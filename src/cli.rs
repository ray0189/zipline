//! Command line version, for scripts and scheduled tasks.

use anyhow::{Context, Result, bail};
use std::io::Write;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use zipline::backend::{Entry, Store, local::Local, sftp};
use zipline::engine::{Conflict, Job, Options, find};
use zipline::link;
use zipline::profile::{self, Kind, Profile};
use zipline::{fmt_bytes, fmt_secs};

const HELP: &str = r"zipline-cli - fast parallel file transfer

  zipline-cli copy <from>... <to folder> [options]
  zipline-cli move <from>... <to folder> [options]
  zipline-cli share <folder> [--writable] [--port N] [--bind IP] [--keep-code]
                         let other computers with Zipline connect to this folder

Locations
  C:\folder  \\server\share  /srv/files   local disks and Windows shares
  zipline://host/folder                  a computer that shares a folder with Zipline
  sftp://user@host/folder                also ftp:// ftps:// ftpis:// (implicit TLS)
  dav+https://host/folder                WebDAV
  s3://bucket/folder                     use --endpoint and --region for other providers
  https://host/file.zip                  download only

Passwords, and the code of a shared folder, are read from ZIPLINE_FROM_PASSWORD and
ZIPLINE_TO_PASSWORD. The share command makes up a new code each time, unless ZIPLINE_CODE holds one or
--keep-code says to use the same one always.

Options
  --verify               read every copy back and compare checksums
  --replace | --skip | --keep-both       for existing files (default: replace if newer)
  --workers N            parallel workers (default: automatic)
  --limit MB             speed limit in MB per second
  --key FILE             SSH key file
  --endpoint URL  --region NAME  --access-key ID     for s3://
  --insecure             accept any TLS certificate
  --trust-host           accept the key of an unknown SFTP server and remember it";

#[derive(Default)]
struct Extra {
    key: String,
    endpoint: String,
    region: String,
    access_key: String,
    insecure: bool,
    trust: bool,
}

/// Connect to a location and return it together with the path inside.
fn open(loc: &str, password_var: &str, x: &Extra) -> Result<(Store, String)> {
    let Some((scheme, rest)) = loc.split_once("://") else {
        return Ok((Arc::new(Local::new(None)), loc.into()));
    };
    let password = std::env::var(password_var).unwrap_or_default();
    let mut p = Profile { key_file: x.key.clone(), region: x.region.clone(), accept_any_cert: x.insecure, ..Default::default() };
    let (authority, path) = rest.split_once('/').map(|(a, p)| (a, format!("/{p}"))).unwrap_or((rest, "/".into()));
    let (user, host) = authority.rsplit_once('@').unwrap_or(("", authority));
    p.user = user.into();
    match scheme {
        "zipline" | "sftp" | "ftp" | "ftps" | "ftpis" => {
            p.kind = match scheme {
                "zipline" => Kind::Zipline,
                "sftp" => Kind::Sftp,
                "ftp" => Kind::Ftp,
                "ftps" => Kind::Ftps,
                _ => Kind::FtpsImplicit,
            };
            match host.rsplit_once(':') {
                Some((h, port)) => (p.host, p.port) = (h.into(), port.parse().context("The port is not a number")?),
                None => p.host = host.into(),
            }
        }
        "dav+https" | "dav+http" => {
            p.kind = Kind::WebDav;
            p.host = format!("{}://{host}/", &scheme[4..]);
        }
        "s3" => (p.kind, p.path, p.host, p.user) = (Kind::S3, host.into(), x.endpoint.clone(), x.access_key.clone()),
        "http" | "https" => (p.kind, p.host) = (Kind::Http, format!("{scheme}://{host}{path}")),
        _ => bail!("{scheme}:// is not supported"),
    }
    let store = match p.connect(&password) {
        Err(e) if x.trust && e.is::<sftp::UnknownHost>() => {
            sftp::trust_host(e.downcast_ref().unwrap())?;
            p.connect(&password)?
        }
        r => r?,
    };
    Ok((store, path))
}

