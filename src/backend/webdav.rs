//! WebDAV: Nextcloud, ownCloud, Synology and QNAP NAS devices, SharePoint and others.

use super::http::{check, get_range, http_time, send, send_body};
use super::*;
use anyhow::{Context, anyhow};
use percent_encoding::percent_decode_str;
use reqwest::blocking::{Client, RequestBuilder};
use reqwest::{Method, Url};

#[derive(Clone)]
pub struct WebDav(Arc<Inner>);

struct Inner {
    client: Client,
    base: Url,
    home: String,
    user: String,
    password: String,
}

const PROPS: &str = r#"<?xml version="1.0" encoding="utf-8"?><D:propfind xmlns:D="DAV:"><D:prop><D:resourcetype/><D:getcontentlength/><D:getlastmodified/></D:prop></D:propfind>"#;

fn decode(s: &str) -> String {
    percent_decode_str(s).decode_utf8_lossy().into_owned()
}

impl WebDav {
    pub fn connect(url: &str, user: &str, password: &str, accept_any_cert: bool) -> Result<Self> {
        let base = Url::parse(url).context("This is not a valid web address")?;
        let home = match decode(base.path().trim_end_matches('/')) {
            p if p.is_empty() => "/".into(),
            p => p,
        };
        let client = http::client(accept_any_cert)?;
        let dav = Self(Arc::new(Inner { client, base, home, user: user.into(), password: password.into() }));
        match dav.list(&dav.0.home) {
            // Some servers only offer folders below the root. Signing in worked, so carry on.
            Err(e) if dav.0.home == "/" && e.downcast_ref::<io::Error>().is_some_and(|e| e.kind() == ErrorKind::NotFound) => {}
            r => drop(r?),
        }
        Ok(dav)
    }

    fn url(&self, path: &str, folder: bool) -> Result<Url> {
        let mut u = self.0.base.clone();
        u.set_query(None);
        {
            let mut seg = u.path_segments_mut().map_err(|_| anyhow!("This is not a valid web address"))?;
            seg.clear().extend(path.split('/').filter(|s| !s.is_empty()));
            if folder {
                seg.push("");
            }
        }
        Ok(u)
    }

    fn req(&self, method: &str, path: &str, folder: bool) -> Result<RequestBuilder> {
        let r = self.0.client.request(Method::from_bytes(method.as_bytes())?, self.url(path, folder)?);
        Ok(if self.0.user.is_empty() { r } else { r.basic_auth(&self.0.user, Some(&self.0.password)) })
    }
}

fn parse_listing(xml: &str, dir: &str) -> Result<Vec<Entry>> {
    let doc = roxmltree::Document::parse(xml).context("The server's answer is not a WebDAV listing")?;
    let mut out = vec![];
    for resp in doc.descendants().filter(|n| n.has_tag_name(("DAV:", "response"))) {
        let find = |tag: &str| resp.descendants().find(|n| n.has_tag_name(("DAV:", tag)));
        let href = find("href").and_then(|n| n.text()).unwrap_or_default().trim();
        // Servers answer with either a full address or just the path.
        let raw = Url::parse(href).map(|u| u.path().to_string()).unwrap_or(href.to_string());
        let path = decode(raw.trim_end_matches('/'));
        let name = path.rsplit('/').next().unwrap_or_default().to_string();
        if name.is_empty() || path.trim_matches('/') == dir.trim_matches('/') {
            continue;
        }
        let is_dir = find("collection").is_some();
        let size = find("getcontentlength").and_then(|n| n.text()).and_then(|t| t.trim().parse().ok());
        out.push(Entry {
            path: unix_join(dir, &name),
            hidden: name.starts_with('.'),
            name,
            is_dir,
            is_link: false,
            size: size.unwrap_or(0),
            size_unknown: size.is_none() && !is_dir,
            mode: None,
            mtime: http_time(find("getlastmodified").and_then(|n| n.text())),
        });
    }
    Ok(out)
}

impl Backend for WebDav {
    fn id(&self) -> String {
        format!("webdav:{}@{}", self.0.user, self.0.base.origin().ascii_serialization())
    }

    fn home(&self) -> String {
        self.0.home.clone()
    }

    fn caps(&self, _: &str) -> Caps {
        Caps { ranged_read: true, parallel_write: false, part_size: 16 << 20, workers: 8, keeps_mtime: false, ignores_case: false }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        let req = self.req("PROPFIND", dir, true)?.header("Depth", "1").header("Content-Type", "application/xml").body(PROPS);
        parse_listing(&send(req)?.text()?, dir)
    }

