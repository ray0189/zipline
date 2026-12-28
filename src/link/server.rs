//! The side that shares a folder.

use super::discover::Responder;
use super::*;
use crate::backend::local::Local;
use crate::os;
use crate::backend::partial::{PartFile, hash_range, is_temporary};
use crate::backend::{Backend, NewContents, Upload};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{Seek, SeekFrom};
use std::net::{IpAddr, SocketAddr, TcpListener, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;

const MAX_CONNECTIONS: usize = 128;
/// Connections that have not proved yet that they know the code: in total, per computer, and for how
/// long. They have their own limits, so that strangers cannot take the place of real clients.
const MAX_STRANGERS: usize = 256;
const MAX_STRANGERS_PER_IP: usize = 64;
const STRANGER_TIME: Duration = Duration::from_secs(10);
/// Clients drop unused connections earlier than this.
const IDLE: Duration = Duration::from_secs(120);

/// Shares folders until it is dropped.
pub struct Server {
    pub addr: SocketAddr,
    /// Waits for new connections.
    door: Option<std::thread::JoinHandle<()>>,
    shared: Arc<Shared>,
    /// Lets others find this computer. `None` if another program is using the port for that.
    _responder: Option<Responder>,
}

struct Shared {
    /// What is shared, by name. A single folder is shared as `/`, several appear inside of it.
    folders: Vec<(String, PathBuf)>,
    writable: bool,
    key: [u8; 32],
    stop: AtomicBool,
    connections: AtomicUsize,
    strangers: Mutex<Vec<Stranger>>,
    /// Kept to be able to hang up when sharing ends.
    open: Mutex<HashMap<u64, TcpStream>>,
    sessions: Mutex<HashMap<String, Session>>,
    next: AtomicU64,
    disk: Local,
}

struct Stranger {
    id: u64,
    ip: IpAddr,
    since: Instant,
    tcp: TcpStream,
}

#[derive(Default)]
struct Session {
    connections: usize,
    uploads: HashMap<u64, (NewFile, usize, Arc<PartFile>)>,
}

impl Server {
    pub fn start(folder: &Path, writable: bool, code: &str, bind: IpAddr, port: u16) -> Result<Server> {
        Self::start_many(&[folder.into()], writable, code, bind, port)
    }

    pub fn start_many(folders: &[PathBuf], writable: bool, code: &str, bind: IpAddr, port: u16) -> Result<Server> {
        if folders.is_empty() {
            return Err(err(ErrorKind::NotFound, "Choose an existing folder to share"));
        }
        let mut named: Vec<(String, PathBuf)> = vec![];
        for f in folders {
            if !f.is_dir() {
                return Err(err(ErrorKind::NotFound, format!("Choose an existing folder to share. {} was not found", f.display())));
            }
            let path = std::path::absolute(f)?;
            if named.iter().any(|n| n.1 == path) {
                continue;
            }
            // A whole drive has no name, only a letter.
            let name = path.file_name().map_or_else(|| text(&path).replace([':', '\\', '/'], ""), |n| n.to_string_lossy().into_owned());
            let name = os::clean_name(if name.is_empty() { "files" } else { &name });
            let used = |n: &str| named.iter().any(|(o, _)| o.eq_ignore_ascii_case(n));
            let name = if used(&name) { (2..).map(|i| format!("{name} ({i})")).find(|n| !used(n)).unwrap() } else { name };
            named.push((name, path));
        }
        let listener = TcpListener::bind((bind, port)).map_err(|e| match e.kind() {
            ErrorKind::AddrInUse => err(ErrorKind::AddrInUse, format!("Port {port} is in use. Is Zipline already sharing a folder?")),
            _ => e.into(),
        })?;
        let addr = listener.local_addr()?;
        let shared = Arc::new(Shared {
            folders: named,
            writable,
            key: key(code)?,
            stop: false.into(),
            connections: 0.into(),
            strangers: Default::default(),
            open: Default::default(),
            sessions: Default::default(),
            next: 1.into(),
            disk: Local::new(None),
        });
        let s = shared.clone();
        let door = std::thread::spawn(move || {
            for tcp in listener.incoming() {
                if s.stop.load(Relaxed) {
                    return;
                }
                let Ok(tcp) = tcp else {
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                };
                let id = s.next.fetch_add(1, Relaxed);
                if s.admit(id, &tcp).is_err() {
                    continue;
                }
                let shared = s.clone();
                let work = move || {
                    let s = shared;
                    if let Ok(t) = tcp.try_clone() {
                        s.open.lock().unwrap().insert(id, t);
                    }
                    // Broken connections are normal; the client reports them and tries again.
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| s.serve(id, tcp)));
                    s.known(id);
                    s.open.lock().unwrap().remove(&id);
                };
                if std::thread::Builder::new().spawn(work).is_err() {
                    s.known(id);
                }
            }
        });
        Ok(Server { addr, door: Some(door), shared, _responder: Responder::start(bind, super::PORT, addr.port()).ok() })
    }

    /// How many computers are connected.
    pub fn peers(&self) -> usize {
        self.shared.sessions.lock().unwrap().len()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stop.store(true, Relaxed);
        for t in self.shared.open.lock().unwrap().values() {
            let _ = t.shutdown(std::net::Shutdown::Both);
        }
        // Wakes the thread that waits for connections, so that it lets go of the port.
        let ip = if self.addr.ip().is_unspecified() { IpAddr::from([127, 0, 0, 1]) } else { self.addr.ip() };
        let woken = TcpStream::connect_timeout(&(ip, self.addr.port()).into(), Duration::from_secs(1)).is_ok();
        // Only then can sharing start again on the same port.
        if let (true, Some(door)) = (woken, self.door.take()) {
            let _ = door.join();
        }
    }
}

