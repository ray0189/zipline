//! Storage backends. Everything the engine can read from or write to implements [`Backend`].

pub mod copy;
pub mod ftp;
pub mod http;
pub mod link;
pub mod local;
pub mod partial;
pub mod s3;
pub mod sftp;
pub mod webdav;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::io::{self, ErrorKind, Read};
use std::sync::Arc;

/// One file or folder in a listing.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Entry {
    pub name: String,
    pub path: String,
    pub is_dir: bool,
    /// Symbolic links and junctions are listed but never followed while copying.
    pub is_link: bool,
    pub hidden: bool,
    pub size: u64,
    /// The server did not say how large the file is. `size` is 0.
    pub size_unknown: bool,
    /// Last modification, in seconds since the Unix epoch.
    pub mtime: Option<i64>,
    /// Who may read, write and run the file, as on Unix. Windows and some servers do not say.
    pub mode: Option<u32>,
}

/// What a backend can do for files under a given path. The engine plans around this.
#[derive(Clone, Copy, Debug)]
pub struct Caps {
    /// Any byte range of a file can be read independently.
    pub ranged_read: bool,
    /// Parts of one file can be written at the same time.
    pub parallel_write: bool,
    /// Preferred part size when a large file is split.
    pub part_size: u64,
    /// How many files or parts to work on at once by default.
    pub workers: usize,
    /// Copies keep the modification time of the original.
    pub keeps_mtime: bool,
    /// `A.txt` and `a.txt` are the same file.
    pub ignores_case: bool,
}

/// A small file that is completely in memory.
pub struct NewContents<'a> {
    pub path: &'a str,
    pub mtime: Option<i64>,
    /// See [`Entry::mode`].
    pub mode: Option<u32>,
    pub data: &'a [u8],
    /// Something may be there already and is to be replaced.
    pub replace: bool,
}

pub trait Backend: Send + Sync {
    /// Two backends with the same id see the same files under the same paths.
    fn id(&self) -> String;
    /// The folder to show first.
    fn home(&self) -> String;
    fn caps(&self, path: &str) -> Caps;
    fn list(&self, dir: &str) -> Result<Vec<Entry>>;
    /// Look up one file as it is right now.
    fn stat(&self, path: &str) -> Result<Entry> {
        let l = self.list(&self.parent(path).unwrap_or_default())?;
        l.into_iter().find(|e| e.path == path).ok_or_else(|| err(ErrorKind::NotFound, "The file is gone"))
    }
    fn parent(&self, path: &str) -> Option<String>;
    /// Path of `name` inside `dir`. `name` must have been through [`Backend::clean_name`].
    fn join(&self, dir: &str, name: &str) -> String;
    /// Turn a name from another system into one that is valid and safe here.
    fn clean_name(&self, name: &str) -> String {
        clean_unix_name(name)
    }
    /// Create a folder. Succeeds if it already exists.
    fn mkdir(&self, path: &str) -> Result<()>;
    fn remove_file(&self, path: &str) -> Result<()>;
    /// Remove a folder only if it is empty.
    fn remove_empty_dir(&self, path: &str) -> Result<()>;
    /// Give a file or folder another name in the same folder. Fails if that name is taken.
    fn rename(&self, _entry: &Entry, _to: &str) -> Result<()> {
        Err(err(ErrorKind::Unsupported, "Nothing can be renamed here"))
    }
    /// Read `len` bytes from `offset`. `len == u64::MAX` reads to the end.
    fn open_read(&self, path: &str, offset: u64, len: u64) -> Result<Box<dyn Read + Send>>;
    /// Start writing a file in `parts` parts. Nothing shows up under `path` before `finish`.
    /// Without `replace`, finishing fails if something is there by then, where the server allows that.
    fn create(&self, path: &str, meta: &Entry, parts: usize, replace: bool) -> Result<Box<dyn Upload>>;
    /// Files have a local path, so [`copy`] can work on them directly.
    fn is_local(&self) -> bool {
        false
    }
    /// Many small files can travel in one request, which avoids waiting for an answer per file.
    fn bundles(&self) -> bool {
        false
    }
    /// Read several small files.
    fn get_many(&self, paths: &[String]) -> Result<Vec<Result<Vec<u8>>>> {
        let read = |p: &String| {
            let mut b = vec![];
            self.open_read(p, 0, u64::MAX)?.read_to_end(&mut b)?;
            Ok(b)
        };
        Ok(paths.iter().map(read).collect())
    }
    /// Write several small files. With `check`, each is read back and compared.
    fn put_many(&self, files: &[NewContents], check: bool) -> Result<Vec<Result<()>>> {
        let write = |f: &NewContents| {
            let meta = Entry { size: f.data.len() as u64, mtime: f.mtime, mode: f.mode, ..Default::default() };
            let up = self.create(f.path, &meta, 1, f.replace)?;
            up.write_part(0, 0, meta.size, &mut &f.data[..]).and_then(|_| up.finish()).inspect_err(|_| up.abort())?;
            if check && self.get_many(&[f.path.into()])?.remove(0)? != f.data {
                let _ = self.remove_file(f.path);
                return Err(err(ErrorKind::InvalidData, "The copy did not match the original and was deleted"));
            }
            Ok(())
        };
        Ok(files.iter().map(write).collect())
    }
    /// BLAKE3 of a part of a file, for backends that can compute it without sending the file here.
    fn hash_range(&self, _path: &str, _offset: u64, _len: u64) -> Option<Result<blake3::Hash>> {
        None
    }
}

