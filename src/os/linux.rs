//! What only Linux can do, or does differently.

use super::Disk;
use crate::backend::Entry;
use anyhow::{Result, bail};
use std::collections::BTreeMap;
use std::ffi::CString;
use std::fs::{self, File, Metadata, OpenOptions, Permissions};
use std::io::{self, ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// `A.txt` and `a.txt` are different files.
pub const IGNORES_CASE: bool = false;

/// Linux has no limit for paths that a prefix could lift.
pub fn verbatim(path: &str) -> String {
    path.into()
}

pub fn home() -> String {
    std::env::var("HOME").unwrap_or("/".into())
}

pub fn config_dir() -> PathBuf {
    match std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
        Some(d) => PathBuf::from(d).join("zipline"),
        None => PathBuf::from(home()).join(".config/zipline"),
    }
}

pub fn computer_name() -> String {
    let name = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    if name.trim().is_empty() { "Linux".into() } else { name.trim().into() }
}

/// Servers do not go to sleep, and desktops have no common way to ask for it.
pub fn stay_awake(_: bool) {}

pub fn clean_name(name: &str) -> String {
    super::linux_name(name)
}

pub fn is_hidden(name: &str, _: &Metadata) -> bool {
    name.starts_with('.')
}

pub fn mode(m: &Metadata) -> Option<u32> {
    Some(m.mode() & 0o777)
}

/// For a new file that is going to have these permission bits. The owner can write until it is done.
/// The umask applies as it does for `cp`.
pub fn new_file(mode: Option<u32>) -> OpenOptions {
    let mut o = OpenOptions::new();
    o.write(true).mode(mode.map_or(0o666, |m| m & 0o777 | 0o600));
    o
}

/// Take away permissions that the original does not have.
pub fn restrict(f: &File, mode: Option<u32>) -> io::Result<()> {
    let Some(mode) = mode else { return Ok(()) };
    let now = f.metadata()?.mode() & 0o777;
    // SAFETY: the name ends with a zero, and without a buffer only the size is returned.
    let has_acl = unsafe { libc::fgetxattr(f.as_raw_fd(), ACL.as_ptr(), std::ptr::null_mut(), 0) > 0 };
    let new = final_mode(now, mode, has_acl);
    if new != now {
        // FAT and some network file systems have fixed permissions.
        let _ = f.set_permissions(Permissions::from_mode(new));
    }
    Ok(())
}

pub fn write_at(f: &File, data: &[u8], offset: u64) -> io::Result<usize> {
    f.write_at(data, offset)
}

/// Writing through the file cache is the faster way here.
pub fn open_uncached(_: &Path) -> Option<File> {
    None
}

pub fn set_end(f: &File, len: u64) -> io::Result<()> {
    f.set_len(len)
}

/// Every file may have holes.
pub fn set_sparse(_: &File, _: bool) {}

/// Open or create a file that nobody else can open like this meanwhile.
pub fn open_alone(path: &Path) -> io::Result<File> {
    loop {
        // Someone else could have put a link there that leads to another file.
        let f = OpenOptions::new().read(true).write(true).create(true).truncate(false).custom_flags(libc::O_NOFOLLOW).open(path)?;
        match f.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Err(ErrorKind::ResourceBusy.into()),
            // Not every network file system has locks.
            Err(fs::TryLockError::Error(e)) if e.kind() == ErrorKind::Unsupported => {}
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        // The previous owner may have deleted the file just before we got the lock.
        let ours = f.metadata()?;
        if fs::metadata(path).is_ok_and(|m| (m.dev(), m.ino()) == (ours.dev(), ours.ino())) {
            return Ok(f);
        }
    }
}

fn c_path(p: &Path) -> io::Result<CString> {
    CString::new(p.as_os_str().as_bytes()).map_err(|_| ErrorKind::InvalidFilename.into())
}

/// Which kind of device a path lives on. Spinning disks get slower when read in parallel.
/// The device in the list of mounts that holds `path`.
fn mounted_from(path: &Path) -> Option<u64> {
    let path = fs::canonicalize(path).ok()?;
    let list = fs::read_to_string("/proc/self/mountinfo").ok()?;
    let device = mount_source(&list, &path)?;
    let m = fs::metadata(device).ok()?;
    m.file_type().is_block_device().then(|| m.rdev())
}

/// Look for the innermost mount around `path`. Later lines hide earlier ones.
fn mount_source(list: &str, path: &Path) -> Option<String> {
    let mut best: Option<(usize, String)> = None;
    for line in list.lines() {
        let Some((before, after)) = line.split_once(" - ") else { continue };
        let (Some(at), Some(source)) = (before.split(' ').nth(4), after.split(' ').nth(1)) else { continue };
        let at = at.replace("\\040", " ");
        let depth = Path::new(&at).components().count();
        if path.starts_with(&at) && best.as_ref().is_none_or(|b| b.0 <= depth) {
            best = Some((depth, source.into()));
        }
    }
    best.map(|b| b.1)
}