fn share(mut args: impl Iterator<Item = String>) -> Result<bool> {
    let mut keep = false;
    let (mut folder, mut writable, mut port, mut bind) = (None, false, link::PORT, IpAddr::from([0, 0, 0, 0]));
    while let Some(a) = args.next() {
        let mut value = || args.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--writable" => writable = true,
            "--keep-code" => keep = true,
            "--port" => port = value()?.parse().context("The port is not a number")?,
            "--bind" => bind = value()?.parse().context("--bind needs an IP address")?,
            o if o.starts_with("--") => bail!("Unknown option {o}"),
            _ => folder = Some(a),
        }
    }
    let folder = folder.context("Say which folder to share")?;
    const SAVED: &str = "share-command";
    let saved = || profile::load_password(SAVED).filter(|c| keep && link::valid_code(c));
    let code = std::env::var("ZIPLINE_CODE").ok().or_else(saved).unwrap_or_else(link::new_code);
    if keep {
        profile::save_password(SAVED, "", &code).context("The code could not be saved")?;
    }
    let s = link::server::Server::start(folder.as_ref(), writable, &code, bind, port)?;
    let ip = if bind.is_unspecified() { link::server::own_address().unwrap_or(bind) } else { bind };
    println!("Sharing {folder} ({})", if writable { "others may add, change and delete files" } else { "read only" });
    println!("Address  zipline://{ip}:{}", s.addr.port());
    println!("Code     {code}");
    println!("Press Ctrl+C to stop.");
    loop {
        std::thread::park();
    }
}

fn run() -> Result<bool> {
    let mut args = std::env::args().skip(1);
    let mut opts = Options::default();
    match args.next().as_deref() {
        Some("copy") => {}
        Some("move") => opts.move_files = true,
        Some("share") => return share(args),
        _ => {
            println!("{HELP}");
            return Ok(true);
        }
    }
    let mut x = Extra::default();
    let mut places = vec![];
    while let Some(a) = args.next() {
        let mut value = || args.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--verify" => opts.verify = true,
            "--replace" => opts.conflict = Conflict::Replace,
            "--skip" => opts.conflict = Conflict::Skip,
            "--keep-both" => opts.conflict = Conflict::KeepBoth,
            "--workers" => opts.workers = value()?.parse()?,
            "--limit" => opts.speed_limit = (value()?.parse::<f64>()? * 1048576.0) as u64,
            "--key" => x.key = value()?,
            "--endpoint" => x.endpoint = value()?,
            "--region" => x.region = value()?,
            "--access-key" => x.access_key = value()?,
            "--insecure" => x.insecure = true,
            "--trust-host" => x.trust = true,
            o if o.starts_with("--") => bail!("Unknown option {o}"),
            _ => places.push(a),
        }
    }
    let to = places.pop().context("Say where to copy to")?;
    if places.is_empty() {
        bail!("Say what to copy and where to");
    }
    let (dst, mut dst_dir) = open(&to, "ZIPLINE_TO_PASSWORD", &x)?;
    if dst.is_local() {
        dst_dir = std::path::absolute(&dst_dir)?.to_string_lossy().into_owned();
    }
    let mut ok = true;
    for from in places {
        let (src, path) = open(&from, "ZIPLINE_FROM_PASSWORD", &x)?;
        let item: Entry = if from.starts_with("http") { src.list("/")?.remove(0) } else { find(&*src, &path)? };
        let items = if item.name.is_empty() { src.list(&path)? } else { vec![item] };
        let job = Job::start(src, items, dst.clone(), dst_dir.clone(), opts)?;
        let c = &job.count;
        while !job.is_finished() {
            print!("\r{:3.0}%  {} of {} files  {}/s   ", job.progress() * 100.0, c.files_done.load(Relaxed), c.files.load(Relaxed), fmt_bytes(job.speed() as u64));
            let _ = std::io::stdout().flush();
            for _ in 0..20 {
                if !job.is_finished() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        let secs = job.elapsed().as_secs_f64().max(0.001);
        println!(
            "\r{} files, {} in {:.2} s ({}/s, {} workers), {} already up to date, {} existing files kept, {} links ignored, {} failed   ",
            c.files_done.load(Relaxed),
            fmt_bytes(c.bytes_done.load(Relaxed)),
            secs,
            fmt_bytes((c.bytes_done.load(Relaxed) as f64 / secs) as u64),
            job.workers(),
            c.same.load(Relaxed),
            c.kept.load(Relaxed),
            c.links.load(Relaxed),
            job.failure_count(),
        );
        if c.resumed.load(Relaxed) > 0 {
            println!("{} of that were already there from an earlier attempt", fmt_bytes(c.resumed.load(Relaxed)));
        }
        if secs > 60.0 {
            println!("took {}", fmt_secs(secs as u64));
        }
        for f in job.failures() {
            eprintln!("failed: {}: {}", f.path, f.reason);
        }
        ok &= job.failure_count() == 0;
    }
    Ok(ok)
}

fn main() {
    match run() {
        Ok(true) => {}
        Ok(false) => std::process::exit(1),
        Err(e) => {
            eprintln!("{e:#}");
            std::process::exit(2);
        }
    }
}
