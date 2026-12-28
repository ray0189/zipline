//! End-to-end tests of the engine on local folders.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};
use zipline::backend::{Backend, Entry, Store, Upload, local::Local};
use zipline::engine::{Conflict, Job, Options, State, find};

/// Jobs run one after another, so parallel tests would only wait for each other.
static ONE: Mutex<()> = Mutex::new(());

struct Dirs(PathBuf);
impl Dirs {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("zipline-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("src")).unwrap();
        fs::create_dir_all(d.join("dst")).unwrap();
        Dirs(d)
    }
    fn src(&self, p: &str) -> PathBuf {
        self.0.join("src").join(p)
    }
    fn dst(&self, p: &str) -> PathBuf {
        self.0.join("dst").join(p)
    }
}
impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn local() -> Store {
    Arc::new(Local::new(None))
}
fn write(p: PathBuf, data: &[u8]) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}
/// The path in the form that Windows accepts at any length.
fn long(p: PathBuf) -> PathBuf {
    if cfg!(windows) { format!(r"\\?\{}", p.display()).replace('/', "\\").into() } else { p }
}
fn age(p: &Path, secs: u64) {
    let f = fs::OpenOptions::new().write(true).open(p).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(secs)).unwrap();
}
fn wait(j: &Job) {
    while !j.is_finished() {
        std::thread::sleep(Duration::from_millis(5));
    }
}
fn leftovers(d: &Path) -> usize {
    fs::read_dir(d).unwrap().filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains("zipline-part")).count()
}
fn copy_as(d: &Dirs, dst: Store, opts: Options) -> Arc<Job> {
    let s = local();
    let items = s.list(&d.src("").to_string_lossy()).unwrap();
    let j = Job::start(s, items, dst, d.dst("").to_string_lossy().into_owned(), opts).unwrap();
    wait(&j);
    j
}
fn copy(d: &Dirs, opts: Options) -> Arc<Job> {
    copy_as(d, local(), opts)
}

/// A local folder that behaves like a remote server, to exercise the split-file path.
struct Remote {
    fail_first: Mutex<usize>,
    corrupt: bool,
}
impl Backend for Remote {
    fn id(&self) -> String {
        "test".into()
    }
    fn home(&self) -> String {
        String::new()
    }
    fn caps(&self, p: &str) -> zipline::backend::Caps {
        zipline::backend::Caps { part_size: 1 << 20, ..Local::new(None).caps(p) }
    }
    fn list(&self, d: &str) -> anyhow::Result<Vec<Entry>> {
        Local::new(None).list(d)
    }
    fn parent(&self, p: &str) -> Option<String> {
        Local::new(None).parent(p)
    }
    fn join(&self, d: &str, n: &str) -> String {
        Local::new(None).join(d, n)
    }
    fn mkdir(&self, p: &str) -> anyhow::Result<()> {
        Local::new(None).mkdir(p)
    }
    fn remove_file(&self, p: &str) -> anyhow::Result<()> {
        Local::new(None).remove_file(p)
    }
    fn remove_empty_dir(&self, p: &str) -> anyhow::Result<()> {
        Local::new(None).remove_empty_dir(p)
    }
    fn open_read(&self, p: &str, o: u64, l: u64) -> anyhow::Result<Box<dyn std::io::Read + Send>> {
        if self.corrupt {
            return Ok(Box::new(std::io::repeat(1).take(l)));
        }
        let mut n = self.fail_first.lock().unwrap();
        if *n > 0 {
            *n -= 1;
            anyhow::bail!("connection lost");
        }
        Local::new(None).open_read(p, o, l)
    }
    fn create(&self, p: &str, m: &Entry, n: usize, r: bool) -> anyhow::Result<Box<dyn Upload>> {
        Local::new(None).create(p, m, n, r)
    }
}
use std::io::Read;

#[test]
fn copies_trees_and_skips_what_is_already_there() {
    let _g = ONE.lock();
    let d = Dirs::new("tree");
    for i in 0..300 {
        write(d.src(&format!("a/b{}/f{i}.txt", i % 7)), format!("file {i}").as_bytes());
    }
    write(d.src("empty.txt"), b"");
    write(d.src("ünïcode 日本.txt"), b"x");
    fs::create_dir_all(d.src("a/empty folder")).unwrap();
    let deep = format!("{}/deep.txt", ["long folder name that adds up"; 12].join("/"));
    write(long(d.src(&deep)), b"deep");
    age(&d.src("a/b0/f0.txt"), 100_000);

    let j = copy(&d, Options::default());
    assert_eq!((j.failure_count(), j.count.files_done.load(Relaxed)), (0, 303));
    assert_eq!(fs::read(d.dst("a/b3/f3.txt")).unwrap(), b"file 3");
    assert!(d.dst("a/empty folder").is_dir());
    assert_eq!(fs::read(long(d.dst(&deep))).unwrap(), b"deep");
    let (a, b) = (fs::metadata(d.src("a/b0/f0.txt")).unwrap(), fs::metadata(d.dst("a/b0/f0.txt")).unwrap());
    assert_eq!(a.modified().unwrap(), b.modified().unwrap());

    let j = copy(&d, Options::default());
    assert_eq!((j.count.files_done.load(Relaxed), j.count.same.load(Relaxed)), (0, 303));
}

