//! The transfer engine. A pool of workers scans folders, copies small files side by side and
//! splits large files into parts, all fed from one queue.

use crate::backend::{Backend, Entry, NewContents, Store, Upload, is_permanent, local, unix_join};
use crate::os;
use crate::link::{BUNDLE_BYTES, BUNDLE_FILES};
use anyhow::{Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, ErrorKind, Read};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering::*};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// What to do when a different file with the same name is already there.
/// Files that are already identical are always skipped.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Serialize, Deserialize)]
pub enum Conflict {
    /// Replace it only if the file being copied is newer.
    #[default]
    ReplaceOlder,
    Replace,
    Skip,
    KeepBoth,
}

impl Conflict {
    pub const ALL: [Conflict; 4] = [Conflict::ReplaceOlder, Conflict::Replace, Conflict::Skip, Conflict::KeepBoth];

    pub fn label(self) -> &'static str {
        match self {
            Conflict::ReplaceOlder => "Replace if newer",
            Conflict::Replace => "Always replace",
            Conflict::Skip => "Skip it",
            Conflict::KeepBoth => "Keep both",
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Options {
    /// Delete each original after its copy has been checked.
    pub move_files: bool,
    pub conflict: Conflict,
    /// Read every copy back and compare checksums.
    pub verify: bool,
    /// Parallel workers; 0 picks a number that suits both sides.
    pub workers: usize,
    /// Bytes per second; 0 means unlimited.
    pub speed_limit: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum State {
    Waiting,
    Running,
    Done,
    Cancelled,
}

#[derive(Clone)]
struct FileTask {
    src: Entry,
    dst: String,
    /// Something is already there under the target name and may be replaced.
    replace: bool,
}

#[derive(Clone)]
struct DirTask {
    /// `None` for the items the user picked, which are in `Job::items`.
    src: Option<String>,
    dst: String,
    existing: bool,
}

/// What is left to do after a job: folders, files, and the source folders to clean up after a move.
#[derive(Clone, Default)]
struct Rest {
    dirs: Vec<DirTask>,
    files: Vec<FileTask>,
    src_dirs: Vec<String>,
}

struct SplitFile {
    task: FileTask,
    upload: Box<dyn Upload>,
    part_size: u64,
    left: AtomicUsize,
    failed: AtomicBool,
    hashes: Mutex<Vec<Option<blake3::Hash>>>,
    active: u64,
}

enum Task {
    Dir(DirTask),
    File(FileTask),
    Part(Arc<SplitFile>, usize),
    /// Small files that travel together.
    Bundle(Vec<FileTask>),
}

#[derive(Default)]
struct Queue {
    dirs: Vec<DirTask>,
    files: VecDeque<FileTask>,
    parts: VecDeque<(Arc<SplitFile>, usize)>,
    /// Queued plus in progress. The job is finished when this reaches zero.
    open: usize,
    scanning: usize,
}

#[derive(Clone)]
pub struct Active {
    pub name: String,
    pub size: u64,
    pub done: u64,
    pub checking: bool,
}

#[derive(Clone)]
pub struct Failure {
    pub path: String,
    pub reason: String,
}

#[derive(Default)]
pub struct Counters {
    pub files: AtomicU64,
    pub bytes: AtomicU64,
    pub files_done: AtomicU64,
    pub bytes_done: AtomicU64,
    /// Bytes of files that failed; they count as handled for the progress bar.
    pub bytes_failed: AtomicU64,
    /// Already there and identical.
    pub same: AtomicU64,
    /// A file with the same name was there and the options said to leave it alone.
    pub kept: AtomicU64,
    pub links: AtomicU64,
    /// Bytes that were already there from an interrupted transfer.
    pub resumed: AtomicU64,
}

pub struct Job {
    pub title: String,
    pub from: String,
    pub to: String,
    pub opts: Options,
    pub count: Counters,
    src: Store,
    dst: Store,
    dst_dir: String,
    items: Vec<Entry>,
    retry: Option<Rest>,
    state: AtomicU8,
    paused: AtomicBool,
    cancelled: AtomicBool,
    /// Leave parts of large files behind, to continue later.
    keep_parts: AtomicBool,
    scanning: AtomicBool,
    queue: Mutex<Queue>,
    wake: Condvar,
    active: Mutex<HashMap<u64, Active>>,
    next_active: AtomicU64,
    failures: Mutex<Vec<Failure>>,
    failed_tasks: Mutex<Rest>,
    src_dirs: Mutex<Vec<String>>,
    limiter: Mutex<Instant>,
    speeds: Mutex<VecDeque<f32>>,
    elapsed_ms: AtomicU64,
}

const CANCELLED: &str = "Cancelled";
/// Time between two speed samples.
pub const SAMPLE: Duration = Duration::from_millis(250);
/// Jobs run one after another, in the order they were started.
static LINE: Mutex<VecDeque<u64>> = Mutex::new(VecDeque::new());
static NEXT_TICKET: AtomicU64 = AtomicU64::new(0);

fn same_place(a: &str, b: &str, ignore_case: bool) -> bool {
    let norm = |s: &str| {
        let s = s.trim_end_matches(['/', '\\']).to_string();
        if ignore_case { s.to_lowercase() } else { s }
    };
    norm(a) == norm(b)
}

fn inside(child: &str, parent: &str, ignore_case: bool) -> bool {
    let norm = |s: &str| {
        let s = format!("{}/", s.replace('\\', "/").trim_end_matches('/'));
        if ignore_case { s.to_lowercase() } else { s }
    };
    norm(child).starts_with(&norm(parent))
}

impl Job {
    /// Start copying `items` from `src` into the folder `dst_dir` of `dst`.
    pub fn start(src: Store, items: Vec<Entry>, dst: Store, dst_dir: String, opts: Options) -> Result<Arc<Job>> {
        if items.is_empty() {
            bail!("Choose something to copy first");
        }
        if dst.is_local() && dst_dir.is_empty() {
            bail!("Open a destination folder first");
        }
        if src.id() == dst.id() {
            let nocase = dst.caps(&dst_dir).ignores_case;
            // Resolves links and mapped drives, so that the same folder is recognised by any name.
            let real = |p: &str| match src.is_local() {
                true => std::fs::canonicalize(p).map(|p| p.to_string_lossy().into_owned()).unwrap_or(p.into()),
                false => p.to_string(),
            };
            let target = real(&dst_dir);
            for i in &items {
                if src.parent(&i.path).is_some_and(|p| same_place(&real(&p), &target, nocase)) {
                    bail!("\"{}\" is already in this folder. Choose a different destination", i.name);
                }
                if i.is_dir && inside(&target, &real(&i.path), nocase) {
                    bail!("\"{}\" cannot be copied into itself", i.name);
                }
            }
        }
        let title = match items.as_slice() {
            [one] => one.name.clone(),
            many => format!("{} items", many.len()),
        };
        let from = src.parent(&items[0].path).unwrap_or_default();
        Ok(Self::launch(src, items, dst, dst_dir, opts, title, from, None))
    }

    /// Start a new job with everything that failed in this one.
    pub fn retry_failed(&self) -> Arc<Job> {
        let mut tasks = self.failed_tasks.lock().unwrap().clone();
        tasks.src_dirs = self.src_dirs.lock().unwrap().clone();
        let title = format!("{} (retry)", self.title.trim_end_matches(" (retry)"));
        Self::launch(self.src.clone(), self.items.clone(), self.dst.clone(), self.dst_dir.clone(), self.opts, title, self.from.clone(), Some(tasks))
    }

    #[allow(clippy::too_many_arguments)]
    fn launch(src: Store, items: Vec<Entry>, dst: Store, dst_dir: String, opts: Options, title: String, from: String, retry: Option<Rest>) -> Arc<Job> {
        let ticket = NEXT_TICKET.fetch_add(1, Relaxed);
        LINE.lock().unwrap().push_back(ticket);
        let src_dirs = Mutex::new(retry.as_ref().map(|r| r.src_dirs.clone()).unwrap_or_default());
        let job = Arc::new(Job {
            title,
            from,
            to: dst_dir.clone(),
            opts,
            count: Counters::default(),
            src,
            dst,
            dst_dir,
            items,
            retry,
            state: AtomicU8::new(State::Waiting as u8),
            paused: false.into(),
            cancelled: false.into(),
            keep_parts: false.into(),
            scanning: true.into(),
            queue: Default::default(),
            wake: Condvar::new(),
            active: Default::default(),
            next_active: 0.into(),
            failures: Default::default(),
            failed_tasks: Default::default(),
            src_dirs,
            limiter: Mutex::new(Instant::now()),
            speeds: Default::default(),
            elapsed_ms: 0.into(),
        });
        let j = job.clone();
        std::thread::spawn(move || {
            while LINE.lock().unwrap().front() != Some(&ticket) && !j.is_cancelled() {
                std::thread::sleep(Duration::from_millis(100));
            }
            if !j.is_cancelled() {
                j.run();
            }
            LINE.lock().unwrap().retain(|t| *t != ticket);
            j.set_state(if j.is_cancelled() { State::Cancelled } else { State::Done });
        });
        job
    }

    fn set_state(&self, s: State) {
        self.state.store(s as u8, Release);
    }

    pub fn state(&self) -> State {
        match self.state.load(Acquire) {
            0 => State::Waiting,
            1 => State::Running,
            2 => State::Done,
            _ => State::Cancelled,
        }
    }

    pub fn is_finished(&self) -> bool {
        matches!(self.state(), State::Done | State::Cancelled)
    }

    pub fn is_paused(&self) -> bool {
        self.paused.load(Relaxed)
    }

    pub fn set_paused(&self, p: bool) {
        self.paused.store(p, Relaxed);
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Relaxed);
        self.wake.notify_all();
    }

    /// Cancel, but keep complete parts of large files, so that copying them again continues there.
    pub fn suspend(&self) {
        self.keep_parts.store(true, Relaxed);
        self.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Relaxed)
    }

    /// Still discovering files, so the totals are not final.
    pub fn is_scanning(&self) -> bool {
        self.scanning.load(Relaxed)
    }

    /// Files being copied right now, in the order they were started.
    pub fn active(&self) -> Vec<Active> {
        let map = self.active.lock().unwrap();
        let mut v: Vec<_> = map.iter().collect();
        v.sort_by_key(|(id, _)| **id);
        v.into_iter().map(|(_, a)| a.clone()).collect()
    }

    pub fn failures(&self) -> Vec<Failure> {
        self.failures.lock().unwrap().clone()
    }

    pub fn failure_count(&self) -> usize {
        self.failures.lock().unwrap().len()
    }

    /// Bytes per second over time, one value per [`SAMPLE`].
    pub fn speeds(&self) -> Vec<f32> {
        self.speeds.lock().unwrap().iter().copied().collect()
    }

    /// Average speed over the last three seconds.
    pub fn speed(&self) -> f64 {
        let s = self.speeds.lock().unwrap();
        let n = s.len().min(12);
        if n == 0 { 0.0 } else { s.iter().rev().take(n).sum::<f32>() as f64 / n as f64 }
    }

    /// Running time without pauses.
    pub fn elapsed(&self) -> Duration {
        Duration::from_millis(self.elapsed_ms.load(Relaxed))
    }

    pub fn progress(&self) -> f32 {
        let total = self.count.bytes.load(Relaxed);
        let done = self.count.bytes_done.load(Relaxed) + self.count.bytes_failed.load(Relaxed);
        match total {
            0 if self.state() == State::Done => 1.0,
            0 => 0.0,
            _ => (done as f64 / total as f64).min(1.0) as f32,
        }
    }

    pub fn eta(&self) -> Option<Duration> {
        let speed = self.speed();
        if speed < 1.0 || self.is_scanning() {
            return None;
        }
        let done = self.count.bytes_done.load(Relaxed) + self.count.bytes_failed.load(Relaxed);
        Some(Duration::from_secs_f64(self.count.bytes.load(Relaxed).saturating_sub(done) as f64 / speed))
    }

    pub fn workers(&self) -> usize {
        if self.opts.workers > 0 {
            return self.opts.workers.min(64);
        }
        let from = self.items.first().map(|i| i.path.as_str()).unwrap_or_default();
        self.src.caps(from).workers.min(self.dst.caps(&self.dst_dir).workers)
    }

    fn run(&self) {
        self.set_state(State::Running);
        // Keeps the computer from going to sleep in the middle of a transfer.
        os::stay_awake(true);
        {
            let mut q = self.queue.lock().unwrap();
            match &self.retry {
                Some(Rest { dirs, files, .. }) => {
                    q.dirs = dirs.clone();
                    q.files = files.clone().into();
                    self.count.files.store(files.len() as u64, Relaxed);
                    self.count.bytes.store(files.iter().map(|f| f.src.size).sum(), Relaxed);
                }
                None => q.dirs.push(DirTask { src: None, dst: self.dst_dir.clone(), existing: true }),
            }
            q.open = q.dirs.len() + q.files.len();
            self.scanning.store(!q.dirs.is_empty(), Relaxed);
        }
        let workers = self.workers();
        // On a single spinning disk, scanning and copying at the same time only causes seeking.
        let scanners = (workers / 4).max(1);
        std::thread::scope(|s| {
            let threads: Vec<_> = (0..workers).map(|_| s.spawn(|| self.work(scanners))).collect();
            let mut last = (Instant::now(), 0u64);
            while threads.iter().any(|t| !t.is_finished()) {
                std::thread::sleep(Duration::from_millis(10));
                let dt = last.0.elapsed();
                if dt < SAMPLE {
                    continue;
                }
                let now = self.count.bytes_done.load(Relaxed);
                let paused = self.is_paused();
                if !paused {
                    self.elapsed_ms.fetch_add(dt.as_millis() as u64, Relaxed);
                    let mut v = self.speeds.lock().unwrap();
                    v.push_back((now.saturating_sub(last.1) as f64 / dt.as_secs_f64()) as f32);
                    if v.len() > 480 {
                        v.pop_front();
                    }
                }
                last = (Instant::now(), now);
            }
            self.elapsed_ms.fetch_add(last.0.elapsed().as_millis() as u64, Relaxed);
        });
        if self.is_cancelled() {
            // Parts that never ran still hold temporary files.
            let parts = std::mem::take(&mut self.queue.lock().unwrap().parts);
            let mut seen = HashSet::new();
            for (f, _) in parts {
                if seen.insert(f.active) {
                    self.stop_upload(&f);
                }
            }
        } else if self.opts.move_files {
            // Children were found after their parents, so going backwards empties folders bottom up.
            // Folders that still contain something, such as skipped files, stay.
            for d in self.src_dirs.lock().unwrap().iter().rev() {
                let _ = self.src.remove_empty_dir(d);
            }
        }
        self.active.lock().unwrap().clear();
        self.scanning.store(false, Relaxed);
        os::stay_awake(false);
    }

    fn work(&self, scanners: usize) {
        while let Some(task) = self.next_task(scanners) {
            let is_dir = matches!(task, Task::Dir(_));
            let weight = if let Task::Bundle(b) = &task { b.len() } else { 1 };
            // A bug in one backend must not leave the job hanging forever.
            let ok = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| match task {
                Task::Dir(d) => self.scan(d),
                Task::File(f) => self.copy_file(f),
                Task::Part(f, i) => self.copy_part(&f, i),
                Task::Bundle(b) => self.copy_bundle(b),
            }));
            if ok.is_err() {
                self.failures.lock().unwrap().push(Failure { path: self.title.clone(), reason: "Internal error, the transfer was stopped".into() });
                self.cancel();
            }
            let mut q = self.queue.lock().unwrap();
            q.open -= weight;
            if is_dir {
                q.scanning -= 1;
                self.scanning.store(q.scanning > 0 || !q.dirs.is_empty(), Relaxed);
                self.wake.notify_all();
            }
            if q.open == 0 {
                self.wake.notify_all();
            }
        }
    }

    fn next_task(&self, scanners: usize) -> Option<Task> {
        let mut q = self.queue.lock().unwrap();
        loop {
            if q.open == 0 || self.is_cancelled() {
                return None;
            }
            if !self.is_paused() {
                // Finish started files first: fewer half-written files, and parts stay in order.
                if let Some((f, i)) = q.parts.pop_front() {
                    return Some(Task::Part(f, i));
                }
                if q.scanning < scanners
                    && let Some(d) = q.dirs.pop()
                {
                    q.scanning += 1;
                    return Some(Task::Dir(d));
                }
                if let Some(f) = q.files.pop_front() {
                    return Some(self.with_neighbours(f, &mut q.files));
                }
            }
            q = self.wake.wait_timeout(q, Duration::from_millis(200)).unwrap().0;
        }
    }

    /// Add more small files from the queue if one side can handle many at once.
    fn with_neighbours(&self, first: FileTask, files: &mut VecDeque<FileTask>) -> Task {
        const SMALL: u64 = 256 << 10;
        let small = |f: &FileTask| f.src.size <= SMALL && !f.src.size_unknown;
        if !small(&first) || !(self.src.bundles() || self.dst.bundles()) {
            return Task::File(first);
        }
        // A fair share, so that the last files do not all end up with one worker.
        let most = (files.len() / self.workers() + 1).min(BUNDLE_FILES);
        let mut bytes = first.src.size;
        let mut bundle = vec![first];
        while bundle.len() < most
            && let Some(f) = files.pop_front_if(|f| small(f) && bytes + f.src.size <= BUNDLE_BYTES)
        {
            bytes += f.src.size;
            bundle.push(f);
        }
        Task::Bundle(bundle)
    }

    fn fail(&self, path: &str, e: &anyhow::Error) -> bool {
        if self.is_cancelled() {
            return false;
        }
        let reason = match e.downcast_ref::<io::Error>().map(|e| e.kind()) {
            Some(ErrorKind::StorageFull) => "The destination is full".into(),
            Some(ErrorKind::PermissionDenied) if e.to_string().contains("os error") => "Access denied".into(),
            _ => format!("{e:#}"),
        };
        self.failures.lock().unwrap().push(Failure { path: path.into(), reason });
        true
    }

    fn scan(&self, d: DirTask) {
        if let Err(e) = self.try_scan(&d) {
            let path = d.src.clone().unwrap_or(d.dst.clone());
            if self.fail(&path, &e) {
                self.failed_tasks.lock().unwrap().dirs.push(d);
            }
        }
    }

    /// Try again after errors that may go away, such as a lost connection.
    fn with_retries<T>(&self, mut f: impl FnMut() -> Result<T>) -> Result<T> {
        let mut wait = Duration::from_millis(500);
        for attempt in 1.. {
            match f() {
                Err(e) if attempt < 4 && !is_permanent(&e) && !self.is_cancelled() => {
                    let until = Instant::now() + wait;
                    while Instant::now() < until && !self.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    wait *= 3;
                }
                r => return r,
            }
        }
        unreachable!()
    }

    /// List one folder, compare it with the destination and queue what has to be copied.
    fn try_scan(&self, d: &DirTask) -> Result<()> {
        let entries = match &d.src {
            Some(p) => self.with_retries(|| self.src.list(p))?,
            None => self.items.clone(),
        };
        let mut present = HashMap::new();
        let nocase = self.dst.caps(&d.dst).ignores_case;
        let fold = |n: &str| if nocase { n.to_lowercase() } else { n.to_string() };
        if d.existing {
            // One listing answers for every file in the folder, instead of one question per file.
            match self.with_retries(|| self.dst.list(&d.dst)) {
                Ok(l) => present = l.into_iter().map(|e| (fold(&e.name), e)).collect(),
                Err(e) if e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == ErrorKind::NotFound) => self.make_path(&d.dst)?,
                Err(e) => return Err(e),
            }
        } else {
            self.with_retries(|| self.dst.mkdir(&d.dst))?;
        }
        if let Some(p) = &d.src {
            self.src_dirs.lock().unwrap().push(p.clone());
        }

        // Different names can become the same one here, for example `a` and `A` from a Linux server.
        let mut taken = HashSet::new();
        let mut dirs = vec![];
        let mut files = vec![];
        for e in entries {
            if e.is_link {
                self.count.links.fetch_add(1, Relaxed);
                continue;
            }
            let mut name = self.dst.clean_name(&e.name);
            if !taken.insert(fold(&name)) {
                name = free_name(&name, |n| taken.contains(&fold(n)) || present.contains_key(&fold(n)));
                taken.insert(fold(&name));
            }
            let old = present.get(&fold(&name));
            if e.is_dir {
                if old.is_some_and(|o| !o.is_dir) {
                    self.fail(&e.path, &anyhow!("A file with the same name is in the way"));
                    self.failed_tasks.lock().unwrap().dirs.push(DirTask { src: Some(e.path), dst: self.dst.join(&d.dst, &name), existing: true });
                    continue;
                }
                dirs.push(DirTask { src: Some(e.path), dst: self.dst.join(&d.dst, &name), existing: old.is_some() });
                continue;
            }
            let replace = old.is_some();
            if let Some(o) = old {
                if o.is_dir {
                    self.fail(&e.path, &anyhow!("A folder with the same name is in the way"));
                    self.failed_tasks.lock().unwrap().files.push(FileTask { dst: self.dst.join(&d.dst, &name), src: e, replace: false });
                    continue;
                }
                let keeps_mtime = self.dst.caps(&d.dst).keeps_mtime;
                let same = !e.size_unknown && e.size == o.size && matches!((e.mtime, o.mtime), (Some(a), Some(b)) if (a - b).abs() <= 2 || !keeps_mtime && b >= a);
                let newer = matches!((e.mtime, o.mtime), (Some(a), Some(b)) if a > b + 2);
                match self.opts.conflict {
                    _ if same => {}
                    Conflict::Replace => {}
                    Conflict::ReplaceOlder if newer => {}
                    Conflict::KeepBoth => {
                        name = free_name(&name, |n| taken.contains(&fold(n)) || present.contains_key(&fold(n)));
                        taken.insert(fold(&name));
                        files.push(FileTask { dst: self.dst.join(&d.dst, &name), src: e, replace: false });
                        continue;
                    }
                    _ => {
                        self.count.kept.fetch_add(1, Relaxed);
                        continue;
                    }
                }
                if same {
                    self.count.same.fetch_add(1, Relaxed);
                    continue;
                }
            }
            files.push(FileTask { dst: self.dst.join(&d.dst, &name), src: e, replace });
        }
        self.count.files.fetch_add(files.len() as u64, Relaxed);
        self.count.bytes.fetch_add(files.iter().map(|f| f.src.size).sum(), Relaxed);
        let mut q = self.queue.lock().unwrap();
        q.open += dirs.len() + files.len();
        q.dirs.extend(dirs);
        q.files.extend(files);
        drop(q);
        self.wake.notify_all();
        Ok(())
    }

    /// Create a folder and whichever of its parents are missing.
    fn make_path(&self, dir: &str) -> Result<()> {
        let Err(e) = self.dst.mkdir(dir) else { return Ok(()) };
        match self.dst.parent(dir).filter(|p| p != dir && !p.is_empty()) {
            Some(parent) => {
                self.make_path(&parent).map_err(|_| e)?;
                self.dst.mkdir(dir)
            }
            None => Err(e),
        }
    }

    fn begin(&self, src: &Entry) -> u64 {
        let id = self.next_active.fetch_add(1, Relaxed);
        self.active.lock().unwrap().insert(id, Active { name: src.name.clone(), size: src.size, done: 0, checking: false });
        id
    }

    /// Add to (or, after a failed attempt, take back from) the progress of a file.
    fn advance(&self, active: u64, bytes: i64) {
        self.count.bytes_done.fetch_add(bytes as u64, Relaxed);
        if let Some(a) = self.active.lock().unwrap().get_mut(&active) {
            a.done = a.done.wrapping_add(bytes as u64);
        }
    }

    /// Wait while paused and keep to the speed limit. `false` means cancelled.
    fn may_continue(&self, bytes: u64) -> bool {
        while self.is_paused() && !self.is_cancelled() {
            std::thread::sleep(Duration::from_millis(50));
        }
        if self.opts.speed_limit > 0 && bytes > 0 {
            let cost = Duration::from_secs_f64(bytes as f64 / self.opts.speed_limit as f64);
            let until = {
                let mut next = self.limiter.lock().unwrap();
                *next = (*next).max(Instant::now()) + cost;
                *next
            };
            while Instant::now() < until && !self.is_cancelled() {
                std::thread::sleep((until - Instant::now()).min(Duration::from_millis(50)));
            }
        }
        !self.is_cancelled()
    }

    fn finish_file(&self, task: FileTask, active: u64, result: Result<()>) {
        self.active.lock().unwrap().remove(&active);
        match result {
            Ok(()) => {
                self.count.files_done.fetch_add(1, Relaxed);
            }
            Err(e) => {
                if self.fail(&task.src.path, &e) {
                    self.count.bytes_failed.fetch_add(task.src.size, Relaxed);
                    self.failed_tasks.lock().unwrap().files.push(task);
                }
            }
        }
    }

    /// Bring a task up to date that has failed before: the original may have changed since, and the
    /// copy may be there although the answer got lost.
    fn refresh(&self, task: &mut FileTask) {
        let src = &mut task.src;
        if !src.size_unknown
            && let Ok(now) = self.src.stat(&src.path)
        {
            self.count.bytes.fetch_add(now.size.wrapping_sub(src.size), Relaxed);
            (src.size, src.mtime, src.mode) = (now.size, now.mtime.or(src.mtime), now.mode.or(src.mode));
        }
        if !task.replace
            && self.dst.caps(&task.dst).keeps_mtime
            && let Ok(there) = self.dst.stat(&task.dst)
        {
            // Our own copy may be written again. Anything else is left alone.
            task.replace = !there.is_dir && there.size == src.size && matches!((there.mtime, src.mtime), (Some(a), Some(b)) if a.abs_diff(b) <= 2);
        }
    }

    fn copy_file(&self, mut task: FileTask) {
        if self.retry.is_some() {
            self.refresh(&mut task);
        }
        let active = self.begin(&task.src);
        if self.src.is_local() && self.dst.is_local() {
            let r = self.copy_local(&mut task, active);
            return self.finish_file(task, active, r);
        }
        let (sc, dc) = (self.src.caps(&task.src.path), self.dst.caps(&task.dst));
        let size = task.src.size;
        // S3 allows at most 10,000 parts.
        let part_size = sc.part_size.max(dc.part_size).max(size.div_ceil(9000));
        let parts = if sc.ranged_read && dc.parallel_write && size >= part_size * 2 { size.div_ceil(part_size) as usize } else { 1 };
        let upload = match self.with_retries(|| self.dst.create(&task.dst, &task.src, parts, task.replace)) {
            Ok(u) => u,
            Err(e) => return self.finish_file(task, active, Err(e)),
        };
        let file = Arc::new(SplitFile {
            task,
            upload,
            part_size,
            left: parts.into(),
            failed: false.into(),
            hashes: Mutex::new(vec![None; parts]),
            active,
        });
        if parts > 1 {
            let mut q = self.queue.lock().unwrap();
            q.open += parts - 1;
            q.parts.extend((1..parts).map(|i| (file.clone(), i)));
            drop(q);
            self.wake.notify_all();
        }
        self.copy_part(&file, 0);
    }

    /// Copy several small files with one request. Whatever goes wrong is tried again file by file,
    /// which also finds the exact reason.
    fn copy_bundle(&self, tasks: Vec<FileTask>) {
        let total: u64 = tasks.iter().map(|t| t.src.size).sum();
        let name = match tasks.as_slice() {
            [one] => one.src.name.clone(),
            many => format!("{} small files", many.len()),
        };
        let active = self.begin(&Entry { name, size: total, ..Default::default() });
        let stored = self.try_bundle(&tasks, total);
        let mut single = vec![];
        for (i, mut t) in tasks.into_iter().enumerate() {
            if !stored.as_ref().is_ok_and(|s| s[i]) {
                single.push(t);
                continue;
            }
            self.advance(active, t.src.size as i64);
            t.replace = true;
            let r = self.remove_source(&t);
            if r.is_err() {
                self.count.bytes_done.fetch_sub(t.src.size, Relaxed);
            }
            self.finish_file(t, u64::MAX, r);
        }
        self.active.lock().unwrap().remove(&active);
        for mut t in single {
            if self.is_cancelled() {
                return;
            }
            self.refresh(&mut t);
            self.copy_file(t);
        }
    }

    /// Says for each file whether it was copied.
    fn try_bundle(&self, tasks: &[FileTask], total: u64) -> Result<Vec<bool>> {
        if !self.may_continue(total) {
            bail!(CANCELLED);
        }
        let paths: Vec<_> = tasks.iter().map(|t| t.src.path.clone()).collect();
        let mut data = self.src.get_many(&paths)?;
        for (d, t) in data.iter_mut().zip(tasks) {
            if d.as_ref().is_ok_and(|b| b.len() as u64 != t.src.size) {
                *d = Err(anyhow!("The file changed while it was being copied"));
            }
        }
        let files: Vec<_> = tasks.iter().zip(&data).filter_map(|(t, d)| Some(NewContents { path: &t.dst, mtime: t.src.mtime, mode: t.src.mode, data: d.as_ref().ok()?, replace: t.replace })).collect();
        if !self.may_continue(0) {
            bail!(CANCELLED);
        }
        let mut stored = self.dst.put_many(&files, self.checks())?.into_iter();
        Ok(data.iter().map(|d| d.is_ok() && stored.next().is_some_and(|r| r.is_ok())).collect())
    }

    fn stop_upload(&self, f: &SplitFile) {
        if self.is_cancelled() && !self.keep_parts.load(Relaxed) { f.upload.abort() } else { f.upload.suspend() }
    }

    fn checks(&self) -> bool {
        self.opts.verify || self.opts.move_files
    }

    fn copy_part(&self, f: &Arc<SplitFile>, index: usize) {
        let size = f.task.src.size;
        let split = f.hashes.lock().unwrap().len() > 1;
        let offset = index as u64 * f.part_size;
        let len = match (split, f.task.src.size_unknown) {
            (true, _) => f.part_size.min(size - offset),
            (false, true) => u64::MAX,
            (false, false) => size,
        };
        let mut error = None;
        let mut there = if split && !self.is_cancelled() { f.upload.have(index, offset, len) } else { None };
        // Size and date may be the same although the original has changed, so a check looks at it.
        if self.checks()
            && let Some(h) = there
            && !self.src.open_read(&f.task.src.path, offset, len).and_then(|mut r| self.hash(&mut r)).is_ok_and(|now| now == h)
        {
            there = None;
        }
        if there.is_some() {
            self.advance(f.active, len as i64);
            self.count.resumed.fetch_add(len, Relaxed);
            f.hashes.lock().unwrap()[index] = there;
        } else if !f.failed.load(Relaxed) {
            let r = self.with_retries(|| {
                let src = self.src.open_read(&f.task.src.path, offset, len)?;
                let mut m = Meter { job: self, inner: src, active: f.active, count: 0, hasher: self.checks().then(blake3::Hasher::new) };
                let r = f.upload.write_part(index, offset, len, &mut m).and_then(|_| {
                    if len != u64::MAX && m.count != len {
                        bail!("The file changed while it was being copied");
                    }
                    Ok(())
                });
                match r {
                    Ok(()) => Ok(m.hasher.map(|h| h.finalize())),
                    Err(e) => {
                        self.advance(f.active, -(m.count as i64));
                        Err(e)
                    }
                }
            });
            match r {
                Ok(h) => f.hashes.lock().unwrap()[index] = h,
                // Parts fail together when a connection breaks; the file is reported once.
                Err(e) => {
                    if !f.failed.swap(true, Relaxed) {
                        error = Some(e);
                    }
                }
            }
        }
        if let Some(e) = error {
            // Only the first failed part reports; the others stop early.
            let mut h = f.hashes.lock().unwrap();
            h.fill(None);
            drop(h);
            if self.fail(&f.task.src.path, &e) {
                self.failed_tasks.lock().unwrap().files.push(f.task.clone());
            }
        }
        if f.left.fetch_sub(1, AcqRel) > 1 {
            return;
        }
        if f.failed.load(Relaxed) || self.is_cancelled() {
            self.stop_upload(f);
            let done = self.active.lock().unwrap().remove(&f.active).map(|a| a.done).unwrap_or(0);
            self.count.bytes_failed.fetch_add(size.saturating_sub(done), Relaxed);
            return;
        }
        let finished = f.upload.finish();
        match &finished {
            Ok(()) => {}
            Err(e) if e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == ErrorKind::AlreadyExists) => f.upload.abort(),
            // All parts are there, so another attempt only has to finish.
            Err(_) => f.upload.suspend(),
        }
        let published = finished.is_ok();
        let r = finished.and_then(|_| {
            if self.checks() {
                self.verify(f)?;
            }
            self.remove_source(&f.task)
        });
        if r.is_err() {
            self.count.bytes_done.fetch_sub(size, Relaxed);
        }
        // What is there now is our own copy, so another attempt may replace it.
        let task = FileTask { replace: f.task.replace || published, ..f.task.clone() };
        self.finish_file(task, f.active, r);
    }

    fn mark_checking(&self, active: u64) {
        if let Some(a) = self.active.lock().unwrap().get_mut(&active) {
            a.checking = true;
        }
    }

    /// Read the copy back and compare it with the checksums taken while reading the original.
    fn verify(&self, f: &SplitFile) -> Result<()> {
        self.mark_checking(f.active);
        let hashes = f.hashes.lock().unwrap().clone();
        let size = f.task.src.size;
        let same = self.with_retries(|| {
            if let Some(same) = self.verify_there(f, &hashes)? {
                return Ok(same);
            }
            let len = if f.task.src.size_unknown { u64::MAX } else { size };
            let mut r = self.dst.open_read(&f.task.dst, 0, len)?;
            for h in &hashes {
                let part = if hashes.len() > 1 { f.part_size } else { u64::MAX };
                if Some(self.hash(&mut (&mut r).take(part))?) != *h {
                    return Ok(false);
                }
            }
            Ok(true)
        })?;
        self.confirm(same, &f.task)
    }

    /// Let the other side read its copy and only send the checksums, if it can.
    fn verify_there(&self, f: &SplitFile, hashes: &[Option<blake3::Hash>]) -> Result<Option<bool>> {
        for (i, h) in hashes.iter().enumerate() {
            if !self.may_continue(0) {
                bail!(CANCELLED);
            }
            let (at, len) = if hashes.len() > 1 { (i as u64 * f.part_size, f.part_size) } else { (0, u64::MAX) };
            match self.dst.hash_range(&f.task.dst, at, len).transpose()? {
                None => return Ok(None),
                there if there != *h => return Ok(Some(false)),
                _ => {}
            }
        }
        Ok(Some(true))
    }

    fn confirm(&self, same: bool, task: &FileTask) -> Result<()> {
        if !same {
            let _ = self.dst.remove_file(&task.dst);
            return Err(io::Error::new(ErrorKind::InvalidData, "The copy did not match the original and was deleted").into());
        }
        Ok(())
    }

    fn hash(&self, r: &mut dyn Read) -> Result<blake3::Hash> {
        let mut h = blake3::Hasher::new();
        let mut buf = vec![0; 1 << 20];
        loop {
            if !self.may_continue(0) {
                bail!(CANCELLED);
            }
            match r.read(&mut buf)? {
                0 => return Ok(h.finalize()),
                n => h.update(&buf[..n]),
            };
        }
    }

    fn remove_source(&self, task: &FileTask) -> Result<()> {
        if self.opts.move_files {
            // The copy matches what was read, but more may have been written to the original since.
            let now = self.with_retries(|| self.src.stat(&task.src.path))?;
            if now.size != task.src.size || matches!((now.mtime, task.src.mtime), (Some(a), Some(b)) if a != b) {
                bail!("Copied, but the original has changed since and was not deleted");
            }
            self.src.remove_file(&task.src.path).map_err(|e| anyhow!("Copied, but the original could not be deleted: {e:#}"))?;
        }
        Ok(())
    }

    /// Both sides are paths of this computer: local disks or network shares.
    fn copy_local(&self, task: &mut FileTask, active: u64) -> Result<()> {
        let (from, to) = (&task.src.path.clone(), &task.dst.clone());
        // On the same volume, moving is just a rename.
        if self.opts.move_files && os::publish(from.as_ref(), to.as_ref(), task.replace, task.src.mode).is_ok() {
            self.advance(active, task.src.size as i64);
            return Ok(());
        }
        // Files appear under their real name once they are complete, so an interrupted copy never
        // looks like a finished one. Renaming doubles the cost of tiny files, and those are written
        // in an instant, so new small files go directly to their place.
        let tmp = if task.replace || task.src.size >= 1 << 20 {
            let p = std::path::Path::new(to);
            p.with_file_name(crate::backend::temp_name(&p.file_name().unwrap_or_default().to_string_lossy())).to_string_lossy().into_owned()
        } else {
            to.clone()
        };
        let mut published = false;
        let hash = self.with_retries(|| {
            let mut w = LocalWatch { job: self, active, done: 0, hasher: self.checks().then(blake3::Hasher::new) };
            match crate::backend::copy::copy(from, &tmp, &mut w) {
                Ok(()) => Ok(w.hasher.map(|h| h.finalize())),
                Err(e) => {
                    self.advance(active, -(w.done as i64));
                    Err(e.into())
                }
            }
        })?;
        let r = (|| {
            if let Some(h) = hash {
                self.mark_checking(active);
                let copy = self.hash(&mut std::fs::File::open(&tmp)?)?;
                self.confirm(copy == h, &FileTask { dst: tmp.clone(), ..task.clone() })?;
            }
            if tmp != *to {
                os::publish(tmp.as_ref(), to.as_ref(), task.replace, task.src.mode)?;
            }
            published = true;
            self.remove_source(task)
        })();
        // What is there now is our own copy, so another attempt may replace it.
        task.replace |= published;
        if r.is_err() {
            if tmp != *to {
                let _ = std::fs::remove_file(&tmp);
            }
            self.count.bytes_done.fetch_sub(task.src.size, Relaxed);
        }
        r
    }
}

