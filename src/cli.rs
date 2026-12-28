//! Command line version, for scripts and scheduled tasks.

use anyhow::{Context, Result, bail};
use std::io::{IsTerminal, Write};
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;
use zipline::backend::{Entry, Store, local::Local, sftp, unix_join};
use zipline::engine::{Conflict, Job, Options, find};
use zipline::link::{self, discover::{Found, search}};
use zipline::profile::{self, Kind, Profile};
use zipline::{fmt_bytes, fmt_secs};

// The usual macros end the program when nobody reads the output any more, as in `share | head`. Sharing and
// copying must go on.
macro_rules! say { ($($t:tt)*) => {{ let _ = writeln!(std::io::stdout(), $($t)*); }}; }
macro_rules! show { ($($t:tt)*) => {{ let _ = write!(std::io::stdout(), $($t)*); }}; }
macro_rules! complain { ($($t:tt)*) => {{ let _ = writeln!(std::io::stderr(), $($t)*); }}; }

const HELP: &str = r"zipline-cli - fast parallel file transfer

  zipline-cli copy <from>... <to folder> [options]
  zipline-cli move <from>... <to folder> [options]
  zipline-cli share <folder>... [--writable] [--port N] [--bind IP] [--keep-code]
                         let other computers with Zipline connect to these folders

  zipline-cli find       show computers in this network that share something
  zipline-cli add <name> [address] [options]
                         remember another computer or server, and its code or password.
                         Without an address, looks for the computer in this network
  zipline-cli ls <place> show what is in a folder
  zipline-cli places     show everything that is remembered
  zipline-cli forget <name>

  Example:  zipline-cli add nas zipline://192.168.1.20
            zipline-cli ls nas:
            zipline-cli copy photos nas:/backup

Locations
  name:/folder                           something remembered with add, or saved in the app
  C:\folder  \\server\share  /srv/files   local disks and Windows shares
  zipline://host/folder                  a computer that shares a folder with Zipline
  sftp://user@host/folder                also ftp:// ftps:// ftpis:// (implicit TLS)
  dav+https://host/folder                WebDAV
  s3://bucket/folder                     use --endpoint and --region for other providers
  https://host/file.zip                  download only

Zipline asks for passwords and codes that it does not know. Scripts can put them into
ZIPLINE_FROM_PASSWORD (also for add and ls) and ZIPLINE_TO_PASSWORD. The share command makes up a new code each time, unless ZIPLINE_CODE holds one or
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

/// Ask on the terminal, or read a line when the input comes from somewhere else.
fn ask(what: &str) -> Result<String> {
    if std::io::stdin().is_terminal() {
        return Ok(rpassword::prompt_password(format!("{what}: "))?.trim().into());
    }
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line.trim().into())
}

fn needs_password(p: &Profile) -> bool {
    match p.kind {
        Kind::Zipline => true,
        Kind::Http | Kind::Smb => false,
        // A key file or the agent of the system may be enough.
        Kind::Sftp => p.key_file.is_empty(),
        _ => !p.user.is_empty(),
    }
}

fn question(p: &Profile) -> String {
    match p.kind {
        Kind::Zipline => format!("Code of {}", p.host),
        _ => format!("Password for {}", p.title()),
    }
}

/// Split an address such as `sftp://user@host/folder` into what is needed to connect, and the folder.
fn parse(loc: &str, x: &Extra) -> Result<(Profile, String)> {
    let (scheme, rest) = loc.split_once("://").with_context(|| format!("{loc} is not an address. Example: zipline://192.168.1.20"))?;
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
    Ok((p, path))
}

fn connect(p: &Profile, password: &str, x: &Extra) -> Result<Store> {
    match p.connect(password) {
        Err(e) if x.trust && e.is::<sftp::UnknownHost>() => {
            sftp::trust_host(e.downcast_ref().unwrap())?;
            p.connect(password)
        }
        r => r,
    }
}

/// A place by its name. The app and this program share them.
fn remembered(name: &str) -> Result<Option<Profile>> {
    Ok(profile::load_connections()?.into_iter().find(|p| p.title().eq_ignore_ascii_case(name)))
}

