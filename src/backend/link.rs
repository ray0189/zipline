//! Another computer that runs Zipline. See [`crate::link`] for the protocol.

use super::*;
use crate::link::*;
use crate::os;
use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Connections that were idle for longer are not used again, because the server may close them.
const FRESH: Duration = Duration::from_secs(60);

pub struct Link(Arc<Pool>);

struct Pool {
    host: String,
    port: u16,
    key: [u8; 32],
    /// Ties all connections of this client together.
    session: String,
    idle: Mutex<Vec<(Wire, Instant)>>,
    /// The other side has the rules of Windows for file names.
    windows: bool,
}

impl Pool {
    fn dial(&self) -> Result<(Wire, bool)> {
        let mut last = err(ErrorKind::NotFound, format!("{} was not found", self.host));
        let addrs = (self.host.as_str(), self.port).to_socket_addrs().map_err(|_| err(ErrorKind::NotFound, format!("{} was not found", self.host)))?;
        for a in addrs {
            let tcp = match TcpStream::connect_timeout(&a, Duration::from_secs(8)) {
                Ok(t) => t,
                Err(e) => {
                    let hint = "Is sharing turned on there, and allowed by its firewall?";
                    last = io::Error::new(e.kind(), format!("{} does not answer on port {}. {hint}", self.host, self.port)).into();
                    continue;
                }
            };
            let mut w = Wire::connect(tcp, &self.key)?;
            w.set_timeout(Duration::from_secs(60))?;
            w.put(&Request::Hello { session: self.session.clone() })?;
            w.flush()?;
            let Reply::Hello { windows, .. } = w.reply()?.ok()? else { return Err(odd()) };
            return Ok((w, windows));
        }
        Err(last)
    }

    /// Find the computer that belongs to the code at another address in the local network.
    fn look_around(&mut self) -> Option<(Wire, bool)> {
        let local = |a: std::net::SocketAddr| match a.ip() {
            std::net::IpAddr::V4(a) => a.is_private() || a.is_link_local(),
            _ => false,
        };
        let known = (self.host.as_str(), self.port).to_socket_addrs().ok();
        // Servers on the internet do not move into the local network.
        if known.is_some_and(|mut a| !a.any(local)) {
            return None;
        }
        let before = (self.host.clone(), self.port);
        for f in discover::search().into_iter().take(16) {
            (self.host, self.port) = (f.address.to_string(), f.port);
            if let Ok(r) = self.dial() {
                return Some(r);
            }
        }
        (self.host, self.port) = before;
        None
    }

    fn take(&self) -> Result<Wire> {
        let mut idle = self.idle.lock().unwrap();
        idle.retain(|(_, since)| since.elapsed() < FRESH);
        if let Some((w, _)) = idle.pop() {
            return Ok(w);
        }
        drop(idle);
        Ok(self.dial()?.0)
    }

    /// Use a connection. After an error, all idle ones are suspect as well: usually the other
    /// computer was restarted, and trying them one by one would only repeat the error.
    fn with<T>(&self, f: impl FnOnce(&mut Wire) -> Result<T>) -> Result<T> {
        let mut w = self.take()?;
        let r = f(&mut w);
        match r {
            Ok(_) => self.give_back(w),
            Err(_) => self.idle.lock().unwrap().clear(),
        }
        r
    }

    fn give_back(&self, w: Wire) {
        self.idle.lock().unwrap().push((w, Instant::now()));
    }

    /// Send a request and wait for the answer. Connections are only reused after a clean exchange.
    fn ask(&self, r: &Request) -> Result<Reply> {
        let exchange = |w: &mut Wire| {
            w.put(r)?;
            w.flush()?;
            w.reply()
        };
        self.with(exchange)?.ok()
    }

    fn done(&self, r: &Request) -> Result<()> {
        match self.ask(r)? {
            Reply::Done => Ok(()),
            _ => Err(odd()),
        }
    }
}

fn odd() -> anyhow::Error {
    err(ErrorKind::InvalidData, "The other computer gave an unexpected answer")
}

impl Link {
    pub fn connect(host: &str, port: u16, code: &str) -> Result<Self> {
        let mut pool = Pool {
            host: host.into(),
            port,
            key: key(code)?,
            session: new_code(),
            idle: Default::default(),
            windows: true,
        };
        let (w, windows) = match pool.dial() {
            Ok(r) => r,
            // Addresses in home networks change now and then. The code shows which computer is the right one.
            Err(e) => pool.look_around().ok_or(e)?,
        };
        pool.windows = windows;
        pool.give_back(w);
        Ok(Self(Arc::new(pool)))
    }
}

