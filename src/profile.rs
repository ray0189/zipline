//! Saved connections and settings. Passwords are kept in the Windows Credential Manager.

use crate::backend::{Store, ftp, link::Link, http::Http, local, s3::S3, sftp, webdav::WebDav};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;
use windows_sys::Win32::Security::Credentials::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
pub enum Kind {
    /// Another computer that runs Zipline.
    Zipline,
    Sftp,
    Ftp,
    Ftps,
    FtpsImplicit,
    Smb,
    WebDav,
    S3,
    Http,
}

impl Kind {
    pub const ALL: [Kind; 9] = [Kind::Zipline, Kind::Sftp, Kind::Smb, Kind::S3, Kind::WebDav, Kind::Http, Kind::Ftp, Kind::Ftps, Kind::FtpsImplicit];

    pub fn label(self) -> &'static str {
        match self {
            Kind::Zipline => "Another PC with Zipline",
            Kind::Sftp => "SFTP (SSH)",
            Kind::Ftp => "FTP (not encrypted)",
            Kind::Ftps => "FTPS (FTP + TLS)",
            Kind::FtpsImplicit => "FTPS (implicit TLS)",
            Kind::Smb => "Windows share (SMB)",
            Kind::WebDav => "WebDAV / Nextcloud",
            Kind::S3 => "S3 / cloud bucket",
            Kind::Http => "Web link (HTTP)",
        }
    }

    pub fn default_port(self) -> u16 {
        match self {
            Kind::Zipline => crate::link::PORT,
            Kind::Sftp => 22,
            Kind::Ftp | Kind::Ftps => 21,
            Kind::FtpsImplicit => 990,
            _ => 0,
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub kind: Kind,
    /// Host name, share path or web address, depending on `kind`.
    pub host: String,
    /// 0 means the usual port.
    pub port: u16,
    /// User name, or access key for S3.
    pub user: String,
    /// Folder to start in, or bucket for S3.
    pub path: String,
    pub region: String,
    pub key_file: String,
    pub accept_any_cert: bool,
}

impl Default for Profile {
    fn default() -> Self {
        use std::hash::{BuildHasher, RandomState};
        Self {
            id: format!("{:016x}", RandomState::new().hash_one(0)),
            name: String::new(),
            kind: Kind::Sftp,
            host: String::new(),
            port: 0,
            user: String::new(),
            path: String::new(),
            region: String::new(),
            key_file: String::new(),
            accept_any_cert: false,
        }
    }
}

impl Profile {
    pub fn title(&self) -> String {
        if !self.name.is_empty() {
            return self.name.clone();
        }
        match (self.kind, self.path.as_str(), self.host.as_str()) {
            (Kind::S3, b, _) if !b.is_empty() => b.into(),
            (.., h) => h.trim_start_matches("https://").trim_start_matches("http://").into(),
        }
    }

    /// Connect and sign in. Blocks, so call it from a background thread.
    pub fn connect(&self, password: &str) -> Result<Store> {
        let host = self.host.trim();
        let optional_host = self.kind == Kind::S3;
        if host.is_empty() && !optional_host {
            bail!("Enter the address of the server");
        }
        let port = if self.port == 0 { self.kind.default_port() } else { self.port };
        let (user, path, tls) = (self.user.trim(), self.path.trim(), self.accept_any_cert);
        Ok(match self.kind {
            Kind::Zipline => Arc::new(Link::connect(host, port, password)?),
            Kind::Sftp => {
                let login = sftp::Login { host: host.into(), port, user: user.into(), password: password.into(), key_file: self.key_file.trim().into() };
                Arc::new(sftp::Sftp::connect(login, path)?)
            }
            Kind::Ftp | Kind::Ftps | Kind::FtpsImplicit => {
                let mode = match self.kind {
                    Kind::Ftp => ftp::Tls::None,
                    Kind::Ftps => ftp::Tls::Explicit,
                    _ => ftp::Tls::Implicit,
                };
                let login = ftp::Login { host: host.into(), port, user: user.into(), password: password.into(), tls: mode, accept_any_cert: tls };
                Arc::new(ftp::Ftp::connect(login, path)?)
            }
            Kind::Smb => {
                let share = format!(r"\\{}", host.replace('/', "\\").trim_matches('\\'));
                if share[2..].split('\\').count() < 2 {
                    bail!(r"Enter the server and the share, for example \\nas\photos");
                }
                if !user.is_empty() {
                    local::connect_share(&share, user, password)?;
                }
                std::fs::read_dir(&share)?;
                Arc::new(local::Local::new(Some(share)))
            }
            Kind::WebDav => {
                let url = if host.contains("://") { host.into() } else { format!("https://{host}") };
                Arc::new(WebDav::connect(&url, user, password, tls)?)
            }
            Kind::S3 => {
                if path.is_empty() {
                    bail!("Enter the name of the bucket");
                }
                Arc::new(S3::connect(host, self.region.trim(), path, user, password, tls)?)
            }
            Kind::Http => Arc::new(Http::connect(host, user, password, tls)?),
        })
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub connections: Vec<Profile>,
    pub options: crate::engine::Options,
    pub show_hidden: bool,
    /// Last local folder of the left and right side.
    pub folders: [String; 2],
    /// The folder other computers may connect to while sharing is on.
    pub share_folder: String,
    /// More folders that are shared together with the first one.
    pub share_more: Vec<String>,
    pub share_writable: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self { connections: vec![], options: Default::default(), show_hidden: false, folders: Default::default(), share_folder: String::new(), share_more: vec![], share_writable: false }
    }
}

pub fn config_dir() -> PathBuf {
    if let Some(d) = std::env::var_os("ZIPLINE_CONFIG") {
        return d.into();
    }
    PathBuf::from(std::env::var_os("APPDATA").unwrap_or_default()).join("Zipline")
}

impl Settings {
    pub fn load() -> Self {
        std::fs::read(config_dir().join("settings.json")).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let dir = config_dir();
        std::fs::create_dir_all(&dir)?;
        // Written to the side first, so that a crash cannot leave half a file behind.
        let tmp = dir.join("settings.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(self)?)?;
        Ok(std::fs::rename(tmp, dir.join("settings.json"))?)
    }
}

fn target(id: &str) -> Vec<u16> {
    local::wide(format!("Zipline:{id}"))
}

pub fn save_password(id: &str, user: &str, password: &str) -> Result<()> {
    let (mut t, mut u, mut blob) = (target(id), local::wide(user), password.as_bytes().to_vec());
    let cred = CREDENTIALW {
        Type: CRED_TYPE_GENERIC,
        TargetName: t.as_mut_ptr(),
        UserName: u.as_mut_ptr(),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_mut_ptr(),
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        ..Default::default()
    };
    if unsafe { CredWriteW(&cred, 0) } == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

pub fn load_password(id: &str) -> Option<String> {
    let mut cred = std::ptr::null_mut();
    if unsafe { CredReadW(target(id).as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred) } == 0 {
        return None;
    }
    // SAFETY: CredReadW succeeded, so `cred` points to a credential that we free afterwards.
    unsafe {
        let c = &*cred;
        let bytes = if c.CredentialBlobSize == 0 { &[] } else { std::slice::from_raw_parts(c.CredentialBlob, c.CredentialBlobSize as usize) };
        let s = String::from_utf8(bytes.to_vec()).ok();
        CredFree(cred as _);
        s
    }
}

pub fn delete_password(id: &str) {
    unsafe { CredDeleteW(target(id).as_ptr(), CRED_TYPE_GENERIC, 0) };
}
