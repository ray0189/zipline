//! Large files that arrive in parts, and that can be continued after an interruption.
//!
//! The parts go into a temporary file next to the target. A list beside it records the checksum of
//! every part that is complete. A later attempt for the same file checks those parts and keeps them.

use super::copy::{Buffer, PAGE};
use super::local::from_unix;
use super::*;
use crate::os::{self, publish, set_end, set_sparse};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

const MAGIC: &[u8; 8] = b"ZLPARTS1";
const HEAD: usize = 32;
const RECORD: usize = 56;

pub struct PartFile {
    tmp: PathBuf,
    list: PathBuf,
    dst: PathBuf,
    /// `None` until the end if the source did not say.
    size: Option<u64>,
    mtime: Option<i64>,
    mode: Option<u32>,
    replace: bool,
    /// The open list, which nobody else can open meanwhile. `None` once the upload has ended.
    state: Mutex<Option<State>>,
}

struct State {
    file: File,
    /// `(offset, length, checksum)` of the complete parts.
    parts: HashMap<usize, (u64, u64, blake3::Hash)>,
}

/// Temporary files of unfinished transfers, which listings leave out.
pub fn is_temporary(name: &str) -> bool {
    // Windows ignores case, so another spelling is the same file.
    let name = name.to_ascii_lowercase();
    name.starts_with('.') && (name.ends_with(".zipline-part") || name.ends_with(".zipline-list"))
}

impl PartFile {
    pub fn open(dst: &Path, meta: &Entry, parts: usize, replace: bool) -> Result<Self> {
        let name = dst.file_name().unwrap_or_default().to_string_lossy();
        let short = shorten(&name);
        let id = &blake3::hash(name.to_lowercase().as_bytes()).to_hex()[..8];
        let tmp = dst.with_file_name(format!(".{short}.{id}.zipline-part"));
        let list = dst.with_file_name(format!(".{short}.{id}.zipline-list"));
        let mut file = os::open_alone(&list).map_err(|e| {
            if e.kind() == ErrorKind::ResourceBusy { io::Error::new(e.kind(), "Another transfer is writing this file right now") } else { e }
        })?;
        let mut head = [0; HEAD];
        head[..8].copy_from_slice(MAGIC);
        head[8..16].copy_from_slice(&meta.size.to_le_bytes());
        head[16..24].copy_from_slice(&meta.mtime.unwrap_or(0).to_le_bytes());
        head[24..].copy_from_slice(&(parts as u64).to_le_bytes());
        let mut old = vec![];
        // One record per part and some for repeated ones. A longer list is not ours.
        let most = (HEAD + parts.saturating_mul(2).saturating_add(1000).saturating_mul(RECORD)).min(64 << 20) as u64;
        if file.metadata()?.len() <= most {
            file.read_to_end(&mut old)?;
        }
        // Without a date there is no telling whether the source is still the same file.
        let same = meta.mtime.is_some() && old.starts_with(&head) && fs::metadata(&tmp).is_ok_and(|m| m.len() == meta.size);
        let mut found = HashMap::new();
        if same {
            for r in old[HEAD..].as_chunks::<RECORD>().0 {
                let n = |i: usize| u64::from_le_bytes(r[i..i + 8].try_into().unwrap());
                found.insert(n(0) as usize, (n(8), n(16), blake3::Hash::from_bytes(r[24..].try_into().unwrap())));
            }
            // A crash can leave half a record at the end.
            let whole = HEAD + (old.len() - HEAD) / RECORD * RECORD;
            file.set_len(whole as u64)?;
            file.seek(SeekFrom::End(0))?;
        } else {
            file.set_len(0)?;
            file.rewind()?;
            file.write_all(&head)?;
        }
        let up = Self { tmp, list, dst: dst.into(), size: (!meta.size_unknown).then_some(meta.size), mtime: meta.mtime, mode: meta.mode, replace, state: Mutex::new(Some(State { file, parts: found })) };
        if !same {
            // A file from an earlier attempt could have other permissions.
            let _ = fs::remove_file(&up.tmp);
            let r = os::new_file(meta.mode).create_new(true).open(&up.tmp).and_then(|f| {
                // Without this, NTFS writes zeros up to the offset of every part that lands early.
                set_sparse(&f, true);
                f.set_len(meta.size)
            });
            if let Err(e) = r {
                up.abort();
                return Err(e.into());
            }
        }
        Ok(up)
    }
}

/// Remove the files of an upload and let go of its list. Windows can only remove the list once it is
/// closed. Elsewhere it must stay locked until then, or these could be the files of the next upload.
fn end(state: &mut Option<State>, files: &[&Path]) {
    if cfg!(windows) {
        *state = None;
    }
    for f in files {
        let _ = fs::remove_file(f);
    }
    *state = None;
}