pub trait Upload: Send + Sync {
    /// Write one part. May be called again for the same part after a failure.
    fn write_part(&self, index: usize, offset: u64, len: u64, src: &mut dyn Read) -> Result<()>;
    /// Publish the finished file under its real name, replacing any existing file.
    fn finish(&self) -> Result<()>;
    /// Throw away everything written so far.
    fn abort(&self);
    /// Stop for now. Backends that can continue later keep the parts that are complete.
    fn suspend(&self) {
        self.abort();
    }
    /// Checksum of a part that is already there from an earlier attempt.
    fn have(&self, _index: usize, _offset: u64, _len: u64) -> Option<blake3::Hash> {
        None
    }
}

pub type Store = Arc<dyn Backend>;

fn taken() -> anyhow::Error {
    err(ErrorKind::AlreadyExists, "There is already something with this name")
}

pub fn err(kind: ErrorKind, msg: impl Into<String>) -> anyhow::Error {
    io::Error::new(kind, msg.into()).into()
}

/// Errors that another attempt cannot fix.
pub fn is_permanent(e: &anyhow::Error) -> bool {
    e.chain().filter_map(|c| c.downcast_ref::<io::Error>()).any(|e| {
        matches!(
            e.kind(),
            ErrorKind::NotFound
                | ErrorKind::PermissionDenied
                | ErrorKind::AlreadyExists
                | ErrorKind::StorageFull
                | ErrorKind::InvalidInput
                | ErrorKind::InvalidData
                | ErrorKind::InvalidFilename
                | ErrorKind::IsADirectory
                | ErrorKind::NotADirectory
                | ErrorKind::ReadOnlyFilesystem
                | ErrorKind::FileTooLarge
                | ErrorKind::Unsupported
        )
    })
}

pub fn clean_unix_name(name: &str) -> String {
    let s: String = name.chars().map(|c| if c == '/' || c.is_control() { '_' } else { c }).collect();
    match s.as_str() {
        "" | "." | ".." => "_".into(),
        _ => s,
    }
}

pub fn unix_join(dir: &str, name: &str) -> String {
    format!("{}/{name}", dir.trim_end_matches('/'))
}

pub fn unix_parent(path: &str) -> Option<String> {
    let p = path.trim_end_matches('/');
    let i = p.rfind('/')?;
    Some(if i == 0 { "/".into() } else { p[..i].into() })
}

/// The start of a name, so that something can be added without making it too long. Linux counts bytes.
fn shorten(name: &str) -> String {
    let mut n = 0;
    name.chars().take(60).take_while(|c| (n += c.len_utf8(), n <= 180).1).collect()
}

/// Name for the temporary file that sits next to `name` until a transfer is complete.
pub fn temp_name(name: &str) -> String {
    use std::hash::{BuildHasher, RandomState};
    format!(".{}.{:08x}.zipline-part", shorten(name), RandomState::new().hash_one(name) as u32)
}

/// Fill `buf` as far as possible; a short count means end of file.
pub fn read_full(src: &mut dyn Read, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match src.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}
