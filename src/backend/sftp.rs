//! SFTP over SSH. Requests are pipelined, and files are spread over several SSH connections, since
//! a single connection is limited by round trips and by one CPU core of encryption.

use super::*;
use anyhow::{Context, anyhow, bail};
use russh::client::{self, Handle, KeyboardInteractiveAuthResponse as Kbd};
use russh::keys::{self, HashAlg, PrivateKeyWithHashAlg, PublicKey};
use russh_sftp::client::{Config as SftpConfig, RawSftpSession, error::Error as SftpError, rawsession::PendingWrite};
use russh_sftp::protocol::{FileAttributes, OpenFlags, StatusCode};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

static RT: LazyLock<Runtime> = LazyLock::new(|| Runtime::new().expect("could not start the network runtime"));

const MAX_CONNECTIONS: usize = 6;
/// Bytes requested but not yet received, per open file part.
const WINDOW: usize = 4 << 20;

/// The server's key has not been seen before, so the user has to decide whether to trust it.
#[derive(Debug, Clone)]
pub struct UnknownHost {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub key: PublicKey,
}

impl std::fmt::Display for UnknownHost {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(f, "The server {} is not known yet. Its key fingerprint is {}", self.host, self.fingerprint)
    }
}
impl std::error::Error for UnknownHost {}

fn known_hosts_files() -> Vec<PathBuf> {
    let mut v = vec![crate::profile::config_dir().join("known_hosts")];
    v.extend(std::env::home_dir().map(|h| h.join(".ssh").join("known_hosts")));
    v
}

/// Remember the key of a server the user decided to trust.
pub fn trust_host(h: &UnknownHost) -> Result<()> {
    std::fs::create_dir_all(crate::profile::config_dir())?;
    Ok(keys::known_hosts::learn_known_hosts_path(&h.host, h.port, &h.key, &known_hosts_files()[0])?)
}

struct Verifier {
    host: String,
    port: u16,
    problem: Arc<Mutex<Option<anyhow::Error>>>,
}

impl client::Handler for Verifier {
    type Error = russh::Error;

    async fn check_server_key(&mut self, key: &keys::PublicKeyOrCertificate) -> Result<bool, Self::Error> {
        let key = key.public_key();
        let mut known = false;
        for file in known_hosts_files().iter().filter(|f| f.exists()) {
            match keys::check_known_hosts_path(&self.host, self.port, &key, file) {
                Ok(found) => known |= found,
                Err(keys::Error::KeyChanged { line }) => {
                    let msg = format!(
                        "The key of {} has changed since you last connected. Someone may be intercepting the connection. \
                         If you know the server was reinstalled, remove line {line} of {}",
                        self.host,
                        file.display()
                    );
                    *self.problem.lock().unwrap() = Some(err(ErrorKind::PermissionDenied, msg));
                    return Ok(false);
                }
                Err(_) => {}
            }
        }
        if !known {
            let fingerprint = key.fingerprint(HashAlg::Sha256).to_string();
            let e = UnknownHost { host: self.host.clone(), port: self.port, fingerprint, key };
            *self.problem.lock().unwrap() = Some(e.into());
        }
        Ok(known)
    }
}

#[derive(Clone)]
pub struct Login {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub key_file: String,
}

struct Conn {
    sftp: RawSftpSession,
    ssh: Handle<Verifier>,
    read_len: u32,
    write_len: usize,
}

