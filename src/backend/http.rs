//! Shared HTTP plumbing, and downloads from plain web links.

use super::*;
use anyhow::{Context, anyhow, bail};
use percent_encoding::percent_decode_str;
use reqwest::blocking::{Body, Client, RequestBuilder, Response};
use reqwest::header::{ACCEPT_RANGES, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, ETAG, IF_RANGE, LAST_MODIFIED, RANGE};
use reqwest::{StatusCode, Url};
use std::sync::mpsc::{Receiver, sync_channel};
use std::time::Duration;

pub fn client(accept_any_cert: bool) -> Result<Client> {
    Ok(Client::builder()
        .user_agent(concat!("zipline/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        // Applies to each read, not to the whole download.
        .timeout(Duration::from_secs(60))
        .tcp_nodelay(true)
        .tcp_keepalive(Duration::from_secs(20))
        .pool_max_idle_per_host(32)
        .danger_accept_invalid_certs(accept_any_cert)
        .build()?)
}

/// Turn HTTP error statuses into errors people can act on.
pub fn check(r: Response) -> Result<Response> {
    let s = r.status();
    if s.is_success() {
        return Ok(r);
    }
    let (kind, msg) = match s {
        StatusCode::UNAUTHORIZED => (ErrorKind::PermissionDenied, "Wrong user name or password".into()),
        StatusCode::FORBIDDEN => (ErrorKind::PermissionDenied, "The server denied access".into()),
        StatusCode::NOT_FOUND => (ErrorKind::NotFound, "Not found on the server".into()),
        StatusCode::INSUFFICIENT_STORAGE => (ErrorKind::StorageFull, "The server is out of space".into()),
        StatusCode::PAYLOAD_TOO_LARGE => (ErrorKind::FileTooLarge, "The server does not accept files this large".into()),
        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS => (ErrorKind::Other, format!("The server is busy ({s})")),
        s if s.is_client_error() => (ErrorKind::InvalidInput, format!("The server rejected the request ({s})")),
        s => (ErrorKind::Other, format!("The server reported a problem ({s})")),
    };
    // S3 puts the actual reason in the body.
    let body = r.text().unwrap_or_default();
    let reason = body.split_once("<Message>").and_then(|(_, m)| m.split_once("</Message>")).map(|(m, _)| m);
    Err(err(kind, reason.map(|r| format!("{msg}: {r}")).unwrap_or(msg)))
}

pub fn send(req: RequestBuilder) -> Result<Response> {
    // The URL is left out: signed S3 links in it work like passwords.
    check(req.send().map_err(|e| anyhow!(e.without_url()))?)
}

/// `Range` header value for a part.
pub fn range(offset: u64, len: u64) -> String {
    match len {
        u64::MAX => format!("bytes={offset}-"),
        _ => format!("bytes={offset}-{}", offset + len.max(1) - 1),
    }
}

/// GET a byte range, making sure the server really sent that range. With `strict`, an answer with
/// the whole file is refused: together with `If-Range` it means that the file has changed.
pub fn get_range(req: RequestBuilder, offset: u64, len: u64, strict: bool) -> Result<Box<dyn Read + Send>> {
    if len == 0 {
        return Ok(Box::new(io::empty()));
    }
    let whole = offset == 0 && len == u64::MAX;
    let r = send(if whole { req } else { req.header(RANGE, range(offset, len)) })?;
    if !whole && r.status() != StatusCode::PARTIAL_CONTENT && (offset > 0 || strict) {
        return Err(err(ErrorKind::Unsupported, "The file changed on the server, or it does not support partial downloads"));
    }
    if r.status() == StatusCode::PARTIAL_CONTENT {
        let got = r.headers().get(CONTENT_RANGE).and_then(|v| v.to_str().ok()).unwrap_or_default();
        if !got.trim_start_matches("bytes ").starts_with(&format!("{offset}-")) {
            bail!("The server sent a different part of the file than requested");
        }
    }
    Ok(Box::new(r.take(len)))
}

struct ChannelReader {
    rx: Receiver<io::Result<Vec<u8>>>,
    chunk: Vec<u8>,
    at: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.at == self.chunk.len() {
            match self.rx.recv() {
                Ok(c) => (self.chunk, self.at) = (c?, 0),
                Err(_) => return Ok(0),
            }
        }
        let n = buf.len().min(self.chunk.len() - self.at);
        buf[..n].copy_from_slice(&self.chunk[self.at..self.at + n]);
        self.at += n;
        Ok(n)
    }
}

/// Stream `len` bytes from `src` as the body of `req` without holding them all in memory.
pub fn send_body(req: RequestBuilder, len: u64, src: &mut dyn Read) -> Result<Response> {
    let (tx, rx) = sync_channel(4);
    // Generous enough for slow uplinks, but a dead connection still ends eventually.
    let req = req
        .timeout(Duration::from_secs(300 + len / 50_000))
        .header(CONTENT_LENGTH, len)
        .body(Body::sized(ChannelReader { rx, chunk: vec![], at: 0 }, len));
    std::thread::scope(|s| {
        let request = s.spawn(move || send(req));
        let mut left = len;
        let mut read_error = None;
        while left > 0 {
            let mut buf = vec![0; left.min(256 << 10) as usize];
            let item = match read_full(src, &mut buf) {
                Ok(n) if n == buf.len() => Ok(buf),
                Ok(_) => Err(io::Error::new(ErrorKind::UnexpectedEof, "The file got shorter while it was being copied")),
                Err(e) => Err(e),
            };
            if let Ok(b) = &item {
                left -= b.len() as u64;
            }
            let failed = item.is_err();
            let item = item.map_err(|e| {
                let copy = io::Error::new(e.kind(), "source failed");
                read_error = Some(e);
                copy
            });
            // A closed channel means the server answered early, for example to refuse the upload.
            if tx.send(item).is_err() || failed {
                break;
            }
        }
        drop(tx);
        let result = request.join().map_err(|_| anyhow!("The upload stopped unexpectedly"))?;
        match read_error {
            Some(e) => Err(e.into()),
            None => result,
        }
    })
}

/// A single file behind a web link.
pub struct Http {
    client: Client,
    url: Url,
    file: Entry,
    ranged: bool,
    etag: Option<String>,
}

fn file_name(r: &Response, url: &Url) -> String {
    let disposition = r.headers().get(CONTENT_DISPOSITION).map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned()).unwrap_or_default();
    let param = |key: &str| disposition.split(';').map(str::trim).find_map(|p| p.strip_prefix(key).map(|v| v.trim_matches('"').to_string()));
    let name = param("filename*=")
        .and_then(|v| Some(percent_decode_str(v.splitn(3, '\'').nth(2)?).decode_utf8_lossy().into_owned()))
        .or_else(|| param("filename="))
        .or_else(|| url.path_segments()?.rfind(|s| !s.is_empty()).map(|s| percent_decode_str(s).decode_utf8_lossy().into_owned()));
    clean_unix_name(&name.unwrap_or("download".into()))
}

