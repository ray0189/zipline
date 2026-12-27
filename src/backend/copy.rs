//! Zipline's own copy engine for files that both have a local path.
//!
//! Small files are read and written in one step each. How large files are copied depends on the system.

#[cfg(not(windows))]
mod linux;
#[cfg(windows)]
mod windows;

#[cfg(not(windows))]
use linux::copy_file;
#[cfg(windows)]
use windows::copy_file;

use crate::os::{self, verbatim};
use std::alloc::{Layout, alloc_zeroed, dealloc, handle_alloc_error};
use std::cell::RefCell;
use std::fs::{self, File};
use std::io::{self, ErrorKind, Read, Write};
use std::path::Path;

/// Files below this size are copied in one read and one write.
const SMALL: usize = 1 << 20;
pub(super) const PAGE: usize = 4096;

pub trait Watch {
    /// Called with every block, in file order, before it is written. An error stops the copy.
    fn block(&mut self, data: &[u8]) -> io::Result<()>;
    /// Whether `block` has to see the data. Otherwise the system may copy it without showing it.
    fn needs_data(&self) -> bool {
        true
    }
    /// Called instead of `block` for data that was copied unseen.
    fn unseen(&mut self, _len: u64) -> io::Result<()> {
        Ok(())
    }
}

/// Copy `from` to the new file `to`, with its modification time and whatever else the system keeps
/// with a file. Fails if `to` exists. Nothing is left behind after an error.
pub fn copy(from: &str, to: &str, watch: &mut dyn Watch) -> io::Result<()> {
    thread_local!(static BUF: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) });
    let (from, to) = (verbatim(from), verbatim(to));
    let mut src = File::open(&from)?;
    let meta = src.metadata()?;
    if !meta.is_file() {
        return Err(io::Error::new(ErrorKind::InvalidInput, "Not a regular file"));
    }
    if meta.len() > SMALL as u64 {
        return copy_file(&src, &from, &to, &meta, Contents::Large(watch));
    }
    let mut buf = BUF.take();
    buf.resize(SMALL, 0);
    let data = &mut buf[..meta.len() as usize];
    let r = (|| {
        src.read_exact(data).map_err(|e| if e.kind() == ErrorKind::UnexpectedEof { changed() } else { e })?;
        // This may wait for a long time, so the new file must not exist yet.
        watch.block(data)?;
        copy_file(&src, &from, &to, &meta, Contents::Small(data))
    })();
    BUF.set(buf);
    r
}

/// What to put into a new file.
enum Contents<'a> {
    Small(&'a [u8]),
    /// Still to be read from the original.
    Large(&'a mut dyn Watch),
}

pub(super) fn write_small(f: &mut File, data: &[u8]) -> io::Result<()> {
    if data.is_empty() {
        return Ok(());
    }
    // Stating the size first matters: when a new file grows as it is written, Microsoft Defender
    // spends about eight times as long on it, which made copying small files three times slower.
    os::set_end(f, data.len() as u64)?;
    f.write_all(data)
}

/// Write a small file that is already in memory. An existing one is replaced only when the new one is
/// complete. With `check`, the file is read back and compared.
pub fn store(file: &super::NewContents, check: bool) -> anyhow::Result<()> {
    let to = verbatim(file.path);
    let data = file.data;
    let write = |at: &str| -> io::Result<()> {
        let mut f = os::new_file(file.mode).create_new(true).open(at)?;
        let r = (|| {
            write_small(&mut f, data)?;
            if let Some(t) = file.mtime.and_then(super::local::from_unix) {
                f.set_modified(t)?;
            }
            if at == to {
                os::restrict(&f, file.mode)?;
            }
            drop(f);
            if check && fs::read(at)? != data {
                return Err(io::Error::new(ErrorKind::InvalidData, "The copy did not match the original and was deleted"));
            }
            Ok(())
        })();
        if r.is_err() {
            let _ = fs::remove_file(at);
        }
        r
    };
    match write(&to) {
        Err(e) if file.replace && e.kind() == ErrorKind::AlreadyExists => {}
        r => return Ok(r?),
    }
    let name = Path::new(&to).file_name().unwrap_or_default().to_string_lossy();
    let tmp = Path::new(&to).with_file_name(super::temp_name(&name)).to_string_lossy().into_owned();
    write(&tmp)?;
    os::publish(tmp.as_ref(), to.as_ref(), true, file.mode).inspect_err(|_| drop(fs::remove_file(&tmp)))?;
    Ok(())
}

pub(super) fn changed() -> io::Error {
    io::Error::other("The file changed while it was being copied")
}

/// Page-aligned memory, as uncached reads and writes require.
pub(super) struct Buffer {
    ptr: *mut u8,
    layout: Layout,
}

impl Buffer {
    pub(super) fn new(len: usize) -> Self {
        let layout = Layout::from_size_align(len, PAGE).unwrap();
        // SAFETY: the layout is not empty.
        let ptr = unsafe { alloc_zeroed(layout) };
        if ptr.is_null() {
            handle_alloc_error(layout);
        }
        Self { ptr, layout }
    }
}

impl std::ops::Deref for Buffer {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        // SAFETY: allocated with this size and initialised in `new`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.layout.size()) }
    }
}

impl std::ops::DerefMut for Buffer {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: as above, and `self` is borrowed exclusively.
        unsafe { std::slice::from_raw_parts_mut(self.ptr, self.layout.size()) }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with the same layout.
        unsafe { dealloc(self.ptr, self.layout) }
    }
}
