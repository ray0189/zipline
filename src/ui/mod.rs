//! The desktop interface.

mod address;
mod clipboard;
mod columns;
mod dialogs;
mod files;
mod places;
mod preview;
#[cfg(test)]
mod tests;
pub mod theme;
mod transfers;

use address::AddressBar;
use clipboard::Clipboard;
use dialogs::{Answer, ConnectionForm, Dialog, Dropped, Sharing};
use eframe::egui::*;
use egui_phosphor::regular as icon;
use columns::{Columns, Side};
use preview::Preview;
use files::{Can, Counter, FileList, Sort, count};
use zipline::link::discover::Finder;
use places::{Nearby, Place, kind_icon};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};
use theme::*;
use transfers::Card;
use zipline::backend::{Entry, Store, is_permanent, local::Local, sftp};
use zipline::delete::{Deletion, can_recycle};
use zipline::engine::{self, Conflict};
use zipline::link::{self, server::{Server, own_address}};
use zipline::profile::{self, Kind, Profile, Settings};
use zipline::search::Search;

pub enum Action {
    /// A folder of this computer. Empty is the list of drives.
    Local(String),
    /// A folder in the place that is open.
    Open(String),
    OpenFile(String),
    /// Show where a search result is.
    Location(String),
    /// Something typed into the address bar.
    Go(String),
    Back,
    Forward,
    Up,
    Refresh,
    /// Connect, with a password that was just typed or the saved one.
    Connect(Profile, Option<String>),
    Edit(Profile),
    Remove(String),
    NewFolder,
    Rename,
    Delete { forever: bool },
    CopyPath,
    Properties,
    SelectAll,
    /// Show or hide the quick preview.
    Preview,
    /// Folders side by side, or one list.
    Columns(bool),
    Copy,
    Cut,
    Paste,
    ClearClipboard,
    StopSearch,
}

/// A folder that was open, for going back to it.
#[derive(Clone)]
struct Location {
    /// `None` is this computer.
    conn: Option<Profile>,
    dir: String,
    /// How far the list was scrolled.
    offset: f32,
}

impl Location {
    fn is_same(&self, other: &Location) -> bool {
        self.dir == other.dir && self.conn.as_ref().map(|c| &c.id) == other.conn.as_ref().map(|c| &c.id)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Step {
    New,
    /// Back or forward to an entry of the history.
    History(usize),
    /// The same folder again.
    Refresh,
}

/// Result of listing a folder in the background.
struct Listing {
    store: Store,
    conn: Option<Profile>,
    dir: String,
    entries: Vec<Entry>,
    /// The connection has just been made, as opposed to used again.
    fresh: bool,
    step: Step,
}

struct Failed {
    error: anyhow::Error,
    /// Set if connecting failed, as opposed to opening a folder.
    conn: Option<(Profile, String)>,
}

enum Change {
    /// Add a connection, or replace the one with the same id.
    Put(Profile),
    Remove(String),
}

struct Results {
    search: Search,
    list: FileList,
}

/// Name of the saved code for sharing this computer.
const SHARE: &str = "share";
/// Searching starts when nothing was typed for this long.
const PAUSE: Duration = Duration::from_millis(250);

pub struct App {
    ctx: Context,
    settings: Settings,

    /// The open folder. There is no store until the first one has loaded.
    store: Option<Store>,
    conn: Option<Profile>,
    dir: String,
    files: FileList,
    error: Option<String>,
    loading: Option<Receiver<Result<Listing, Failed>>>,
    /// Another folder is being opened, as opposed to the same one again.
    opening: bool,
    /// Paths to select once the folder has loaded.
    select_next: Vec<String>,
    history: Vec<Location>,
    position: usize,

    address: AddressBar,
    query: String,
    typed_at: Option<Instant>,
    results: Option<Results>,

    clipboard: Option<Clipboard>,
    /// Ctrl+V has been handled when it was pressed, so letting go of it means nothing.
    pasted: bool,

    columns: Columns,
    /// What is shown for the selected file.
    preview: Option<Preview>,
    quick_look: bool,
    look_counter: Counter,
    /// Select the first entry of the folder that is being opened.
    enter: bool,
    quick: Vec<Place>,
    drives: Vec<Entry>,
    new_drives: Option<Receiver<Vec<Entry>>>,
    /// Computers that share a folder on the local network.
    nearby: Vec<Nearby>,
    /// Searches for them. Tests do without.
    finder: Option<Finder>,
    /// When the saved connections were last read.
    looked: Instant,

    /// Open connections by profile id.
    stores: HashMap<String, Store>,
    passwords: HashMap<String, String>,
    cards: Vec<Card>,
    dialog: Option<Dialog>,
    /// Whether the open folder has a Recycle Bin.
    recycle: Option<(String, bool)>,
    /// The new path of something that is being renamed.
    renaming: Option<Receiver<anyhow::Result<String>>>,
    /// Something to tell, and whether it is a problem.
    notice: Option<(String, bool)>,
    /// Set while a folder is shared, together with its code.
    server: Option<(Server, String)>,
    /// The folders that `server` really shares.
    shared: Vec<String>,
    quitting: bool,
}

fn search_id() -> Id {
    Id::unique("search")
}

impl App {
    pub fn new(ctx: Context) -> Self {
        let mut app = Self::with_settings(ctx.clone(), Settings::load());
        app.finder = Some(Finder::start(move || ctx.request_repaint()));
        app
    }

    fn with_settings(ctx: Context, mut settings: Settings) -> Self {
        // Moving is decided by Cut and Paste now. Earlier versions had a switch for it.
        settings.options.move_files = false;
        let last = settings.folders[0].clone();
        // Network folders can take long to answer when the server is off, so do not start there.
        let ok = !last.is_empty() && !last.starts_with(r"\\") && std::path::Path::new(&last).is_dir();
        let dir = if ok { last } else { places::home() };
        let mut app = Self {
            ctx,
            store: None,
            conn: None,
            dir: String::new(),
            files: FileList::new(vec![], (Sort::Name, true), settings.show_hidden, false),
            error: None,
            loading: None,
            opening: false,
            select_next: vec![],
            history: vec![],
            position: 0,
            address: AddressBar::default(),
            query: String::new(),
            typed_at: None,
            results: None,
            clipboard: None,
            pasted: false,
            columns: Columns::default(),
            preview: None,
            quick_look: false,
            look_counter: Counter::default(),
            enter: false,
            quick: places::quick_places(),
            drives: vec![],
            new_drives: None,
            nearby: vec![],
            finder: None,
            looked: Instant::now(),
            stores: HashMap::new(),
            passwords: HashMap::new(),
            cards: vec![],
            dialog: None,
            recycle: None,
            renaming: None,
            notice: None,
            server: None,
            shared: vec![],
            quitting: false,
            settings,
        };
        app.find_drives();
        app.load(Arc::new(Local::new(None)), None, dir, Step::New);
        app
    }

    /// Look for drives in the background, since a sleeping or missing one can take a while.
    fn find_drives(&mut self) {
        let (tx, rx) = channel();
        self.new_drives = Some(rx);
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let _ = tx.send(zipline::backend::Backend::list(&Local::new(None), "").unwrap_or_default());
            ctx.request_repaint();
        });
    }