/// The address other computers in the same network can reach this one at.
pub fn own_address() -> Option<IpAddr> {
    // Connecting a UDP socket sends nothing; it only makes the system choose the network adapter.
    let s = UdpSocket::bind("0.0.0.0:0").ok()?;
    s.connect("192.0.2.1:9").ok()?;
    s.local_addr().ok().map(|a| a.ip())
}

/// Leaves the session when the connection ends, however that happens.
struct Member<'a>(&'a Shared, String);

impl Drop for Member<'_> {
    fn drop(&mut self) {
        let mut all = self.0.sessions.lock().unwrap();
        if let Some(s) = all.get_mut(&self.1) {
            s.connections -= 1;
            if s.connections == 0 {
                // Unfinished uploads stay on disk and can be continued.
                all.remove(&self.1);
            }
        }
    }
}

/// Takes one place among the connections, as long as it lives.
struct Place<'a>(&'a AtomicUsize);

impl Drop for Place<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

impl Shared {
    /// Watch a new connection until it has signed in. Makes room by hanging up on the oldest ones.
    fn admit(&self, id: u64, tcp: &TcpStream) -> io::Result<()> {
        let new = Stranger { id, ip: tcp.peer_addr()?.ip(), since: Instant::now(), tcp: tcp.try_clone()? };
        let mut all = self.strangers.lock().unwrap();
        let mut same_ip = all.iter().filter(|s| s.ip == new.ip).count();
        let mut total = all.len();
        all.retain(|s| {
            let crowded = total >= MAX_STRANGERS || s.ip == new.ip && same_ip >= MAX_STRANGERS_PER_IP;
            let leave = crowded || s.since.elapsed() > STRANGER_TIME;
            if leave {
                let _ = s.tcp.shutdown(std::net::Shutdown::Both);
                total -= 1;
                same_ip -= (s.ip == new.ip) as usize;
            }
            !leave
        });
        all.push(new);
        Ok(())
    }

    fn known(&self, id: u64) {
        self.strangers.lock().unwrap().retain(|s| s.id != id);
    }

    fn serve(&self, id: u64, tcp: TcpStream) -> Result<()> {
        let mut w = Wire::accept(tcp, &self.key)?;
        let Request::Hello { session } = w.get(MAX_REQUEST)? else { bail!("expected Hello") };
        self.known(id);
        let place = Place(&self.connections);
        if place.0.fetch_add(1, Relaxed) >= MAX_CONNECTIONS {
            bail!("too many connections");
        }
        self.sessions.lock().unwrap().entry(session.clone()).or_default().connections += 1;
        let member = Member(self, session);
        w.put(&Reply::Hello { name: os::computer_name(), windows: cfg!(windows) })?;
        w.flush()?;
        w.set_timeout(IDLE)?;
        while !self.stop.load(Relaxed) {
            let request = w.get(MAX_REQUEST)?;
            self.answer(&mut w, &member.1, request)?;
            w.flush()?;
        }
        Ok(())
    }

