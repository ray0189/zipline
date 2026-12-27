//! Amazon S3 and compatible storage: MinIO, Cloudflare R2, Backblaze B2, Wasabi, Google Cloud (HMAC keys).

use super::http::{get_range, send, send_body};
use super::*;
use anyhow::{Context, anyhow};
use reqwest::blocking::Client;
use rusty_s3::actions::{CompleteMultipartUploadResponse, CreateMultipartUpload, ListObjectsV2, S3Action};
use rusty_s3::{Bucket, Credentials, UrlStyle};
use std::sync::Mutex;
use std::time::Duration;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

const VALID: Duration = Duration::from_secs(6 * 3600);

#[derive(Clone)]
pub struct S3(Arc<Inner>);

struct Inner {
    client: Client,
    bucket: Bucket,
    creds: Credentials,
}

fn key(path: &str) -> &str {
    path.trim_start_matches('/')
}

fn folder_key(path: &str) -> String {
    match path.trim_matches('/') {
        "" => String::new(),
        p => format!("{p}/"),
    }
}

impl S3 {
    pub fn connect(endpoint: &str, region: &str, bucket: &str, access_key: &str, secret: &str, accept_any_cert: bool) -> Result<Self> {
        let region = if region.is_empty() { "us-east-1" } else { region };
        let (url, style) = if endpoint.is_empty() {
            (format!("https://s3.{region}.amazonaws.com"), UrlStyle::VirtualHost)
        } else if endpoint.contains("://") {
            (endpoint.into(), UrlStyle::Path)
        } else {
            (format!("https://{endpoint}"), UrlStyle::Path)
        };
        let url = url.parse().context("The server address is not valid")?;
        let bucket = Bucket::new(url, style, bucket.to_string(), region.to_string()).map_err(|e| anyhow!("The bucket name is not valid: {e}"))?;
        let s3 = Self(Arc::new(Inner { client: http::client(accept_any_cert)?, bucket, creds: Credentials::new(access_key, secret) }));
        s3.list("/")?;
        Ok(s3)
    }

    fn delete(&self, key: &str) -> Result<()> {
        let i = &self.0;
        send(i.client.delete(i.bucket.delete_object(Some(&i.creds), key).sign(VALID))).map(drop)
    }
}

impl Backend for S3 {
    fn id(&self) -> String {
        format!("s3:{}", self.0.bucket.base_url())
    }

    fn home(&self) -> String {
        "/".into()
    }

    fn caps(&self, _: &str) -> Caps {
        Caps { ranged_read: true, parallel_write: true, part_size: 16 << 20, workers: 16, keeps_mtime: false, ignores_case: false }
    }