/// Connect to a location and return it together with the path inside.
fn open(loc: &str, password_var: &str, x: &Extra) -> Result<(Store, String)> {
    let given = std::env::var(password_var).ok();
    if loc.contains("://") {
        let (p, path) = parse(loc, x)?;
        let password = match given {
            Some(p) => p,
            None if needs_password(&p) => ask(&question(&p))?,
            None => String::new(),
        };
        return Ok((connect(&p, &password, x)?, path));
    }
    // One letter is a drive. A file that really has such a name wins.
    if let Some((name, path)) = loc.split_once(':')
        && name.len() > 1
        && !name.contains(['/', '\\'])
        && !std::path::Path::new(loc).exists()
    {
        let p = remembered(name)?.with_context(|| format!("Nothing is remembered as {name}. See: zipline-cli places"))?;
        let password = match given.or_else(|| profile::load_password(&p.id)) {
            Some(p) => p,
            None if needs_password(&p) => ask(&question(&p))?,
            None => String::new(),
        };
        let store = connect(&p, &password, x).with_context(|| format!("Could not connect to {name}"))?;
        let path = match path {
            "" => store.home(),
            p if p.starts_with('/') || store.is_local() => p.into(),
            p => unix_join(&store.home(), p),
        };
        return Ok((store, path));
    }
    Ok((Arc::new(Local::new(None)), loc.into()))
}

fn add(name: &str, address: Option<&str>, x: &Extra) -> Result<()> {
    if name.len() < 2 || name.contains([':', '/', '\\']) || name.starts_with('-') {
        bail!("Choose a name with at least two characters and without : / \\");
    }
    let address = match address {
        Some(a) => a.into(),
        None => {
            let all = search();
            match (all.iter().find(|f| f.name.eq_ignore_ascii_case(name)), &all[..]) {
                (Some(f), _) | (None, [f]) => {
                    say!("Found {} at {}", f.name, f.address);
                    format!("zipline://{}:{}", f.address, f.port)
                }
                (None, []) => bail!("No computer was found that shares something. Start sharing there, or give its address: zipline-cli add {name} zipline://ADDRESS"),
                _ => {
                    show_found(&all);
                    bail!("Say which one: zipline-cli add {name} zipline://ADDRESS")
                }
            }
        }
    };
    let (mut p, path) = parse(&address, x)?;
    match p.kind {
        Kind::Sftp | Kind::Ftp | Kind::Ftps | Kind::FtpsImplicit if path != "/" => p.path = path,
        Kind::WebDav => p.host.push_str(&path[1..]),
        Kind::Http => {}
        _ if path != "/" => bail!("Leave out the folder. It can be given later, as in {name}:{path}"),
        _ => {}
    }
    p.name = name.into();
    let password = match std::env::var("ZIPLINE_FROM_PASSWORD") {
        Ok(p) => p,
        Err(_) if needs_password(&p) => ask(&question(&p))?,
        Err(_) => String::new(),
    };
    // Only what works is worth remembering.
    let store = connect(&p, &password, x)?;
    store.list(&store.home())?;
    if !password.is_empty() {
        profile::save_password(&p.id, &p.user, &password).context("The password could not be saved")?;
    }
    // The same name again replaces the old one.
    let mut old: Vec<String> = vec![];
    profile::change_connections(|all| {
        old = all.extract_if(.., |o| o.title().eq_ignore_ascii_case(name)).map(|o| o.id).collect();
        all.push(p);
    })?;
    old.iter().for_each(|id| profile::delete_password(id));
    say!("Connected. From now on, use it as {name}:  for example: zipline-cli ls {name}:");
    Ok(())
}

fn forget(name: &str) -> Result<()> {
    let mut gone: Vec<String> = vec![];
    profile::change_connections(|all| gone = all.extract_if(.., |o| o.title().eq_ignore_ascii_case(name)).map(|o| o.id).collect())?;
    if gone.is_empty() {
        bail!("Nothing is remembered as {name}. See: zipline-cli places");
    }
    gone.iter().for_each(|id| profile::delete_password(id));
    say!("{name} is forgotten.");
    Ok(())
}

fn show_found(all: &[Found]) {
    for f in all {
        say!("{:<20} zipline://{}:{}  ({})", f.name, f.address, f.port, if f.windows { "Windows" } else { "Linux" });
    }
}

fn find_computers() {
    let all = search();
    if all.is_empty() {
        say!("No computer in this network shares something with Zipline right now.");
        say!("If one should, allow port {} (TCP and UDP) in its firewall.", link::PORT);
    }
    show_found(&all);
}

fn places() -> Result<()> {
    let all = profile::load_connections()?;
    if all.is_empty() {
        say!("Nothing yet. Example: zipline-cli add nas zipline://192.168.1.20");
    }
    for p in all {
        let port = if p.port == 0 { String::new() } else { format!(":{}", p.port) };
        say!("{:<20} {}{port}  ({})", format!("{}:", p.title()), p.host, p.kind.label());
    }
    Ok(())
}