async fn connect(l: &Login) -> Result<Conn> {
    let mut config = client::Config::default();
    config.window_size = 16 << 20;
    config.maximum_packet_size = 65535;
    config.nodelay = true;
    config.keepalive_interval = Some(Duration::from_secs(20));
    config.keepalive_max = 3;
    let problem = Arc::new(Mutex::new(None));
    let verifier = Verifier { host: l.host.clone(), port: l.port, problem: problem.clone() };
    let attempt = client::connect(Arc::new(config), (l.host.as_str(), l.port), verifier);
    let mut ssh = match tokio::time::timeout(Duration::from_secs(20), attempt).await {
        Err(_) => bail!("{} did not answer within 20 seconds", l.host),
        Ok(Ok(s)) => s,
        Ok(Err(e)) => return Err(problem.lock().unwrap().take().unwrap_or_else(|| anyhow!("Could not connect to {}: {e}", l.host))),
    };
    authenticate(&mut ssh, l).await?;

    let channel = ssh.channel_open_session().await?;
    channel.request_subsystem(true, "sftp").await.context("The server does not offer SFTP")?;
    let cfg = SftpConfig { request_timeout_secs: 90, ..Default::default() };
    let sftp = RawSftpSession::new_with_config(channel.into_stream(), cfg);
    let version = sftp.init().await?;
    let (mut read_len, mut write_len) = (32 << 10, 32 << 10);
    if version.extensions.contains_key("limits@openssh.com")
        && let Ok(lim) = sftp.limits().await
    {
        // One SFTP packet may be at most 256 KiB including its header.
        const MAX: u64 = 255 << 10;
        if lim.max_read_len > 0 {
            read_len = lim.max_read_len.min(MAX) as u32;
        }
        if lim.max_write_len > 0 {
            write_len = lim.max_write_len.min(MAX) as usize;
        }
    }
    Ok(Conn { sftp, ssh, read_len, write_len })
}

async fn authenticate(ssh: &mut Handle<Verifier>, l: &Login) -> Result<()> {
    let mut key_files = vec![];
    if !l.key_file.is_empty() {
        key_files.push(PathBuf::from(&l.key_file));
    } else if l.password.is_empty() {
        let ssh_dir = std::env::home_dir().unwrap_or_default().join(".ssh");
        key_files.extend(["id_ed25519", "id_ecdsa", "id_rsa"].map(|n| ssh_dir.join(n)).into_iter().filter(|p| p.exists()));
    }
    let passphrase = (!l.password.is_empty()).then_some(l.password.as_str());
    for file in &key_files {
        let key = match keys::load_secret_key(file, passphrase) {
            Ok(k) => k,
            Err(_) if l.key_file.is_empty() => continue,
            Err(keys::Error::KeyIsEncrypted) => {
                return Err(err(ErrorKind::PermissionDenied, "This key file is protected. Enter its passphrase as the password"));
            }
            Err(e) => return Err(err(ErrorKind::PermissionDenied, format!("Could not read the key file {}: {e}", file.display()))),
        };
        let hash = ssh.best_supported_rsa_hash().await?.flatten();
        let key = PrivateKeyWithHashAlg::new(Arc::new(key), hash);
        if ssh.authenticate_publickey(&l.user, key).await?.success() {
            return Ok(());
        }
    }
    if !l.password.is_empty() {
        if ssh.authenticate_password(&l.user, &l.password).await?.success() {
            return Ok(());
        }
        // Some servers only ask for the password through a prompt.
        let mut step = ssh.authenticate_keyboard_interactive_start(&l.user, None).await?;
        for _ in 0..4 {
            match step {
                Kbd::Success => return Ok(()),
                Kbd::Failure { .. } => break,
                Kbd::InfoRequest { prompts, .. } => {
                    let answers = prompts.iter().map(|_| l.password.clone()).collect();
                    step = ssh.authenticate_keyboard_interactive_respond(answers).await?;
                }
            }
        }
    }
    let hint = if l.password.is_empty() && key_files.is_empty() { ". Enter a password or choose a key file" } else { "" };
    Err(err(ErrorKind::PermissionDenied, format!("The server rejected the sign-in for {}{hint}", l.user)))
}

fn sftp_err(e: SftpError) -> anyhow::Error {
    let SftpError::Status(s) = &e else { return e.into() };
    let kind = match s.status_code {
        StatusCode::NoSuchFile => ErrorKind::NotFound,
        StatusCode::PermissionDenied => ErrorKind::PermissionDenied,
        StatusCode::OpUnsupported => ErrorKind::Unsupported,
        _ => ErrorKind::Other,
    };
    let detail = if s.error_message.is_empty() { s.status_code.to_string() } else { s.error_message.clone() };
    err(kind, detail)
}

