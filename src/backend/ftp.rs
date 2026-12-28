//! FTP, and FTP secured with TLS. FTP carries one transfer per connection, so speed comes from
//! using several connections.

use super::*;
use anyhow::{Context, anyhow};
use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::time::Duration;
use suppaftp::list::{File as FtpFile, ListParser};
use suppaftp::native_tls::TlsConnector;
use suppaftp::types::{FileType, FtpError};
use suppaftp::{Mode, NativeTlsConnector, NativeTlsFtpStream as Stream, Status, TransferStream};

type Tcp = <NativeTlsConnector as suppaftp::TlsConnector>::Stream;

const TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone, Copy, PartialEq)]
pub enum Tls {
    None,
    /// Starts in plain text and upgrades with `AUTH TLS`, usually on port 21.
    Explicit,
    /// Encrypted from the first byte, usually on port 990.
    Implicit,
}

pub struct Login {
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
    pub tls: Tls,
    pub accept_any_cert: bool,
}

struct Pool {
    login: Login,
    home: String,
    idle: Mutex<Vec<Stream>>,
    no_mlsd: AtomicBool,
    no_resume: AtomicBool,
}

#[derive(Clone)]
pub struct Ftp(Arc<Pool>);

fn ftp_err(e: FtpError) -> anyhow::Error {
    match e {
        FtpError::ConnectionError(e) => e.into(),
        FtpError::UnexpectedResponse(r) => {
            let text = String::from_utf8_lossy(&r.body).trim().to_string();
            let kind = match r.status {
                Status::NotLoggedIn => ErrorKind::PermissionDenied,
                Status::FileUnavailable => ErrorKind::NotFound,
                Status::BadFilename => ErrorKind::InvalidFilename,
                Status::ExceededStorage => ErrorKind::StorageFull,
                _ => ErrorKind::Other,
            };
            err(kind, text)
        }
        e => anyhow!("{e}"),
    }
}

fn dial(l: &Login) -> Result<Stream> {
    let mut last = anyhow!("{} was not found", l.host);
    for addr in (l.host.as_str(), l.port).to_socket_addrs().with_context(|| format!("{} was not found", l.host))? {
        let sock = match TcpStream::connect_timeout(&addr, Duration::from_secs(15)) {
            Ok(s) => s,
            Err(e) => {
                last = e.into();
                continue;
            }
        };
        sock.set_read_timeout(Some(TIMEOUT))?;
        sock.set_write_timeout(Some(TIMEOUT))?;
        sock.set_nodelay(true)?;
        let tls = || -> Result<NativeTlsConnector> {
            let mut b = TlsConnector::builder();
            b.danger_accept_invalid_certs(l.accept_any_cert).danger_accept_invalid_hostnames(l.accept_any_cert);
            Ok(b.build()?.into())
        };
        let mut s = match l.tls {
            Tls::None => Stream::connect_with_stream(sock).map_err(ftp_err)?,
            Tls::Explicit => {
                let plain = Stream::connect_with_stream(sock).map_err(ftp_err)?;
                plain.into_secure(tls()?, &l.host).map_err(ftp_err).context("Could not set up encryption")?
            }
            Tls::Implicit => Stream::connect_secure_implicit_with_stream(sock, tls()?, &l.host)
                .map_err(ftp_err)
                .context("Could not set up encryption")?,
        };
        s = s.passive_stream_builder(|addr| {
            let open = || {
                let d = TcpStream::connect_timeout(&addr, Duration::from_secs(15))?;
                d.set_read_timeout(Some(TIMEOUT))?;
                d.set_write_timeout(Some(TIMEOUT))?;
                Ok(d)
            };
            open().map_err(FtpError::ConnectionError)
        });
        s.set_mode(if addr.is_ipv6() { Mode::ExtendedPassive } else { Mode::Passive });
        // Servers behind a router often announce an address that only works inside their network.
        s.set_passive_nat_workaround(true);
        let user = if l.user.is_empty() { "anonymous" } else { &l.user };
        s.login(user, &l.password).map_err(ftp_err)?;
        s.transfer_type(FileType::Binary).map_err(ftp_err)?;
        let _ = s.opts("UTF8", Some("ON"));
        return Ok(s);
    }
    Err(last)
}

/// Line breaks would let a file name smuggle in extra commands.
fn check(path: &str) -> Result<&str> {
    if path.contains(['\r', '\n', '\0']) {
        return Err(err(ErrorKind::InvalidFilename, "This name cannot be used over FTP"));
    }
    Ok(path)
}

impl Ftp {
    pub fn connect(login: Login, start: &str) -> Result<Self> {
        let mut s = dial(&login)?;
        if !start.is_empty() {
            s.cwd(check(start)?).map_err(ftp_err)?;
        }
        let home = s.pwd().unwrap_or("/".into());
        Ok(Self(Arc::new(Pool { login, home, idle: Mutex::new(vec![s]), no_mlsd: false.into(), no_resume: false.into() })))
    }

