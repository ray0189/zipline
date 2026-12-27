//! Large files go through a ring of buffers with several reads in flight, past the system's file
//! cache, so a big copy neither waits for the source between blocks nor pushes everything else out of
//! memory.

use super::{Buffer, Contents, PAGE, Watch, changed, write_small};
use crate::os::set_end;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::*;
use windows_sys::Win32::System::Threading::CreateEventW;

const UNCACHED: u32 = FILE_FLAG_OVERLAPPED | FILE_FLAG_NO_BUFFERING;

/// Create `to`, fill it, and give it the attributes and alternate streams of the original.
pub fn copy_file(src: &File, from: &str, to: &str, meta: &Metadata, contents: Contents) -> io::Result<()> {
    const KEPT: u32 = FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM | FILE_ATTRIBUTE_ARCHIVE | FILE_ATTRIBUTE_NOT_CONTENT_INDEXED | FILE_ATTRIBUTE_ENCRYPTED;
    let has = |m: &Metadata, a: u32| m.file_attributes() & a != 0;
    let flags = if matches!(contents, Contents::Large(_)) { UNCACHED } else { 0 };
    let mut dst = OpenOptions::new().write(true).create_new(true).attributes(meta.file_attributes() & KEPT).custom_flags(flags).open(to)?;
    let r = (|| {
        if has(meta, FILE_ATTRIBUTE_ENCRYPTED) && !has(&dst.metadata()?, FILE_ATTRIBUTE_ENCRYPTED) {
            return Err(io::Error::new(ErrorKind::Unsupported, "This file is encrypted, and the destination cannot store it encrypted"));
        }
        match contents {
            Contents::Small(data) => write_small(&mut dst, data)?,
            Contents::Large(watch) => {
                // Reserving the space up front reduces fragmentation and reports a full disk immediately.
                set_end(&dst, meta.len())?;
                let direct = OpenOptions::new().read(true).custom_flags(UNCACHED).open(from)?;
                copy_large(&direct, &dst, meta.len(), watch)?;
                set_end(&dst, meta.len())?;
            }
        }
        copy_streams(src, from, to)?;
        dst.set_modified(meta.modified()?)?;
        drop(dst);
        // Last, because streams cannot be added to a read-only file.
        if has(meta, FILE_ATTRIBUTE_READONLY) {
            fs::set_permissions(to, meta.permissions())?;
        }
        Ok(())
    })();
    if r.is_err() {
        let _ = fs::remove_file(to);
    }
    r
}

fn check(ok: i32) -> io::Result<()> {
    if ok != 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// One buffer and the request that is using it.
struct Slot {
    buf: Buffer,
    /// Boxed because Windows writes to it until the request is done.
    io: Box<OVERLAPPED>,
    _event: OwnedHandle,
    pending: Option<HANDLE>,
}

impl Slot {
    fn new(len: usize) -> io::Result<Self> {
        // SAFETY: creates an unnamed manual-reset event that `OwnedHandle` closes.
        let event = unsafe { CreateEventW(null(), 1, 0, null()) };
        if event.is_null() {
            return Err(io::Error::last_os_error());
        }
        let event_handle = unsafe { OwnedHandle::from_raw_handle(event as _) };
        let io = Box::new(OVERLAPPED { hEvent: event, ..Default::default() });
        Ok(Self { buf: Buffer::new(len), io, _event: event_handle, pending: None })
    }

    fn start(&mut self, file: &File, offset: u64, len: usize, write: bool) -> io::Result<()> {
        assert!(self.pending.is_none() && len <= self.buf.layout.size());
        let h = file.as_raw_handle() as HANDLE;
        self.io.Anonymous.Anonymous.Offset = offset as u32;
        self.io.Anonymous.Anonymous.OffsetHigh = (offset >> 32) as u32;
        // SAFETY: the buffer and OVERLAPPED stay in place until `wait` or `drop` has seen the end of the request.
        let ok = unsafe {
            if write {
                WriteFile(h, self.buf.ptr, len as u32, null_mut(), &mut *self.io)
            } else {
                ReadFile(h, self.buf.ptr, len as u32, null_mut(), &mut *self.io)
            }
        };
        if ok == 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                return Err(e);
            }
        }
        self.pending = Some(h);
        Ok(())
    }

    /// Wait for the request and return how many bytes it moved.
    fn wait(&mut self) -> io::Result<usize> {
        let Some(h) = self.pending.take() else { return Ok(0) };
        let mut n = 0;
        // SAFETY: `h` belongs to a file that outlives the slot, and the request was started on it.
        check(unsafe { GetOverlappedResult(h, &*self.io, &mut n, 1) })?;
        Ok(n as usize)
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        if let Some(h) = self.pending {
            // SAFETY: as in `wait`. The buffer may only be freed once Windows has let go of it.
            unsafe { CancelIoEx(h, &*self.io) };
            let _ = self.wait();
        }
    }
}