#[derive(Clone)]
pub struct Sftp(Arc<Pool>);

struct Pool {
    login: Login,
    home: String,
    conns: Mutex<Vec<Arc<Conn>>>,
}

impl Sftp {
    pub fn connect(login: Login, start: &str) -> Result<Self> {
        let conn = RT.block_on(connect(&login))?;
        let start = if start.is_empty() { "." } else { start };
        let name = RT.block_on(conn.sftp.realpath(start)).map_err(sftp_err)?;
        let home = name.files.first().map(|f| f.filename.to_string()).unwrap_or("/".into());
        Ok(Self(Arc::new(Pool { login, home, conns: Mutex::new(vec![Arc::new(conn)]) })))
    }

    /// The least busy connection; opens another one while all are busy and the limit allows.
    fn conn(&self) -> Result<Arc<Conn>> {
        let mut conns = self.0.conns.lock().unwrap();
        conns.retain(|c| !c.ssh.is_closed());
        let best = conns.iter().min_by_key(|c| Arc::strong_count(c)).cloned();
        match best {
            Some(c) if Arc::strong_count(&c) <= 2 || conns.len() >= MAX_CONNECTIONS => Ok(c),
            other => match (RT.block_on(connect(&self.0.login)), other) {
                (Ok(c), _) => {
                    let c = Arc::new(c);
                    conns.push(c.clone());
                    Ok(c)
                }
                // The server may allow fewer connections. Share the ones there are.
                (Err(_), Some(c)) => Ok(c),
                (Err(e), None) => Err(e),
            },
        }
    }
}

fn close_later(conn: &Arc<Conn>, handle: Arc<[u8]>) {
    let conn = conn.clone();
    RT.spawn(async move { conn.sftp.close(&handle[..]).await });
}

impl Backend for Sftp {
    fn id(&self) -> String {
        let l = &self.0.login;
        format!("sftp://{}@{}:{}", l.user, l.host, l.port)
    }

    fn home(&self) -> String {
        self.0.home.clone()
    }

    fn caps(&self, _: &str) -> Caps {
        Caps { ranged_read: true, parallel_write: true, part_size: 32 << 20, workers: 16, keeps_mtime: true, ignores_case: false }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        let conn = self.conn()?;
        RT.block_on(async {
            let handle = conn.sftp.opendir(dir).await.map_err(sftp_err)?.handle;
            let mut out = vec![];
            let result = loop {
                match conn.sftp.readdir(handle.clone()).await {
                    Ok(batch) => out.extend(batch.files),
                    Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => break Ok(()),
                    Err(e) => break Err(sftp_err(e)),
                }
            };
            let _ = conn.sftp.close(handle).await;
            result?;
            let mut entries = vec![];
            for f in out {
                let name = f.filename.to_string();
                if name == "." || name == ".." {
                    continue;
                }
                let path = unix_join(dir, &name);
                let is_link = f.attrs.is_symlink();
                let is_dir = f.attrs.is_dir() || is_link && conn.sftp.stat(&path).await.is_ok_and(|a| a.attrs.is_dir());
                entries.push(Entry {
                    hidden: name.starts_with('.'),
                    is_dir,
                    // Sockets and devices are skipped the same way links are.
                    is_link: is_link || f.attrs.permissions.is_some() && f.attrs.file_type().is_other(),
                    size: if is_dir { 0 } else { f.attrs.size.unwrap_or(0) },
                    size_unknown: false,
                    mtime: f.attrs.mtime.map(i64::from),
                    mode: f.attrs.permissions.map(|p| p & 0o777),
                    name,
                    path,
                });
            }
            Ok(entries)
        })
    }

    fn stat(&self, path: &str) -> Result<Entry> {
        let a = RT.block_on(self.conn()?.sftp.stat(path)).map_err(sftp_err)?.attrs;
        Ok(Entry { path: path.into(), is_dir: a.is_dir(), size: a.size.unwrap_or(0), mtime: a.mtime.map(i64::from), mode: a.permissions.map(|p| p & 0o777), ..Default::default() })
    }

