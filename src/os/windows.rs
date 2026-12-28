//! What only Windows can do, or does differently.

use super::Disk;
use crate::backend::Entry;
use anyhow::Result;
use std::ffi::c_void;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, ErrorKind};
use std::os::windows::ffi::OsStrExt;
use std::os::windows::fs::{FileExt, MetadataExt, OpenOptionsExt};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use windows_sys::Win32::NetworkManagement::WNet::*;
use windows_sys::Win32::Security::Credentials::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::*;
use windows_sys::Win32::System::Power::{ES_CONTINUOUS, ES_SYSTEM_REQUIRED, SetThreadExecutionState};

/// `A.txt` and `a.txt` are the same file.
pub const IGNORES_CASE: bool = true;

fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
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

pub fn home() -> String {
    std::env::var("USERPROFILE").unwrap_or_default()
}

pub fn config_dir() -> PathBuf {
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("Zipline")
}

pub fn computer_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or("Zipline".into())
}

/// Keep the computer from going to sleep in the middle of a transfer. Counts for the calling thread.
pub fn stay_awake(on: bool) {
    unsafe { SetThreadExecutionState(if on { ES_CONTINUOUS | ES_SYSTEM_REQUIRED } else { ES_CONTINUOUS }) };
}

pub fn clean_name(name: &str) -> String {
    super::windows_name(name)
}

pub fn is_hidden(_name: &str, m: &Metadata) -> bool {
    m.file_attributes() & (FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM) != 0
}

/// Windows has no permission bits.
pub fn mode(_: &Metadata) -> Option<u32> {
    None
}

/// For a new file that is going to have these permission bits.
pub fn new_file(_mode: Option<u32>) -> OpenOptions {
    let mut o = OpenOptions::new();
    o.write(true);
    o
}

/// Take away permissions that the original does not have.
pub fn restrict(_: &File, _mode: Option<u32>) -> io::Result<()> {
    Ok(())
}

pub fn write_at(f: &File, data: &[u8], offset: u64) -> io::Result<usize> {
    f.seek_write(data, offset)
}

/// Open for writes that go past the file cache. They need whole pages at page boundaries.
pub fn open_uncached(path: &Path) -> Option<File> {
    OpenOptions::new().write(true).custom_flags(FILE_FLAG_NO_BUFFERING).open(path).ok()
}

/// Open or create a file that nobody else can open meanwhile.
pub fn open_alone(path: &Path) -> io::Result<File> {
    const SHARING_VIOLATION: i32 = 32;
    OpenOptions::new().read(true).write(true).create(true).truncate(false).share_mode(0).open(path).map_err(|e| {
        if e.raw_os_error() == Some(SHARING_VIOLATION) { ErrorKind::ResourceBusy.into() } else { e }
    })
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

/// Give a finished file its real name.
pub fn publish(tmp: &Path, dst: &Path, replace: bool, _mode: Option<u32>) -> io::Result<()> {
    rename(tmp, dst, replace)
}

/// Rename a file, and replace another one only if that is wanted.
pub fn rename(tmp: &Path, dst: &Path, replace: bool) -> io::Result<()> {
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

pub fn set_end(f: &File, len: u64) -> io::Result<()> {
    let info = FILE_END_OF_FILE_INFO { EndOfFile: len as i64 };
    // SAFETY: the pointer and size describe `info`.
    let ok = unsafe { SetFileInformationByHandle(f.as_raw_handle() as _, FileEndOfFileInfo, &info as *const _ as _, size_of_val(&info) as u32) };
    if ok != 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// The top level: all drives.
pub fn drives() -> Vec<Entry> {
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

fn target(id: &str) -> Vec<u16> {
    wide(format!("Zipline:{id}"))
}

pub fn save_password(id: &str, user: &str, password: &str) -> Result<()> {
    let (mut t, mut u, mut blob) = (target(id), wide(user), password.as_bytes().to_vec());
    let cred = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: t.as_mut_ptr(),
        UserName: u.as_mut_ptr(),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    if unsafe { CredWriteW(&cred, 0) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn load_password(id: &str) -> Option<String> {
    let mut cred = std::ptr::null_mut();
    if unsafe { CredReadW(target(id).as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) } == 0 {
        return None;
    }
    // SAFETY: CredReadW succeeded, so `cred` points to a credential that we free afterwards.
    unsafe {
        let c = &*cred;
        let bytes = if c.CredentialBlobSize == 0 { &[] } else { std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize) };
        let s = String::from_utf8(bytes.to_vec()).ok();
        CredFree(cred as _);
        s
    }
}

pub fn delete_password(id: &str) {
    unsafe { CredDeleteW(target(id).as_ptr(), CRED_TYPE_GENERIC, 0) };
}

/// Move to the Recycle Bin. Windows asks if something is too large for it.
pub fn recycle(path: &Path) -> io::Result<()> {
    use windows_sys::Win32::UI::Shell::*;
    let mut from: Vec<u16> = path.as_os_str().encode_wide().collect();
    // Longer paths are cut off by Windows here, which could hit something else.
    if !path.is_absolute() || from.len() > 258 || from.contains(&0) {
        return Err(io::Error::new(ErrorKind::InvalidInput, "The path is too long for the Recycle Bin. Use \"Delete permanently\""));
    }
    // `?` and `*` would be patterns, but cannot be part of a name. The list ends with an empty entry.
    from.extend([0, 0]);
    // SAFETY: zeros are valid for all fields, and `from` ends with two zeros and outlives the call.
    let (code, aborted) = unsafe {
        let mut op: SHFILEOPSTRUCTW = std::mem::zeroed();
        op.wFunc = FO_DELETE;
        op.pFrom = from.as_ptr();
        op.fFlags = (FOF_ALLOWUNDO | FOF_NOCONFIRMATION | FOF_WANTNUKEWARNING | FOF_SILENT | FOF_NOERRORUI) as _;
        (SHFileOperationW(&mut op), op.fAnyOperationsAborted != 0)
    };
    if code == 0 && !aborted && std::fs::symlink_metadata(path).is_err() {
        return Ok(());
    }
    let why = if aborted { "It was not deleted" } else { "It could not be moved to the Recycle Bin. It may be open in another program" };
    Err(io::Error::other(why))
}

/// Open a file with the program that belongs to it.
pub fn open_file(path: &Path) -> io::Result<()> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    let file: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let none = std::ptr::null();
    // SAFETY: the path ends with a zero and outlives the call.
    let r = unsafe { ShellExecuteW(std::ptr::null_mut(), none, file.as_ptr(), none, none, 1) };
    // Numbers up to 32 are errors.
    if r as usize > 32 { Ok(()) } else { Err(io::Error::other("No program could open this file")) }
}