/// Counts, limits and checksums the blocks of a local copy.
struct LocalWatch<'a> {
    job: &'a Job,
    active: u64,
    done: u64,
    hasher: Option<blake3::Hasher>,
}

impl crate::backend::copy::Watch for LocalWatch<'_> {
    fn block(&mut self, data: &[u8]) -> io::Result<()> {
        if !self.job.may_continue(data.len() as u64) {
            return Err(io::Error::other(CANCELLED));
        }
        self.done += data.len() as u64;
        self.job.advance(self.active, data.len() as i64);
        if let Some(h) = &mut self.hasher {
            h.update(data);
        }
        Ok(())
    }

    fn needs_data(&self) -> bool {
        self.hasher.is_some()
    }

    fn unseen(&mut self, len: u64) -> io::Result<()> {
        self.done += len;
        self.job.advance(self.active, len as i64);
        if self.job.may_continue(len) { Ok(()) } else { Err(io::Error::other(CANCELLED)) }
    }
}

/// Counts, limits and checksums everything that is read from the source.
struct Meter<'a> {
    job: &'a Job,
    inner: Box<dyn Read + Send>,
    active: u64,
    count: u64,
    hasher: Option<blake3::Hasher>,
}

impl Read for Meter<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // With a speed limit, small steps keep the flow even.
        let max = match self.job.opts.speed_limit {
            0 => buf.len(),
            l => buf.len().min((l / 20).clamp(4096, 1 << 20) as usize),
        };
        if !self.job.may_continue(0) {
            return Err(io::Error::other(CANCELLED));
        }
        let n = self.inner.read(&mut buf[..max])?;
        if !self.job.may_continue(n as u64) {
            return Err(io::Error::other(CANCELLED));
        }
        self.count += n as u64;
        self.job.advance(self.active, n as i64);
        if let Some(h) = &mut self.hasher {
            h.update(&buf[..n]);
        }
        Ok(n)
    }
}