    fn parent(&self, path: &str) -> Option<String> {
        unix_parent(path)
    }

    fn join(&self, dir: &str, name: &str) -> String {
        unix_join(dir, name)
    }

    fn mkdir(&self, path: &str) -> Result<()> {
        let conn = self.conn()?;
        RT.block_on(async {
            match conn.sftp.mkdir(path, FileAttributes::empty()).await {
                Ok(_) => Ok(()),
                Err(_) if conn.sftp.stat(path).await.is_ok_and(|a| a.attrs.is_dir()) => Ok(()),
                Err(e) => Err(sftp_err(e)),
            }
        })
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        RT.block_on(self.conn()?.sftp.remove(path)).map(drop).map_err(sftp_err)
    }

    fn remove_empty_dir(&self, path: &str) -> Result<()> {
        RT.block_on(self.conn()?.sftp.rmdir(path)).map(drop).map_err(sftp_err)
    }

    fn rename(&self, entry: &Entry, to: &str) -> Result<()> {
        if self.stat(to).is_ok() {
            return Err(super::taken());
        }
        RT.block_on(self.conn()?.sftp.rename(entry.path.as_str(), to)).map(drop).map_err(sftp_err)
    }

    fn open_read(&self, path: &str, offset: u64, len: u64) -> Result<Box<dyn Read + Send>> {
        let conn = self.conn()?;
        let h = RT.block_on(conn.sftp.open(path, OpenFlags::READ, FileAttributes::empty())).map_err(sftp_err)?;
        Ok(Box::new(SftpReader {
            conn,
            handle: h.handle.as_ref().into(),
            next: offset,
            end: offset.saturating_add(len),
            inflight: VecDeque::new(),
            chunk: vec![],
            at: 0,
        }))
    }

    fn create(&self, path: &str, meta: &Entry, _: usize, replace: bool) -> Result<Box<dyn Upload>> {
        let dir = unix_parent(path).unwrap_or("/".into());
        let name = path.rsplit('/').next().unwrap_or_default();
        let tmp = unix_join(&dir, &temp_name(name));
        let conn = self.conn()?;
        let flags = OpenFlags::WRITE | OpenFlags::CREATE | OpenFlags::TRUNCATE;
        let h = RT.block_on(conn.sftp.open(&tmp, flags, FileAttributes::empty())).map_err(sftp_err)?;
        let first = Mutex::new(Some((conn, h.handle.as_ref().into())));
        Ok(Box::new(SftpUpload { store: self.clone(), first, tmp, dst: path.into(), mtime: meta.mtime, mode: meta.mode, replace }))
    }
}

struct SftpReader {
    conn: Arc<Conn>,
    handle: Arc<[u8]>,
    next: u64,
    end: u64,
    inflight: VecDeque<JoinHandle<Result<Vec<u8>>>>,
    chunk: Vec<u8>,
    at: usize,
}

/// Read exactly `len` bytes unless the file ends first. Servers may answer with less than asked.
async fn read_chunk(conn: Arc<Conn>, handle: Arc<[u8]>, offset: u64, len: u32) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    while out.len() < len as usize {
        match conn.sftp.read(&handle[..], offset + out.len() as u64, len - out.len() as u32).await {
            Ok(d) if d.data.is_empty() => break,
            Ok(d) if out.is_empty() => out = d.data,
            Ok(d) => out.extend_from_slice(&d.data),
            Err(SftpError::Status(s)) if s.status_code == StatusCode::Eof => break,
            Err(e) => return Err(sftp_err(e)),
        }
    }
    Ok(out)
}

