//! The search over real folders, and what happens when its results are copied.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::*};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zipline::backend::{Backend, Caps, Entry, Store, Upload, local::Local};
use zipline::engine::{Job, Options};
use zipline::search::{LIMIT, Search};

/// A new folder with a few tiny files. It stays in the temporary folder of the system.
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let d = std::env::temp_dir().join(format!("zipline-search-{name}-{now}"));
        fs::create_dir_all(&d).unwrap();
        Dir(d)
    }
    fn write(&self, p: &str) {
        let p = self.0.join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, p.to_string_lossy().as_bytes()).unwrap();
    }
    fn path(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }
}

fn local() -> Store {
    Arc::new(Local::new(None))
}

fn wait(s: &Search) -> Vec<Entry> {
    let end = Instant::now() + Duration::from_secs(20);
    while !s.is_done() {
        assert!(Instant::now() < end, "the search does not end");
        std::thread::sleep(Duration::from_millis(2));
    }
    s.take()
}

fn names(mut v: Vec<Entry>) -> Vec<String> {
    v.sort_by(|a, b| a.name.cmp(&b.name));
    v.into_iter().map(|e| e.name).collect()
}

#[test]
fn looks_into_subfolders() {
    let d = Dir::new("deep");
    for p in ["notes.txt", "a/Notes old.txt", "a/b/c/d/my notes.md", "a/b/other.txt", "notes folder/x.txt"] {
        d.write(p);
    }
    let told = Arc::new(AtomicUsize::new(0));
    let t = told.clone();
    let s = Search::start(local(), d.path(), "notes", false, move || {
        t.fetch_add(1, Relaxed);
    });
    let found = wait(&s);
    assert_eq!(names(found.clone()), ["Notes old.txt", "my notes.md", "notes folder", "notes.txt"]);
    assert!(found.iter().any(|e| e.is_dir));
    assert_eq!((s.folders(), s.skipped(), s.is_full()), (6, 0, false));
    assert!(told.load(Relaxed) > 0);
    assert_eq!(names(wait(&Search::start(local(), d.path(), "*.md", false, || {}))), ["my notes.md"]);
}

/// Folders without end, to see that a search can be stopped and has a limit. Some are locked.
struct Endless(AtomicUsize);

impl Backend for Endless {
    fn id(&self) -> String {
        "endless".into()
    }
    fn home(&self) -> String {
        "/".into()
    }
    fn caps(&self, p: &str) -> Caps {
        Local::new(None).caps(p)
    }
    fn list(&self, dir: &str) -> anyhow::Result<Vec<Entry>> {
        let n = self.0.fetch_add(1, Relaxed);
        if n % 10 == 5 {
            anyhow::bail!("locked");
        }
        let e = |name: &str, is_dir, is_link, hidden| Entry { name: name.into(), path: format!("{dir}/{name}"), is_dir, is_link, hidden, ..Default::default() };
        let mut v = vec![e("one", true, false, false), e("two", true, false, false), e("link", true, true, false), e("secret", true, false, true)];
        v.extend((0..100).map(|i| e(&format!("file{i}"), false, false, false)));
        Ok(v)
    }
    fn parent(&self, _: &str) -> Option<String> {
        None
    }
    fn join(&self, d: &str, n: &str) -> String {
        format!("{d}/{n}")
    }
    fn mkdir(&self, _: &str) -> anyhow::Result<()> {
        unreachable!()
    }
    fn remove_file(&self, _: &str) -> anyhow::Result<()> {
        unreachable!()
    }
    fn remove_empty_dir(&self, _: &str) -> anyhow::Result<()> {
        unreachable!()
    }
    fn open_read(&self, _: &str, _: u64, _: u64) -> anyhow::Result<Box<dyn std::io::Read + Send>> {
        unreachable!()
    }
    fn create(&self, _: &str, _: &Entry, _: usize, _: bool) -> anyhow::Result<Box<dyn Upload>> {
        unreachable!()
    }
}

#[test]
fn stops_at_the_limit_and_skips_links_and_locked_folders() {
    let s = Search::start(Arc::new(Endless(0.into())), "".into(), "file", false, || {});
    let found = wait(&s);
    assert_eq!(found.len(), LIMIT);
    assert!(s.is_full() && s.skipped() > 0);
    assert!(!found.iter().any(|e| e.path.contains("/link/") || e.path.contains("/secret/")));
}

#[test]
fn hidden_folders_are_searched_if_wanted() {
    let s = Search::start(Arc::new(Endless(0.into())), "".into(), "file", true, || {});
    assert!(wait(&s).iter().any(|e| e.path.contains("/secret/")));
}

#[test]
fn dropping_a_search_stops_it() {
    let store = Arc::new(Endless(0.into()));
    let s = Search::start(store.clone(), "".into(), "no such name", false, || {});
    while store.0.load(Relaxed) < 100 {
        std::thread::yield_now();
    }
    drop(s);
    std::thread::sleep(Duration::from_millis(100));
    let then = store.0.load(Relaxed);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(store.0.load(Relaxed), then);
    assert_eq!(Arc::strong_count(&store), 1, "the threads are gone");
}

#[test]
fn results_with_equal_names_do_not_overwrite_each_other() {
    let d = Dir::new("same");
    for p in ["src/a/photo.jpg", "src/b/photo.jpg", "src/c/photo.jpg", "src/c/deeper/photo.jpg"] {
        d.write(p);
    }
    fs::create_dir_all(d.0.join("dst")).unwrap();
    let items = wait(&Search::start(local(), d.0.join("src").to_string_lossy().into_owned(), "photo", false, || {}));
    assert_eq!(items.len(), 4);
    let mut originals: Vec<_> = items.iter().map(|e| fs::read_to_string(&e.path).unwrap()).collect();
    for move_files in [false, true] {
        let to = d.0.join("dst").join(if move_files { "moved" } else { "copied" });
        fs::create_dir_all(&to).unwrap();
        let j = Job::start(local(), items.clone(), local(), to.to_string_lossy().into_owned(), Options { move_files, ..Default::default() }).unwrap();
        while !j.is_finished() {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(j.failure_count(), 0);
        let mut copies: Vec<_> = fs::read_dir(&to).unwrap().map(|e| fs::read_to_string(e.unwrap().path()).unwrap()).collect();
        originals.sort();
        copies.sort();
        assert_eq!(copies, originals);
    }
    assert!(items.iter().all(|e| !PathBuf::from(&e.path).exists()));
}