/// `photo.jpg` → `photo (2).jpg`, or the first number that is free.
fn free_name(name: &str, used: impl Fn(&str) -> bool) -> String {
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    (2..).map(|n| format!("{stem} ({n}){ext}")).find(|n| !used(n)).unwrap()
}

/// Describe an item by its path, for starting a job without a listing.
pub fn find(store: &dyn Backend, path: &str) -> Result<Entry> {
    if store.is_local() {
        let p = std::path::absolute(path)?;
        let m = std::fs::metadata(&p)?;
        return Ok(Entry {
            name: p.file_name().unwrap_or_default().to_string_lossy().into_owned(),
            path: p.to_string_lossy().into_owned(),
            is_dir: m.is_dir(),
            size: if m.is_file() { m.len() } else { 0 },
            mtime: m.modified().ok().map(local::unix_secs),
            mode: os::mode(&m),
            ..Default::default()
        });
    }
    let path = if path.starts_with('/') { path.to_string() } else { unix_join(&store.home(), path) };
    let dir = store.parent(&path).unwrap_or("/".into());
    let name = path.trim_end_matches('/').rsplit('/').next().unwrap_or_default();
    let found = store.list(&dir)?.into_iter().find(|e| e.name == name);
    found.ok_or_else(|| crate::backend::err(ErrorKind::NotFound, format!("{path} was not found")))
}
