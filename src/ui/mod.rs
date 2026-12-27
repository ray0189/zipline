//! The desktop interface.

mod dialogs;
mod pane;
pub mod theme;
mod transfers;

use dialogs::{Answer, ConnectionForm, Dialog, Sharing};
use eframe::egui::*;
use egui_phosphor::regular as icon;
use pane::{Failed, Listing, Pane};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::sync::Arc;
use std::sync::mpsc::channel;
use std::time::Duration;
use theme::*;
use transfers::Card;
use zipline::backend::{Store, local::Local, sftp};
use zipline::engine::{Conflict, Job};
use zipline::fmt_bytes;
use zipline::link::{self, server::{Server, own_address}};
use zipline::profile::{self, Kind, Profile, Settings};

pub enum Action {
    ThisPc(usize),
    /// Connect, with a password that was just typed or the saved one.
    Connect(usize, Profile, Option<String>),
    Edit(usize, Profile),
    Open(usize, String),
    /// Something typed into the address bar.
    Go(usize, String),
    NewFolder(usize),
}

/// Name of the saved code for sharing this computer.
const SHARE: &str = "share";

pub struct App {
    ctx: Context,
    settings: Settings,
    panes: [Pane; 2],
    /// Open connections by profile id, shared by both sides.
    stores: HashMap<String, Store>,
    passwords: HashMap<String, String>,
    cards: Vec<Card>,
    dialog: Option<Dialog>,
    problem: Option<String>,
    /// Set while a folder is shared, together with its code.
    server: Option<(Server, String)>,
    quitting: bool,
}

impl App {
    pub fn new(ctx: Context) -> Self {
        let settings = Settings::load();
        let mut app = Self {
            ctx,
            panes: [Pane::new(0), Pane::new(1)],
            stores: HashMap::new(),
            passwords: HashMap::new(),
            cards: vec![],
            dialog: None,
            problem: None,
            server: None,
            quitting: false,
            settings,
        };
        for side in 0..2 {
            let last = app.settings.folders[side].clone();
            // Network folders can take long to answer when the server is off, so do not start there.
            let ok = !last.is_empty() && !last.starts_with(r"\\") && std::path::Path::new(&last).is_dir();
            let local = Local::new(None);
            let dir = if ok { last } else { zipline::backend::Backend::home(&local) };
            app.load(side, Arc::new(local), None, dir);
        }
        app
    }

