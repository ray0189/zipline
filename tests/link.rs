//! Two Ziplines talking to each other on this computer.

use std::fs;
use std::io::{Read, Write};
use std::net::{IpAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use zipline::backend::{Backend, Entry, NewContents, Store, link::Link, local::Local};
use zipline::engine::{Conflict, Job, Options};
use zipline::link::{new_code, server::Server};

const HERE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);

struct Dirs(PathBuf);
impl Dirs {
    fn new(name: &str) -> Self {
        let d = std::env::temp_dir().join(format!("zipline-link-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        for s in ["src", "shared", "back"] {
            fs::create_dir_all(d.join(s)).unwrap();
        }
        Dirs(d)
    }
    fn at(&self, p: &str) -> PathBuf {
        self.0.join(p)
    }
    fn share(&self, writable: bool) -> (Server, Link) {
        let code = new_code();
        let s = Server::start(&self.at("shared"), writable, &code, HERE, 0).unwrap();
        // Codes are typed by hand, so the exact form does not matter.
        let l = Link::connect("127.0.0.1", s.addr.port(), &code.to_lowercase().replace('-', " ")).unwrap();
        (s, l)
    }
}
impl Drop for Dirs {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn noise(n: usize, seed: u32) -> Vec<u8> {
    let mut x = seed | 1;
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 17;
            x ^= x << 5;
            x as u8
        })
        .collect()
}

fn write(p: PathBuf, data: &[u8]) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, data).unwrap();
}

fn copy(src: Store, from: &str, dst: Store, to: &str, opts: Options) -> Arc<Job> {
    let items = src.list(from).unwrap();
    let j = Job::start(src, items, dst, to.into(), opts).unwrap();
    wait(&j);
    j
}