    /// List a folder in the background.
    fn load(&mut self, store: Store, conn: Option<Profile>, dir: String, step: Step) {
        let (tx, rx) = channel();
        self.loading = Some(rx);
        self.opening = step != Step::Refresh;
        self.error = None;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            // An idle connection may have been closed by the server. The second try makes a new one.
            let listed = match store.list(&dir) {
                Err(e) if conn.is_some() && !is_permanent(&e) => store.list(&dir),
                r => r,
            };
            let r = match listed {
                Ok(entries) => Ok(Listing { store, conn, dir, entries, fresh: false, step }),
                Err(error) => Err(Failed { error, conn: None }),
            };
            let _ = tx.send(r);
            ctx.request_repaint();
        });
    }

    /// Connect and open `dir`, or the folder the server starts with.
    fn connect(&mut self, p: Profile, password: String, dir: Option<String>, step: Step) {
        let (tx, rx) = channel();
        self.loading = Some(rx);
        self.opening = true;
        self.error = None;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let r = p.connect(&password).and_then(|store| {
                let dir = dir.unwrap_or_else(|| store.home());
                let entries = store.list(&dir)?;
                Ok(Listing { store, conn: Some(p.clone()), dir, entries, fresh: true, step })
            });
            let _ = tx.send(r.map_err(|error| Failed { error, conn: Some((p, password)) }));
            ctx.request_repaint();
        });
    }

    fn password(&self, id: &str) -> String {
        self.passwords.get(id).cloned().or_else(|| profile::load_password(id)).unwrap_or_default()
    }

    /// Open a folder anywhere, with the connection that is there or a new one.
    fn go(&mut self, conn: Option<Profile>, dir: Option<String>, step: Step) {
        self.stop_search();
        self.notice = None;
        self.select_next.clear();
        let Some(conn) = conn else { return self.load(Arc::new(Local::new(None)), None, dir.unwrap_or_default(), step) };
        // It may have been edited since.
        let conn = self.settings.connections.iter().find(|c| c.id == conn.id).cloned().unwrap_or(conn);
        match self.stores.get(&conn.id).cloned() {
            Some(store) => {
                let dir = dir.unwrap_or_else(|| store.home());
                self.load(store, Some(conn), dir, step);
            }
            None => {
                let password = self.password(&conn.id);
                self.connect(conn, password, dir, step);
            }
        }
    }

    fn receive(&mut self) {
        if let Some(d) = self.new_drives.as_ref().and_then(|rx| rx.try_recv().ok()) {
            self.new_drives = None;
            self.drives = d;
        }
        let Some(result) = self.loading.as_ref().and_then(|rx| rx.try_recv().ok()) else { return };
        self.loading = None;
        self.opening = false;
        match result {
            Ok(l) => {
                if let Some(c) = l.conn.as_ref().filter(|_| l.fresh) {
                    self.stores.insert(c.id.clone(), l.store.clone());
                    // Copied items may still hold on to this connection as it was before a change.
                    if let Some(clip) = self.clipboard.as_mut().filter(|clip| clip.conn.as_ref() == Some(&c.id) && clip.store.id() == l.store.id()) {
                        clip.store = l.store.clone();
                    }
                }
                if l.conn.is_none() {
                    self.settings.folders[0] = l.dir.clone();
                }
                self.show_listing(l);
            }
            Err(Failed { error, conn: Some((profile, password)) }) => {
                if let Some(host) = error.downcast_ref::<sftp::UnknownHost>() {
                    self.dialog = Some(Dialog::Trust { host: host.clone(), profile, password });
                } else {
                    // Straight back to the form, since that is where most problems are fixed.
                    self.edit_connection(profile, password, Some(format!("{error:#}")));
                }
            }
            Err(Failed { error, conn: None }) => {
                // The other PC has a new code now, so ask for it.
                if let Some(p) = self.conn.clone().filter(|p| p.kind == Kind::Zipline)
                    && error.to_string().starts_with(link::WRONG_CODE)
                {
                    self.stores.remove(&p.id);
                    return self.edit_connection(p, String::new(), Some(format!("{error:#}")));
                }
                let denied = error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == ErrorKind::PermissionDenied);
                self.error = Some(if denied { "You do not have permission to open this folder".into() } else { format!("{error:#}") });
                self.select_next.clear();
            }
        }
    }

    fn show_listing(&mut self, l: Listing) {
        let here = Location { conn: l.conn.clone(), dir: l.dir.clone(), offset: 0.0 };
        let before = Location { conn: self.conn.clone(), dir: self.dir.clone(), offset: self.files.offset };
        let stays = self.store.is_some() && here.is_same(&before);
        // After going up, the folder one came from is selected.
        let came_up = before.conn.as_ref().map(|c| &c.id) == here.conn.as_ref().map(|c| &c.id) && l.store.parent(&before.dir).as_ref() == Some(&l.dir);
        let mut offset = None;
        match l.step {
            Step::History(i) if self.history.get(i).is_some_and(|h| h.is_same(&here)) => {
                offset = Some(self.history[i].offset);
                self.position = i;
            }
            _ if stays => {}
            _ => {
                self.history.truncate(self.position + 1);
                self.history.push(here);
                self.position = self.history.len() - 1;
            }
        }
        if l.dir.is_empty() && l.conn.is_none() {
            self.drives = l.entries.clone();
        }
        let has_store = self.store.is_some();
        self.store = Some(l.store);
        self.conn = l.conn;
        self.dir = l.dir;
        self.error = None;
        if stays {
            self.columns.clear();
            self.files.refresh(l.entries);
        } else {
            let new = FileList::new(l.entries, self.files.sort, self.settings.show_hidden, false);
            let mut old = std::mem::replace(&mut self.files, new);
            if before.conn.as_ref().map(|c| &c.id) != self.conn.as_ref().map(|c| &c.id) {
                self.columns.clear();
            } else if self.settings.columns && has_store {
                old.counter = Default::default();
                old.scroll_to(old.offset);
                self.columns.keep(before.dir.clone(), old);
                offset = offset.or(self.columns.take_offset(&self.dir));
            }
            // Something was typed into the search box while the folder was loading.
            self.results = None;
            if !self.query.trim().is_empty() {
                self.typed_at = Some(Instant::now());
            }
        }
        if !self.select_next.is_empty() {
            self.files.select_paths(&std::mem::take(&mut self.select_next), offset.is_none());
        } else if came_up && !stays {
            self.files.select_paths(&[before.dir], offset.is_none());
        }
        if let Some(y) = offset {
            self.files.scroll_to(y);
        }
        if std::mem::take(&mut self.enter) && !self.files.has_selection() {
            self.files.key(Key::Home, false);
        }
        // A web link has exactly one file, so there is nothing to choose.
        if self.conn.as_ref().is_some_and(|c| c.kind == Kind::Http) {
            self.files.select_all();
        }
    }

    /// The list that is on screen.
    fn list(&mut self) -> &mut FileList {
        match &mut self.results {
            Some(r) => &mut r.list,
            None => &mut self.files,
        }
    }

    fn place(&self) -> String {
        self.conn.as_ref().map(|c| c.title()).unwrap_or("This PC".into())
    }

    fn parent(&self, dir: &str) -> Option<String> {
        let store = self.store.as_ref()?;
        // A Windows share ends at its own top, not at the drives of this computer.
        let top = self.conn.is_some() && store.is_local() && dir.trim_end_matches('\\').eq_ignore_ascii_case(store.home().trim_end_matches('\\'));
        store.parent(dir).filter(|_| !top)
    }

    /// Names and paths of all folders from the top to `dir`.
    fn crumbs(&self) -> Vec<(String, String)> {
        let mut v = vec![];
        let mut at = Some(self.dir.clone());
        while let Some(dir) = at {
            at = self.parent(&dir).filter(|p| *p != dir);
            let last = dir.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().unwrap_or_default().to_string();
            v.push((if at.is_none() || last.is_empty() { self.place() } else { last }, dir));
        }
        v.reverse();
        v
    }

    fn folder_name(&self) -> String {
        self.crumbs().pop().map(|c| c.0).unwrap_or_default()
    }

    /// Why nothing can be put into the open folder, if that is so.
    /// Nobody wants to wait for a whole drive, and web pages do not say how much they hold.
    fn countable(&self) -> bool {
        self.conn.as_ref().map_or(!self.dir.is_empty(), |c| c.kind != Kind::Http)
    }

    /// Why nothing can be renamed or deleted here.
    fn no_change(&self) -> Option<&'static str> {
        if self.opening || self.store.is_none() {
            Some("The folder is still being opened. Try again in a moment.")
        } else if self.conn.as_ref().is_some_and(|c| c.kind == Kind::Http) {
            Some("Nothing can be changed behind a web link.")
        } else if self.conn.is_none() && self.dir.is_empty() {
            Some("Drives cannot be renamed or deleted here.")
        } else {
            None
        }
    }

    fn no_target(&self) -> Option<&'static str> {
        if self.opening || self.store.is_none() {
            Some("The folder is still being opened. Try again in a moment.")
        } else if self.results.is_some() {
            Some("These are search results. Close the search or open a folder first.")
        } else if self.conn.as_ref().is_some_and(|c| c.kind == Kind::Http) {
            Some("Files can only be copied from a web link, not to it. Open a folder first.")
        } else if self.conn.is_none() && self.dir.is_empty() {
            Some("Open a drive or a folder first. Files cannot be put next to the drives.")
        } else {
            None
        }
    }

    fn edit_connection(&mut self, p: Profile, password: String, error: Option<String>) {
        let is_new = !self.settings.connections.iter().any(|c| c.id == p.id);
        self.dialog = Some(Dialog::Connection(Box::new(ConnectionForm::new(p, password, is_new, error))));
    }

    fn refresh(&mut self) {
        if let Some(store) = self.store.clone() {
            self.load(store, self.conn.clone(), self.dir.clone(), Step::Refresh);
        }
    }

    fn act(&mut self, a: Action) {
        match a {
            Action::Local(dir) => self.go(None, Some(dir), Step::New),
            Action::Open(dir) => {
                if let Some(store) = self.store.clone() {
                    self.stop_search();
                    self.notice = None;
                    self.select_next.clear();
                    self.load(store, self.conn.clone(), dir, Step::New);
                }
            }
            Action::OpenFile(path) => match &self.store {
                Some(s) if s.is_local() => {
                    if let Err(e) = zipline::os::open_file(path.as_ref()) {
                        self.notice = Some((format!("{e}"), true));
                    }
                }
                _ => self.notice = Some(("This file is on another computer. Press Space for a preview, or copy it to this one to open it.".into(), false)),
            },
            Action::Rename => match (self.no_change(), self.list().chosen().as_slice(), self.store.clone()) {
                (Some(why), ..) => self.notice = Some((why.into(), false)),
                (_, [one], Some(store)) => self.dialog = Some(Dialog::Rename { entry: one.clone(), store, name: one.name.clone() }),
                _ => {}
            },
            Action::Delete { forever } => {
                let items = self.list().chosen();
                match (self.no_change(), self.store.clone()) {
                    (Some(why), _) => self.notice = Some((why.into(), false)),
                    (None, Some(store)) if !items.is_empty() => {
                        let recycle = !forever && can_recycle(&store, &items[0].path);
                        self.dialog = Some(Dialog::Delete { items, store, recycle });
                    }
                    _ => {}
                }
            }
            Action::Preview => self.quick_look = !self.quick_look && self.list().single().is_some(),
            Action::Columns(on) => {
                self.settings.columns = on;
                self.save();
            }
            Action::CopyPath => {
                let l: Vec<String> = self.list().chosen().into_iter().map(|e| e.path).collect();
                if !l.is_empty() {
                    self.ctx.copy_text(l.join("\n"));
                }
            }
            Action::Properties => {
                if let [one] = self.list().chosen().as_slice() {
                    let store = self.store.clone().filter(|_| self.countable());
                    self.dialog = Some(Dialog::Properties { entry: one.clone(), store, counter: Default::default() });
                }
            }
            Action::Location(path) => {
                if let Some(dir) = self.store.as_ref().and_then(|s| s.parent(&path)) {
                    self.act(Action::Open(dir));
                    self.select_next = vec![path];
                }
            }
            Action::Go(text) => {
                let lower = text.to_ascii_lowercase();
                // A folder of this computer, typed while a server is open.
                let here = self.conn.is_none();
                let is_drive = cfg!(windows) && !self.store.as_ref().is_some_and(|s| s.is_local()) && matches!(text.as_bytes(), [d, b':', ..] if d.is_ascii_alphabetic());
                if lower.starts_with("http://") || lower.starts_with("https://") {
                    let p = Profile { kind: Kind::Http, host: text, ..Default::default() };
                    self.go(Some(p), None, Step::New);
                } else if here || is_drive {
                    // `C:` alone would mean the current folder of that drive.
                    let dir = if text.len() == 2 && text.ends_with(':') { format!("{text}\\") } else { text.trim_matches('"').to_string() };
                    let dir = if dir.is_empty() { dir } else { std::path::absolute(&dir).map(|p| p.to_string_lossy().into_owned()).unwrap_or(dir) };
                    self.act(Action::Local(dir));
                } else {
                    self.act(Action::Open(if text.is_empty() { "/".into() } else { text }));
                }
            }
            Action::Back if self.results.is_some() => self.stop_search(),
            Action::Back if self.position > 0 => self.step_to(self.position - 1),
            Action::Forward if self.position + 1 < self.history.len() => self.step_to(self.position + 1),
            Action::Back | Action::Forward => {}
            Action::Up => {
                if let Some(dir) = self.parent(&self.dir) {
                    self.act(Action::Open(dir));
                }
            }
            Action::Refresh => {
                self.find_drives();
                if self.results.is_some() {
                    self.start_search();
                }
                if !self.opening {
                    self.refresh();
                }
            }
            Action::Connect(p, None) => self.go(Some(p), None, Step::New),
            Action::Connect(p, Some(password)) => {
                self.stop_search();
                self.connect(p, password, None, Step::New);
            }
            Action::Edit(p) => {
                let password = self.password(&p.id);
                self.edit_connection(p, password, None);
            }
            Action::Remove(id) => self.answer(Answer::Delete(id)),
            Action::NewFolder => match self.no_target() {
                Some(why) => self.notice = Some((why.into(), false)),
                None => self.dialog = Some(Dialog::NewFolder { name: String::new() }),
            },
            Action::SelectAll => self.list().select_all(),
            Action::Copy => self.take(false),
            Action::Cut => self.take(true),
            Action::Paste => self.paste(),
            Action::ClearClipboard => self.clipboard = None,
            Action::StopSearch => self.stop_search(),
        }
    }

    fn step_to(&mut self, i: usize) {
        if let Some(h) = self.history.get_mut(self.position) {
            h.offset = self.files.offset;
        }
        let to = self.history[i].clone();
        self.go(to.conn, Some(to.dir), Step::History(i));
    }

    /// Remember the selected items for pasting.
    fn take(&mut self, cut: bool) {
        let items = self.list().chosen();
        let Some(store) = self.store.clone() else { return };
        if items.is_empty() {
            self.notice = Some(("Select files or folders first. Hold Ctrl or Shift to select several.".into(), false));
            return;
        }
        if cut && self.conn.as_ref().is_some_and(|c| c.kind == Kind::Http) {
            self.notice = Some(("A file behind a web link cannot be moved. Use Copy instead.".into(), false));
            return;
        }
        if cut && self.conn.is_none() && self.dir.is_empty() && self.results.is_none() {
            self.notice = Some(("Drives cannot be moved. Use Copy instead.".into(), false));
            return;
        }
        // Ctrl+V only reaches this window while there is text on the clipboard of the system.
        let paths: Vec<&str> = items.iter().take(1000).map(|e| e.path.as_str()).collect();
        self.ctx.copy_text(paths.join("\r\n"));
        self.notice = None;
        self.clipboard = Some(Clipboard { store, items, cut, place: self.place(), conn: self.conn.as_ref().map(|c| c.id.clone()) });
    }

    fn paste(&mut self) {
        let Some(clip) = &self.clipboard else {
            self.notice = Some(("Nothing to paste yet. Select files here in Zipline and press Copy, then open the folder where they should go.".into(), false));
            return;
        };
        if let Some(why) = self.no_target() {
            self.notice = Some((why.into(), false));
            return;
        }
        let (src, items, cut) = (clip.store.clone(), clip.items.clone(), clip.cut);
        let Some(dst) = self.store.clone() else { return };
        if self.start(src, items, dst, self.dir.clone(), cut) && cut {
            self.clipboard = None;
        }
    }

    /// Start a transfer. Returns whether that worked.
    fn start(&mut self, src: Store, items: Vec<Entry>, dst: Store, dir: String, cut: bool) -> bool {
        if self.quitting {
            return false;
        }
        let touched = clipboard::touched(&src, &items, &dst, &dir, cut);
        match clipboard::paste(&src, items, &dst, &dir, cut, self.files.names(), self.settings.options) {
            Ok(jobs) => {
                self.notice = None;
                for job in jobs {
                    self.cards.insert(0, Card { job, open: false, settled: false, touched: touched.clone() });
                }
                self.save();
                true
            }
            Err(e) => {
                self.notice = Some((format!("{e:#}"), true));
                false
            }
        }
    }

    fn start_search(&mut self) {
        self.typed_at = None;
        let Some(store) = self.store.clone().filter(|_| !self.query.trim().is_empty()) else { return };
        let ctx = self.ctx.clone();
        let search = Search::start(store, self.dir.clone(), &self.query, self.settings.show_hidden, move || ctx.request_repaint());
        let sort = self.results.as_ref().map_or((Sort::Name, true), |r| r.list.sort);
        self.results = Some(Results { search, list: FileList::new(vec![], sort, self.settings.show_hidden, true) });
    }

    fn stop_search(&mut self) {
        self.query.clear();
        self.typed_at = None;
        self.results = None;
    }

    fn answer(&mut self, a: Answer) {
        let dialog = if matches!(a, Answer::Open) { None } else { self.dialog.take() };
        match a {
            // It goes away by itself once it has really stopped.
            Answer::Close if matches!(dialog, Some(Dialog::Deleting(_))) => {
                if let Some(Dialog::Deleting(d)) = &dialog {
                    d.cancel();
                }
                self.dialog = dialog;
            }
            Answer::Open | Answer::Close => {}
            Answer::Rename(name) => {
                let Some(Dialog::Rename { entry, store, .. }) = dialog else { return };
                let to = store.join(&store.parent(&entry.path).unwrap_or_default(), &name);
                let (tx, rx) = channel();
                self.renaming = Some(rx);
                let ctx = self.ctx.clone();
                std::thread::spawn(move || {
                    let _ = tx.send(store.rename(&entry, &to).map(|_| to));
                    ctx.request_repaint();
                });
            }
            Answer::DeleteItems => {
                let Some(Dialog::Delete { items, store, recycle }) = dialog else { return };
                let ctx = self.ctx.clone();
                self.dialog = Some(Dialog::Deleting(Deletion::start(store, items, recycle, move || ctx.request_repaint())));
            }
            Answer::Connect { profile: p, password, remember } => {
                self.stores.remove(&p.id);
                self.passwords.insert(p.id.clone(), password.clone());
                if remember && !password.is_empty() {
                    if let Err(e) = profile::save_password(&p.id, &p.user, &password) {
                        self.notice = Some((format!("The password could not be saved: {e:#}"), true));
                    }
                } else {
                    profile::delete_password(&p.id);
                }
                self.change_connections(Change::Put(p.clone()));
                self.act(Action::Connect(p, Some(password)));
            }
            Answer::Delete(id) => {
                self.change_connections(Change::Remove(id.clone()));
                self.stores.remove(&id);
                self.passwords.remove(&id);
                profile::delete_password(&id);
                let gone = |h: &Location| h.conn.as_ref().is_some_and(|c| c.id == id);
                let before = self.history.iter().take(self.position).filter(|h| gone(h)).count();
                self.history.retain(|h| !gone(h));
                self.position = (self.position - before).min(self.history.len().saturating_sub(1));
                if self.conn.as_ref().is_some_and(|c| c.id == id) {
                    self.act(Action::Local(String::new()));
                }
            }
            Answer::Trust(host, p, password) => match sftp::trust_host(&host) {
                Ok(()) => self.act(Action::Connect(p, Some(password))),
                Err(e) => self.notice = Some((format!("The server could not be remembered: {e:#}"), true)),
            },
            Answer::CreateFolder(name) => {
                if let Some(store) = self.store.clone().filter(|_| !self.opening) {
                    let path = store.join(&self.dir, &store.clean_name(&name));
                    let (tx, rx) = channel();
                    self.loading = Some(rx);
                    self.select_next = vec![path.clone()];
                    let (ctx, dir, conn) = (self.ctx.clone(), self.dir.clone(), self.conn.clone());
                    std::thread::spawn(move || {
                        let r = store.mkdir(&path).and_then(|_| store.list(&dir));
                        let _ = tx.send(r.map(|entries| Listing { store, conn, dir, entries, fresh: false, step: Step::Refresh }).map_err(|error| Failed { error, conn: None }));
                        ctx.request_repaint();
                    });
                }
            }
            Answer::CopyDropped => {
                let Some(Dialog::Drop(d)) = dialog else { return };
                let local: Store = Arc::new(Local::new(None));
                match d.paths.iter().map(|p| engine::find(&*local, &p.to_string_lossy())).collect() {
                    Ok(items) => {
                        self.start(local, items, d.store, d.dir, false);
                    }
                    Err(e) => self.notice = Some((format!("The dropped files could not be read: {e:#}"), true)),
                }
            }
            Answer::StartSharing { folders, writable } => {
                let code = profile::load_password(SHARE).filter(|c| link::valid_code(c)).unwrap_or_else(link::new_code);
                self.start_sharing(folders, writable, code);
            }
            Answer::StopSharing => self.server = None,
            Answer::NewCode => {
                self.server = None;
                self.start_sharing(self.share_folders(), self.settings.share_writable, link::new_code());
            }
            Answer::Quit => {
                self.quitting = true;
                self.cards.iter().for_each(|c| c.job.suspend());
            }
        }
    }

    fn share_folders(&self) -> Vec<String> {
        let s = &self.settings;
        std::iter::once(&s.share_folder).chain(&s.share_more).filter(|f| !f.is_empty()).cloned().collect()
    }

    fn start_sharing(&mut self, folders: Vec<String>, writable: bool, code: String) {
        // For tests, and for computers with several networks.
        let bind = std::env::var("ZIPLINE_BIND").ok().and_then(|b| b.parse().ok()).unwrap_or(std::net::IpAddr::from([0, 0, 0, 0]));
        let mut error = None;
        // The code stays the same next time, so saved connections keep working. Saved before anything
        // can fail, so that a code that was replaced never comes back.
        if let Err(e) = profile::save_password(SHARE, "", &code) {
            self.notice = Some((format!("The code could not be saved: {e:#}"), true));
        }
        let paths: Vec<_> = folders.iter().map(Into::into).collect();
        match Server::start_many(&paths, writable, &code, bind, link::PORT) {
            Ok(s) => {
                self.server = Some((s, code));
                self.shared = folders.clone();
                self.settings.share_writable = writable;
                self.settings.share_folder = folders.first().cloned().unwrap_or_default();
                self.settings.share_more = folders.iter().skip(1).cloned().collect();
                self.save();
            }
            Err(e) => error = Some(format!("{e:#}")),
        }
        self.dialog = Some(Dialog::Share { folders, writable, error });
    }

    /// The only place that changes the list of saved connections, which zipline-cli uses too.
    fn change_connections(&mut self, change: Change) {
        let done = profile::change_connections(|list| match change {
            Change::Put(p) => match list.iter_mut().find(|c| c.id == p.id) {
                Some(c) => *c = p,
                None => list.push(p),
            },
            Change::Remove(id) => list.retain(|c| c.id != id),
        });
        match done {
            Ok(all) => self.settings.connections = all,
            Err(e) => self.notice = Some((format!("The connection could not be saved: {e:#}"), true)),
        }
    }

    /// Show computers that came or went, and connections that zipline-cli has added or removed.
    fn look_around(&mut self) {
        let Some(f) = &self.finder else { return };
        self.nearby = f.found().into_iter().map(|f| Nearby { name: f.name, address: f.address, port: f.port, windows: f.windows }).collect();
        if self.looked.elapsed() > Duration::from_secs(1) {
            self.looked = Instant::now();
            if let Ok(all) = profile::load_connections() {
                self.settings.connections = all;
            }
        }
    }

    fn save(&mut self) {
        if let Err(e) = self.settings.save() {
            self.notice = Some((format!("Settings could not be saved: {e:#}"), true));
        }
    }

    /// Where one is, how to get elsewhere, and the search box.
    fn toolbar(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let mut nav = |ui: &mut Ui, ic, label, enabled, action| {
                if icon_button(ui, ic, label, enabled) {
                    actions.push(action);
                }
            };
            nav(ui, icon::ARROW_LEFT, "Back", self.position > 0 || self.results.is_some(), Action::Back);
            nav(ui, icon::ARROW_RIGHT, "Forward", self.position + 1 < self.history.len(), Action::Forward);
            nav(ui, icon::ARROW_UP, "Up one folder", self.parent(&self.dir).is_some(), Action::Up);
            nav(ui, icon::ARROW_CLOCKWISE, "Refresh", self.store.is_some(), Action::Refresh);
            let on = self.settings.columns;
            let (ic, label) = if on { (icon::LIST, "Show as a list") } else { (icon::COLUMNS, "Show as columns") };
            nav(ui, ic, label, true, Action::Columns(!on));
            ui.add_space(4.0);

            let search_width = (ui.available_width() * 0.3).clamp(190.0, 320.0);
            let width = ui.available_width() - search_width - 12.0;
            let crumbs = self.crumbs();
            self.address.ui(ui, width, kind_icon(self.conn.as_ref().map(|c| c.kind)), &crumbs, self.conn.is_none(), actions);
            ui.add_space(4.0);
            self.search_box(ui, actions);
        });
    }

    fn search_box(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let c = colors(ui);
        let hint = format!("Search {}", self.folder_name());
        let usable = self.store.is_some() && self.conn.as_ref().is_none_or(|c| c.kind != Kind::Http);
        let used = !self.query.is_empty();
        let margin = Margin { left: 30, right: if used { 30 } else { 8 }, top: 7, bottom: 7 };
        let edit = TextEdit::singleline(&mut self.query).id(search_id()).hint_text(hint).desired_width(ui.available_width()).margin(margin);
        let r = ui.add_enabled(usable, edit);
        r.widget_info(|| address::named(&self.query, "Search"));
        ui.painter().text(r.rect.left_center() + vec2(10.0, 0.0), Align2::LEFT_CENTER, icon::MAGNIFYING_GLASS, FontId::proportional(15.0), c.muted);
        if used {
            let at = Rect::from_center_size(r.rect.right_center() - vec2(16.0, 0.0), vec2(22.0, 22.0));
            // Drawn over the text field, so it must not take part in the layout.
            let x = ui.new_child(UiBuilder::new().max_rect(at)).put(at, Button::new(RichText::new(icon::X).size(13.0)).frame(false));
            x.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Close search"));
            if x.on_hover_text("Close search").clicked() {
                actions.push(Action::StopSearch);
            }
        }
        if r.changed() {
            if self.query.trim().is_empty() {
                self.typed_at = None;
                self.results = None;
            } else {
                self.typed_at = Some(Instant::now());
            }
        }
        if r.lost_focus() {
            if ui.input(|i| i.key_pressed(Key::Escape)) {
                actions.push(Action::StopSearch);
            } else if ui.input(|i| i.key_pressed(Key::Enter)) && self.typed_at.is_some() {
                self.start_search();
            }
        }
        r.on_hover_text("Looks into all folders below this one. *.jpg finds all names with that ending.");
    }

    fn command_row(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let c = colors(ui);
        let some = self.list().has_selection();
        let one = self.list().has_one();
        let target = self.no_target().is_none();
        ui.horizontal(|ui| {
            let mut command = |ui: &mut Ui, ic: &str, label: &str, enabled, hint: &str, action| {
                let r = ui.add_enabled(enabled, Button::new(format!("{ic}  {label}")).frame_when_inactive(false));
                r.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
                if r.on_hover_text(hint).clicked() {
                    actions.push(action);
                }
            };
            command(ui, icon::FOLDER_PLUS, "New folder", target, "Make a folder here", Action::NewFolder);
            command(ui, icon::SCISSORS, "Cut", some, "Move the selected items: cut, open another folder, paste (Ctrl+X)", Action::Cut);
            command(ui, icon::COPY, "Copy", some, "Copy the selected items: copy, open another folder, paste (Ctrl+C)", Action::Copy);
            command(ui, icon::CLIPBOARD, "Paste", target && self.clipboard.is_some(), "Put the copied items into this folder (Ctrl+V)", Action::Paste);
            let change = some && self.no_change().is_none();
            command(ui, icon::PENCIL_SIMPLE, "Rename", change && one, "Give the selected item another name (F2)", Action::Rename);
            command(ui, icon::TRASH, "Delete", change, "Delete the selected items (Del)", Action::Delete { forever: false });
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let dark = ui.visuals().dark_mode;
                let (ic, label) = if dark { (icon::SUN, "Use light colours") } else { (icon::MOON, "Use dark colours") };
                if icon_button(ui, ic, label, true) {
                    ui.ctx().set_theme(if dark { ThemePreference::Light } else { ThemePreference::Dark });
                }
                self.options_menu(ui);
                let share = match self.server {
                    Some(_) => RichText::new(format!("{}  Sharing is on", icon::BROADCAST)).color(c.accent),
                    None => RichText::new(format!("{}  Share this PC", icon::BROADCAST)),
                };
                if ui.button(share).clicked() {
                    self.dialog = Some(Dialog::Share { folders: self.share_folders(), writable: self.settings.share_writable, error: None });
                }
            });
        });
    }

    fn options_menu(&mut self, ui: &mut Ui) {
        let c = colors(ui);
        let mut hidden_changed = false;
        let menu = containers::menu::MenuConfig::new().close_behavior(PopupCloseBehavior::CloseOnClickOutside);
        containers::menu::MenuButton::new(format!("{}  Options", icon::SLIDERS_HORIZONTAL)).config(menu).ui(ui, |ui| {
            ui.set_width(300.0);
            // Menus draw buttons without a frame, but boxes and sliders are invisible that way.
            ui.set_style(ui.ctx().global_style());
            ui.visuals_mut().widgets.inactive.bg_fill = c.line;
            let o = &mut self.settings.options;
            ui.label(bold("If a file exists already"));
            for k in Conflict::ALL {
                ui.radio_value(&mut o.conflict, k, k.label());
            }
            ui.separator();
            ui.checkbox(&mut o.verify, "Check every copy");
            ui.label(RichText::new("Reads each file back and compares checksums. Safer, but slower.").small().color(c.muted));
            ui.add_space(4.0);
            ui.label("Files at the same time");
            ui.add(Slider::new(&mut o.workers, 0..=64).custom_formatter(|n, _| if n == 0.0 { "Auto".into() } else { format!("{n:.0}") }));
            ui.add_space(4.0);
            ui.label("Speed limit");
            let mut mb = o.speed_limit as f64 / 1048576.0;
            let limit = Slider::new(&mut mb, 0.0..=1000.0).logarithmic(true).smallest_positive(0.5).custom_formatter(|n, _| if n == 0.0 { "None".into() } else { format!("{n:.1} MB/s") });
            if ui.add(limit).changed() {
                o.speed_limit = (mb * 1048576.0) as u64;
            }
            ui.separator();
            hidden_changed = ui.checkbox(&mut self.settings.show_hidden, "Show hidden files").changed();
        });
        if hidden_changed {
            self.save();
            self.files.show_hidden = self.settings.show_hidden;
            self.files.arrange();
            if self.results.is_some() {
                self.start_search();
            }
        }
    }

    /// Says what was copied and offers to paste it, for everyone who does not know the keys.
    fn paste_bar(&self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let Some(clip) = &self.clipboard else { return };
        let c = colors(ui);
        let target = self.no_target().is_none();
        Frame::new().fill(c.selected).corner_radius(8).inner_margin(Margin::symmetric(12, 5)).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new(if clip.cut { icon::SCISSORS } else { icon::COPY }).size(16.0));
                let what = match clip.items.as_slice() {
                    [one] => format!("\"{}\"", one.name),
                    many => count(many.len(), "item", "items"),
                };
                let from = if clip.conn.is_some() { format!(" from {}", clip.place) } else { String::new() };
                let hint = match (target, clip.cut) {
                    (false, _) => "Open the folder where it should go.",
                    (_, true) => "Pasting moves it here.",
                    _ => "",
                };
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.add(Button::new("Clear").frame_when_inactive(false)).clicked() {
                        actions.push(Action::ClearClipboard);
                    }
                    if primary(ui, "Paste here", target, vec2(100.0, 28.0)) {
                        actions.push(Action::Paste);
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(Label::new(format!("{what}{from} ready to paste.  {hint}")).truncate());
                    });
                });
            });
        });
        ui.add_space(4.0);
    }

    fn message(&mut self, ui: &mut Ui) {
        let c = colors(ui);
        let mut closed = false;
        for (text, bad) in self.error.iter().map(|e| (e, true)).chain(self.notice.iter().map(|(t, bad)| (t, *bad))) {
            let color = if bad { c.bad } else { c.text };
            ui.horizontal(|ui| {
                ui.colored_label(if bad { c.bad } else { c.accent }, RichText::new(if bad { icon::WARNING_CIRCLE } else { icon::INFO }).size(16.0));
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    closed |= icon_button(ui, icon::X, "Close this message", true);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| ui.add(Label::new(RichText::new(text).color(color)).wrap()));
                });
            });
        }
        if closed {
            self.error = None;
            self.notice = None;
        }
    }

    fn main_area(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        self.paste_bar(ui, actions);
        card(ui).inner_margin(Margin { left: 10, right: 10, top: 8, bottom: 6 }).show(ui, |ui| {
            ui.set_min_size(ui.available_size());
            self.message(ui);
            let mut status = vec![];
            if let Some(r) = &self.results {
                let done = r.search.is_done();
                let folders = count(r.search.folders(), "folder", "folders");
                ui.horizontal(|ui| {
                    if !done {
                        ui.spinner();
                    }
                    let name = self.folder_name();
                    let text = match (r.list.len(), done) {
                        (0, true) => format!("Nothing in {name} fits \"{}\"", self.query.trim()),
                        (0, false) => format!("Searching {name}…"),
                        (n, _) => format!("{} found in {name}", count(n, "item", "items")),
                    };
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Close search").clicked() {
                            actions.push(Action::StopSearch);
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(Label::new(bold(text)).truncate());
                            ui.add(Label::new(RichText::new(if done { format!("{folders} searched") } else { format!("Searching…  {folders} so far") }).color(colors(ui).muted)).truncate());
                        });
                    });
                });
                if r.search.is_full() {
                    status.push(format!("Only the first {} are shown. Type more to find less", count(r.list.len(), "result", "results")));
                }
                if r.search.skipped() > 0 {
                    status.push(format!("{} could not be opened", count(r.search.skipped(), "folder", "folders")));
                }
            }

            let can_paste = self.no_target().is_none();
            let (store, dir, top) = (self.store.clone(), self.dir.clone(), self.folder_name());
            let folder = |e: &Entry| {
                let parent = store.as_ref().and_then(|s| s.parent(&e.path)).unwrap_or_default();
                match parent.strip_prefix(dir.as_str()).unwrap_or(&parent).trim_matches(['/', '\\']) {
                    "" => top.clone(),
                    below => below.to_string(),
                }
            };
            let (busy, failed, searching) = (self.loading.is_some(), self.error.is_some(), self.results.is_some());
            let countable = self.countable();
            let change = self.no_change().is_none();
            // Asking the system takes a moment, so only once per folder.
            if self.recycle.as_ref().is_none_or(|r| r.0 != dir) {
                self.recycle = Some((dir.clone(), store.as_ref().is_some_and(|s| can_recycle(s, &dir))));
            }
            let recycle = change && self.conn.as_ref().is_none_or(|c| c.kind == Kind::Smb) && self.recycle.as_ref().is_some_and(|r| r.1);
            let can = Can { paste: can_paste, change, recycle };
            let side_by_side = self.settings.columns && !searching;
            let nothing = self.list().len() == 0;
            let height = ui.available_height() - 28.0;
            ui.allocate_ui(vec2(ui.available_width(), height), |ui| {
                ui.set_min_size(vec2(ui.available_width(), height));
                if nothing && !side_by_side && !searching && !busy && !failed {
                    let at = pos2(ui.max_rect().center().x, ui.max_rect().top() + 70.0);
                    ui.painter().text(at, Align2::CENTER_CENTER, "This folder is empty", TextStyle::Body.resolve(ui.style()), colors(ui).muted);
                }
                if side_by_side {
                    self.columns_ui(ui, can, actions);
                } else {
                    let list = self.list();
                    list.compact = false;
                    list.ui(ui, store.as_ref().filter(|_| countable), can, folder, actions);
                }
            });
            status.insert(0, self.list().summary());
            if self.opening {
                status.push("Opening…".into());
            }
            ui.spacing_mut().interact_size.y = 18.0;
            ui.horizontal(|ui| {
                ui.add(Label::new(RichText::new(status.join("  ·  ")).small().color(colors(ui).muted)).truncate());
                if self.opening {
                    ui.add(Spinner::new().size(14.0));
                }
            });
        });
    }

    /// The folders on the way here, the open folder, and what is selected in it.
    fn columns_ui(&mut self, ui: &mut Ui, can: Can, actions: &mut Vec<Action>) {
        let Some(store) = self.store.clone() else { return };
        let countable = Some(&store).filter(|_| self.countable());
        let mut way = vec![self.dir.clone()];
        while let Some(up) = self.parent(way.last().unwrap()).filter(|up| way.len() < 30 && !way.contains(up)) {
            way.push(up);
        }
        way.reverse();
        let chosen = self.files.single().cloned();
        let (sort, hidden) = (self.files.sort, self.settings.show_hidden);
        let (room, height) = (ui.available_width(), ui.available_height() - 12.0);
        let now = (self.dir.clone(), chosen.as_ref().map(|e| e.path.clone()).unwrap_or_default());
        let moved = self.columns.shown != now;
        self.columns.shown = now;
        let title = |dir: &str| dir.trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next().filter(|n| !n.is_empty()).map(str::to_string);
        let top = self.place();
        ScrollArea::horizontal().id_salt("columns").auto_shrink(false).show(ui, |ui| {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                let column = |ui: &mut Ui, id: &str, width: f32, name: &str, add: &mut dyn FnMut(&mut Ui)| {
                    ui.push_id(id, |ui| {
                        ui.allocate_ui_with_layout(vec2(width, height), Layout::top_down(Align::Min), |ui| {
                            ui.set_min_size(vec2(width, height));
                            ui.set_max_width(width);
                            if !name.is_empty() {
                                ui.add(Label::new(RichText::new(files::shown(name)).small().color(colors(ui).muted)).truncate());
                            }
                            add(ui);
                        });
                    });
                };
                let mut clicked = None;
                let mut side = |ui: &mut Ui, columns: &mut Columns, dir: &str, way: Option<&str>| {
                    let ctx = ui.ctx().clone();
                    column(ui, dir, columns::WIDTH, &title(dir).unwrap_or_else(|| top.clone()), &mut |ui| match columns.side(&store, dir, sort, hidden, &ctx) {
                        Side::Ready(l) if l.len() == 0 => {
                            ui.weak("This folder is empty");
                        }
                        Side::Ready(l) => clicked = l.side_ui(ui, way).or(clicked.take()),
                        Side::Failed(e) => {
                            ui.add(Label::new(RichText::new(e.as_str()).small().color(colors(ui).bad)).wrap());
                        }
                        Side::Loading(_) => {
                            ui.spinner();
                        }
                    });
                    ui.separator();
                };
                for pair in way.windows(2) {
                    side(ui, &mut self.columns, &pair[0], Some(&pair[1]));
                }
                self.files.compact = true;
                let files = &mut self.files;
                column(ui, &self.dir, columns::WIDTH, &title(&self.dir).unwrap_or_else(|| top.clone()), &mut |ui| {
                    if files.len() == 0 {
                        ui.weak("This folder is empty");
                    }
                    files.ui(ui, countable, can, |_| String::new(), actions);
                });
                ui.separator();
                match &chosen {
                    Some(e) if e.is_dir => side(ui, &mut self.columns, &e.path, None),
                    Some(e) => {
                        let width = (room - (columns::WIDTH + 20.0) * way.len() as f32).clamp(300.0, 640.0);
                        let p = match &mut self.preview {
                            Some(p) if p.is_of(e) => p,
                            p => p.insert(Preview::new(e.clone())),
                        };
                        column(ui, "preview", width, "", &mut |ui| p.ui(ui, Some(&store), countable, &mut Default::default()));
                    }
                    None => {}
                }
                if moved {
                    ui.scroll_to_cursor(Some(Align::Max));
                }
                if let Some(e) = clicked {
                    // Its column becomes the open folder.
                    actions.push(Action::Location(e.path));
                }
            });
        });
    }

    /// A large preview over the list, until Space or Escape is pressed.
    fn quick_look_ui(&mut self, ctx: &Context) {
        let Some(e) = self.list().single().cloned().filter(|_| self.quick_look && self.dialog.is_none()) else {
            self.quick_look &= self.dialog.is_none() && self.opening;
            return;
        };
        let (store, countable) = (self.store.clone(), self.countable());
        let p = match &mut self.preview {
            Some(p) if p.is_of(&e) => p,
            p => p.insert(Preview::new(e.clone())),
        };
        let screen = ctx.content_rect();
        let size = screen.size() * vec2(0.72, 0.82);
        let mut open = true;
        let frame = Frame::window(&ctx.global_style()).inner_margin(Margin::same(16));
        Window::new("Quick preview").title_bar(false).resizable(false).frame(frame).fixed_rect(Rect::from_center_size(screen.center(), size)).order(Order::Foreground).show(ctx, |ui| {
            ui.set_min_size(ui.available_size());
            ui.allocate_ui_with_layout(vec2(ui.available_width(), 32.0), Layout::right_to_left(Align::Center), |ui| {
                open = !icon_button(ui, icon::X, "Close (Space)", true);
            });
            p.ui(ui, store.as_ref(), store.as_ref().filter(|_| countable), &mut self.look_counter);
        });
        self.quick_look = open;
    }

    fn keys(&mut self, ctx: &Context, actions: &mut Vec<Action>) {
        // Whatever is typed belongs to an open dialog or menu.
        if self.dialog.is_some() || ctx.any_popup_open() {
            return;
        }
        let typing = ctx.text_edit_focused();
        // Otherwise the keys belong to the button that has the focus.
        let focus = ctx.memory(|m| m.focused());
        let free = focus.is_none() || focus == self.list().focused;
        let side_by_side = free && self.settings.columns && self.results.is_none();
        for e in ctx.input(|i| i.events.clone()) {
            match e {
                Event::Key { key, pressed: true, modifiers: m, .. } => match key {
                    Key::F5 => actions.push(Action::Refresh),
                    Key::F3 => ctx.memory_mut(|m| m.request_focus(search_id())),
                    Key::F if m.command => ctx.memory_mut(|m| m.request_focus(search_id())),
                    Key::L if m.command => self.address.edit(&self.dir),
                    Key::D if m.alt => self.address.edit(&self.dir),
                    _ if typing => {}
                    Key::ArrowLeft if m.alt => actions.push(Action::Back),
                    Key::ArrowRight if m.alt => actions.push(Action::Forward),
                    Key::ArrowLeft if side_by_side => actions.push(Action::Up),
                    Key::ArrowRight if side_by_side => {
                        if let Some(e) = self.files.single().filter(|e| e.is_dir) {
                            actions.push(Action::Open(e.path.clone()));
                            self.enter = true;
                        }
                    }
                    Key::Escape if self.quick_look => self.quick_look = false,
                    Key::ArrowUp if m.alt => actions.push(Action::Up),
                    Key::A if m.command => actions.push(Action::SelectAll),
                    Key::Escape if self.results.is_some() => actions.push(Action::StopSearch),
                    Key::Escape => self.files.clear_selection(),
                    Key::Backspace if self.results.is_some() => actions.push(Action::StopSearch),
                    Key::Backspace => actions.push(Action::Up),
                    Key::Delete if m.is_none() => actions.push(Action::Delete { forever: false }),
                    Key::F2 => actions.push(Action::Rename),
                    Key::Enter if m.alt => actions.push(Action::Properties),
                    Key::Enter if free => self.list().open_selected(actions),
                    _ if free && !m.command && !m.alt => {
                        if self.list().key(key, m.shift) && let Some(row) = focus {
                            ctx.memory_mut(|m| m.surrender_focus(row));
                        }
                    }
                    _ => {}
                },
                // Without text on the clipboard of the system, only letting go of Ctrl+V is reported.
                Event::Key { key: Key::V, pressed: false, modifiers: m, .. } => {
                    if !std::mem::take(&mut self.pasted) && m.command && !typing {
                        actions.push(Action::Paste);
                    }
                }
                Event::Paste(_) | Event::PasteImage(_) => {
                    self.pasted = true;
                    if !typing {
                        actions.push(Action::Paste);
                    }
                }
                Event::Copy if !typing => actions.push(Action::Copy),
                Event::Cut if !typing => actions.push(Action::Cut),
                Event::Text(t) if free && t == " " && !self.list().is_typing() => actions.push(Action::Preview),
                Event::Text(t) if free => self.list().type_to_select(&t),
                Event::PointerButton { button: PointerButton::Extra1, pressed: true, .. } => actions.push(Action::Back),
                Event::PointerButton { button: PointerButton::Extra2, pressed: true, .. } => actions.push(Action::Forward),
                // A stick may have been plugged in meanwhile.
                Event::WindowFocused(true) => self.find_drives(),
                _ => {}
            }
        }
    }

    fn handle_drops(&mut self, ctx: &Context) {
        let paths: Vec<PathBuf> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        if paths.is_empty() || self.dialog.is_some() || self.quitting {
            return;
        }
        match (self.no_target(), &self.store) {
            // Asked first, so nothing starts by accident.
            (None, Some(store)) => {
                let title = if self.conn.is_some() { format!("\"{}\" on {}", self.folder_name(), self.place()) } else { format!("\"{}\"", self.folder_name()) };
                self.dialog = Some(Dialog::Drop(Dropped { paths, store: store.clone(), dir: self.dir.clone(), title }));
            }
            (why, _) => self.notice = Some((why.unwrap_or_default().into(), false)),
        }
    }

    /// Show the result of renaming and deleting.
    fn settle_changes(&mut self) {
        if let Some(r) = self.renaming.as_ref().and_then(|r| r.try_recv().ok()) {
            self.renaming = None;
            match r {
                Ok(path) => {
                    self.changed();
                    self.select_next = vec![path];
                }
                Err(e) => self.notice = Some((format!("{e:#}"), true)),
            }
        }
        if let Some(Dialog::Deleting(d)) = &self.dialog && d.is_done() {
            let (failed, why) = d.failures();
            if failed > 0 {
                self.notice = Some((format!("{} could not be deleted. {why}", count(failed, "item", "items")), true));
            }
            self.dialog = None;
            self.changed();
        }
    }

    /// Something in the open folder or in the search results is different now.
    fn changed(&mut self) {
        if self.results.is_some() {
            self.typed_at = Some(Instant::now());
        }
        self.refresh();
    }

    fn settle_jobs(&mut self, ctx: &Context) {
        let mut finished = false;
        let mut stale = false;
        let open = self.store.as_ref().map(|s| (s.id(), self.dir.clone()));
        for c in self.cards.iter_mut().filter(|c| !c.settled && c.job.is_finished()) {
            c.settled = true;
            c.open |= c.job.failure_count() > 0;
            finished = true;
            // Copied folders may have changed something further down as well.
            stale |= open.as_ref().is_some_and(|(id, dir)| c.touched.iter().any(|(s, d)| s == id && dir.to_lowercase().starts_with(&d.to_lowercase())));
            if c.job.opts.move_files && self.results.is_some() {
                self.typed_at = Some(Instant::now());
            }
        }
        if finished {
            ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(UserAttentionType::Informational));
            if stale && self.loading.is_none() {
                self.refresh();
            }
        }
        let busy = self.cards.iter().any(|c| !c.job.is_finished());
        if busy {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        if self.quitting && !busy {
            ctx.send_viewport_cmd(ViewportCommand::Close);
        } else if ctx.input(|i| i.viewport().close_requested()) && busy {
            // Cancelled jobs still need a moment to remove their temporary files.
            ctx.send_viewport_cmd(ViewportCommand::CancelClose);
            if !self.quitting {
                self.dialog = Some(Dialog::Quit);
            }
        }
    }

    fn run_search(&mut self, ctx: &Context) {
        match self.typed_at.map(|t| t.elapsed()) {
            Some(t) if t >= PAUSE && !self.opening => self.start_search(),
            Some(t) => ctx.request_repaint_after(PAUSE.saturating_sub(t).max(Duration::from_millis(20))),
            None => {}
        }
        if let Some(r) = &mut self.results {
            // Asked before taking the results, or the last ones could be missed.
            if !r.search.is_done() {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
            r.list.add(r.search.take());
        }
    }

    fn show(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.receive();
        self.handle_drops(&ctx);
        self.settle_jobs(&ctx);
        self.settle_changes();
        self.run_search(&ctx);
        let mut actions = vec![];
        self.keys(&ctx, &mut actions);

        let bar = |ui: &Ui, top, bottom| Frame::new().fill(colors(ui).page).inner_margin(Margin { left: 12, right: 12, top, bottom });
        Panel::top("top").frame(bar(ui, 10, 2)).show_separator_line(false).show(ui, |ui| {
            self.toolbar(ui, &mut actions);
            self.command_row(ui, &mut actions);
        });
        if self.cards.is_empty() {
            let frame = bar(ui, 4, 6);
            Panel::bottom("no transfers").frame(frame).show_separator_line(false).resizable(false).exact_size(38.0).show(ui, |ui| transfers::ui(ui, &mut self.cards));
        } else {
            let frame = bar(ui, 8, 12);
            Panel::bottom("transfers").frame(frame).resizable(true).default_size(180.0).size_range(90.0..=420.0).show(ui, |ui| transfers::ui(ui, &mut self.cards));
        }
        let frame = Frame::new().fill(colors(ui).page).inner_margin(Margin { left: 10, right: 6, top: 4, bottom: 4 });
        Panel::left("places").frame(frame).resizable(true).show_separator_line(false).default_size(236.0).size_range(160.0..=360.0).show(ui, |ui| {
            places::ui(ui, &self.quick, &self.drives, &self.settings.connections, &self.nearby, self.conn.as_ref(), &self.dir, &mut actions);
        });
        let frame = Frame::new().fill(colors(ui).page).inner_margin(Margin { left: 4, right: 12, top: 4, bottom: 4 });
        CentralPanel::default().frame(frame).show(ui, |ui| {
            let area = ui.max_rect();
            self.main_area(ui, &mut actions);
            if ctx.input(|i| !i.raw.hovered_files.is_empty()) && self.dialog.is_none() {
                let c = colors(ui);
                let text = match self.no_target() {
                    None => format!("Drop here to copy into \"{}\"", self.folder_name()),
                    Some(why) => why.into(),
                };
                ui.painter().rect(area, 10, c.selected.gamma_multiply(0.92), Stroke::new(2.0, c.accent), StrokeKind::Inside);
                ui.painter().text(area.center(), Align2::CENTER_CENTER, text, FontId::proportional(18.0), c.text);
            }
        });
        for a in actions {
            self.act(a);
        }
        self.quick_look_ui(&ctx);
        if let Some(d) = &mut self.dialog {
            let sharing = self.server.as_ref().map(|(s, code)| {
                ctx.request_repaint_after(Duration::from_secs(1));
                let ip = if s.addr.ip().is_unspecified() { own_address().unwrap_or(s.addr.ip()) } else { s.addr.ip() };
                Sharing { address: ip.to_string(), code: code.clone(), peers: s.peers(), folders: self.shared.clone() }
            });
            let a = dialogs::show(&ctx, d, sharing.as_ref());
            self.answer(a);
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        self.look_around();
        self.show(ui);
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        let _ = self.settings.save();
    }
}