    fn list(&self, dir: &str) -> Result<Vec<Entry>> {
        let i = &self.0;
        let prefix = folder_key(dir);
        let mut out = vec![];
        let mut token: Option<String> = None;
        loop {
            let mut a = ListObjectsV2::new(&i.bucket, Some(&i.creds));
            a.with_prefix(prefix.as_str());
            a.with_delimiter("/");
            if let Some(t) = &token {
                a.with_continuation_token(t.as_str());
            }
            let page = ListObjectsV2::parse_response(&send(i.client.get(a.sign(VALID)))?.text()?)?;
            out.extend(page.common_prefixes.iter().filter_map(|p| {
                let name = p.prefix.strip_prefix(&prefix)?.trim_end_matches('/');
                (!name.is_empty()).then(|| Entry { name: name.into(), path: format!("/{prefix}{name}"), is_dir: true, ..Default::default() })
            }));
            out.extend(page.contents.iter().filter_map(|o| {
                let name = o.key.strip_prefix(&prefix)?;
                (!name.is_empty()).then(|| Entry {
                    name: name.into(),
                    path: format!("/{}", o.key),
                    size: o.size.unwrap_or(0),
                    mtime: o.last_modified.as_deref().and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok()).map(|t| t.unix_timestamp()),
                    ..Default::default()
                })
            }));
            token = page.next_continuation_token;
            if token.is_none() {
                return Ok(out);
            }
        }
    }

    fn stat(&self, path: &str) -> Result<Entry> {
        let i = &self.0;
        let mut a = ListObjectsV2::new(&i.bucket, Some(&i.creds));
        // The exact name sorts before all longer ones.
        a.with_prefix(key(path));
        a.with_max_keys(1);
        let page = ListObjectsV2::parse_response(&send(i.client.get(a.sign(VALID)))?.text()?)?;
        let o = page.contents.iter().find(|o| o.key == key(path)).ok_or_else(|| err(ErrorKind::NotFound, "The file is gone"))?;
        let mtime = o.last_modified.as_deref().and_then(|t| OffsetDateTime::parse(t, &Rfc3339).ok()).map(|t| t.unix_timestamp());
        Ok(Entry { path: path.into(), size: o.size.unwrap_or(0), mtime, ..Default::default() })
    }

    fn parent(&self, path: &str) -> Option<String> {
        unix_parent(path)
    }

    fn join(&self, dir: &str, name: &str) -> String {
        unix_join(dir, name)
    }

    fn mkdir(&self, path: &str) -> Result<()> {
        // S3 has no folders. An empty object whose name ends in a slash is the usual stand-in.
        let k = folder_key(path);
        if k.is_empty() {
            return Ok(());
        }
        let i = &self.0;
        send(i.client.put(i.bucket.put_object(Some(&i.creds), &k).sign(VALID)).body("")).map(drop)
    }

    fn remove_file(&self, path: &str) -> Result<()> {
        self.delete(key(path))
    }

    fn remove_empty_dir(&self, path: &str) -> Result<()> {
        self.delete(&folder_key(path))
    }

    fn open_read(&self, path: &str, offset: u64, len: u64) -> Result<Box<dyn Read + Send>> {
        let i = &self.0;
        get_range(i.client.get(i.bucket.get_object(Some(&i.creds), key(path)).sign(VALID)), offset, len, false)
    }

    fn create(&self, path: &str, _: &Entry, parts: usize, _: bool) -> Result<Box<dyn Upload>> {
        let i = &self.0;
        let k = key(path).to_string();
        let id = if parts > 1 {
            let url = i.bucket.create_multipart_upload(Some(&i.creds), &k).sign(VALID);
            let body = send(i.client.post(url).body(""))?.text()?;
            Some(CreateMultipartUpload::parse_response(&body)?.upload_id().to_string())
        } else {
            None
        };
        Ok(Box::new(S3Upload { s3: self.clone(), key: k, id, etags: Mutex::new(vec![String::new(); parts]) }))
    }
}

struct S3Upload {
    s3: S3,
    key: String,
    /// Set for multipart uploads. Small files are sent with a single request.
    id: Option<String>,
    etags: Mutex<Vec<String>>,
}

impl Upload for S3Upload {
    fn write_part(&self, index: usize, _: u64, len: u64, src: &mut dyn Read) -> Result<()> {
        let i = &self.s3.0;
        let url = match &self.id {
            Some(id) => i.bucket.upload_part(Some(&i.creds), &self.key, index as u16 + 1, id).sign(VALID),
            None => i.bucket.put_object(Some(&i.creds), &self.key).sign(VALID),
        };
        let r = send_body(i.client.put(url), len, src)?;
        let tag = r.headers().get("etag").and_then(|v| v.to_str().ok()).unwrap_or_default().to_string();
        if self.id.is_some() && tag.is_empty() {
            return Err(anyhow!("The server did not confirm a part of the upload"));
        }
        self.etags.lock().unwrap()[index] = tag;
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        let Some(id) = &self.id else { return Ok(()) };
        let i = &self.s3.0;
        let etags = self.etags.lock().unwrap().clone();
        let action = i.bucket.complete_multipart_upload(Some(&i.creds), &self.key, id, etags.iter().map(String::as_str));
        let url = action.sign(VALID);
        let body = send(i.client.post(url).body(action.body()).timeout(Duration::from_secs(600)))?.text()?;
        // S3 can answer "200 OK" and still report a failure in the body.
        CompleteMultipartUploadResponse::parse(&body).map_err(|e| anyhow!("The server could not assemble the file: {e}"))?;
        Ok(())
    }

    fn abort(&self) {
        if let Some(id) = &self.id {
            let i = &self.s3.0;
            let _ = send(i.client.delete(i.bucket.abort_multipart_upload(Some(&i.creds), &self.key, id).sign(VALID)));
        }
    }
}