fn ended() -> anyhow::Error {
    err(ErrorKind::NotFound, "This upload has already ended")
}

impl Upload for PartFile {
    fn have(&self, index: usize, offset: u64, len: u64) -> Option<blake3::Hash> {
        let (o, l, want) = *self.state.lock().unwrap().as_ref()?.parts.get(&index)?;
        // The list may have reached the disk before the data did, so look at the data.
        let good = (o, l) == (offset, len) && hash_range(&self.tmp, offset, len).is_ok_and(|h| h == want);
        if !good {
            self.state.lock().unwrap().as_mut()?.parts.remove(&index);
        }
        good.then_some(want)
    }

    fn write_part(&self, index: usize, offset: u64, len: u64, src: &mut dyn Read) -> Result<()> {
        if self.size.is_some_and(|size| offset.checked_add(len).is_none_or(|end| end > size)) {
            return Err(err(ErrorKind::InvalidInput, "This part lies outside of the file"));
        }
        // Each part has its own handle: Windows serialises requests on a shared one.
        // On Windows, going past the file cache makes writing three times faster here. It needs whole
        // pages, so only the last part of the file may end in the middle of one.
        let page = PAGE as u64;
        let last = self.size == Some(offset.wrapping_add(len));
        let direct = offset % page == 0 && self.size.is_some() && (last || len % page == 0);
        let (f, direct) = match direct.then(|| os::open_uncached(&self.tmp)).flatten() {
            Some(f) => (f, true),
            None => (File::options().write(true).open(&self.tmp)?, false),
        };
        let mut hasher = blake3::Hasher::new();
        let mut buf = Buffer::new(1 << 20);
        let mut done = 0;
        while done < len {
            let want = buf.len().min((len - done) as usize);
            let n = read_full(src, &mut buf[..want])?;
            if n == 0 && len == u64::MAX && self.size.is_none() {
                // An earlier attempt may have been longer.
                f.set_len(offset + done)?;
                break;
            }
            if n == 0 {
                return Err(io::Error::from(ErrorKind::UnexpectedEof).into());
            }
            hasher.update(&buf[..n]);
            let end = if direct { n.next_multiple_of(PAGE) } else { n };
            buf[n..end].fill(0);
            let mut at = 0;
            while at < end {
                at += os::write_at(&f, &buf[at..end], offset + done + at as u64)?;
            }
            done += n as u64;
        }
        if direct && last && !len.is_multiple_of(page) {
            set_end(&f, offset + len)?;
        }
        let hash = hasher.finalize();
        let mut record = [0; RECORD];
        for (i, v) in [index as u64, offset, done].into_iter().enumerate() {
            record[i * 8..i * 8 + 8].copy_from_slice(&v.to_le_bytes());
        }
        record[24..].copy_from_slice(hash.as_bytes());
        let mut state = self.state.lock().unwrap();
        let s = state.as_mut().ok_or_else(ended)?;
        s.file.write_all(&record)?;
        s.parts.insert(index, (offset, done, hash));
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let s = state.as_ref().ok_or_else(ended)?;
        let mut parts: Vec<_> = s.parts.values().map(|p| (p.0, p.1)).collect();
        parts.sort_unstable();
        let covered = parts.iter().try_fold(0, |at, (o, l)| (*o == at).then_some(o + l));
        if parts.is_empty() || covered.is_none() || self.size.is_some_and(|s| covered != Some(s)) {
            return Err(err(ErrorKind::InvalidData, "Some parts of the file are missing"));
        }
        let f = File::options().write(true).open(&self.tmp)?;
        set_sparse(&f, false);
        if let Some(size) = self.size {
            // Uncached writes end with a whole page.
            f.set_len(size)?;
        }
        if let Some(t) = self.mtime.and_then(from_unix) {
            f.set_modified(t)?;
        }
        drop(f);
        publish(&self.tmp, &self.dst, self.replace, self.mode)?;
        end(&mut state, &[&self.list]);
        Ok(())
    }

    fn abort(&self) {
        let mut state = self.state.lock().unwrap();
        if state.is_some() {
            end(&mut state, &[&self.tmp, &self.list]);
        }
    }

    fn suspend(&self) {
        *self.state.lock().unwrap() = None;
    }
}

pub fn hash_range(path: &Path, offset: u64, len: u64) -> Result<blake3::Hash> {
    let mut f = File::open(path)?;
    f.seek(SeekFrom::Start(offset))?;
    let mut h = blake3::Hasher::new();
    let mut buf = vec![0; 1 << 20];
    let mut f = f.take(len);
    loop {
        match read_full(&mut f, &mut buf)? {
            0 => return Ok(h.finalize()),
            n => h.update(&buf[..n]),
        };
    }
}