pub fn http_time(r: Option<&str>) -> Option<i64> {
    httpdate::parse_http_date(r?).ok().map(local::unix_secs)
}

impl Http {
    pub fn connect(url: &str, user: &str, password: &str, accept_any_cert: bool) -> Result<Self> {
        let mut url = Url::parse(url).context("This is not a valid web address")?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("Web links start with http:// or https://");
        }
        let client = client(accept_any_cert)?;
        if !user.is_empty() {
            let _ = url.set_username(user);
            let _ = url.set_password(Some(password));
        }
        // Asking for one byte tells us the size and whether partial downloads work.
        let r = client.get(url.clone()).header(RANGE, "bytes=0-0").send().map_err(|e| anyhow!(e.without_url()))?;
        // An empty file has no first byte, so servers answer with "range not satisfiable".
        let r = if r.status() == StatusCode::RANGE_NOT_SATISFIABLE { send(client.get(url.clone()))? } else { check(r)? };
        let header = |h| r.headers().get(h).and_then(|v| v.to_str().ok());
        let total = header(CONTENT_RANGE).and_then(|v| v.rsplit('/').next()?.parse::<u64>().ok());
        let ranged = r.status() == StatusCode::PARTIAL_CONTENT && total.is_some() && header(ACCEPT_RANGES) != Some("none");
        let size = if r.status() == StatusCode::PARTIAL_CONTENT { total } else { header(CONTENT_LENGTH).and_then(|v| v.parse().ok()) };
        let file = Entry {
            name: file_name(&r, r.url()),
            path: "/file".into(),
            size: size.unwrap_or(0),
            size_unknown: size.is_none(),
            mtime: http_time(header(LAST_MODIFIED)),
            ..Default::default()
        };
        // Weak tags do not promise identical bytes, so they cannot guard partial downloads.
        let etag = header(ETAG).filter(|t| !t.starts_with("W/")).map(str::to_string);
        Ok(Self { client, url, ranged, etag, file })
    }
}

fn read_only<T>() -> Result<T> {
    Err(err(ErrorKind::Unsupported, "Web links are download only"))
}

impl Backend for Http {
    fn id(&self) -> String {
        self.url.to_string()
    }
    fn home(&self) -> String {
        "/".into()
    }
    fn caps(&self, _: &str) -> Caps {
        Caps { ranged_read: self.ranged, parallel_write: false, part_size: 8 << 20, workers: 8, keeps_mtime: false, ignores_case: false }
    }
    fn list(&self, _: &str) -> Result<Vec<Entry>> {
        Ok(vec![self.file.clone()])
    }
    fn parent(&self, _: &str) -> Option<String> {
        None
    }
    fn join(&self, dir: &str, name: &str) -> String {
        unix_join(dir, name)
    }
    fn mkdir(&self, _: &str) -> Result<()> {
        read_only()
    }
    fn remove_file(&self, _: &str) -> Result<()> {
        read_only()
    }
    fn remove_empty_dir(&self, _: &str) -> Result<()> {
        read_only()
    }
    fn open_read(&self, _: &str, offset: u64, len: u64) -> Result<Box<dyn Read + Send>> {
        let whole = offset == 0 && len >= self.file.size;
        let mut req = self.client.get(self.url.clone());
        if let (Some(tag), false) = (&self.etag, whole) {
            req = req.header(IF_RANGE, tag);
        }
        if whole { Ok(Box::new(get_range(req, 0, u64::MAX, false)?.take(len))) } else { get_range(req, offset, len, true) }
    }
    fn create(&self, _: &str, _: &Entry, _: usize, _: bool) -> Result<Box<dyn Upload>> {
        read_only()
    }
}
