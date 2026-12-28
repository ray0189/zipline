//! Deletes files and folders in the background.

use crate::backend::{Entry, Store};
use crate::os;
use std::io::{self, ErrorKind};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::*};
use std::sync::{Arc, Mutex};

struct Shared {
    store: Store,
    /// Move to the Recycle Bin instead.
    recycle: bool,
    deleted: AtomicUsize,
    failed: AtomicUsize,
    /// Why the first one failed.
    reason: Mutex<Option<String>>,
    cancelled: AtomicBool,
    done: AtomicBool,
}

pub struct Deletion(Arc<Shared>);

/// Whether what is deleted here can be brought back.
pub fn can_recycle(store: &Store, path: &str) -> bool {
    store.is_local() && os::disk_kind(path) != os::Disk::Network
}

impl Deletion {
    /// `notify` is called when everything is done.
    pub fn start(store: Store, items: Vec<Entry>, recycle: bool, notify: impl FnOnce() + Send + 'static) -> Self {
        let s = Arc::new(Shared {
            store,
            recycle,
            deleted: 0.into(),
            failed: 0.into(),
            reason: Mutex::new(None),
            cancelled: false.into(),
            done: false.into(),
        });
        let shared = s.clone();
        std::thread::spawn(move || {
            for e in &items {
                if catch_unwind(AssertUnwindSafe(|| s.remove(e))).is_err() {
                    s.fail(e, "an unexpected problem".into());
                }
            }
            s.done.store(true, Release);
            notify();
        });
        Self(shared)
    }

    /// Stop with what is being deleted right now. What is gone stays gone.
    pub fn cancel(&self) {
        self.0.cancelled.store(true, Relaxed);
    }

    pub fn is_done(&self) -> bool {
        self.0.done.load(Acquire)
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Relaxed)
    }

    pub fn deleted(&self) -> usize {
        self.0.deleted.load(Relaxed)
    }

    /// How many could not be deleted, and what was wrong with the first one.
    pub fn failures(&self) -> (usize, String) {
        (self.0.failed.load(Relaxed), self.0.reason.lock().unwrap().clone().unwrap_or_default())
    }
}

impl Shared {
    fn fail(&self, e: &Entry, why: String) {
        self.failed.fetch_add(1, Relaxed);
        self.reason.lock().unwrap().get_or_insert_with(|| format!("{}: {why}", e.name));
    }

    /// Returns whether it is gone.
    fn finish(&self, e: &Entry, r: anyhow::Result<()>) -> bool {
        match r {
            Ok(()) => {
                self.deleted.fetch_add(1, Relaxed);
                true
            }
            // Somebody else was faster, or it was inside of a folder that has just been deleted.
            Err(x) if x.downcast_ref::<io::Error>().is_some_and(|x| x.kind() == ErrorKind::NotFound) => true,
            Err(x) => {
                self.fail(e, format!("{x:#}"));
                false
            }
        }
    }

    fn remove(&self, e: &Entry) -> bool {
        if self.cancelled.load(Relaxed) {
            return false;
        }
        if self.recycle {
            return self.finish(e, os::recycle(Path::new(&e.path)).map_err(Into::into));
        }
        // What a link points to is never touched.
        if e.is_link {
            let r = self.store.remove_file(&e.path).or_else(|x| if e.is_dir { self.store.remove_empty_dir(&e.path) } else { Err(x) });
            return self.finish(e, r);
        }
        if !e.is_dir {
            return self.finish(e, self.store.remove_file(&e.path));
        }
        let inside = match self.store.list(&e.path) {
            Ok(l) => l,
            Err(x) => return self.finish(e, Err(x)),
        };
        let (dirs, files): (Vec<_>, Vec<_>) = inside.into_iter().partition(|e| e.is_dir && !e.is_link);
        let next = AtomicUsize::new(0);
        let kept = AtomicBool::new(false);
        // Waiting for the answer takes longest, so ask for several at once.
        std::thread::scope(|s| {
            for _ in 0..files.len().min(8) {
                s.spawn(|| {
                    while let Some(f) = files.get(next.fetch_add(1, Relaxed)) {
                        if !self.remove(f) {
                            kept.store(true, Relaxed);
                        }
                    }
                });
            }
        });
        for d in &dirs {
            if !self.remove(d) {
                kept.store(true, Relaxed);
            }
        }
        // Not empty then, which has been reported already.
        !kept.load(Relaxed) && !self.cancelled.load(Relaxed) && self.finish(e, self.store.remove_empty_dir(&e.path))
    }
}