fn copy_large(src: &File, dst: &File, size: u64, watch: &mut dyn Watch) -> io::Result<()> {
    // Larger blocks and more requests at once made no difference on NVMe drives.
    const READS: u64 = 3;
    const WRITES: u64 = 1;
    let (block, reads, writes) = (4 << 20, READS, WRITES);
    let blocks = size.div_ceil(block as u64);
    let ring = (reads + writes).min(blocks);
    let len = |i: u64| (size - i * block as u64).min(block as u64) as usize;
    let mut slots = (0..ring).map(|_| Slot::new(block)).collect::<io::Result<Vec<_>>>()?;
    for i in 0..ring {
        slots[i as usize].start(src, i * block as u64, len(i).next_multiple_of(PAGE), false)?;
    }
    // Blocks are written in order, because NTFS fills any gap before a write with zeros first.
    for i in 0..blocks {
        let s = &mut slots[(i % ring) as usize];
        let n = len(i);
        if s.wait()? < n {
            return Err(changed());
        }
        let padded = n.next_multiple_of(PAGE);
        // SAFETY: the read is done, it filled `n` bytes, and `padded` is within the buffer.
        unsafe {
            s.buf.ptr.add(n).write_bytes(0, padded - n);
            watch.block(std::slice::from_raw_parts(s.buf.ptr, n))?;
        }
        s.start(dst, i * block as u64, padded, true)?;
        // Finish the oldest write and use its buffer to read further ahead.
        if i + 1 >= writes {
            let old = i + 1 - writes;
            let s = &mut slots[(old % ring) as usize];
            finish_write(s, len(old))?;
            let next = old + ring;
            if next < blocks {
                s.start(src, next * block as u64, len(next).next_multiple_of(PAGE), false)?;
            }
        }
    }
    for i in blocks.saturating_sub(writes)..blocks {
        finish_write(&mut slots[(i % ring) as usize], len(i))?;
    }
    Ok(())
}

fn finish_write(s: &mut Slot, len: usize) -> io::Result<()> {
    if s.pending.is_some() && s.wait()? < len {
        return Err(io::Error::from(ErrorKind::WriteZero));
    }
    Ok(())
}

/// Alternate data streams, such as the mark Windows puts on downloaded files.
fn copy_streams(src: &File, from: &str, to: &str) -> io::Result<()> {
    for name in stream_names(src) {
        let mut a = File::open(format!("{from}{name}"))?;
        let mut b = match File::create(format!("{to}{name}")) {
            Ok(f) => f,
            // FAT, exFAT and some servers have no streams.
            Err(e) if matches!(e.raw_os_error().map(|c| c as u32), Some(ERROR_INVALID_NAME | ERROR_NOT_SUPPORTED | ERROR_INVALID_PARAMETER)) => return Ok(()),
            Err(e) => return Err(e),
        };
        io::copy(&mut a, &mut b)?;
    }
    Ok(())
}

/// Names like `:Zone.Identifier:$DATA`, without the main stream.
fn stream_names(f: &File) -> Vec<String> {
    let mut buf = vec![0u64; 64];
    loop {
        let bytes = size_of_val(&buf[..]);
        // SAFETY: the pointer and size describe `buf`.
        let ok = unsafe { GetFileInformationByHandleEx(f.as_raw_handle() as _, FileStreamInfo, buf.as_mut_ptr() as _, bytes as u32) };
        if ok != 0 {
            break;
        }
        match unsafe { GetLastError() } {
            ERROR_MORE_DATA if bytes < 1 << 20 => buf.resize(buf.len() * 4, 0),
            _ => return vec![],
        }
    }
    // SAFETY: any initialised memory can be viewed as bytes.
    let raw = unsafe { std::slice::from_raw_parts(buf.as_ptr() as *const u8, size_of_val(&buf[..])) };
    let u32_at = |i: usize| u32::from_le_bytes(raw[i..i + 4].try_into().unwrap()) as usize;
    let (mut at, mut out) = (0, vec![]);
    loop {
        // Layout: next entry (4), name length (4), size (8), allocated size (8), name.
        let name: Vec<u16> = raw[at + 24..at + 24 + u32_at(at + 4)].as_chunks::<2>().0.iter().map(|c| u16::from_le_bytes(*c)).collect();
        let name = String::from_utf16_lossy(&name);
        if !name.is_empty() && name != "::$DATA" {
            out.push(name);
        }
        match u32_at(at) {
            0 => return out,
            n => at += n,
        }
    }
}
