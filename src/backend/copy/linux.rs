//! Large files are copied by the kernel, which shares the data between both files on Btrfs and XFS and
//! lets a file server copy by itself. When the contents have to be checked they pass through here.

use super::{Buffer, Contents, Watch, changed, write_small};
use crate::os;
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind, Read, Write};
use std::os::fd::AsRawFd;
use std::ptr::null_mut;

/// How much to copy between two looks at pause, cancel and the speed limit.
const STEP: usize = 8 << 20;

/// Create `to`, fill it, and give it the date and permissions of the original.
pub fn copy_file(src: &File, _from: &str, to: &str, meta: &Metadata, contents: Contents) -> io::Result<()> {
    let mode = os::mode(meta);
    let mut dst = os::new_file(mode).create_new(true).open(to)?;
    let r = (|| {
        match contents {
            Contents::Small(data) => write_small(&mut dst, data)?,
            Contents::Large(watch) => copy_large(src, &dst, meta.len(), watch)?,
        }
        dst.set_modified(meta.modified()?)?;
        os::restrict(&dst, mode)
    })();
    if r.is_err() {
        let _ = fs::remove_file(to);
    }
    r
}

fn copy_large(mut src: &File, mut dst: &File, size: u64, watch: &mut dyn Watch) -> io::Result<()> {
    // SAFETY: only a hint about an open file.
    unsafe { libc::posix_fadvise(src.as_raw_fd(), 0, 0, libc::POSIX_FADV_SEQUENTIAL) };
    let mut left = size;
    while left > 0 && !watch.needs_data() {
        // SAFETY: both files are open. Without offsets, both positions move along.
        let n = unsafe { libc::copy_file_range(src.as_raw_fd(), null_mut(), dst.as_raw_fd(), null_mut(), left.min(STEP as u64) as usize, 0) };
        match n {
            // Not every pair of file systems can do this. Reading and writing goes on from here, and
            // reports whatever is really wrong.
            ..=0 => break,
            n => {
                watch.unseen(n as u64)?;
                left -= n as u64;
            }
        }
    }
    let mut buf = Buffer::new(1 << 20);
    while left > 0 {
        let n = buf.len().min(left as usize);
        src.read_exact(&mut buf[..n]).map_err(|e| if e.kind() == ErrorKind::UnexpectedEof { changed() } else { e })?;
        watch.block(&buf[..n])?;
        dst.write_all(&buf[..n])?;
        left -= n as u64;
    }
    Ok(())
}