impl Backend for Link {
    fn id(&self) -> String {
        format!("zipline:{}:{}", self.0.host.to_lowercase(), self.0.port)
    }

    fn home(&self) -> String {
        "/".into()
    }

    fn caps(&self, _: &str) -> Caps {
        Caps { ranged_read: true, parallel_write: true, part_size: 16 << 20, workers: 12, keeps_mtime: true, ignores_case: self.0.windows }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        match self.0.ask(&Request::List(dir.into()))? {
            Reply::Entries(l) => Ok(l),
            _ => Err(odd()),
        }
    }

    fn stat(&self, path: &str) -> Result<Entry> {
        match self.0.ask(&Request::Stat(path.into()))? {
            Reply::Entries(mut l) if l.len() == 1 => Ok(l.remove(0)),
            _ => Err(odd()),
        }
    }

    fn parent(&self, path: &str) -> Option<String> {
        unix_parent(path)
    }

    fn join(&self, dir: &str, name: &str) -> String {
        unix_join(dir, name)
    }

    fn clean_name(&self, name: &str) -> String {
        if self.0.windows { os::windows_name(name) } else { os::linux_name(name) }
    }

    fn mkdir(&self, path: &str) -> Result<()> {
        self.0.done(&Request::Mkdir(path.into()))
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        self.0.done(&Request::RemoveFile(path.into()))
    }

    fn remove_empty_dir(&self, path: &str) -> Result<()> {
        self.0.done(&Request::RemoveDir(path.into()))
    }

    fn rename(&self, entry: &Entry, to: &str) -> Result<()> {
        match self.0.done(&Request::Rename { from: entry.path.clone(), to: to.into() }) {
            // Older versions hang up when they are asked for something they do not know.
            Err(e) if e.downcast_ref::<std::io::Error>().is_none_or(|e| !matches!(e.kind(), ErrorKind::AlreadyExists | ErrorKind::PermissionDenied | ErrorKind::NotFound | ErrorKind::InvalidInput)) && self.stat(&entry.path).is_ok() => {
                Err(e.context("It could not be renamed. If Zipline on the other computer is older, update it there"))
            }
            r => r,
        }
    }

    fn open_read(&self, path: &str, offset: u64, len: u64) -> Result<Box<dyn Read + Send>> {
        let mut w = self.0.take()?;
        let sent = w.put(&Request::Read { path: path.into(), offset, len }).and_then(|_| Ok(w.flush()?)).and_then(|_| w.reply());
        let reply = sent.inspect_err(|_| self.0.idle.lock().unwrap().clear())?;
        if let Err(e) = reply.ok() {
            self.0.give_back(w);
            return Err(e);
        }
        Ok(Box::new(Download { pool: self.0.clone(), blocks: Some(Blocks::new(w)), left: len }))
    }

    fn create(&self, path: &str, meta: &Entry, parts: usize, replace: bool) -> Result<Box<dyn Upload>> {
        let up = LinkUpload { pool: self.0.clone(), path: path.into(), size: meta.size, unknown: meta.size_unknown, mtime: meta.mtime, mode: meta.mode, replace, parts, id: Mutex::new(0) };
        up.begin()?;
        Ok(Box::new(up))
    }

    fn bundles(&self) -> bool {
        true
    }

    fn get_many(&self, paths: &[String]) -> Result<Vec<Result<Vec<u8>>>> {
        self.0.with(|w| {
            w.put(&Request::Get(paths.to_vec()))?;
            w.flush()?;
            let Reply::Files(sizes) = w.reply()?.ok()? else { return Err(odd()) };
            if sizes.len() != paths.len() || sizes.iter().flatten().try_fold(0u64, |a, n| a.checked_add(*n)).is_none_or(|t| t > BUNDLE_BYTES) {
                return Err(odd());
            }
            let mut out = vec![];
            let mut blocks = Blocks::new(&mut *w);
            for s in sizes {
                out.push(match s {
                    Ok(n) => {
                        let mut b = vec![0; n as usize];
                        blocks.read_exact(&mut b)?;
                        Ok(b)
                    }
                    Err(e) => Err(anyhow::Error::msg(e)),
                });
            }
            blocks.drain()?;
            Ok(out)
        })
    }