#[test]
fn conflict_rules() {
    let _g = ONE.lock();
    for (rule, older, newer) in [
        (Conflict::ReplaceOlder, "new!", "keep"),
        (Conflict::Replace, "new!", "new!"),
        (Conflict::Skip, "old", "keep"),
        (Conflict::KeepBoth, "old", "keep"),
    ] {
        let d = Dirs::new("conflict");
        write(d.src("older.txt"), b"new!");
        write(d.src("newer.txt"), b"new!");
        age(&d.src("newer.txt"), 5000);
        write(d.dst("older.txt"), b"old");
        age(&d.dst("older.txt"), 9000);
        write(d.dst("newer.txt"), b"keep");
        let j = copy(&d, Options { conflict: rule, ..Default::default() });
        assert_eq!(j.failure_count(), 0);
        assert_eq!(fs::read_to_string(d.dst("older.txt")).unwrap(), older, "{rule:?}");
        assert_eq!(fs::read_to_string(d.dst("newer.txt")).unwrap(), newer, "{rule:?}");
        assert_eq!(d.dst("older (2).txt").exists(), rule == Conflict::KeepBoth);
        assert_eq!(leftovers(&d.dst("")), 0);
    }
}

#[test]
fn moving_keeps_files_that_were_not_copied() {
    let _g = ONE.lock();
    for remote in [false, true] {
        let d = Dirs::new("move");
        write(d.src("a/1.txt"), b"1");
        write(d.src("a/b/2.txt"), b"2");
        write(d.src("c/kept.txt"), b"mine");
        age(&d.src("c/kept.txt"), 5000);
        write(d.dst("c/kept.txt"), b"other");
        let dst: Store = if remote { Arc::new(Remote { fail_first: Mutex::new(0), corrupt: false }) } else { local() };
        let j = copy_as(&d, dst, Options { move_files: true, ..Default::default() });
        assert_eq!((j.failure_count(), j.count.kept.load(Relaxed)), (0, 1));
        assert!(!d.src("a").exists());
        assert_eq!(fs::read(d.src("c/kept.txt")).unwrap(), b"mine");
        assert_eq!(fs::read(d.dst("a/b/2.txt")).unwrap(), b"2");
    }
}

#[test]
fn split_files_survive_lost_connections() {
    let _g = ONE.lock();
    let d = Dirs::new("split");
    let data: Vec<u8> = (0..10_500_000u32).map(|i| (i.wrapping_mul(2654435761) >> 13) as u8).collect();
    write(d.src("big.bin"), &data);
    let remote = Arc::new(Remote { fail_first: Mutex::new(5), corrupt: false });
    // Both sides use 1 MB parts, so the file is split into eleven.
    let s: Store = Arc::new(Remote { fail_first: Mutex::new(0), corrupt: false });
    let items = remote.list(&d.src("").to_string_lossy()).unwrap();
    let j = Job::start(remote, items, s, d.dst("").to_string_lossy().into_owned(), Options { verify: true, ..Default::default() }).unwrap();
    wait(&j);
    assert!(j.failures().is_empty(), "{}", j.failures()[0].reason);
    assert!(fs::read(d.dst("big.bin")).unwrap() == data);
    assert_eq!(j.count.bytes_done.load(Relaxed), data.len() as u64);
    #[cfg(windows)]
    assert_eq!(std::os::windows::fs::MetadataExt::file_attributes(&fs::metadata(d.dst("big.bin")).unwrap()) & 0x200, 0, "sparse flag is cleared");
}

#[test]
fn a_bad_copy_is_reported_and_never_costs_the_original() {
    let _g = ONE.lock();
    let d = Dirs::new("corrupt");
    write(d.src("x.txt"), b"precious");
    let dst = Arc::new(Remote { fail_first: Mutex::new(0), corrupt: true });
    let j = copy_as(&d, dst, Options { move_files: true, ..Default::default() });
    assert_eq!(j.failure_count(), 1);
    assert_eq!(fs::read(d.src("x.txt")).unwrap(), b"precious");
    assert!(!d.dst("x.txt").exists());
}

