//! Local disks, and anything the system exposes as a path: SMB shares, mapped drives, NFS mounts.

use super::*;
use crate::os;
use std::fs::{self, File};
use std::io::{Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub use os::Disk;

const MB: u64 = 1 << 20;

pub struct Local {
    home: String,
}

pub fn unix_secs(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

/// `None` for dates that the system cannot store. Servers can send any number.
pub fn from_unix(secs: i64) -> Option<SystemTime> {
    let d = Duration::from_secs(secs.unsigned_abs());
    if secs >= 0 { UNIX_EPOCH.checked_add(d) } else { UNIX_EPOCH.checked_sub(d) }
}

impl Local {
    pub fn new(home: Option<String>) -> Self {
        let home = home.unwrap_or_else(os::home);
        Self { home }
    }

}

impl Backend for Local {
    fn id(&self) -> String {
        "local".into()
    }

    fn home(&self) -> String {
        self.home.clone()
    }

    fn caps(&self, path: &str) -> Caps {
        let disk = os::disk_kind(path);
        Caps {
            // Even where parts are not faster, they let an interrupted transfer continue.
            ranged_read: true,
            parallel_write: true,
            part_size: 16 * MB,
            workers: if disk == Disk::Spinning { 2 } else { 16 },
            keeps_mtime: true,
            ignores_case: os::IGNORES_CASE,
        }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        if dir.is_empty() {
            return Ok(os::drives());
        }
        let mut out = vec![];
        for e in fs::read_dir(dir)? {
            let e = e?;
            let m = e.metadata()?;
            let path = e.path();
            let is_link = m.file_type().is_symlink();
            let name = e.file_name().to_string_lossy().into_owned();
            out.push(Entry {
                is_dir: m.is_dir() || is_link && path.is_dir(),
                path: path.to_string_lossy().into_owned(),
                // Pipes, sockets and devices are skipped the same way links are.
                is_link: is_link || !m.is_file() && !m.is_dir(),
                hidden: os::is_hidden(&name, &m),
                name,
                size: if m.is_file() { m.len() } else { 0 },
                size_unknown: false,
                mtime: m.modified().ok().map(unix_secs),
                mode: os::mode(&m),
            });
        }
        Ok(out)
    }

    fn stat(&self, path: &str) -> Result<Entry> {
        let m = fs::metadata(path)?;
        Ok(Entry { path: path.into(), is_dir: m.is_dir(), size: if m.is_file() { m.len() } else { 0 }, mtime: m.modified().ok().map(unix_secs), mode: os::mode(&m), ..Default::default() })
    }

    fn parent(&self, path: &str) -> Option<String> {
        if path.is_empty() {
            return None;
        }
        Some(Path::new(path).parent().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default())
    }

    fn join(&self, dir: &str, name: &str) -> String {
        Path::new(dir).join(name).to_string_lossy().into_owned()
    }

    fn clean_name(&self, name: &str) -> String {
        os::clean_name(name)
    }

    fn mkdir(&self, path: &str) -> Result<()> {
        Ok(fs::create_dir_all(path)?)
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        Ok(fs::remove_file(path)?)
    }

    fn remove_empty_dir(&self, path: &str) -> Result<()> {
        Ok(fs::remove_dir(path)?)
    }

    fn rename(&self, entry: &Entry, to: &str) -> Result<()> {
        os::rename(entry.path.as_ref(), to.as_ref(), false).map_err(|e| match e.kind() {
            ErrorKind::AlreadyExists => super::taken(),
            _ => e.into(),
        })
    }

    fn open_read(&self, path: &str, offset: u64, len: u64) -> Result<Box<dyn Read + Send>> {
        let mut f = File::open(path)?;
        if offset > 0 {
            f.seek(SeekFrom::Start(offset))?;
        }
        Ok(Box::new(f.take(len)))
    }

    fn create(&self, path: &str, meta: &Entry, parts: usize, replace: bool) -> Result<Box<dyn Upload>> {
        let dst = PathBuf::from(path);
        if parts > 1 {
            return Ok(Box::new(partial::PartFile::open(&dst, meta, parts, replace)?));
        }
        let name = dst.file_name().unwrap_or_default().to_string_lossy();
        let tmp = dst.with_file_name(temp_name(&name));
        let f = os::new_file(meta.mode).create_new(true).open(&tmp)?;
        let up = LocalUpload { tmp, dst, mtime: meta.mtime, mode: meta.mode, replace };
        // Reserving the space up front reduces fragmentation and reports a full disk immediately.
        if let Err(e) = f.set_len(meta.size) {
            drop(f);
            up.abort();
            return Err(e.into());
        }
        Ok(Box::new(up))
    }

    fn is_local(&self) -> bool {
        true
    }

    fn put_many(&self, files: &[NewContents], check: bool) -> Result<Vec<Result<()>>> {
        Ok(files.iter().map(|f| copy::store(f, check)).collect())
    }
}

struct LocalUpload {
    tmp: PathBuf,
    dst: PathBuf,
    mtime: Option<i64>,
    mode: Option<u32>,
    replace: bool,
}

impl Upload for LocalUpload {
    fn write_part(&self, _: usize, offset: u64, len: u64, src: &mut dyn Read) -> Result<()> {
        // Each part has its own handle: Windows serialises requests on a shared one.
        let f = File::options().write(true).open(&self.tmp)?;
        let mut buf = vec![0; len.clamp(1, MB) as usize];
        let mut pos = offset;
        let src = &mut src.take(len);
        loop {
            let n = read_full(src, &mut buf)?;
            let mut at = 0;
            while at < n {
                at += os::write_at(&f, &buf[at..n], pos + at as u64)?;
            }
            pos += n as u64;
            if n < buf.len() || pos - offset == len {
                if len == u64::MAX {
                    // An earlier attempt may have been longer.
                    f.set_len(pos)?;
                }
                return Ok(());
            }
        }
    }

    fn finish(&self) -> Result<()> {
        let f = File::options().write(true).open(&self.tmp)?;
        if let Some(t) = self.mtime.and_then(from_unix) {
            f.set_modified(t)?;
        }
        drop(f);
        Ok(os::publish(&self.tmp, &self.dst, self.replace, self.mode)?)
    }

    fn abort(&self) {
        let _ = fs::remove_file(&self.tmp);
    }
}