    /// List a folder in the background.
    fn load(&mut self, side: usize, store: Store, conn: Option<Profile>, dir: String) {
        let (tx, rx) = channel();
        self.panes[side].loading = Some(rx);
        self.panes[side].error = None;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let r = match store.list(&dir) {
                Ok(entries) => Ok(Listing { store, conn, dir, entries, fresh: false }),
                Err(error) => Err(Failed { error, conn: None }),
            };
            let _ = tx.send(r);
            ctx.request_repaint();
        });
    }

    fn connect(&mut self, side: usize, p: Profile, password: String) {
        let (tx, rx) = channel();
        self.panes[side].loading = Some(rx);
        self.panes[side].error = None;
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            let r = p.connect(&password).and_then(|store| {
                let dir = store.home();
                let entries = store.list(&dir)?;
                Ok(Listing { store, conn: Some(p.clone()), dir, entries, fresh: true })
            });
            let _ = tx.send(r.map_err(|error| Failed { error, conn: Some((p, password)) }));
            ctx.request_repaint();
        });
    }

    fn receive(&mut self, side: usize) {
        let Some(result) = self.panes[side].loading.as_ref().and_then(|rx| rx.try_recv().ok()) else { return };
        self.panes[side].loading = None;
        match result {
            Ok(l) => {
                match &l.conn {
                    Some(c) if l.fresh => {
                        self.stores.insert(c.id.clone(), l.store.clone());
                        // The other side may still show this connection as it was before a change.
                        let other = 1 - side;
                        if self.panes[other].conn.as_ref().is_some_and(|o| o.id == c.id) {
                            self.load(other, l.store.clone(), l.conn.clone(), l.dir.clone());
                        }
                    }
                    Some(_) => {}
                    None => self.settings.folders[side] = l.dir.clone(),
                }
                self.panes[side].show_listing(l);
            }
            Err(Failed { error, conn: Some((profile, password)) }) => {
                if let Some(host) = error.downcast_ref::<sftp::UnknownHost>() {
                    self.dialog = Some(Dialog::Trust { host: host.clone(), side, profile, password });
                } else {
                    // Straight back to the form, since that is where most problems are fixed.
                    let is_new = !self.settings.connections.iter().any(|c| c.id == profile.id);
                    self.dialog = Some(Dialog::Connection(Box::new(ConnectionForm::new(side, profile, password, is_new, Some(format!("{error:#}"))))));
                }
            }
            Err(Failed { error, conn: None }) => {
                // The other PC has a new code now, so ask for it.
                if let Some(p) = self.panes[side].conn.clone().filter(|p| p.kind == Kind::Zipline)
                    && error.to_string().starts_with(link::WRONG_CODE)
                {
                    self.stores.remove(&p.id);
                    self.dialog = Some(Dialog::Connection(Box::new(ConnectionForm::new(side, p, String::new(), false, Some(format!("{error:#}"))))));
                    return;
                }
                let denied = error.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == ErrorKind::PermissionDenied);
                self.panes[side].error = Some(if denied { "You do not have permission to open this folder".into() } else { format!("{error:#}") });
                self.panes[side].address = self.panes[side].dir.clone();
                self.panes[side].select_next.clear();
            }
        }
    }

    fn act(&mut self, a: Action) {
        match a {
            Action::ThisPc(side) => self.load(side, Arc::new(Local::new(None)), None, String::new()),
            Action::Connect(side, p, typed) => {
                if let (Some(store), None) = (self.stores.get(&p.id), &typed) {
                    let store = store.clone();
                    let dir = store.home();
                    return self.load(side, store, Some(p), dir);
                }
                let password = typed.or_else(|| self.passwords.get(&p.id).cloned()).or_else(|| profile::load_password(&p.id)).unwrap_or_default();
                self.connect(side, p, password);
            }
            Action::Edit(side, p) => {
                let is_new = !self.settings.connections.iter().any(|c| c.id == p.id);
                let password = self.passwords.get(&p.id).cloned().or_else(|| profile::load_password(&p.id)).unwrap_or_default();
                self.dialog = Some(Dialog::Connection(Box::new(ConnectionForm::new(side, p, password, is_new, None))));
            }
            Action::Open(side, dir) => {
                if let Some(store) = self.panes[side].store.clone() {
                    let conn = self.panes[side].conn.clone();
                    self.load(side, store, conn, dir);
                }
            }
            Action::Go(side, text) => {
                let lower = text.to_ascii_lowercase();
                if lower.starts_with("http://") || lower.starts_with("https://") {
                    let p = Profile { kind: Kind::Http, host: text, ..Default::default() };
                    self.connect(side, p, String::new());
                } else if self.panes[side].conn.is_none() {
                    // `C:` alone would mean the current folder of that drive.
                    let dir = if text.len() == 2 && text.ends_with(':') { format!("{text}\\") } else { text.trim_matches('"').to_string() };
                    let dir = if dir.is_empty() { dir } else { std::path::absolute(&dir).map(|p| p.to_string_lossy().into_owned()).unwrap_or(dir) };
                    self.act(Action::Open(side, dir));
                } else {
                    self.act(Action::Open(side, if text.is_empty() { "/".into() } else { text }));
                }
            }
            Action::NewFolder(side) => self.dialog = Some(Dialog::NewFolder { side, name: String::new() }),
        }
    }

    fn answer(&mut self, a: Answer) {
        if !matches!(a, Answer::Open) {
            self.dialog = None;
        }
        match a {
            Answer::Open | Answer::Close => {}
            Answer::Connect { side, profile: p, password, remember } => {
                self.stores.remove(&p.id);
                self.passwords.insert(p.id.clone(), password.clone());
                if remember && !password.is_empty() {
                    if let Err(e) = profile::save_password(&p.id, &p.user, &password) {
                        self.problem = Some(format!("The password could not be saved: {e:#}"));
                    }
                } else {
                    profile::delete_password(&p.id);
                }
                self.change_connections(|all| match all.iter_mut().find(|c| c.id == p.id) {
                    Some(c) => *c = p.clone(),
                    None => all.push(p.clone()),
                });
                self.act(Action::Connect(side, p, Some(password)));
            }
            Answer::Delete(id) => {
                self.change_connections(|all| all.retain(|c| c.id != id));
                self.stores.remove(&id);
                self.passwords.remove(&id);
                profile::delete_password(&id);
                self.save();
                for side in 0..2 {
                    if self.panes[side].conn.as_ref().is_some_and(|c| c.id == id) {
                        self.act(Action::ThisPc(side));
                    }
                }
            }
            Answer::Trust(host, side, p, password) => match sftp::trust_host(&host) {
                Ok(()) => self.act(Action::Connect(side, p, Some(password))),
                Err(e) => self.problem = Some(format!("The server could not be remembered: {e:#}")),
            },
            Answer::CreateFolder(side, name) => {
                let pane = &mut self.panes[side];
                if let Some(store) = pane.store.clone() {
                    let path = store.join(&pane.dir, &store.clean_name(&name));
                    let (tx, rx) = channel();
                    pane.loading = Some(rx);
                    pane.select_next = vec![path.clone()];
                    pane.selected.clear();
                    let (ctx, dir, conn) = (self.ctx.clone(), pane.dir.clone(), pane.conn.clone());
                    std::thread::spawn(move || {
                        let r = store.mkdir(&path).and_then(|_| store.list(&dir));
                        let _ = tx.send(r.map(|entries| Listing { store, conn, dir, entries, fresh: false }).map_err(|error| Failed { error, conn: None }));
                        ctx.request_repaint();
                    });
                }
            }
            Answer::StartSharing { folder, writable } => {
                let code = profile::load_password(SHARE).filter(|c| link::valid_code(c)).unwrap_or_else(link::new_code);
                self.start_sharing(folder, writable, code);
            }
            Answer::StopSharing => self.server = None,
            Answer::NewCode => {
                self.server = None;
                self.start_sharing(self.settings.share_folder.clone(), self.settings.share_writable, link::new_code());
            }
            Answer::Quit => {
                self.quitting = true;
                self.cards.iter().for_each(|c| c.job.suspend());
            }
        }
    }

    fn start_sharing(&mut self, folder: String, writable: bool, code: String) {
        // For tests, and for computers with several networks.
        let bind = std::env::var("ZIPLINE_BIND").ok().and_then(|b| b.parse().ok()).unwrap_or(std::net::IpAddr::from([0, 0, 0, 0]));
        let mut error = None;
        // The code stays the same next time, so saved connections keep working. Saved before anything
        // can fail, so that a code that was replaced never comes back.
        if let Err(e) = profile::save_password(SHARE, "", &code) {
            self.problem = Some(format!("The code could not be saved: {e:#}"));
        }
        match Server::start(folder.as_ref(), writable, &code, bind, link::PORT) {
            Ok(s) => {
                self.server = Some((s, code));
                (self.settings.share_folder, self.settings.share_writable) = (folder.clone(), writable);
                self.save();
            }
            Err(e) => error = Some(format!("{e:#}")),
        }
        self.dialog = Some(Dialog::Share { folder, writable, error });
    }

    fn change_connections(&mut self, change: impl FnOnce(&mut Vec<Profile>)) {
        match profile::change_connections(change) {
            Ok(all) => self.settings.connections = all,
            Err(e) => self.problem = Some(format!("The connection could not be saved: {e:#}")),
        }
    }

    fn save(&mut self) {
        if let Err(e) = self.settings.save() {
            self.problem = Some(format!("Settings could not be saved: {e:#}"));
        }
    }

    fn start(&mut self) {
        if self.quitting {
            return;
        }
        let (Some(src), Some(dst)) = (self.panes[0].store.clone(), self.panes[1].store.clone()) else { return };
        match Job::start(src, self.panes[0].chosen(), dst, self.panes[1].target(), self.settings.options) {
            Ok(job) => {
                self.problem = None;
                self.cards.insert(0, Card { job, open: false, settled: false });
                self.panes[0].selected.clear();
                self.save();
            }
            Err(e) => self.problem = Some(format!("{e:#}")),
        }
    }

    fn top_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let c = colors(ui);
            ui.label(RichText::new(icon::LIGHTNING).size(20.0).color(c.accent));
            ui.label(bold("Zipline").size(18.0));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let dark = ui.visuals().dark_mode;
                let (ic, label) = if dark { (icon::SUN, "Use light colours") } else { (icon::MOON, "Use dark colours") };
                if icon_button(ui, ic, label, true) {
                    ui.ctx().set_theme(if dark { ThemePreference::Light } else { ThemePreference::Dark });
                }
                if ui.checkbox(&mut self.settings.show_hidden, "Show hidden files").changed() {
                    self.save();
                }
                let share = match self.server {
                    Some(_) => RichText::new(format!("{}  Sharing is on", icon::BROADCAST)).color(c.accent),
                    None => RichText::new(format!("{}  Share this PC", icon::BROADCAST)),
                };
                if ui.button(share).clicked() {
                    self.dialog = Some(Dialog::Share { folder: self.settings.share_folder.clone(), writable: self.settings.share_writable, error: None });
                }
                if icon_button(ui, icon::ARROWS_LEFT_RIGHT, "Swap the two sides", true) {
                    self.panes.swap(0, 1);
                    self.panes[0].side = 0;
                    self.panes[1].side = 1;
                    self.panes.iter_mut().for_each(|p| p.selected.clear());
                    self.settings.folders.swap(0, 1);
                }
            });
        });
    }

    fn action_bar(&mut self, ui: &mut Ui) {
        let c = colors(ui);
        let items = self.panes[0].chosen();
        let target = self.panes[1].target();
        let to_folder = self.panes[1].store.is_some() && !(self.panes[1].conn.is_none() && target.is_empty());
        let writable = self.panes[1].conn.as_ref().is_none_or(|c| c.kind != Kind::Http);
        let ready = !items.is_empty() && to_folder && writable;
        let o = &mut self.settings.options;
        let verb = if o.move_files { "Move" } else { "Copy" };
        let mut go = false;
        ui.horizontal(|ui| {
            let text = match items.len() {
                0 => verb.to_string(),
                1 => format!("{verb} 1 item  {}", icon::ARROW_RIGHT),
                n => format!("{verb} {n} items  {}", icon::ARROW_RIGHT),
            };
            go = primary(ui, &text, ready, vec2(150.0, 38.0));
            ui.add_space(6.0);
            ui.checkbox(&mut o.move_files, "Delete originals (move)").on_hover_text("Each original is deleted after its copy has been checked");
            ui.add_space(6.0);
            let label = ui.label("If a file exists");
            let combo = ComboBox::from_id_salt("conflict").width(140.0).selected_text(o.conflict.label()).show_ui(ui, |ui| {
                for k in Conflict::ALL {
                    ui.selectable_value(&mut o.conflict, k, k.label());
                }
            });
            combo.response.labelled_by(label.id);
            let menu = containers::menu::MenuConfig::new().close_behavior(PopupCloseBehavior::CloseOnClickOutside);
            containers::menu::MenuButton::new(format!("{}  Options", icon::SLIDERS_HORIZONTAL)).config(menu).ui(ui, |ui| {
                ui.set_width(300.0);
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
            });
        });
        let size: u64 = items.iter().map(|i| i.size).sum();
        let hint = if let Some(p) = &self.problem {
            RichText::new(p).color(c.bad)
        } else if !writable {
            RichText::new("Web links are download only. Put them on the left side.").color(c.muted)
        } else if items.is_empty() {
            RichText::new("Select files or folders on the left. Hold Ctrl or Shift for several.").color(c.muted)
        } else if !to_folder {
            RichText::new("Open the folder on the right where the files should go.").color(c.muted)
        } else {
            let files = if items.iter().any(|i| i.is_dir) { String::new() } else { format!("{} ", fmt_bytes(size)) };
            let place = if self.panes[1].conn.is_some() { format!("{} on {}", target, self.panes[1].place()) } else { target };
            RichText::new(format!("{files}to {place}")).color(c.muted)
        };
        ui.add(Label::new(hint).truncate());
        if go {
            self.start();
        }
    }

    fn handle_drops(&mut self, ctx: &Context) {
        let paths: Vec<_> = ctx.input(|i| i.raw.dropped_files.iter().map(|f| f.path().to_path_buf()).collect());
        // Dropped items are shown and selected on the left, so nothing starts by accident.
        if let Some(dir) = paths.first().and_then(|p| p.parent()) {
            let dir = dir.to_string_lossy().into_owned();
            self.panes[0].select_next = paths.iter().map(|p| p.to_string_lossy().into_owned()).collect();
            self.panes[0].selected.clear();
            self.load(0, Arc::new(Local::new(None)), None, dir);
        }
    }

    fn settle_jobs(&mut self, ctx: &Context) {
        let mut finished = false;
        for c in self.cards.iter_mut().filter(|c| !c.settled && c.job.is_finished()) {
            c.settled = true;
            c.open |= c.job.failure_count() > 0;
            finished = true;
        }
        if finished {
            ctx.send_viewport_cmd(ViewportCommand::RequestUserAttention(UserAttentionType::Informational));
            for side in 0..2 {
                if self.panes[side].loading.is_none() && self.panes[side].store.is_some() {
                    let dir = self.panes[side].dir.clone();
                    self.act(Action::Open(side, dir));
                }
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
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut Ui, _: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.receive(0);
        self.receive(1);
        self.handle_drops(&ctx);
        self.settle_jobs(&ctx);
        if ctx.input(|i| i.key_pressed(Key::F5)) {
            for side in 0..2 {
                self.act(Action::Open(side, self.panes[side].dir.clone()));
            }
        }

        let bar = |ui: &Ui, top, bottom| Frame::new().fill(colors(ui).page).inner_margin(Margin { left: 14, right: 14, top, bottom });
        Panel::top("top").frame(bar(ui, 10, 4)).show_separator_line(false).show(ui, |ui| self.top_bar(ui));
        let frame = bar(ui, 8, 12);
        Panel::bottom("transfers").frame(frame).resizable(true).default_size(190.0).size_range(90.0..=420.0).show(ui, |ui| transfers::ui(ui, &mut self.cards));
        Panel::bottom("actions").frame(bar(ui, 8, 8)).show_separator_line(false).show(ui, |ui| self.action_bar(ui));
        let mut actions = vec![];
        CentralPanel::default().frame(bar(ui, 4, 0)).show(ui, |ui| {
            let (connections, hidden) = (&self.settings.connections, self.settings.show_hidden);
            let [left, right] = &mut self.panes;
            const GAP: f32 = 12.0;
            let all = ui.available_rect_before_wrap();
            let (a, b) = all.split_left_right_at_x(all.center().x);
            for (pane, rect) in [(left, a.with_max_x(a.max.x - GAP / 2.0)), (right, b.with_min_x(b.min.x + GAP / 2.0))] {
                ui.scope_builder(UiBuilder::new().max_rect(rect), |ui| pane.ui(ui, connections, hidden, &mut actions));
            }
        });
        for a in actions {
            self.act(a);
        }
        if let Some(d) = &mut self.dialog {
            let sharing = self.server.as_ref().map(|(s, code)| {
                ctx.request_repaint_after(Duration::from_secs(1));
                let ip = if s.addr.ip().is_unspecified() { own_address().unwrap_or(s.addr.ip()) } else { s.addr.ip() };
                Sharing { address: ip.to_string(), code: code.clone(), peers: s.peers() }
            });
            let a = dialogs::show(&ctx, d, sharing.as_ref());
            self.answer(a);
        }
    }

    fn on_exit(&mut self, _: Option<&eframe::glow::Context>) {
        let _ = self.settings.save();
    }
}