    fn put_many(&self, files: &[NewContents], check: bool) -> Result<Vec<Result<()>>> {
        self.0.with(|w| {
            let list = files.iter().map(|f| NewFile { path: f.path.into(), size: f.data.len() as u64, mtime: f.mtime, mode: f.mode, unknown: false, replace: f.replace }).collect();
            w.put(&Request::Put { files: list, check })?;
            let all: Vec<u8> = files.iter().flat_map(|f| f.data).copied().collect();
            w.put_blocks(&mut &all[..])??;
            w.flush()?;
            let Reply::Stored(r) = w.reply()?.ok()? else { return Err(odd()) };
            if r.len() != files.len() {
                return Err(odd());
            }
            Ok(r.into_iter().map(|e| e.map_or(Ok(()), |e| Err(anyhow::Error::msg(e)))).collect())
        })
    }

    fn hash_range(&self, path: &str, offset: u64, len: u64) -> Option<Result<blake3::Hash>> {
        Some(self.0.ask(&Request::Hash { path: path.into(), offset, len }).and_then(|r| match r {
            Reply::Hash(h) => parse_hash(&h),
            _ => Err(odd()),
        }))
    }
}

struct Download {
    pool: Arc<Pool>,
    /// `None` once everything has arrived and the connection went back to the pool.
    blocks: Option<Blocks<Wire>>,
    left: u64,
}

impl Read for Download {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Some(b) = &mut self.blocks else { return Ok(0) };
        let most = buf.len().min(self.left.min(usize::MAX as u64) as usize);
        let n = b.read(&mut buf[..most])?;
        self.left -= n as u64;
        // Callers that know the length stop there, so fetch the end mark right away.
        if self.left == 0 && !b.done() && b.read(&mut [0])? > 0 {
            return Err(io::Error::new(ErrorKind::InvalidData, "The other computer sent more than was asked for"));
        }
        if b.done() {
            self.pool.give_back(self.blocks.take().unwrap().into_wire());
        }
        Ok(n)
    }
}

struct LinkUpload {
    pool: Arc<Pool>,
    path: String,
    size: u64,
    unknown: bool,
    mtime: Option<i64>,
    mode: Option<u32>,
    replace: bool,
    parts: usize,
    id: Mutex<u64>,
}

impl LinkUpload {
    fn begin(&self) -> Result<()> {
        let file = NewFile { path: self.path.clone(), size: self.size, mtime: self.mtime, mode: self.mode, unknown: self.unknown, replace: self.replace };
        match self.pool.ask(&Request::Begin { file, parts: self.parts })? {
            Reply::Upload(id) => *self.id.lock().unwrap() = id,
            _ => return Err(odd()),
        }
        Ok(())
    }

    fn id(&self) -> u64 {
        *self.id.lock().unwrap()
    }

    /// The other computer forgets uploads when all connections are lost. Finished parts are still
    /// on its disk, so picking the upload up again continues where it was.
    fn renew<T>(&self, r: Result<T>) -> Result<T> {
        if r.as_ref().is_err_and(|e| e.to_string() == NO_UPLOAD) {
            self.begin()?;
        }
        r
    }
}

impl Upload for LinkUpload {
    fn write_part(&self, index: usize, offset: u64, len: u64, src: &mut dyn Read) -> Result<()> {
        let (sent, reply) = self.pool.with(|w| {
            w.put(&Request::Part { upload: self.id(), index, offset, len })?;
            let sent = w.put_blocks(&mut src.take(len))?;
            w.flush()?;
            Ok((sent, w.reply()?))
        })?;
        sent?;
        self.renew(reply.ok())?;
        Ok(())
    }

    fn have(&self, index: usize, offset: u64, len: u64) -> Option<blake3::Hash> {
        match self.pool.ask(&Request::Have { upload: self.id(), index, offset, len }) {
            Ok(Reply::Part(Some(h))) => parse_hash(&h).ok(),
            _ => None,
        }
    }

    fn finish(&self) -> Result<()> {
        let mut r = self.renew(self.pool.done(&Request::Finish(self.id())));
        if r.as_ref().is_err_and(|e| e.to_string() == NO_UPLOAD) {
            r = self.pool.done(&Request::Finish(self.id()));
        }
        r
    }

    fn abort(&self) {
        let _ = self.pool.done(&Request::Stop { upload: self.id(), keep: false });
    }

    fn suspend(&self) {
        let _ = self.pool.done(&Request::Stop { upload: self.id(), keep: true });
    }
}