#[test]
fn failures_can_be_retried() {
    let _g = ONE.lock();
    let d = Dirs::new("retry");
    write(d.src("ok.txt"), b"ok");
    write(d.src("locked.txt"), b"locked");
    #[cfg(windows)]
    let lock = std::os::windows::fs::OpenOptionsExt::share_mode(fs::OpenOptions::new().read(true), 0).open(d.src("locked.txt")).unwrap();
    // A folder in the way works for every user, while root can read files without permission.
    #[cfg(unix)]
    let (path, aside) = (d.src("locked.txt"), d.0.join("aside"));
    #[cfg(unix)]
    let s: Store = Arc::new(Remote { fail_first: Mutex::new(0), corrupt: false });
    #[cfg(unix)]
    let items = s.list(&d.src("").to_string_lossy()).unwrap();
    #[cfg(unix)]
    fs::rename(&path, &aside).unwrap();
    #[cfg(unix)]
    let j = {
        let j = Job::start(s, items, local(), d.dst("").to_string_lossy().into_owned(), Options::default()).unwrap();
        wait(&j);
        j
    };
    #[cfg(windows)]
    let j = copy(&d, Options::default());
    assert_eq!((j.failure_count(), j.count.files_done.load(Relaxed)), (1, 1));
    assert_eq!(j.progress(), 1.0);
    #[cfg(windows)]
    drop(lock);
    #[cfg(unix)]
    fs::rename(&aside, &path).unwrap();
    let j = j.retry_failed();
    wait(&j);
    assert_eq!((j.failure_count(), j.count.files_done.load(Relaxed)), (0, 1));
    assert_eq!(fs::read(d.dst("locked.txt")).unwrap(), b"locked");
}

#[test]
fn cancel_pause_and_speed_limit() {
    let _g = ONE.lock();
    let d = Dirs::new("cancel");
    write(d.src("big.bin"), &vec![7; 30 << 20]);
    let opts = Options { speed_limit: 10 << 20, ..Default::default() };
    for remote in [false, true] {
        let s = local();
        let items = s.list(&d.src("").to_string_lossy()).unwrap();
        let dst: Store = if remote { Arc::new(Remote { fail_first: Mutex::new(0), corrupt: false }) } else { local() };
        let j = Job::start(s, items, dst, d.dst("").to_string_lossy().into_owned(), opts).unwrap();
        std::thread::sleep(Duration::from_millis(700));
        let done = j.count.bytes_done.load(Relaxed);
        assert!(done > 0 && done < 25 << 20, "limit is respected: {done}");
        j.set_paused(true);
        std::thread::sleep(Duration::from_millis(500));
        let at = j.count.bytes_done.load(Relaxed);
        std::thread::sleep(Duration::from_millis(400));
        assert_eq!(j.count.bytes_done.load(Relaxed), at, "paused");
        j.cancel();
        wait(&j);
        assert_eq!((j.state(), j.failure_count()), (State::Cancelled, 0));
        assert_eq!(fs::read_dir(d.dst("")).unwrap().count(), 0, "nothing is left behind");
    }
}

#[test]
fn refuses_to_copy_a_folder_into_itself() {
    let d = Dirs::new("self");
    write(d.src("a/x.txt"), b"x");
    fs::create_dir_all(d.src("a/inner")).unwrap();
    let s = local();
    let a = find(&*s, &d.src("a").to_string_lossy()).unwrap();
    // On Linux, "A" would be another folder.
    let other_case = cfg!(windows).then_some("A/INNER");
    for target in ["", "a", "a/inner"].into_iter().chain(other_case) {
        assert!(Job::start(s.clone(), vec![a.clone()], s.clone(), d.src(target).to_string_lossy().into_owned(), Options::default()).is_err(), "{target}");
    }
}

#[test]
fn names_from_other_systems_are_made_safe() {
    use zipline::os::{linux_name, windows_name};
    for (name, safe) in [("a:b?.txt", "a_b_.txt"), (r"..\..\evil", ".._.._evil"), ("..", "_"), ("CON", "_CON"), ("com1.txt", "_com1.txt"), ("dot.", "dot_"), (".setup.exe.0a1b2c3d.zipline-LIST", "_.setup.exe.0a1b2c3d.zipline-LIST"), ("fine.txt", "fine.txt"), ("console.log", "console.log")] {
        assert_eq!(windows_name(name), safe);
    }
    for (name, safe) in [("a:b?.txt", "a:b?.txt"), ("../evil", ".._evil"), ("..", "_"), ("CON", "CON"), (".x.0a1b2c3d.zipline-part", "_.x.0a1b2c3d.zipline-part")] {
        assert_eq!(linux_name(name), safe);
    }
}