    fn take(&self) -> Result<Stream> {
        loop {
            let idle = self.0.idle.lock().unwrap().pop();
            match idle {
                // The server may have dropped a connection that sat unused.
                Some(mut s) => {
                    if s.custom_command("NOOP", &[Status::CommandOk]).is_ok() {
                        return Ok(s);
                    }
                }
                None => return dial(&self.0.login),
            }
        }
    }

    fn give(&self, s: Stream) {
        self.0.idle.lock().unwrap().push(s);
    }

    /// Run a command, keeping the connection if the server is still talking to us.
    fn run<T>(&self, f: impl FnOnce(&mut Stream) -> suppaftp::types::FtpResult<T>) -> Result<T> {
        let mut s = self.take()?;
        let r = f(&mut s);
        if matches!(r, Ok(_) | Err(FtpError::UnexpectedResponse(_))) {
            self.give(s);
        }
        r.map_err(ftp_err)
    }
}

fn to_entry(dir: &str, f: &FtpFile, exact_time: bool) -> Option<Entry> {
    let name = f.name().trim_end_matches('/').rsplit('/').next()?.to_string();
    if name.is_empty() || name == "." || name == ".." {
        return None;
    }
    Some(Entry {
        path: unix_join(dir, &name),
        hidden: name.starts_with('.'),
        name,
        is_dir: f.is_directory(),
        is_link: f.is_symlink(),
        size: if f.is_directory() { 0 } else { f.size() as u64 },
        size_unknown: false,
        // `LIST` rounds to minutes in an unknown time zone, which is useless for comparisons.
        mode: None,
        mtime: exact_time.then(|| local::unix_secs(f.modified())),
    })
}

impl Backend for Ftp {
    fn id(&self) -> String {
        format!("ftp://{}@{}:{}", self.0.login.user, self.0.login.host, self.0.login.port)
    }

    fn home(&self) -> String {
        self.0.home.clone()
    }

    fn caps(&self, _: &str) -> Caps {
        let resume = !self.0.no_resume.load(Relaxed);
        Caps { ranged_read: resume, parallel_write: false, part_size: 64 << 20, workers: 6, keeps_mtime: false, ignores_case: false }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        check(dir)?;
        if !self.0.no_mlsd.load(Relaxed) {
            match self.run(|s| s.mlsd(Some(dir))) {
                Ok(lines) => {
                    return Ok(lines
                        .iter()
                        .filter(|l| {
                            let l = l.to_ascii_lowercase();
                            !l.contains("type=cdir") && !l.contains("type=pdir")
                        })
                        .filter_map(|l| ListParser::parse_mlsd(l).ok())
                        .filter_map(|f| to_entry(dir, &f, true))
                        .collect());
                }
                Err(e) if is_permanent(&e) => return Err(e),
                Err(_) => {}
            }
        }
        // Changing into the folder first avoids servers that read a path with spaces as options.
        let lines = self.run(|s| {
            s.cwd(dir)?;
            s.list(None)
        })?;
        self.0.no_mlsd.store(true, Relaxed);
        Ok(lines
            .iter()
            .filter_map(|l| ListParser::parse_posix(l).or_else(|_| ListParser::parse_dos(l)).ok())
            .filter_map(|f| to_entry(dir, &f, false))
            .collect())
    }

    fn stat(&self, path: &str) -> Result<Entry> {
        check(path)?;
        let size = self.run(|s| s.size(path))? as u64;
        let format = time::macros::format_description!("[year]-[month]-[day]T[hour]:[minute]:[second]");
        let exact = !self.0.no_mlsd.load(Relaxed);
        let time = if exact { self.run(|s| s.mdtm(path)).ok() } else { None };
        let mtime = time.and_then(|t| time::PrimitiveDateTime::parse(t.to_string().get(..19)?, format).ok()).map(|t| t.assume_utc().unix_timestamp());
        Ok(Entry { path: path.into(), size, mtime, ..Default::default() })
    }

    fn parent(&self, path: &str) -> Option<String> {
        unix_parent(path)
    }

    fn join(&self, dir: &str, name: &str) -> String {
        unix_join(dir, name)
    }

    fn mkdir(&self, path: &str) -> Result<()> {
        check(path)?;
        match self.run(|s| s.mkdir(path)) {
            Err(e) if self.run(|s| s.cwd(path)).is_err() => Err(e),
            _ => Ok(()),
        }
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        check(path)?;
        self.run(|s| s.rm(path))
    }

    fn remove_empty_dir(&self, path: &str) -> Result<()> {
        // A few servers delete folders together with their contents.
        if !self.list(path)?.is_empty() {
            return Err(err(ErrorKind::DirectoryNotEmpty, "The folder is not empty"));
        }
        self.run(|s| s.rmdir(path))
    }