    /// Handle one request. An error means that the connection is no longer usable.
    fn answer(&self, w: &mut Wire, session: &str, request: Request) -> Result<()> {
        let reply = match request {
            Request::Read { path, offset, len } => return self.read(w, &path, offset, len),
            Request::Get(paths) => return self.get(w, &paths),
            Request::Put { files, check } => self.put(w, &files, check)?,
            Request::Part { upload, index, offset, len } => {
                let mut blocks = Blocks::new(&mut *w);
                let r = self.upload(session, upload).and_then(|u| u.write_part(index, offset, len, &mut blocks));
                blocks.drain()?;
                r.map(|_| Reply::Done)
            }
            r => self.simple(session, r),
        };
        w.put(&reply.unwrap_or_else(|e| Reply::error(&e)))
    }

    fn simple(&self, session: &str, request: Request) -> Result<Reply> {
        Ok(match request {
            Request::List(dir) => Reply::Entries(self.list(&dir)?),
            Request::Stat(p) => {
                let e = self.disk.stat(&text(&self.locate(&p)?))?;
                Reply::Entries(vec![Entry { path: p, ..e }])
            }
            Request::Mkdir(p) if self.locate(&p).is_ok_and(|p| p.is_dir()) => Reply::Done,
            Request::Mkdir(p) => {
                self.disk.mkdir(&text(&self.target(&p)?))?;
                Reply::Done
            }
            Request::RemoveFile(p) => {
                fs::remove_file(self.target(&p)?)?;
                Reply::Done
            }
            Request::RemoveDir(p) => {
                fs::remove_dir(self.target(&p)?)?;
                Reply::Done
            }
            Request::Rename { from, to } => {
                let entry = Entry { path: text(&self.target(&from)?), ..Default::default() };
                self.disk.rename(&entry, &text(&self.target(&to)?))?;
                Reply::Done
            }
            Request::Hash { path, offset, len } => Reply::Hash(hash_range(&self.locate(&path)?, offset, len)?.to_hex().to_string()),
            Request::Begin { file, parts } => {
                let dst = self.target(&file.path)?;
                if file.unknown && (file.size != 0 || parts != 1) {
                    return Err(err(ErrorKind::InvalidInput, "Files of unknown size cannot be split"));
                }
                // The client may have lost its connection and is asking again.
                let known = |s: &Session| s.uploads.iter().find(|(_, u)| u.0.path == file.path).map(|(id, u)| (*id, u.0 == file && u.1 == parts));
                let old = self.sessions.lock().unwrap().get(session).and_then(known);
                match old {
                    Some((id, true)) => return Ok(Reply::Upload(id)),
                    // The file has changed since, so its parts are of no use.
                    Some((id, false)) => {
                        self.upload(session, id)?.abort();
                        self.forget(session, id);
                    }
                    None => {}
                }
                let meta = Entry { size: file.size, size_unknown: file.unknown, mtime: file.mtime, mode: file.mode, ..Default::default() };
                let up = PartFile::open(&dst, &meta, parts, file.replace)?;
                let id = self.next.fetch_add(1, Relaxed);
                self.sessions.lock().unwrap().entry(session.into()).or_default().uploads.insert(id, (file, parts, Arc::new(up)));
                Reply::Upload(id)
            }
            Request::Have { upload, index, offset, len } => Reply::Part(self.upload(session, upload)?.have(index, offset, len).map(|h| h.to_hex().to_string())),
            Request::Finish(id) => {
                self.upload(session, id)?.finish()?;
                self.forget(session, id);
                Reply::Done
            }
            Request::Stop { upload, keep } => {
                if let Ok(u) = self.upload(session, upload) {
                    if keep { u.suspend() } else { u.abort() }
                }
                self.forget(session, upload);
                Reply::Done
            }
            _ => bail!("Unexpected request"),
        })
    }

    fn upload(&self, session: &str, id: u64) -> Result<Arc<PartFile>> {
        let all = self.sessions.lock().unwrap();
        let found = all.get(session).and_then(|s| s.uploads.get(&id)).map(|u| u.2.clone());
        found.ok_or_else(|| err(ErrorKind::Other, super::NO_UPLOAD))
    }

    fn forget(&self, session: &str, id: u64) {
        if let Some(s) = self.sessions.lock().unwrap().get_mut(session) {
            s.uploads.remove(&id);
        }
    }