    fn stat(&self, path: &str) -> Result<Entry> {
        let req = self.req("PROPFIND", path, false)?.header("Depth", "0").header("Content-Type", "application/xml").body(PROPS);
        let l = parse_listing(&send(req)?.text()?, &unix_parent(path).unwrap_or("/".into()))?;
        l.into_iter().next().ok_or_else(|| err(ErrorKind::NotFound, "The file is gone"))
    }

    fn parent(&self, path: &str) -> Option<String> {
        if path.trim_end_matches('/') == self.0.home.trim_end_matches('/') { None } else { unix_parent(path) }
    }

    fn join(&self, dir: &str, name: &str) -> String {
        unix_join(dir, name)
    }

    fn mkdir(&self, path: &str) -> Result<()> {
        let r = self.req("MKCOL", path, true)?.send()?;
        // "Method not allowed" is how WebDAV says that the folder exists.
        if r.status().as_u16() == 405 { Ok(()) } else { check(r).map(drop) }
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        send(self.req("DELETE", path, false)?).map(drop)
    }

    fn remove_empty_dir(&self, path: &str) -> Result<()> {
        // Deleting a WebDAV folder also deletes everything in it, so look first.
        if !self.list(path)?.is_empty() {
            return Err(err(ErrorKind::DirectoryNotEmpty, "The folder is not empty"));
        }
        send(self.req("DELETE", path, true)?).map(drop)
    }

    fn rename(&self, entry: &Entry, to: &str) -> Result<()> {
        if self.stat(to).is_ok() {
            return Err(super::taken());
        }
        let to = self.url(to, entry.is_dir)?;
        send(self.req("MOVE", &entry.path, entry.is_dir)?.header("Destination", to.as_str()).header("Overwrite", "F")).map(drop)
    }

    fn open_read(&self, path: &str, offset: u64, len: u64) -> Result<Box<dyn Read + Send>> {
        get_range(self.req("GET", path, false)?, offset, len, false)
    }

    fn create(&self, path: &str, meta: &Entry, _: usize, replace: bool) -> Result<Box<dyn Upload>> {
        let dir = unix_parent(path).unwrap_or("/".into());
        let tmp = unix_join(&dir, &temp_name(path.rsplit('/').next().unwrap_or_default()));
        Ok(Box::new(DavUpload { dav: self.clone(), tmp, dst: path.into(), mtime: meta.mtime, replace }))
    }
}

struct DavUpload {
    dav: WebDav,
    tmp: String,
    dst: String,
    mtime: Option<i64>,
    replace: bool,
}

impl Upload for DavUpload {
    fn write_part(&self, _: usize, _: u64, len: u64, src: &mut dyn Read) -> Result<()> {
        let mut req = self.dav.req("PUT", &self.tmp, false)?;
        if let Some(t) = self.mtime {
            // Understood by Nextcloud and ownCloud, ignored by others.
            req = req.header("X-OC-Mtime", t);
        }
        send_body(req, len, src).map(drop)
    }

    fn finish(&self) -> Result<()> {
        let to = self.dav.url(&self.dst, false)?;
        let req = self.dav.req("MOVE", &self.tmp, false)?.header("Destination", to.as_str()).header("Overwrite", if self.replace { "T" } else { "F" });
        send(req).map(drop)
    }

    fn abort(&self) {
        let _ = self.dav.remove_file(&self.tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_handles_full_addresses_encoding_and_the_folder_itself() {
        let xml = r#"<d:multistatus xmlns:d="DAV:">
          <d:response><d:href>/dav/My%20Files/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat></d:response>
          <d:response><d:href>https://x.example/dav/My%20Files/a%2Bb%20%C3%A9.txt</d:href><d:propstat><d:prop><d:resourcetype/><d:getcontentlength>12</d:getcontentlength><d:getlastmodified>Sun, 06 Nov 1994 08:49:37 GMT</d:getlastmodified></d:prop></d:propstat></d:response>
          <d:response><d:href>/dav/My%20Files/sub/</d:href><d:propstat><d:prop><d:resourcetype><d:collection/></d:resourcetype></d:prop></d:propstat></d:response>
        </d:multistatus>"#;
        let l = parse_listing(xml, "/dav/My Files").unwrap();
        assert_eq!(l.len(), 2);
        assert_eq!((l[0].name.as_str(), l[0].size, l[0].mtime), ("a+b é.txt", 12, Some(784111777)));
        assert_eq!((l[1].path.as_str(), l[1].is_dir), ("/dav/My Files/sub", true));
    }
}