pub fn disk_kind(path: &str) -> Disk {
    // The folder may not exist yet.
    let Some(m) = Path::new(path).ancestors().find_map(|p| fs::metadata(p).ok()) else { return Disk::Solid };
    let Some(at) = Path::new(path).ancestors().find(|p| p.exists()) else { return Disk::Solid };
    const NFS: i64 = 0x6969;
    const SMB: i64 = 0x517B;
    const CIFS: i64 = 0xFF53_4D42;
    const SMB2: i64 = 0xFE53_4D42;
    const CEPH: i64 = 0x00C3_6400;
    if let Ok(p) = c_path(at) {
        let mut s = std::mem::MaybeUninit::<libc::statfs>::zeroed();
        // SAFETY: the path ends with a zero and `s` is large enough. All zeros is a valid value.
        let kind = unsafe {
            libc::statfs(p.as_ptr(), s.as_mut_ptr());
            s.assume_init().f_type as i64 & 0xFFFF_FFFF
        };
        if [NFS, SMB, CIFS, SMB2, CEPH].contains(&kind) {
            return Disk::Network;
        }
    }
    // Btrfs, which many network storage devices use, only tells its disk in the list of mounts.
    let id = if libc::major(m.dev()) == 0 { mounted_from(at).unwrap_or(m.dev()) } else { m.dev() };
    let dev = format!("/sys/dev/block/{}:{}", libc::major(id), libc::minor(id));
    // Virtual disks say that they spin, whatever they are stored on.
    let vendor = ["device/vendor", "../device/vendor"].iter().find_map(|q| fs::read_to_string(format!("{dev}/{q}")).ok()).unwrap_or_default();
    let name = fs::canonicalize(&dev).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    if ["/virtio", "/vbd-"].iter().any(|v| name.contains(v)) || ["Msft", "VMware", "QEMU", "Google", "VBOX"].contains(&vendor.trim()) {
        return Disk::Solid;
    }
    // Partitions are folders inside the folder of their disk.
    let flag = ["queue/rotational", "../queue/rotational"].iter().find_map(|q| fs::read_to_string(format!("{dev}/{q}")).ok());
    if flag.is_some_and(|f| f.trim() == "1") { Disk::Spinning } else { Disk::Solid }
}

pub fn connect_share(_share: &str, _user: &str, _password: &str) -> Result<()> {
    bail!("Mount the Windows share as a folder first, then open that folder")
}

/// Give a finished file its real name, and its final permissions. Without `mode`, for files that come
/// from Windows, a file that is replaced passes its permissions on.
pub fn publish(tmp: &Path, dst: &Path, replace: bool, mode: Option<u32>) -> io::Result<()> {
    if let Some(mode) = mode {
        // Not through an open file, because the owner may lack the permission to read it.
        let now = fs::metadata(tmp)?.mode() & 0o777;
        let new = final_mode(now, mode, has_acl(tmp));
        if new != now {
            let _ = fs::set_permissions(tmp, Permissions::from_mode(new));
        }
    } else if replace && let Ok(old) = fs::metadata(dst) {
        let _ = fs::set_permissions(tmp, Permissions::from_mode(old.mode() & 0o777));
    }
    rename(tmp, dst, replace)
}

const ACL: &std::ffi::CStr = c"system.posix_acl_access";

/// The permissions of a finished file: never more than the original has, with one exception. A shared
/// folder can give further users access to everything inside of it (access control lists). The group bits
/// limit what they may do, so the usual 644 would make each new file read-only for them. Files that were
/// private stay private.
fn final_mode(now: u32, mode: u32, has_acl: bool) -> u32 {
    let shared = has_acl && mode & 0o240 == 0o240;
    now & mode | if shared { 0o020 } else { 0 }
}

/// Whether a file has more permissions than those for owner, group and others.
fn has_acl(path: &Path) -> bool {
    let Ok(p) = c_path(path) else { return false };
    // SAFETY: both texts end with a zero, and without a buffer only the size is returned.
    unsafe { libc::getxattr(p.as_ptr(), ACL.as_ptr(), std::ptr::null_mut(), 0) > 0 }
}

/// Rename a file, and replace another one only if that is wanted.
pub fn rename(tmp: &Path, dst: &Path, replace: bool) -> io::Result<()> {
    if replace {
        return fs::rename(tmp, dst);
    }
    let (a, b) = (c_path(tmp)?, c_path(dst)?);
    const NOREPLACE: libc::c_uint = 1;
    // SAFETY: both paths end with a zero.
    if unsafe { libc::syscall(libc::SYS_renameat2, libc::AT_FDCWD, a.as_ptr(), libc::AT_FDCWD, b.as_ptr(), NOREPLACE) } == 0 {
        return Ok(());
    }
    let mut e = io::Error::last_os_error();
    if matches!(e.raw_os_error(), Some(libc::EINVAL | libc::ENOSYS | libc::EPERM)) {
        // Some file systems cannot do this in one step. A second name for a file never replaces another.
        e = match fs::hard_link(tmp, dst) {
            Ok(()) => return fs::remove_file(tmp),
            Err(e) if e.kind() == ErrorKind::AlreadyExists => e,
            // FAT and some network file systems have no second names either.
            Err(_) if fs::symlink_metadata(dst).is_err() => return fs::rename(tmp, dst),
            Err(_) => ErrorKind::AlreadyExists.into(),
        };
    }
    Err(if e.kind() == ErrorKind::AlreadyExists { io::Error::new(e.kind(), "Another program created this file in the meantime") } else { e })
}

