//! Local disks, and anything Windows exposes as a path: SMB shares, mapped drives, NFS mounts.

use super::*;
use std::ffi::c_void;
use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use windows_sys::Win32::NetworkManagement::WNet::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::*;

const MB: u64 = 1 << 20;

pub struct Local {
    home: String,
}

pub fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

/// `\\?\` form of an absolute path, which lifts the 260 character limit.
pub fn verbatim(path: &str) -> String {
    let p = path.replace('/', "\\");
    if p.starts_with(r"\\?\") || p.starts_with(r"\\.\") {
        p
    } else if let Some(unc) = p.strip_prefix(r"\\") {
        format!(r"\\?\UNC\{unc}")
    } else {
        format!(r"\\?\{p}")
    }
}

pub fn unix_secs(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

/// `None` for dates that Windows cannot store. Servers can send any number.
pub fn from_unix(secs: i64) -> Option<SystemTime> {
    let d = Duration::from_secs(secs.unsigned_abs());
    if secs >= 0 { UNIX_EPOCH.checked_add(d) } else { UNIX_EPOCH.checked_sub(d) }
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Disk {
    Solid,
    Spinning,
    Network,
}

/// Which kind of device a path lives on. Spinning disks get slower when read in parallel.
pub fn disk_kind(path: &str) -> Disk {
    if path.starts_with(r"\\") && !path.starts_with(r"\\?\") {
        return Disk::Network;
    }
    let mut vol = [0u16; 512];
    let p = wide(path);
    if unsafe { GetVolumePathNameW(p.as_ptr(), vol.as_mut_ptr(), vol.len() as u32) } == 0 {
        return Disk::Solid;
    }
    const DRIVE_REMOTE: u32 = 4;
    if unsafe { GetDriveTypeW(vol.as_ptr()) } == DRIVE_REMOTE {
        return Disk::Network;
    }
    let root = String::from_utf16_lossy(&vol[..vol.iter().position(|&c| c == 0).unwrap_or(0)]);
    let device = format!(r"\\.\{}", root.trim_end_matches('\\'));
    let Ok(dev) = OpenOptions::new().access_mode(0).share_mode(7).open(device) else {
        return Disk::Solid;
    };
    let query = STORAGE_PROPERTY_QUERY { PropertyId: StorageDeviceSeekPenaltyProperty, QueryType: 0, AdditionalParameters: [0] };
    let mut out = DEVICE_SEEK_PENALTY_DESCRIPTOR { Version: 0, Size: 0, IncursSeekPenalty: 0 };
    let mut n = 0;
    let ok = unsafe {
        DeviceIoControl(
            dev.as_raw_handle() as _,
            IOCTL_STORAGE_QUERY_PROPERTY,
            &query as *const _ as *const c_void,
            size_of_val(&query) as u32,
            &mut out as *mut _ as *mut c_void,
            size_of_val(&out) as u32,
            &mut n,
            std::ptr::null_mut(),
        )
    };
    if ok != 0 && out.IncursSeekPenalty != 0 { Disk::Spinning } else { Disk::Solid }
}

/// Sign in to a network share with a user name and password.
pub fn connect_share(share: &str, user: &str, password: &str) -> Result<()> {
    let mut remote = wide(share.trim_end_matches('\\'));
    let (user, password) = (wide(user), wide(password));
    let res = NETRESOURCEW { dwType: RESOURCETYPE_DISK, lpRemoteName: remote.as_mut_ptr(), ..Default::default() };
    match unsafe { WNetAddConnection2W(&res, password.as_ptr(), user.as_ptr(), CONNECT_TEMPORARY) } {
        0 => Ok(()),
        code => Err(io::Error::from_raw_os_error(code as i32).into()),
    }
}

/// `(free, total)` bytes on the volume that holds `path`.
pub fn disk_space(path: &str) -> Option<(u64, u64)> {
    let p = wide(path);
    let (mut free, mut total) = (0, 0);
    (unsafe { GetDiskFreeSpaceExW(p.as_ptr(), &mut free, &mut total, std::ptr::null_mut()) } != 0).then_some((free, total))
}

/// Give a finished file its real name.
pub fn publish(tmp: &Path, dst: &Path, replace: bool) -> io::Result<()> {
    if replace {
        return fs::rename(tmp, dst);
    }
    let w = |p: &Path| wide(verbatim(&p.to_string_lossy()));
    if unsafe { MoveFileExW(w(tmp).as_ptr(), w(dst).as_ptr(), 0) } != 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    Err(if e.kind() == ErrorKind::AlreadyExists { io::Error::new(e.kind(), "Another program created this file in the meantime") } else { e })
}

/// Mark a file as sparse, so that skipped ranges cost nothing, or clear the mark. File systems
/// without sparse files ignore this.
pub fn set_sparse(f: &File, on: bool) {
    let info = FILE_SET_SPARSE_BUFFER { SetSparse: on as _ };
    let (mut n, null) = (0, std::ptr::null_mut());
    unsafe { DeviceIoControl(f.as_raw_handle() as _, FSCTL_SET_SPARSE, &info as *const _ as _, size_of_val(&info) as u32, null, 0, &mut n, null as _) };
}

impl Local {
    pub fn new(home: Option<String>) -> Self {
        let home = home.or_else(|| std::env::var("USERPROFILE").ok()).unwrap_or_default();
        Self { home }
    }

    fn drives() -> Vec<Entry> {
        let mask = unsafe { GetLogicalDrives() };
        (0..26)
            .filter(|i| mask & (1 << i) != 0)
            .map(|i| format!("{}:\\", (b'A' + i as u8) as char))
            .map(|root| {
                let mut label = [0u16; 128];
                let r = wide(&root);
                let null = std::ptr::null_mut();
                unsafe { GetVolumeInformationW(r.as_ptr(), label.as_mut_ptr(), 128, null, null, null, std::ptr::null_mut(), 0) };
                let label = String::from_utf16_lossy(&label[..label.iter().position(|&c| c == 0).unwrap_or(0)]);
                let label = if label.is_empty() { "Local Disk".into() } else { label };
                Entry { name: format!("{label} ({})", &root[..2]), path: root, is_dir: true, ..Default::default() }
            })
            .collect()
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
        let disk = disk_kind(path);
        Caps {
            ranged_read: disk != Disk::Spinning,
            parallel_write: disk != Disk::Spinning,
            part_size: 16 * MB,
            workers: if disk == Disk::Spinning { 2 } else { 16 },
            keeps_mtime: true,
            ignores_case: true,
        }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        if dir.is_empty() {
            return Ok(Self::drives());
        }
        let mut out = vec![];
        for e in fs::read_dir(dir)? {
            let e = e?;
            let m = e.metadata()?;
            let path = e.path();
            let is_link = m.file_type().is_symlink();
            const HIDDEN_OR_SYSTEM: u32 = 2 | 4;
            out.push(Entry {
                name: e.file_name().to_string_lossy().into_owned(),
                is_dir: m.is_dir() || is_link && path.is_dir(),
                path: path.to_string_lossy().into_owned(),
                is_link,
                hidden: m.file_attributes() & HIDDEN_OR_SYSTEM != 0,
                size: if m.is_file() { m.len() } else { 0 },
                size_unknown: false,
                mtime: m.modified().ok().map(unix_secs),
            });
        }
        Ok(out)
    }

    fn stat(&self, path: &str) -> Result<Entry> {
        let m = fs::metadata(path)?;
        Ok(Entry { path: path.into(), is_dir: m.is_dir(), size: if m.is_file() { m.len() } else { 0 }, mtime: m.modified().ok().map(unix_secs), ..Default::default() })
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
        let s: String = name
            .chars()
            .map(|c| if c.is_control() || r#"<>:"/\|?*"#.contains(c) { '_' } else { c })
            .collect();
        let trimmed = s.trim_end_matches(['.', ' ']);
        let mut s = if trimmed.len() < s.len() { format!("{trimmed}_") } else { s };
        // Device names such as `CON` or `com1.txt` cannot be used as file names.
        let stem = s.split('.').next().unwrap_or("").trim_end().to_ascii_uppercase();
        let numbered = (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.chars().count() == 4
            && stem.ends_with(|c: char| c.is_ascii_digit() || "¹²³".contains(c));
        // Names of unfinished transfers: a server must not be able to plant parts of a later one.
        if numbered || partial::is_temporary(&s) || matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
            s.insert(0, '_');
        }
        if s.is_empty() { "_".into() } else { s }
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
        let f = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        let up = LocalUpload { tmp, dst, mtime: meta.mtime, replace };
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
    replace: bool,
}

impl Upload for LocalUpload {
    fn write_part(&self, _: usize, offset: u64, len: u64, src: &mut dyn Read) -> Result<()> {
        // Each part has its own handle: Windows serialises requests on a shared one.
        let f = OpenOptions::new().write(true).open(&self.tmp)?;
        let mut buf = vec![0; len.clamp(1, MB) as usize];
        let mut pos = offset;
        let src = &mut src.take(len);
        loop {
            let n = read_full(src, &mut buf)?;
            let mut at = 0;
            while at < n {
                at += f.seek_write(&buf[at..n], pos + at as u64)?;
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
        let f = OpenOptions::new().write(true).open(&self.tmp)?;
        if let Some(t) = self.mtime.and_then(from_unix) {
            f.set_modified(t)?;
        }
        drop(f);
        Ok(publish(&self.tmp, &self.dst, self.replace)?)
    }

    fn abort(&self) {
        let _ = fs::remove_file(&self.tmp);
    }
}