impl Read for SftpReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.at == self.chunk.len() {
            let step = self.conn.read_len;
            while self.next < self.end && self.inflight.len() < (WINDOW / step as usize).clamp(4, 128) {
                let len = (self.end - self.next).min(step as u64) as u32;
                self.inflight.push_back(RT.spawn(read_chunk(self.conn.clone(), self.handle.clone(), self.next, len)));
                self.next += len as u64;
            }
            let Some(task) = self.inflight.pop_front() else { return Ok(0) };
            self.chunk = RT.block_on(task).map_err(io::Error::other)?.map_err(into_io)?;
            self.at = 0;
        }
        let n = buf.len().min(self.chunk.len() - self.at);
        buf[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

impl Drop for SftpReader {
    fn drop(&mut self) {
        self.inflight.iter().for_each(|t| t.abort());
        close_later(&self.conn, self.handle.clone());
    }
}

pub fn into_io(e: anyhow::Error) -> io::Error {
    match e.downcast::<io::Error>() {
        Ok(e) => e,
        Err(e) => io::Error::other(format!("{e:#}")),
    }
}

struct SftpUpload {
    store: Sftp,
    /// The handle that created the file, used for whichever part starts first.
    first: Mutex<Option<(Arc<Conn>, Arc<[u8]>)>>,
    tmp: String,
    dst: String,
    mtime: Option<i64>,
    mode: Option<u32>,
    replace: bool,
}

impl SftpUpload {
    fn send(conn: &Conn, handle: &[u8], mut offset: u64, src: &mut dyn Read) -> Result<()> {
        let mut buf = vec![0; conn.write_len];
        let limit = (WINDOW / conn.write_len).clamp(4, 128);
        let mut inflight: VecDeque<PendingWrite> = VecDeque::new();
        let _runtime = RT.enter();
        loop {
            let n = read_full(src, &mut buf)?;
            if n > 0 {
                inflight.push_back(conn.sftp.write_nowait(handle, offset, &buf[..n]).map_err(sftp_err)?);
                offset += n as u64;
            }
            let done = n < buf.len();
            while inflight.len() >= limit || done && !inflight.is_empty() {
                RT.block_on(inflight.pop_front().unwrap()).map_err(sftp_err)?;
            }
            if done {
                return Ok(());
            }
        }
    }
}

impl Upload for SftpUpload {
    fn write_part(&self, _: usize, offset: u64, _: u64, src: &mut dyn Read) -> Result<()> {
        let reuse = self.first.lock().unwrap().take();
        let (conn, handle) = match reuse {
            Some(x) => x,
            None => {
                let conn = self.store.conn()?;
                let h = RT.block_on(conn.sftp.open(&self.tmp, OpenFlags::WRITE, FileAttributes::empty())).map_err(sftp_err)?;
                (conn, h.handle.as_ref().into())
            }
        };
        let sent = Self::send(&conn, &handle, offset, src);
        // Servers may only report a full disk or quota when the file is closed.
        let closed = RT.block_on(conn.sftp.close(&handle[..])).map(drop).map_err(sftp_err);
        sent.and(closed)
    }

    fn finish(&self) -> Result<()> {
        let conn = self.store.conn()?;
        RT.block_on(async {
            let time = self.mtime.and_then(|t| u32::try_from(t).ok());
            if time.is_some() || self.mode.is_some() {
                let attrs = FileAttributes { mtime: time, atime: time, permissions: self.mode, ..FileAttributes::empty() };
                // Not every server allows this, and the content is what matters.
                let _ = conn.sftp.setstat(&self.tmp, attrs).await;
            }
            if !self.replace {
                // Plain SFTP renames refuse to replace an existing file.
                return conn.sftp.rename(&self.tmp, &self.dst).await.map(drop).map_err(sftp_err);
            }
            if conn.sftp.posix_rename(&self.tmp, &self.dst).await.is_ok() {
                return Ok(());
            }
            if conn.sftp.rename(&self.tmp, &self.dst).await.is_ok() {
                return Ok(());
            }
            let _ = conn.sftp.remove(&self.dst).await;
            conn.sftp.rename(&self.tmp, &self.dst).await.map(drop).map_err(sftp_err)
        })
    }

    fn abort(&self) {
        if let Some((conn, handle)) = self.first.lock().unwrap().take() {
            let _ = RT.block_on(conn.sftp.close(&handle[..]));
        }
        if let Ok(conn) = self.store.conn() {
            let _ = RT.block_on(conn.sftp.remove(&self.tmp));
        }
    }
}
