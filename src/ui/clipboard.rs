//! What was copied or cut, and starting the transfers for a paste.

use anyhow::{Result, bail};
use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::sync::Arc;
use zipline::backend::{Backend, Caps, Entry, NewContents, Store, Upload};
use zipline::engine::{Conflict, Job, Options};

pub struct Clipboard {
    pub store: Store,
    pub items: Vec<Entry>,
    pub cut: bool,
    /// Name of the computer or server the items are on.
    pub place: String,
    /// The connection they came from, if it was not this computer.
    pub conn: Option<String>,
}

/// The same store under another name. The engine refuses to copy into the folder where the items
/// already are, because they would meet themselves. Here they have got new names before.
struct Beside(Store);

impl Backend for Beside {
    fn id(&self) -> String {
        format!("beside:{}", self.0.id())
    }
    fn home(&self) -> String {
        self.0.home()
    }
    fn caps(&self, path: &str) -> Caps {
        self.0.caps(path)
    }
    fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        self.0.list(dir)
    }
    fn stat(&self, path: &str) -> Result<Entry> {
        self.0.stat(path)
    }
    fn parent(&self, path: &str) -> Option<String> {
        self.0.parent(path)
    }
    fn join(&self, dir: &str, name: &str) -> String {
        self.0.join(dir, name)
    }
    fn clean_name(&self, name: &str) -> String {
        self.0.clean_name(name)
    }
    fn mkdir(&self, path: &str) -> Result<()> {
        self.0.mkdir(path)
    }
    fn remove_file(&self, path: &str) -> Result<()> {
        self.0.remove_file(path)
    }
    fn remove_empty_dir(&self, path: &str) -> Result<()> {
        self.0.remove_empty_dir(path)
    }
    fn open_read(&self, path: &str, offset: u64, len: u64) -> Result<Box<dyn Read + Send>> {
        self.0.open_read(path, offset, len)
    }
    fn create(&self, path: &str, meta: &Entry, parts: usize, replace: bool) -> Result<Box<dyn Upload>> {
        self.0.create(path, meta, parts, replace)
    }
    fn is_local(&self) -> bool {
        self.0.is_local()
    }
    fn bundles(&self) -> bool {
        self.0.bundles()
    }
    fn get_many(&self, paths: &[String]) -> Result<Vec<Result<Vec<u8>>>> {
        self.0.get_many(paths)
    }
    fn put_many(&self, files: &[NewContents], check: bool) -> Result<Vec<Result<()>>> {
        self.0.put_many(files, check)
    }
    fn hash_range(&self, path: &str, offset: u64, len: u64) -> Option<Result<blake3::Hash>> {
        self.0.hash_range(path, offset, len)
    }
}

/// `photo.jpg` → `photo (2).jpg`, or the first number that is free. Folders have no ending.
fn free_name(e: &Entry, taken: &HashSet<String>) -> String {
    let (stem, ending) = match e.name.rfind('.') {
        Some(i) if i > 0 && !e.is_dir => e.name.split_at(i),
        _ => (e.name.as_str(), ""),
    };
    (2..).map(|n| format!("{stem} ({n}){ending}")).find(|n| !taken.contains(&n.to_lowercase())).unwrap()
}

/// A form of a folder that is the same however it was written.
fn real(store: &Store, dir: &str) -> String {
    let full = if store.is_local() { std::fs::canonicalize(dir).map(|p| p.to_string_lossy().into_owned()).unwrap_or(dir.into()) } else { dir.to_string() };
    let full = full.trim_end_matches(['/', '\\']);
    if store.caps(dir).ignores_case { full.to_lowercase() } else { full.into() }
}

fn parent(store: &Store, e: &Entry) -> String {
    store.parent(&e.path).unwrap_or_default()
}

/// Folders that change when these items are copied or moved, as store and path.
pub fn touched(src: &Store, items: &[Entry], dst: &Store, dst_dir: &str, cut: bool) -> Vec<(String, String)> {
    let mut v = vec![(dst.id(), dst_dir.to_string())];
    if cut {
        let from: HashSet<String> = items.iter().map(|e| parent(src, e)).collect();
        v.extend(from.into_iter().map(|p| (src.id(), p)));
    }
    v
}

/// Start copying or moving `items` into `dst_dir`, which contains `present` already.
pub fn paste<'a>(src: &Store, mut items: Vec<Entry>, dst: &Store, dst_dir: &str, cut: bool, present: impl Iterator<Item = &'a str>, options: Options) -> Result<Vec<Arc<Job>>> {
    let options = Options { move_files: cut, ..options };
    if cut {
        // Items inside a folder that moves as well come along with it.
        let folders: HashSet<String> = items.iter().filter(|e| e.is_dir && !e.is_link).map(|e| e.path.clone()).collect();
        if !folders.is_empty() {
            items.retain(|e| {
                let mut up = src.parent(&e.path);
                while let Some(p) = up.take() {
                    if folders.contains(&p) {
                        return false;
                    }
                    up = src.parent(&p).filter(|next| *next != p);
                }
                true
            });
        }
    }
    let mut here = vec![];
    if src.id() == dst.id() {
        let target = real(dst, dst_dir);
        let mut known: HashMap<String, bool> = HashMap::new();
        (here, items) = items.into_iter().partition(|e| *known.entry(parent(src, e)).or_insert_with_key(|p| real(src, p) == target));
    }
    if cut && items.is_empty() && !here.is_empty() {
        bail!("These items are already in this folder. Open another folder and paste them there");
    }
    let mut jobs = vec![];
    if !items.is_empty() {
        jobs.push(Job::start(src.clone(), items, dst.clone(), dst_dir.into(), options)?);
    }
    if !here.is_empty() && !cut {
        // The engine takes the new name from the entry and reads from its path.
        let mut taken: HashSet<String> = present.map(|n| n.to_lowercase()).collect();
        for e in &mut here {
            e.name = free_name(e, &taken);
            taken.insert(e.name.to_lowercase());
        }
        let beside: Store = Arc::new(Beside(src.clone()));
        jobs.push(Job::start(beside, here, dst.clone(), dst_dir.into(), Options { conflict: Conflict::KeepBoth, ..options })?);
    }
    Ok(jobs)
}