fn list(loc: &str, x: &Extra) -> Result<()> {
    let (store, mut path) = open(loc, "ZIPLINE_FROM_PASSWORD", x)?;
    if store.is_local() {
        path = std::path::absolute(&path)?.to_string_lossy().into_owned();
    }
    let mut l = store.list(&path)?;
    l.sort_by_key(|e| (!e.is_dir, e.name.to_lowercase()));
    let mut out = std::io::stdout().lock();
    for e in &l {
        // Names from other computers must not be able to control the terminal.
        let name: String = e.name.chars().map(|c| if c.is_control() { '?' } else { c }).collect();
        let size = if e.is_dir { "folder".into() } else if e.size_unknown { "?".into() } else { fmt_bytes(e.size) };
        let date = e.mtime.and_then(|t| time::OffsetDateTime::from_unix_timestamp(t).ok());
        let date = date.map(|d| format!("{} {:02}:{:02}", d.date(), d.hour(), d.minute())).unwrap_or_default();
        // The reader may stop early, as `head` does.
        if writeln!(out, "{size:>10}  {date:<16}  {name}{}", if e.is_dir { "/" } else { "" }).is_err() {
            return Ok(());
        }
    }
    let _ = writeln!(out, "{} items, times in UTC", l.len());
    Ok(())
}

fn share(mut args: impl Iterator<Item = String>) -> Result<bool> {
    let mut keep = false;
    let (mut folders, mut writable, mut port, mut bind) = (vec![], false, link::PORT, IpAddr::from([0, 0, 0, 0]));
    while let Some(a) = args.next() {
        let mut value = || args.next().with_context(|| format!("{a} needs a value"));
        match a.as_str() {
            "--writable" => writable = true,
            "--keep-code" => keep = true,
            "--port" => port = value()?.parse().context("The port is not a number")?,
            "--bind" => bind = value()?.parse().context("--bind needs an IP address")?,
            o if o.starts_with("--") => bail!("Unknown option {o}"),
            _ => folders.push(PathBuf::from(a)),
        }
    }
    if folders.is_empty() {
        bail!("Say which folder to share");
    }
    const SAVED: &str = "share-command";
    let saved = || profile::load_password(SAVED).filter(|c| keep && link::valid_code(c));
    let code = std::env::var("ZIPLINE_CODE").ok().or_else(saved).unwrap_or_else(link::new_code);
    if keep {
        profile::save_password(SAVED, "", &code).context("The code could not be saved")?;
    }
    let s = link::server::Server::start_many(&folders, writable, &code, bind, port)?;
    let ip = if bind.is_unspecified() { link::server::own_address().unwrap_or(bind) } else { bind };
    let names: Vec<_> = folders.iter().map(|f| f.display().to_string()).collect();
    say!("Sharing {} ({})", names.join(", "), if writable { "others may add, change and delete files" } else { "read only" });
    say!("Address  zipline://{ip}:{}", s.addr.port());
    say!("Code     {code}");
    say!("Press Ctrl+C to stop.");
    loop {
        std::thread::park();
    }
}

fn run() -> Result<bool> {
    let mut args = std::env::args().skip(1);
    let mut opts = Options::default();
    let command = args.next();
    match command.as_deref() {
        Some("copy") => {}
        Some("move") => opts.move_files = true,
        Some("share") => return share(args),
        Some("find" | "add" | "ls" | "places" | "forget") => {}
        _ => {
            say!("{HELP}");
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
    let words: Vec<&str> = places.iter().map(String::as_str).collect();
    match (command.as_deref(), &words[..]) {
        (Some("add"), [name]) => return add(name, None, &x).map(|_| true),
        (Some("add"), [name, address]) => return add(name, Some(address), &x).map(|_| true),
        (Some("find"), []) => {
            find_computers();
            return Ok(true);
        }
        (Some("ls"), [place]) => return list(place, &x).map(|_| true),
        (Some("forget"), [name]) => return forget(name).map(|_| true),
        (Some("places"), []) => return self::places().map(|_| true),
        (Some("add"), _) => bail!("Say a name and an address. Example: zipline-cli add nas zipline://192.168.1.20"),
        (Some("ls" | "forget"), _) => bail!("Say which one. See: zipline-cli places"),
        (Some("find"), _) => bail!("find needs nothing else"),
        (Some("places"), _) => bail!("places needs nothing else"),
        _ => {}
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
            show!("\r{:3.0}%  {} of {} files  {}/s   ", job.progress() * 100.0, c.files_done.load(Relaxed), c.files.load(Relaxed), fmt_bytes(job.speed() as u64));
            let _ = std::io::stdout().flush();
            for _ in 0..20 {
                if !job.is_finished() {
                    std::thread::sleep(Duration::from_millis(10));
                }
            }
        }
        let secs = job.elapsed().as_secs_f64().max(0.001);
        say!(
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
            say!("{} of that were already there from an earlier attempt", fmt_bytes(c.resumed.load(Relaxed)));
        }
        if secs > 60.0 {
            say!("took {}", fmt_secs(secs as u64));
        }
        for f in job.failures() {
            complain!("failed: {}: {}", f.path, f.reason);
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
            complain!("{e:#}");
            std::process::exit(2);
        }
    }
}