    /// Turn a path of the protocol, such as `/photos/a.jpg`, into a real one inside the shared
    /// folder. Everything that could lead outside is refused, links included.
    fn locate(&self, path: &str) -> Result<PathBuf> {
        let mut names = path.split('/').filter(|n| !n.is_empty());
        let mut p = match &self.folders[..] {
            [one] => one.1.clone(),
            many => {
                let first = names.next().ok_or_else(|| err(ErrorKind::InvalidInput, "Open one of the shared folders first"))?;
                let same = |n: &str| if os::IGNORES_CASE { n.to_lowercase() == first.to_lowercase() } else { n == first };
                let found = many.iter().find(|(n, _)| same(n));
                found.ok_or_else(|| err(ErrorKind::NotFound, format!("\"{first}\" is not shared")))?.1.clone()
            }
        };
        for name in names {
            // `clean_name` changes `..`, separators, device names and `file:stream`.
            if name == "." || self.disk.clean_name(name) != name || is_temporary(name) {
                return Err(err(ErrorKind::InvalidInput, format!("\"{name}\" is not a valid name")));
            }
            p.push(name);
            if fs::symlink_metadata(&p).is_ok_and(|m| m.is_symlink()) {
                return Err(err(ErrorKind::PermissionDenied, "Links are not followed"));
            }
        }
        Ok(p)
    }

    /// Like `locate`, for something that is about to be changed.
    fn target(&self, path: &str) -> Result<PathBuf> {
        if !self.writable {
            return Err(err(ErrorKind::PermissionDenied, "This folder is shared for reading only"));
        }
        let p = self.locate(path)?;
        if self.folders.iter().any(|f| f.1 == p) {
            return Err(err(ErrorKind::InvalidInput, "The shared folder itself cannot be changed"));
        }
        Ok(p)
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        let base = dir.trim_end_matches('/');
        if base.is_empty() && self.folders.len() > 1 {
            let entry = |(n, _): &(String, PathBuf)| Entry { name: n.clone(), path: format!("/{n}"), is_dir: true, ..Default::default() };
            return Ok(self.folders.iter().map(entry).collect());
        }
        let mut l = self.disk.list(&text(&self.locate(dir)?))?;
        l.retain(|e| !is_temporary(&e.name));
        for e in &mut l {
            e.path = format!("{base}/{}", e.name);
        }
        Ok(l)
    }

    fn read(&self, w: &mut Wire, path: &str, offset: u64, len: u64) -> Result<()> {
        let opened = self.locate(path).and_then(|p| {
            let mut f = File::open(p)?;
            f.seek(SeekFrom::Start(offset))?;
            Ok(f.take(len))
        });
        match opened {
            Err(e) => w.put(&Reply::error(&e)),
            Ok(mut f) => {
                w.put(&Reply::Done)?;
                // A read error has been passed on, so the connection is still fine.
                w.put_blocks(&mut f).map(|_| ())
            }
        }
    }

    fn get(&self, w: &mut Wire, paths: &[String]) -> Result<()> {
        let mut left = BUNDLE_BYTES;
        let read = |p: &String| -> Result<Vec<u8>> {
            let f = File::open(self.locate(p)?)?;
            let size = f.metadata()?.len();
            if size > left {
                bail!("Too large for a bundle");
            }
            let mut b = Vec::with_capacity(size as usize);
            f.take(size).read_to_end(&mut b)?;
            left -= b.len() as u64;
            Ok(b)
        };
        let files: Vec<_> = paths.iter().take(BUNDLE_FILES).map(read).collect();
        w.put(&Reply::Files(files.iter().map(|f| f.as_ref().map(|b| b.len() as u64).map_err(|e| format!("{e:#}"))).collect()))?;
        let all: Vec<u8> = files.into_iter().flatten().flatten().collect();
        w.put_blocks(&mut &all[..]).map(|_| ())
    }

    fn put(&self, w: &mut Wire, files: &[NewFile], check: bool) -> Result<Result<Reply>> {
        let total = files.iter().try_fold(0u64, |a, f| a.checked_add(f.size));
        if files.len() > BUNDLE_FILES || total.is_none_or(|t| t > BUNDLE_BYTES) {
            bail!("The bundle is too large");
        }
        let mut buf = vec![0; total.unwrap() as usize];
        let mut blocks = Blocks::new(&mut *w);
        blocks.read_exact(&mut buf)?;
        blocks.drain()?;
        let mut rest = &buf[..];
        let stored = files.iter().map(|f| {
            let data = rest.split_off(..f.size as usize).unwrap();
            let r = self.target(&f.path).and_then(|p| crate::backend::copy::store(&NewContents { path: &text(&p), mtime: f.mtime, mode: f.mode, data, replace: f.replace }, check));
            r.err().map(|e| format!("{e:#}"))
        });
        Ok(Ok(Reply::Stored(stored.collect())))
    }
}

fn text(p: &Path) -> String {
    p.to_string_lossy().into_owned()
}