    fn rename(&self, entry: &Entry, to: &str) -> Result<()> {
        check(&entry.path)?;
        check(to)?;
        if self.stat(to).is_ok() {
            return Err(super::taken());
        }
        self.run(|s| s.rename(&entry.path, &to.to_string()))
    }

    fn open_read(&self, path: &str, offset: u64, len: u64) -> Result<Box<dyn Read + Send>> {
        check(path)?;
        if len == 0 {
            return Ok(Box::new(io::empty()));
        }
        let mut s = self.take()?;
        s.resume_transfer(offset as usize).map_err(ftp_err)?;
        match s.retr_as_stream(path) {
            Ok(data) => Ok(Box::new(FtpReader { store: self.clone(), active: Some((data, s)), left: len })),
            Err(FtpError::UnexpectedResponse(r)) if offset > 0 && matches!(r.status, Status::NotImplemented | Status::BadCommand | Status::NotImplementedParameter) => {
                self.0.no_resume.store(true, Relaxed);
                Err(anyhow!("This server cannot resume downloads. Try again to download the file in one piece"))
            }
            Err(e) => Err(ftp_err(e)),
        }
    }

    fn create(&self, path: &str, meta: &Entry, _: usize, _: bool) -> Result<Box<dyn Upload>> {
        check(path)?;
        let dir = unix_parent(path).unwrap_or("/".into());
        let tmp = unix_join(&dir, &temp_name(path.rsplit('/').next().unwrap_or_default()));
        Ok(Box::new(FtpUpload { store: self.clone(), tmp, dst: path.into(), mtime: meta.mtime }))
    }
}

struct FtpReader {
    store: Ftp,
    active: Option<(TransferStream<Tcp>, Stream)>,
    left: u64,
}

impl Read for FtpReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let max = (buf.len() as u64).min(self.left) as usize;
        let Some((data, _)) = &mut self.active else { return Ok(0) };
        if max == 0 {
            return Ok(0);
        }
        let n = data.read(&mut buf[..max])?;
        self.left -= n as u64;
        // At the end of the file the connection can be reused. After a partial read it cannot.
        if n == 0 || self.left == 0 && matches!(data.read(&mut [0]), Ok(0)) {
            let (data, s) = self.active.take().unwrap();
            data.finish().map_err(|e| sftp::into_io(ftp_err(e)))?;
            self.store.give(s);
        }
        Ok(n)
    }
}

/// Give up on a transfer that is not complete. Closing the control connection first keeps the
/// library from waiting for a final reply, which some servers never send.
fn abandon(data: TransferStream<Tcp>, s: Stream) {
    let _ = s.get_ref().shutdown(std::net::Shutdown::Both);
    drop(data);
}

impl Drop for FtpReader {
    fn drop(&mut self) {
        if let Some((data, s)) = self.active.take() {
            abandon(data, s);
        }
    }
}

struct FtpUpload {
    store: Ftp,
    tmp: String,
    dst: String,
    mtime: Option<i64>,
}

impl Upload for FtpUpload {
    fn write_part(&self, _: usize, _: u64, _: u64, src: &mut dyn Read) -> Result<()> {
        let mut s = self.store.take()?;
        let mut data = s.put_with_stream(&self.tmp).map_err(ftp_err)?;
        // Marks the stream as an upload even if the file is empty. Otherwise the library skips the
        // orderly TLS shutdown, and some servers then never confirm the transfer.
        let _ = data.write(&[]);
        let sent = (|| {
            let mut buf = vec![0; 256 << 10];
            loop {
                let n = read_full(src, &mut buf)?;
                data.write_all(&buf[..n])?;
                if n < buf.len() {
                    return data.flush();
                }
            }
        })();
        if let Err(e) = sent {
            abandon(data, s);
            return Err(e.into());
        }
        data.finish().map_err(ftp_err)?;
        self.store.give(s);
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        if let Some(t) = self.mtime.and_then(|t| time::OffsetDateTime::from_unix_timestamp(t).ok()) {
            let stamp = t.format(time::macros::format_description!("[year][month][day][hour][minute][second]"))?;
            // An optional extension; without it the upload time is kept.
            let _ = self.store.run(|s| s.custom_command(format!("MFMT {stamp} {}", self.tmp), &[Status::File]));
        }
        if self.store.run(|s| s.rename(&self.tmp, &self.dst)).is_ok() {
            return Ok(());
        }
        // Some servers refuse to rename over an existing file.
        let _ = self.store.run(|s| s.rm(&self.dst));
        self.store.run(|s| s.rename(&self.tmp, &self.dst))
    }

    fn abort(&self) {
        let _ = self.store.run(|s| s.rm(&self.tmp));
    }
}