fn wait(j: &Job) {
    while !j.is_finished() {
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn good(j: &Job) {
    assert!(j.failures().is_empty(), "{}: {}", j.failures()[0].path, j.failures()[0].reason);
}

fn assert_same(a: &Path, b: &Path) {
    let names = |d: &Path| {
        let mut v: Vec<_> = fs::read_dir(d).unwrap().map(|e| e.unwrap().file_name()).collect();
        v.sort();
        v
    };
    assert_eq!(names(a), names(b));
    for n in names(a) {
        let (x, y) = (a.join(&n), b.join(&n));
        if x.is_dir() {
            assert_same(&x, &y);
        } else {
            assert!(fs::read(&x).unwrap() == fs::read(&y).unwrap(), "{x:?}");
            let t = |p: &Path| fs::metadata(p).unwrap().modified().unwrap().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
            assert_eq!(t(&x), t(&y), "{x:?}");
        }
    }
}

fn text(p: PathBuf) -> String {
    p.to_string_lossy().into_owned()
}

#[test]
fn there_and_back() {
    let d = Dirs::new("trip");
    for i in 0..700 {
        write(d.at(&format!("src/a/d{}/f{i}.bin", i % 9)), &noise(i * 37 % 9000, i as u32));
    }
    write(d.at("src/empty.txt"), b"");
    write(d.at("src/ünï 日本.txt"), b"x");
    write(d.at("src/middle.bin"), &noise(3_000_001, 5));
    write(d.at("src/big.bin"), &noise(70_000_003, 6));
    fs::create_dir_all(d.at("src/no files")).unwrap();
    let (_s, l) = d.share(true);
    let (l, here): (Store, Store) = (Arc::new(l), Arc::new(Local::new(None)));
    let opts = Options { verify: true, ..Default::default() };
    let j = copy(here.clone(), &text(d.at("src")), l.clone(), "/", opts);
    good(&j);
    assert_eq!((j.count.files_done.load(Relaxed), j.count.bytes_done.load(Relaxed)), (704, j.count.bytes.load(Relaxed)));
    assert_same(&d.at("src"), &d.at("shared"));
    let j = copy(l.clone(), "/", here.clone(), &text(d.at("back")), opts);
    good(&j);
    assert_same(&d.at("src"), &d.at("back"));
    // Everything is recognised as identical.
    let j = copy(here.clone(), &text(d.at("src")), l.clone(), "/", opts);
    assert_eq!((j.count.files_done.load(Relaxed), j.count.same.load(Relaxed)), (0, 704));
    // Small and large files are replaced, and moving empties the source.
    write(d.at("src/a/d0/f0.bin"), b"changed");
    write(d.at("src/big.bin"), &noise(40_000_000, 9));
    let expected = [fs::read(d.at("src/a/d0/f0.bin")).unwrap(), fs::read(d.at("src/big.bin")).unwrap()];
    let j = copy(here, &text(d.at("src")), l, "/", Options { move_files: true, conflict: Conflict::Replace, ..Default::default() });
    good(&j);
    assert!(fs::read(d.at("shared/a/d0/f0.bin")).unwrap() == expected[0] && fs::read(d.at("shared/big.bin")).unwrap() == expected[1]);
    assert!(!d.at("src/big.bin").exists() && !d.at("src/a/d0/f0.bin").exists());
}

#[test]
fn only_the_right_code_opens_the_door() {
    let d = Dirs::new("code");
    let s = Server::start(&d.at("shared"), true, &new_code(), HERE, 0).unwrap();
    let e = Link::connect("127.0.0.1", s.addr.port(), &new_code()).err().unwrap();
    assert!(e.to_string().contains("code is wrong"), "{e}");
    let e = Link::connect("127.0.0.1", s.addr.port(), "hello").err().unwrap();
    assert!(e.to_string().contains("not a complete code"), "{e}");
    assert!(Server::start(&d.at("shared"), true, "1234", HERE, 0).is_err(), "weak codes are refused");
    assert_eq!(s.peers(), 0);
    // Garbage and silence do not disturb anyone.
    let mut t = TcpStream::connect(s.addr).unwrap();
    t.write_all(&[7; 5000]).unwrap();
    let _quiet = TcpStream::connect(s.addr).unwrap();
}

#[test]
fn nothing_outside_the_shared_folder_can_be_reached() {
    let d = Dirs::new("escape");
    write(d.at("secret.txt"), b"secret");
    write(d.at("shared/ok.txt"), b"ok");
    write(d.at("outside/x.txt"), b"x");
    #[cfg(windows)]
    let made = std::process::Command::new("cmd").args(["/c", "mklink", "/J"]).arg(d.at("shared").join("junction")).arg(d.at("outside")).output().unwrap().status.success();
    #[cfg(unix)]
    let made = std::os::unix::fs::symlink(d.at("outside"), d.at("shared/junction")).is_ok();
    assert!(made);
    let (_s, l) = d.share(true);
    let read = |p: &str| l.open_read(p, 0, u64::MAX).map(|mut r| r.read_to_end(&mut vec![]).unwrap());
    assert_eq!(read("/ok.txt").unwrap(), 2);
    let absolute = text(d.at("secret.txt"));
    let drive = format!("/{absolute}");
    let mut paths = vec!["/../secret.txt", "/./../secret.txt", "/junction/x.txt", "/junction/../../secret.txt"];
    if cfg!(windows) {
        paths.extend([r"/..\secret.txt", "/ok.txt:stream", "/CON", "/.. /secret.txt", "/ok.txt.", &absolute, &drive]);
    }
    for p in paths {
        assert!(read(p).is_err(), "read {p}");
        assert!(l.remove_file(p).is_err(), "remove {p}");
        assert!(l.hash_range(p, 0, 9).unwrap().is_err(), "hash {p}");
        assert!(l.mkdir(&format!("{p}/new")).is_err(), "mkdir {p}");
        let meta = Entry { size: 1, ..Default::default() };
        assert!(l.create(p, &meta, 1, true).is_err(), "create {p}");
        assert!(l.get_many(&[p.into()]).unwrap()[0].is_err(), "get {p}");
        assert!(l.put_many(&[NewContents { path: p, mtime: None, mode: None, data: b"evil", replace: true }], false).unwrap()[0].is_err(), "put {p}");
    }
    assert!(l.list("/..").is_err() && l.list("/junction").is_err());
    assert!(l.remove_empty_dir("/").is_err());
    assert_eq!(fs::read(d.at("secret.txt")).unwrap(), b"secret");
    assert_eq!(fs::read_dir(d.at("outside")).unwrap().count(), 1);
    #[cfg(windows)]
    fs::remove_dir(d.at("shared/junction")).unwrap();
}

#[test]
fn read_only_means_read_only() {
    let d = Dirs::new("readonly");
    write(d.at("shared/a.txt"), b"mine");
    let (_s, l) = d.share(false);
    assert_eq!(l.list("/").unwrap().len(), 1);
    assert!(l.remove_file("/a.txt").is_err());
    assert!(l.mkdir("/new").is_err());
    assert!(l.create("/a.txt", &Entry::default(), 1, true).is_err());
    assert!(l.put_many(&[NewContents { path: "/a.txt", mtime: None, mode: None, data: b"x", replace: true }], false).unwrap()[0].is_err());
    assert_eq!(fs::read(d.at("shared/a.txt")).unwrap(), b"mine");
}

/// Passes everything on, remembers what it saw, and can cut all connections.
struct Between {
    port: u16,
    seen: Arc<Mutex<Vec<u8>>>,
    bytes: Arc<AtomicU64>,
    open: Arc<Mutex<Vec<TcpStream>>>,
    refuse: Arc<AtomicBool>,
    /// Bytes per second for each connection and direction. 0 is as fast as possible.
    speed: Arc<AtomicU64>,
}

impl Between {
    fn new(to: std::net::SocketAddr) -> Self {
        let listener = TcpListener::bind((HERE, 0)).unwrap();
        let b = Between { port: listener.local_addr().unwrap().port(), seen: Default::default(), bytes: Default::default(), open: Default::default(), refuse: Default::default(), speed: Default::default() };
        let (seen, bytes, open, refuse, speed) = (b.seen.clone(), b.bytes.clone(), b.open.clone(), b.refuse.clone(), b.speed.clone());
        std::thread::spawn(move || {
            for c in listener.incoming().flatten() {
                if refuse.load(Relaxed) {
                    continue;
                }
                let s = TcpStream::connect(to).unwrap();
                open.lock().unwrap().extend([c.try_clone().unwrap(), s.try_clone().unwrap()]);
                for (mut a, mut b) in [(c.try_clone().unwrap(), s.try_clone().unwrap()), (s, c)] {
                    let (seen, bytes, speed) = (seen.clone(), bytes.clone(), speed.clone());
                    std::thread::spawn(move || {
                        let mut buf = vec![0; 1 << 16];
                        while let Ok(n) = a.read(&mut buf) {
                            if n == 0 || b.write_all(&buf[..n]).is_err() {
                                break;
                            }
                            bytes.fetch_add(n as u64, Relaxed);
                            if let speed @ 1.. = speed.load(Relaxed) {
                                std::thread::sleep(Duration::from_secs_f64(n as f64 / speed as f64));
                            }
                            let mut s = seen.lock().unwrap();
                            if s.len() < 2_000_000 {
                                s.extend_from_slice(&buf[..n]);
                            }
                        }
                        let _ = b.shutdown(std::net::Shutdown::Both);
                    });
                }
            }
        });
        b
    }
    fn cut(&self) {
        for t in self.open.lock().unwrap().drain(..) {
            let _ = t.shutdown(std::net::Shutdown::Both);
        }
    }
}

#[test]
fn traffic_is_encrypted_and_survives_cut_connections() {
    let d = Dirs::new("cut");
    let marker = b"this sentence must never be readable on the network";
    write(d.at("src/plain-name.txt"), marker);
    write(d.at("src/big.bin"), &noise(150_000_000, 3));
    let code = new_code();
    let s = Server::start(&d.at("shared"), true, &code, HERE, 0).unwrap();
    let mid = Between::new(s.addr);
    let l: Store = Arc::new(Link::connect("127.0.0.1", mid.port, &code).unwrap());
    let here: Store = Arc::new(Local::new(None));
    for (src, from, dst, to) in [(here.clone(), text(d.at("src")), l.clone(), "/".to_string()), (l.clone(), "/".into(), here.clone(), text(d.at("back")))] {
        let before = mid.bytes.load(Relaxed);
        let items = src.list(&from).unwrap();
        let j = Job::start(src, items, dst, to, Options { verify: true, workers: 4, ..Default::default() }).unwrap();
        for cut_at in [30_000_000, 90_000_000] {
            while mid.bytes.load(Relaxed) - before < cut_at && !j.is_finished() {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(!j.is_finished());
            mid.cut();
        }
        wait(&j);
        good(&j);
    }
    assert_same(&d.at("src"), &d.at("shared"));
    assert_same(&d.at("src"), &d.at("back"));
    let seen = mid.seen.lock().unwrap();
    for secret in [&marker[..], b"plain-name", b"big.bin", b"Hello"] {
        assert!(!seen.windows(secret.len()).any(|w| w == secret));
    }
}

#[test]
fn interrupted_transfers_continue_later() {
    let d = Dirs::new("resume");
    write(d.at("src/big.bin"), &noise(200_000_000, 4));
    let here: Store = Arc::new(Local::new(None));
    let slow = Options { speed_limit: 150_000_000, workers: 4, ..Default::default() };
    for download in [false, true] {
        let mut left = 0;
        for attempt in 0..2 {
            // A new server and client each time, as after a restart of both computers.
            let (_s, l) = d.share(true);
            let l: Store = Arc::new(l);
            let (src, from, dst, to, at) = match download {
                false => (here.clone(), text(d.at("src")), l, "/".to_string(), d.at("shared")),
                true => (l, "/".into(), here.clone(), text(d.at("back")), d.at("back")),
            };
            let items = src.list(&from).unwrap();
            assert_eq!(items.len(), 1);
            let j = Job::start(src, items, dst.clone(), to.clone(), if attempt == 0 { slow } else { Options { verify: true, ..Default::default() } }).unwrap();
            if attempt == 0 {
                while j.count.bytes_done.load(Relaxed) < 100_000_000 {
                    std::thread::sleep(Duration::from_millis(5));
                }
                j.suspend();
                wait(&j);
                assert!(!at.join("big.bin").exists());
                left = fs::read_dir(&at).unwrap().count();
                assert_eq!(dst.list(&to).unwrap().iter().filter(|e| e.name == "big.bin").count(), 0);
                // Damage the start of the file: that part has to be sent again.
                let part = fs::read_dir(&at).unwrap().map(|e| e.unwrap().path()).find(|p| p.to_string_lossy().ends_with("part")).unwrap();
                fs::OpenOptions::new().write(true).open(part).unwrap().write_all(b"damaged").unwrap();
            } else {
                wait(&j);
                good(&j);
                let kept = j.count.resumed.load(Relaxed);
                assert!((30_000_000..150_000_000).contains(&kept), "{kept}");
            }
        }
        assert_eq!(left, 2, "the parts and their list");
    }
    assert_same(&d.at("src"), &d.at("shared"));
    assert_same(&d.at("src"), &d.at("back"));
}

#[test]
fn cancelling_cleans_up_and_stopping_hangs_up() {
    let d = Dirs::new("stop");
    write(d.at("src/big.bin"), &noise(100_000_000, 8));
    let (s, l) = d.share(true);
    let (l, here): (Store, Store) = (Arc::new(l), Arc::new(Local::new(None)));
    let start = || {
        let items = here.list(&text(d.at("src"))).unwrap();
        let j = Job::start(here.clone(), items, l.clone(), "/".into(), Options { speed_limit: 60 << 20, ..Default::default() }).unwrap();
        while j.count.bytes_done.load(Relaxed) < 40_000_000 {
            std::thread::sleep(Duration::from_millis(5));
        }
        j
    };
    let j = start();
    j.cancel();
    wait(&j);
    assert_eq!(fs::read_dir(d.at("shared")).unwrap().count(), 0);
    assert_eq!(s.peers(), 1);
    let j = start();
    let addr = s.addr;
    drop(s);
    wait(&j);
    assert_eq!(j.failure_count(), 1);
    assert!(TcpStream::connect_timeout(&addr, Duration::from_millis(500)).is_err());
}

#[test]
fn strangers_cannot_block_the_door() {
    let d = Dirs::new("strangers");
    let code = new_code();
    let s = Server::start(&d.at("shared"), true, &code, HERE, 0).unwrap();
    // More silent connections than there are places for real clients.
    let quiet: Vec<_> = (0..300).map(|_| TcpStream::connect(s.addr).unwrap()).collect();
    let l = Link::connect("127.0.0.1", s.addr.port(), &code).unwrap();
    assert!(l.list("/").unwrap().is_empty());
    drop(quiet);
}

#[test]
fn impossible_dates_and_names_do_no_harm() {
    let d = Dirs::new("hostile");
    let (_s, l) = d.share(true);
    for (i, t) in [i64::MAX, i64::MIN, 253_402_300_799].into_iter().enumerate() {
        let p = format!("/{i}.txt");
        l.put_many(&[NewContents { path: &p, mtime: Some(t), mode: None, data: b"x", replace: true }], true).unwrap().remove(0).unwrap();
        let up = l.create(&format!("/{i}.bin"), &Entry { size: 3, mtime: Some(t), ..Default::default() }, 1, true).unwrap();
        up.write_part(0, 0, 3, &mut &b"abc"[..]).unwrap();
        up.finish().unwrap();
        assert_eq!(fs::read(d.at(&format!("shared/{i}.bin"))).unwrap(), b"abc");
    }
    assert_eq!(l.list("/").unwrap().len(), 6);
    assert!(l.put_many(&[NewContents { path: "/.a.12345678.ZIPLINE-LIST", mtime: None, mode: None, data: b"x", replace: true }], false).unwrap()[0].is_err());
    assert!(l.create("/big", &Entry { size: 30 << 30, size_unknown: true, ..Default::default() }, 1, true).is_err());
}

#[test]
fn files_of_others_are_not_overwritten() {
    let d = Dirs::new("theirs");
    write(d.at("shared/a.txt"), b"theirs");
    let (_s, l) = d.share(true);
    let new = |replace| l.put_many(&[NewContents { path: "/a.txt", mtime: None, mode: None, data: b"mine", replace }], false).unwrap().remove(0);
    let big = |replace| {
        let up = l.create("/a.txt", &Entry { size: 4, ..Default::default() }, 1, replace).unwrap();
        up.write_part(0, 0, 4, &mut &b"mine"[..]).unwrap();
        up.finish().inspect_err(|_| up.abort())
    };
    assert!(new(false).is_err() && big(false).is_err());
    assert_eq!(fs::read(d.at("shared/a.txt")).unwrap(), b"theirs");
    new(true).unwrap();
    assert_eq!(fs::read(d.at("shared/a.txt")).unwrap(), b"mine");
    big(true).unwrap();
    assert_eq!(fs::read_dir(d.at("shared")).unwrap().count(), 1);
}

#[test]
fn a_checked_resume_notices_a_changed_original() {
    let d = Dirs::new("changed");
    let file = d.at("src/big.bin");
    write(file.clone(), &noise(80_000_000, 1));
    let time = fs::metadata(&file).unwrap().modified().unwrap();
    let (_s, l) = d.share(true);
    let (l, here): (Store, Store) = (Arc::new(l), Arc::new(Local::new(None)));
    let items = here.list(&text(d.at("src"))).unwrap();
    let j = Job::start(here.clone(), items, l.clone(), "/".into(), Options { speed_limit: 80_000_000, workers: 2, ..Default::default() }).unwrap();
    while j.count.bytes_done.load(Relaxed) < 45_000_000 {
        std::thread::sleep(Duration::from_millis(5));
    }
    j.suspend();
    wait(&j);
    // Same size, same date, different contents.
    write(file.clone(), &noise(80_000_000, 2));
    fs::OpenOptions::new().write(true).open(&file).unwrap().set_modified(time).unwrap();
    let j = copy(here, &text(d.at("src")), l, "/", Options { verify: true, ..Default::default() });
    good(&j);
    assert_eq!(j.count.resumed.load(Relaxed), 0);
    assert_same(&d.at("src"), &d.at("shared"));
}

#[test]
fn sharing_can_restart_at_once_and_the_speed_limit_is_met() {
    let d = Dirs::new("again");
    write(d.at("shared/f.bin"), &noise(40_000_000, 1));
    let code = new_code();
    let mut s = Server::start(&d.at("shared"), false, &code, HERE, 0).unwrap();
    let port = s.addr.port();
    let l = Arc::new(Link::connect("127.0.0.1", port, &code).unwrap());
    for _ in 0..5 {
        // One idle connection for every reader; all are dead after the restart.
        let open: Vec<_> = (0..8).map(|_| l.open_read("/f.bin", 0, 10).unwrap()).collect();
        for mut r in open {
            r.read_to_end(&mut vec![]).unwrap();
        }
        drop(s);
        s = Server::start(&d.at("shared"), false, &code, HERE, port).unwrap();
        assert!(l.list("/").is_err());
        assert_eq!(l.list("/").unwrap().len(), 1);
    }
    let j = copy(l, "/", Arc::new(Local::new(None)), &text(d.at("back")), Options { speed_limit: 20_000_000, ..Default::default() });
    good(&j);
    let secs = j.elapsed().as_secs_f64();
    // Two seconds, but a busy computer may need longer. It must never be faster.
    assert!((1.0..8.0).contains(&secs), "{secs}");
}

/// Lines like those of a log file.
fn lines(n: usize) -> Vec<u8> {
    let mut v = Vec::with_capacity(n + 100);
    let mut i = 0u32;
    while v.len() < n {
        i = i.wrapping_add(1);
        writeln!(v, "2026-12-27 12:{:02}:{:02} request {} took {} ms and was answered", i / 60 % 60, i % 60, i.wrapping_mul(2654435761), i % 977).unwrap();
    }
    v
}

#[test]
fn slow_networks_carry_less() {
    let d = Dirs::new("slow");
    write(d.at("src/server.log"), &lines(60_000_000));
    write(d.at("src/photos.zip"), &noise(40_000_000, 8));
    // The kind of contents changes in the middle.
    write(d.at("src/mixed.tar"), &[noise(20_000_000, 9), lines(20_000_000), noise(5, 1)].concat());
    for i in 0..300 {
        write(d.at(&format!("src/pages/{i}.html")), &lines(6000 + i));
    }
    let code = new_code();
    let s = Server::start(&d.at("shared"), true, &code, HERE, 0).unwrap();
    let mid = Between::new(s.addr);
    mid.speed.store(5_000_000, Relaxed);
    let l: Store = Arc::new(Link::connect("127.0.0.1", mid.port, &code).unwrap());
    let here: Store = Arc::new(Local::new(None));
    for (src, from, dst, to) in [(here.clone(), text(d.at("src")), l.clone(), "/".to_string()), (l.clone(), "/".into(), here.clone(), text(d.at("back")))] {
        let before = mid.bytes.load(Relaxed);
        let j = copy(src, &from, dst, &to, Options { verify: true, ..Default::default() });
        good(&j);
        // 60 of the 142 MB cannot get smaller. How much of the rest does depends on how busy the processor is.
        let sent = (mid.bytes.load(Relaxed) - before) / 1_000_000;
        println!("{sent} MB sent in {:.1} s", j.elapsed().as_secs_f64());
        assert!((60..128).contains(&sent), "{sent} MB");
    }
    assert_same(&d.at("src"), &d.at("shared"));
    assert_same(&d.at("src"), &d.at("back"));
}

#[test]
fn several_folders_appear_side_by_side() {
    let d = Dirs::new("many");
    write(d.at("one/files/a.txt"), b"a");
    write(d.at("two/files/b.txt"), b"b");
    write(d.at("private/c.txt"), b"c");
    let code = new_code();
    let s = Server::start_many(&[d.at("one/files"), d.at("two/files"), d.at("one/files")], true, &code, HERE, 0).unwrap();
    let l: Store = Arc::new(Link::connect("127.0.0.1", s.addr.port(), &code).unwrap());
    let names = |dir: &str| l.list(dir).unwrap().into_iter().map(|e| e.path).collect::<Vec<_>>();
    assert_eq!(names("/"), ["/files", "/files (2)"]);
    assert_eq!(names("/files (2)"), ["/files (2)/b.txt"]);
    let here: Store = Arc::new(Local::new(None));
    good(&copy(here.clone(), &text(d.at("private")), l.clone(), "/files", Options::default()));
    assert_eq!(fs::read(d.at("one/files/c.txt")).unwrap(), b"c");
    good(&copy(l.clone(), "/", here, &text(d.at("back")), Options { verify: true, ..Default::default() }));
    assert_eq!(fs::read(d.at("back/files (2)/b.txt")).unwrap(), b"b");
    // Nothing else can be reached, and the shared folders themselves stay.
    assert!(l.list("/private").is_err() && l.list("/files/../../../private").is_err());
    assert!(l.mkdir("/new").is_err() && l.remove_empty_dir("/files (2)").is_err());
    assert!(l.put_many(&[NewContents { path: "/x.txt", mtime: None, mode: None, data: b"x", replace: true }], false).unwrap()[0].is_err());
    assert!(Server::start_many(&[d.at("one/files"), d.at("missing")], true, &code, HERE, 0).is_err());
}

#[test]
fn files_can_be_renamed_and_deleted() {
    use zipline::delete::Deletion;
    let d = Dirs::new("rename");
    for f in ["a.txt", "b.txt", "dir/x.txt", "dir/sub/y.txt", "dir/sub/z.txt"] {
        write(d.at("shared").join(f), f.as_bytes());
    }
    fs::create_dir_all(d.at("shared/dir/empty")).unwrap();
    let (s, l) = d.share(true);
    let l: Store = Arc::new(l);
    let get = |p: &str| l.list("/").unwrap().into_iter().find(|e| e.path == p).unwrap();
    l.rename(&get("/a.txt"), "/new.txt").unwrap();
    assert_eq!(fs::read(d.at("shared/new.txt")).unwrap(), b"a.txt");
    assert!(l.rename(&get("/new.txt"), "/b.txt").unwrap_err().to_string().contains("already"));
    assert!(l.rename(&get("/new.txt"), "/../out.txt").is_err() && !d.at("out.txt").exists());
    assert_eq!(fs::read(d.at("shared/b.txt")).unwrap(), b"b.txt");
    l.rename(&get("/dir"), "/folder").unwrap();
    assert!(d.at("shared/folder/sub/y.txt").exists());

    let delete = |l: &Store, items: Vec<Entry>| {
        let j = Deletion::start(l.clone(), items, false, || {});
        while !j.is_done() {
            std::thread::sleep(Duration::from_millis(5));
        }
        (j.deleted(), j.failures().0)
    };
    // One of them is inside of the other, as search results can be.
    let inner = l.list("/folder").unwrap().into_iter().find(|e| e.name == "x.txt").unwrap();
    assert_eq!(delete(&l, vec![get("/folder"), inner]), (6, 0));
    assert_eq!(l.list("/").unwrap().len(), 2);

    drop((s, l));
    let (_s, l) = d.share(false);
    let l: Store = Arc::new(l);
    let e = l.list("/").unwrap();
    assert!(l.rename(&e[0], "/c.txt").unwrap_err().to_string().contains("reading only"));
    assert_eq!(delete(&l, e), (0, 2));
    assert_eq!(fs::read_dir(d.at("shared")).unwrap().count(), 2);
}