#[test]
fn moving_keeps_an_original_that_changed_meanwhile() {
    let _g = ONE.lock();
    let d = Dirs::new("log");
    write(d.src("log.txt"), &vec![b'a'; 20 << 20]);
    let dst = Arc::new(Remote { fail_first: Mutex::new(0), corrupt: false });
    let s = local();
    let items = s.list(&d.src("").to_string_lossy()).unwrap();
    let opts = Options { move_files: true, speed_limit: 20 << 20, ..Default::default() };
    let j = Job::start(s, items, dst, d.dst("").to_string_lossy().into_owned(), opts).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    use std::io::Write;
    fs::OpenOptions::new().append(true).open(d.src("log.txt")).unwrap().write_all(b"important").unwrap();
    wait(&j);
    assert_eq!(j.failure_count(), 1);
    assert!(j.failures()[0].reason.contains("not deleted"), "{}", j.failures()[0].reason);
    // Trying again copies the new state and finishes the move.
    let j = j.retry_failed();
    wait(&j);
    assert!(j.failures().is_empty(), "{}", j.failures()[0].reason);
    assert!(!d.src("log.txt").exists());
    assert!(fs::read(d.dst("log.txt")).unwrap().ends_with(b"aimportant"));
}

#[cfg(windows)]
#[test]
fn attributes_and_streams_are_kept() {
    let _g = ONE.lock();
    let d = Dirs::new("streams");
    for (name, size) in [("small.txt", 10), ("large.bin", 3_000_001)] {
        let p = d.src(name);
        write(p.clone(), &vec![3; size]);
        fs::write(format!("{}:Zone.Identifier", p.display()), b"[ZoneTransfer]").unwrap();
        let mut perm = fs::metadata(&p).unwrap().permissions();
        perm.set_readonly(true);
        fs::set_permissions(&p, perm).unwrap();
    }
    let j = copy(&d, Options { verify: true, ..Default::default() });
    assert!(j.failures().is_empty(), "{}", j.failures()[0].reason);
    for name in ["small.txt", "large.bin"] {
        let p = d.dst(name);
        assert!(fs::read(&p).unwrap() == fs::read(d.src(name)).unwrap());
        assert_eq!(fs::read(format!("{}:Zone.Identifier", p.display())).unwrap(), b"[ZoneTransfer]");
        assert!(fs::metadata(&p).unwrap().permissions().readonly());
    }
}

#[cfg(unix)]
#[test]
fn permissions_are_kept_and_special_files_skipped() {
    use std::os::unix::fs::PermissionsExt;
    let _g = ONE.lock();
    let modes = [("run.sh", 0o755), ("secret.txt", 0o600), ("fixed.bin", 0o444), ("plain.txt", 0o644)];
    let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let d = Dirs::new("modes");
    for (i, (name, m)) in modes.into_iter().enumerate() {
        write(d.src(name), &vec![7; if i % 2 == 0 { 10 } else { 3_000_001 }]);
        fs::set_permissions(d.src(name), fs::Permissions::from_mode(m)).unwrap();
    }
    std::os::unix::fs::symlink("run.sh", d.src("link")).unwrap();
    assert!(std::process::Command::new("mkfifo").arg(d.src("pipe")).status().unwrap().success());
    for (verify, remote) in [(false, false), (true, false), (true, true)] {
        let _ = fs::remove_dir_all(d.dst(""));
        let dst: Store = if remote { Arc::new(Remote { fail_first: Mutex::new(0), corrupt: false }) } else { local() };
        let j = copy_as(&d, dst, Options { verify, ..Default::default() });
        assert!(j.failures().is_empty(), "{}", j.failures()[0].reason);
        assert_eq!(j.count.links.load(Relaxed), 2);
        for (name, m) in modes {
            assert_eq!(mode(&d.dst(name)), m, "{name}");
            assert!(fs::read(d.dst(name)).unwrap() == fs::read(d.src(name)).unwrap());
        }
    }
    // Names that only differ in case are different files.
    write(d.src("RUN.sh"), b"other");
    let j = copy_as(&d, local(), Options::default());
    assert_eq!((j.failure_count(), j.count.files_done.load(Relaxed)), (0, 1));
    assert_eq!(fs::read(d.dst("RUN.sh")).unwrap(), b"other");
}

/// Leaves a file in the Recycle Bin, so it only runs when somebody asks for it.
#[test]
#[ignore]
fn deleted_files_go_to_the_recycle_bin() {
    let d = Dirs::new("bin");
    write(d.src("zipline test.txt"), b"x");
    let items = local().list(&d.src("").to_string_lossy()).unwrap();
    let j = zipline::delete::Deletion::start(local(), items, true, || {});
    while !j.is_done() {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!((j.deleted(), j.failures()), (1, (0, String::new())));
    assert!(!d.src("zipline test.txt").exists());
}
