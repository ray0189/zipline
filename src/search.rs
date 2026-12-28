//! Finds files and folders by name, in a folder and everything below it, or counts what is there.

use crate::backend::{Entry, Store};
use std::collections::VecDeque;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex};

/// More results than this help nobody, and the search stops there.
pub const LIMIT: usize = 10_000;

/// Decides which names fit what was typed. Upper and lower case are the same.
pub struct Matcher {
    whole: Vec<char>,
    words: Vec<String>,
}

fn is_pattern(s: &str) -> bool {
    s.contains(['*', '?'])
}

/// `*` stands for any number of characters and `?` for exactly one.
fn fits(pattern: &[char], name: &[char]) -> bool {
    let (mut p, mut n) = (0, 0);
    // Where to go on after the last `*` if it has to cover one more character.
    let mut again = None;
    while n < name.len() {
        match pattern.get(p) {
            Some('*') => {
                again = Some((p + 1, n));
                p += 1;
            }
            Some(&c) if c == '?' || c == name[n] => (p, n) = (p + 1, n + 1),
            _ => match again {
                Some((after, at)) => {
                    again = Some((after, at + 1));
                    (p, n) = (after, at + 1);
                }
                None => return false,
            },
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

impl Matcher {
    pub fn new(query: &str) -> Self {
        let query = query.trim().to_lowercase();
        Self { whole: query.chars().collect(), words: query.split_whitespace().map(Into::into).collect() }
    }

    /// Every word has to occur in the name. A word with `*` or `?` describes the whole name, and so
    /// does everything together, for patterns such as `my photo*.jpg`.
    pub fn matches(&self, name: &str) -> bool {
        let name = name.to_lowercase();
        let chars: Vec<char> = name.chars().collect();
        let word = |w: &String| match is_pattern(w) {
            true => fits(&w.chars().collect::<Vec<_>>(), &chars),
            false => name.contains(w.as_str()),
        };
        !self.words.is_empty() && (self.words.iter().all(word) || self.words.iter().any(|w| is_pattern(w)) && fits(&self.whole, &chars))
    }
}

#[derive(Default)]
struct Queue {
    dirs: VecDeque<String>,
    /// Folders that are being read right now and may still add more.
    busy: usize,
}

struct Shared {
    store: Store,
    /// Without one, everything is only counted.
    matcher: Option<Matcher>,
    hidden: bool,
    queue: Mutex<Queue>,
    wake: Condvar,
    found: Mutex<Vec<Entry>>,
    count: AtomicUsize,
    folders: AtomicUsize,
    skipped: AtomicUsize,
    files: AtomicUsize,
    bytes: AtomicU64,
    stop: AtomicBool,
    full: AtomicBool,
    done: AtomicBool,
    notify: Box<dyn Fn() + Send + Sync>,
}

/// A search that runs in the background. Dropping it stops it.
pub struct Search(Arc<Shared>);

impl Search {
    /// Look for `query` in `dir`. `notify` is called when there is something new to show.
    pub fn start(store: Store, dir: String, query: &str, hidden: bool, notify: impl Fn() + Send + Sync + 'static) -> Self {
        Self::walk(store, dir, Some(Matcher::new(query)), hidden, notify)
    }

    /// Count the files in `dir` and everything below it, and add up their sizes.
    pub fn measure(store: Store, dir: String, notify: impl Fn() + Send + Sync + 'static) -> Self {
        Self::walk(store, dir, None, true, notify)
    }

    fn walk(store: Store, dir: String, matcher: Option<Matcher>, hidden: bool, notify: impl Fn() + Send + Sync + 'static) -> Self {
        let shared = Arc::new(Shared {
            store,
            matcher,
            hidden,
            queue: Mutex::new(Queue { dirs: [dir.clone()].into(), busy: 0 }),
            wake: Condvar::new(),
            found: Default::default(),
            count: 0.into(),
            folders: 0.into(),
            skipped: 0.into(),
            files: 0.into(),
            bytes: 0.into(),
            stop: false.into(),
            full: false.into(),
            done: false.into(),
            notify: Box::new(notify),
        });
        let s = shared.clone();
        std::thread::spawn(move || {
            let most = if s.store.is_local() { 8 } else { 4 };
            // Spinning disks ask for few workers, because reading in many places slows them down.
            let threads = s.store.caps(&dir).workers.clamp(1, most);
            std::thread::scope(|scope| {
                for _ in 0..threads {
                    scope.spawn(|| s.work());
                }
            });
            s.done.store(true, Release);
            s.tell();
        });
        Self(shared)
    }

    /// Everything found since the last call.
    pub fn take(&self) -> Vec<Entry> {
        std::mem::take(&mut self.0.found.lock().unwrap())
    }

    /// Once this is true, one more [`Search::take`] gets the rest.
    pub fn is_done(&self) -> bool {
        self.0.done.load(Acquire)
    }

    /// Folders that have been looked into.
    pub fn folders(&self) -> usize {
        self.0.folders.load(Relaxed)
    }

    /// Files that have been counted. Only [`Search::measure`] does that.
    pub fn files(&self) -> usize {
        self.0.files.load(Relaxed)
    }

    /// Their size.
    pub fn bytes(&self) -> u64 {
        self.0.bytes.load(Relaxed)
    }

    /// Folders that could not be opened.
    pub fn skipped(&self) -> usize {
        self.0.skipped.load(Relaxed)
    }

    /// The search ended early because there were more than [`LIMIT`] results.
    pub fn is_full(&self) -> bool {
        self.0.full.load(Relaxed)
    }
}

impl Drop for Search {
    fn drop(&mut self) {
        self.0.stop();
    }
}

impl Shared {
    fn stop(&self) {
        // Taking the lock makes sure that no thread is just about to fall asleep.
        let _queue = self.queue.lock().unwrap();
        self.stop.store(true, Relaxed);
        self.wake.notify_all();
    }

    fn tell(&self) {
        if !self.stop.load(Relaxed) || self.full.load(Relaxed) {
            (self.notify)();
        }
    }

    fn next(&self) -> Option<String> {
        let mut q = self.queue.lock().unwrap();
        loop {
            if self.stop.load(Relaxed) {
                return None;
            }
            // Oldest first, so what is close to the start is found before what is deep down.
            if let Some(d) = q.dirs.pop_front() {
                q.busy += 1;
                return Some(d);
            }
            if q.busy == 0 {
                return None;
            }
            q = self.wake.wait(q).unwrap();
        }
    }

    fn work(&self) {
        while let Some(dir) = self.next() {
            // A bug in one backend must not leave the other threads waiting forever.
            let listing = catch_unwind(AssertUnwindSafe(|| self.store.list(&dir)));
            let below = match listing {
                Ok(Ok(entries)) => {
                    self.folders.fetch_add(1, Relaxed);
                    self.look_at(entries)
                }
                _ => {
                    self.skipped.fetch_add(1, Relaxed);
                    vec![]
                }
            };
            let mut q = self.queue.lock().unwrap();
            q.dirs.extend(below);
            q.busy -= 1;
            drop(q);
            self.wake.notify_all();
        }
    }

    /// Keep what matches and return the folders to look into.
    fn look_at(&self, entries: Vec<Entry>) -> Vec<String> {
        let (mut below, mut hits) = (vec![], vec![]);
        for e in entries.into_iter().filter(|e| self.hidden || !e.hidden) {
            if e.is_dir && !e.is_link {
                below.push(e.path.clone());
            }
            match &self.matcher {
                Some(m) if m.matches(&e.name) => hits.push(e),
                None if !e.is_dir && !e.is_link => {
                    self.files.fetch_add(1, Relaxed);
                    self.bytes.fetch_add(e.size, Relaxed);
                }
                _ => {}
            }
        }
        if !hits.is_empty() && !self.stop.load(Relaxed) {
            let before = self.count.fetch_add(hits.len(), Relaxed);
            let full = before + hits.len() > LIMIT;
            hits.truncate(LIMIT.saturating_sub(before));
            self.found.lock().unwrap().extend(hits);
            if full {
                self.full.store(true, Relaxed);
                self.stop();
            }
            self.tell();
        }
        below
    }
}

#[cfg(test)]
mod tests {
    use super::Matcher;

    fn m(query: &str, name: &str) -> bool {
        Matcher::new(query).matches(name)
    }

    #[test]
    fn words_match_anywhere_and_in_any_order() {
        assert!(m("report", "Annual REPORT 2024.pdf"));
        assert!(m("  2024 annual ", "Annual report 2024.pdf"));
        assert!(m("ÄPFEL", "grüne äpfel.txt"));
        assert!(m(".pdf", "a.PDF"));
        assert!(!m("annual 2025", "Annual report 2024.pdf"));
    }

    #[test]
    fn wildcards_describe_the_whole_name() {
        assert!(m("*.jpg", "Beach.JPG"));
        assert!(!m("*.jpg", "beach.jpg.txt"));
        assert!(m("img_????.png", "IMG_0042.png"));
        assert!(!m("img_????.png", "IMG_42.png"));
        assert!(m("a*b*c", "a-b-b-c"));
        assert!(!m("a*b", "a-b-c"));
        assert!(m("*", "anything"));
        assert!(m("?", "ü"));
    }

    #[test]
    fn words_and_wildcards_together() {
        assert!(m("holiday *.jpg", "Beach holiday 1.jpg"));
        assert!(!m("holiday *.jpg", "Beach holiday 1.png"));
        assert!(m("my photo*.jpg", "My photo 7.jpg"));
        assert!(!m("my photo*.jpg", "Not my photo 7.jpg"));
    }

    #[test]
    fn nothing_typed_finds_nothing() {
        assert!(!m("", "a"));
        assert!(!m("   ", "a b"));
    }
}