/// The top level: the whole system, and disks that were added to it.
pub fn drives() -> Vec<Entry> {
    let place = |name: String, path: String| Entry { name, path, is_dir: true, ..Default::default() };
    let mut out = vec![place("File system".into(), "/".into())];
    for line in fs::read_to_string("/proc/self/mounts").unwrap_or_default().lines() {
        // Spaces in paths are written as octal numbers.
        let Some(path) = line.split(' ').nth(1).map(|p| p.replace("\\040", " ")) else { continue };
        if ["/media/", "/mnt/", "/run/media/", "/srv/"].iter().any(|p| path.starts_with(p)) && !out.iter().any(|e| e.path == path) {
            out.push(place(path.rsplit('/').next().unwrap_or(&path).into(), path));
        }
    }
    out
}

/// Passwords by connection. Servers have no key ring, so they are in a file only the user can read.
fn passwords() -> PathBuf {
    crate::profile::config_dir().join("passwords.json")
}

static PASSWORDS: Mutex<()> = Mutex::new(());

fn read_passwords() -> io::Result<BTreeMap<String, String>> {
    match fs::read(passwords()) {
        Ok(b) => serde_json::from_slice(&b).map_err(io::Error::other),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e),
    }
}

fn change_passwords(change: impl FnOnce(&mut BTreeMap<String, String>)) -> Result<()> {
    let _one = PASSWORDS.lock().unwrap();
    let mut all = read_passwords()?;
    let before = all.clone();
    change(&mut all);
    if all == before {
        return Ok(());
    }
    let path = passwords();
    fs::DirBuilder::new().recursive(true).mode(0o700).create(path.parent().unwrap())?;
    let tmp = path.with_file_name(crate::backend::temp_name("passwords.json"));
    let mut f = OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp)?;
    let r = f.write_all(&serde_json::to_vec_pretty(&all)?).and_then(|_| fs::rename(&tmp, &path));
    Ok(r.inspect_err(|_| drop(fs::remove_file(&tmp)))?)
}

pub fn save_password(id: &str, _user: &str, password: &str) -> Result<()> {
    change_passwords(|all| drop(all.insert(id.into(), password.into())))
}

pub fn load_password(id: &str) -> Option<String> {
    read_passwords().ok()?.remove(id)
}

pub fn delete_password(id: &str) {
    let _ = change_passwords(|all| drop(all.remove(id)));
}

/// Move to the trash of the desktop.
pub fn recycle(path: &Path) -> io::Result<()> {
    let out = std::process::Command::new("gio").arg("trash").arg("--").arg(path).output();
    match out {
        Ok(o) if o.status.success() => Ok(()),
        Ok(o) => Err(io::Error::other(format!("It could not be moved to the trash. {}", String::from_utf8_lossy(&o.stderr).trim()))),
        Err(_) => Err(io::Error::other("This system has no trash. Use \"Delete permanently\"")),
    }
}

/// Open a file with the program that belongs to it.
pub fn open_file(path: &Path) -> io::Result<()> {
    let mut c = std::process::Command::new("xdg-open").arg(path).stdin(std::process::Stdio::null()).spawn()?;
    std::thread::spawn(move || c.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folders_can_give_more_users_access() {
        assert_eq!(final_mode(0o644, 0o644, true), 0o664);
        assert_eq!(final_mode(0o600, 0o600, true), 0o600);
        assert_eq!(final_mode(0o666, 0o644, false), 0o644);
        assert_eq!(final_mode(0o640, 0o440, true), 0o440);
    }

    #[test]
    fn the_innermost_mount_holds_a_folder() {
        let list = "22 1 9:0 / / rw - ext4 /dev/md0 rw\n30 22 0:35 /@syno /volume1 rw,relatime shared:9 - btrfs /dev/mapper/cachedev_0 rw\n31 22 0:36 / /my\\040disk rw - btrfs /dev/md3 rw\n";
        let source = |p: &str| mount_source(list, Path::new(p)).unwrap();
        assert_eq!(source("/volume1/photos"), "/dev/mapper/cachedev_0");
        assert_eq!(source("/volume10"), "/dev/md0");
        assert_eq!(source("/my disk/x"), "/dev/md3");
    }
}
