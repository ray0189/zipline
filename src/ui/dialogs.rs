//! Windows that ask something.

use super::{files::{Counter, count, details_ui, shown}, theme::*};
use eframe::egui::*;
use egui_phosphor::regular as icon;
use std::path::PathBuf;
use zipline::backend::{Entry, Store, sftp::UnknownHost};
use zipline::delete::Deletion;
use zipline::profile::{Kind, Profile};

pub enum Dialog {
    Connection(Box<ConnectionForm>),
    Trust { host: UnknownHost, profile: Profile, password: String },
    NewFolder { name: String },
    Rename { entry: Entry, store: Store, name: String },
    /// Asks before anything is deleted. The store is the one that was open when it asked.
    Delete { items: Vec<Entry>, store: Store, recycle: bool },
    Deleting(Deletion),
    Properties { entry: Entry, store: Option<Store>, counter: Counter },
    /// Files from another program were dropped onto the window.
    Drop(Dropped),
    Share { folders: Vec<String>, writable: bool, error: Option<String> },
    Quit,
}

/// Where dropped files will go is decided when they are dropped.
pub struct Dropped {
    pub paths: Vec<PathBuf>,
    pub store: Store,
    pub dir: String,
    /// How the folder is called in the question.
    pub title: String,
}

/// What the sharing window shows while sharing is on.
pub struct Sharing {
    pub address: String,
    pub code: String,
    pub peers: usize,
    /// What others really can open right now.
    pub folders: Vec<String>,
}

pub struct ConnectionForm {
    pub profile: Profile,
    pub password: String,
    pub remember: bool,
    pub is_new: bool,
    pub error: Option<String>,
    port: String,
    /// Everything but the code is known already.
    only_code: bool,
}

pub enum Answer {
    Open,
    Close,
    Connect { profile: Profile, password: String, remember: bool },
    Delete(String),
    Trust(UnknownHost, Profile, String),
    CreateFolder(String),
    Rename(String),
    DeleteItems,
    CopyDropped,
    StartSharing { folders: Vec<String>, writable: bool },
    StopSharing,
    NewCode,
    Quit,
}

impl ConnectionForm {
    pub fn new(profile: Profile, password: String, is_new: bool, error: Option<String>) -> Self {
        let port = if profile.port == 0 { String::new() } else { profile.port.to_string() };
        let only_code = is_new && profile.kind == Kind::Zipline && !profile.host.is_empty() && password.is_empty();
        Self { profile, password, remember: true, is_new, error, port, only_code }
    }

    fn row(ui: &mut Ui, label: &str, text: &mut String, hint: &str, secret: bool) -> Response {
        let l = ui.label(label);
        let r = ui.add(TextEdit::singleline(text).hint_text(hint).password(secret).desired_width(300.0).margin(Margin::symmetric(8, 7)));
        ui.end_row();
        r.labelled_by(l.id)
    }

    fn ui(&mut self, ui: &mut Ui) -> Answer {
        let c = colors(ui);
        ui.heading(bold(if self.is_new { "Add a PC, server or cloud" } else { "Edit connection" }));
        ui.add_space(6.0);
        let p = &mut self.profile;
        Grid::new("connection").num_columns(2).spacing([14.0, 9.0]).show(ui, |ui| {
            ui.label("Type");
            ComboBox::from_id_salt("kind").width(300.0).selected_text(p.kind.label()).show_ui(ui, |ui| {
                for k in Kind::ALL {
                    ui.selectable_value(&mut p.kind, k, k.label());
                }
            });
            ui.end_row();
            let (label, hint) = match p.kind {
                Kind::Zipline => ("Address", "192.168.1.20 or the name of the PC"),
                Kind::Smb => ("Share", r"\\nas\photos"),
                Kind::WebDav => ("Web address", "https://cloud.example.com/remote.php/dav/files/me"),
                Kind::S3 => ("Endpoint", "Leave empty for Amazon S3"),
                Kind::Http => ("Link", "https://example.com/file.zip"),
                _ => ("Server", "server.example.com or 192.168.1.20"),
            };
            let r = Self::row(ui, label, &mut p.host, hint, false);
            if self.is_new && !self.only_code && self.error.is_none() && ui.memory(|m| m.focused().is_none()) {
                r.request_focus();
            }
            if p.kind == Kind::S3 {
                Self::row(ui, "Bucket", &mut p.path, "my-bucket", false);
                Self::row(ui, "Region", &mut p.region, "us-east-1", false);
            }
            if p.kind.default_port() != 0 {
                Self::row(ui, "Port", &mut self.port, &p.kind.default_port().to_string(), false);
            }
            let (user, pass) = if p.kind == Kind::S3 { ("Access key", "Secret key") } else { ("User name", "Password") };
            let optional = match p.kind {
                Kind::Http | Kind::Ftp | Kind::Smb => "Optional",
                _ => "",
            };
            if p.kind == Kind::Zipline {
                let r = Self::row(ui, "Code", &mut self.password, "ABCDE-FGHJK-LMNPQ-RSTUV", false);
                if self.only_code && self.error.is_none() && ui.memory(|m| m.focused().is_none()) {
                    r.request_focus();
                }
            } else {
                Self::row(ui, user, &mut p.user, optional, false);
                let pass_hint = if p.kind == Kind::Sftp { "Password, or passphrase of the key" } else { optional };
                Self::row(ui, pass, &mut self.password, pass_hint, true);
            }
            if p.kind == Kind::Sftp {
                ui.label("Key file");
                ui.horizontal(|ui| {
                    ui.add(TextEdit::singleline(&mut p.key_file).hint_text("Optional").desired_width(212.0).margin(Margin::symmetric(8, 7)));
                    if ui.button("Browse…").clicked()
                        && let Some(f) = rfd::FileDialog::new().set_title("Choose an SSH key").pick_file()
                    {
                        p.key_file = f.to_string_lossy().into_owned();
                    }
                });
                ui.end_row();
            }
            Self::row(ui, "Name", &mut p.name, "Optional, shown in the list", false);
            ui.label("");
            ui.vertical(|ui| {
                ui.checkbox(&mut self.remember, if p.kind == Kind::Zipline { "Remember the code in Windows" } else { "Remember password in Windows" });
                if matches!(p.kind, Kind::Ftps | Kind::FtpsImplicit | Kind::WebDav | Kind::S3 | Kind::Http) {
                    ui.checkbox(&mut p.accept_any_cert, "Accept self-signed certificates")
                        .on_hover_text("Only for servers you run yourself. Others could read or change what you transfer.");
                }
            });
            ui.end_row();
        });
        if p.kind == Kind::Zipline {
            ui.label(RichText::new("Open Zipline on the other PC and press \"Share this PC\". It shows the address and the code.").small().color(c.muted));
        }
        if p.kind == Kind::Ftp {
            ui.label(RichText::new("FTP sends passwords and files unencrypted. Use SFTP or FTPS if the server offers it.").small().color(c.muted));
        }
        if let Some(e) = &self.error {
            ui.set_max_width(420.0);
            ui.add(Label::new(RichText::new(e).color(c.bad)).wrap());
        }
        ui.add_space(8.0);
        let mut answer = Answer::Open;
        ui.horizontal(|ui| {
            if primary(ui, "Connect", true, vec2(96.0, 32.0)) {
                match self.port.trim() {
                    "" => p.port = 0,
                    t => match t.parse() {
                        Ok(n) => p.port = n,
                        Err(_) => {
                            self.error = Some("The port has to be a number up to 65535".into());
                            return;
                        }
                    },
                }
                answer = Answer::Connect { profile: p.clone(), password: self.password.clone(), remember: self.remember };
            }
            if ui.button("Cancel").clicked() {
                answer = Answer::Close;
            }
            if !self.is_new {
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if ui.button(RichText::new(format!("{} Remove", icon::TRASH)).color(c.bad)).clicked() {
                        answer = Answer::Delete(p.id.clone());
                    }
                });
            }
        });
        answer
    }
}

/// The window behind "Share this PC".
fn share_ui(ui: &mut Ui, folders: &mut Vec<String>, writable: &mut bool, error: &Option<String>, on: Option<&Sharing>) -> Answer {
    let c = colors(ui);
    let mut a = Answer::Open;
    let access = |w: bool| if w { "Others can add, change and delete files there." } else { "Others can only copy files from there." };
    if let Some(s) = on {
        ui.heading(bold("This PC is shared"));
        for f in &s.folders {
            ui.add(Label::new(f).truncate());
        }
        ui.label(access(*writable));
        ui.label(RichText::new("On the other PC, open Zipline, click \"Add a PC, server or cloud…\" on the left and enter:").color(c.muted));
        Grid::new("sharing").num_columns(3).spacing([14.0, 9.0]).show(ui, |ui| {
            for (label, value) in [("Address", &s.address), ("Code", &s.code)] {
                ui.label(label);
                ui.add(Label::new(RichText::new(value).monospace().size(16.0)).selectable(true));
                if icon_button(ui, icon::COPY, &format!("Copy the {}", label.to_lowercase()), true) {
                    ui.ctx().copy_text(value.clone());
                }
                ui.end_row();
            }
        });
        let peers = match s.peers {
            0 => "Nobody is connected right now.".into(),
            1 => "1 PC is connected.".into(),
            n => format!("{n} PCs are connected."),
        };
        ui.label(RichText::new(format!("{peers} Sharing ends when you close Zipline.")).small().color(c.muted));
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            if primary(ui, "Done", true, vec2(90.0, 32.0)) {
                a = Answer::Close;
            }
            if ui.button("Stop sharing").clicked() {
                a = Answer::StopSharing;
            }
            if ui.button("New code").on_hover_text("Disconnects everyone. They need the new code to connect again").clicked() {
                a = Answer::NewCode;
            }
        });
        return a;
    }
    ui.heading(bold("Share this PC"));
    ui.label("Lets another PC with Zipline connect to the folders you choose here. The connection is encrypted and needs a code.");
    if folders.is_empty() {
        folders.push(String::new());
    }
    let several = folders.len() > 1;
    let mut remove = None;
    for (i, folder) in folders.iter_mut().enumerate() {
        ui.push_id(i, |ui| {
            ui.horizontal(|ui| {
                let l = ui.label("Folder");
                ui.add(TextEdit::singleline(folder).hint_text("Choose a folder").desired_width(230.0).margin(Margin::symmetric(8, 7))).labelled_by(l.id);
                if ui.button("Browse…").clicked()
                    && let Some(f) = rfd::FileDialog::new().set_title("Choose the folder to share").pick_folder()
                {
                    *folder = f.to_string_lossy().into_owned();
                }
                if several && icon_button(ui, icon::X, "Do not share this folder", true) {
                    remove = Some(i);
                }
            });
        });
    }
    if let Some(i) = remove {
        folders.remove(i);
    }
    if ui.button(format!("{}  Add another folder", icon::PLUS)).clicked() {
        folders.push(String::new());
    }
    ui.checkbox(writable, "Let others add, change and delete files");
    ui.label(RichText::new("Windows may ask whether Zipline can use the network. Allow it for private networks.").small().color(c.muted));
    if let Some(e) = error {
        ui.add(Label::new(RichText::new(e).color(c.bad)).wrap());
    }
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        if primary(ui, "Start sharing", folders.iter().any(|f| !f.trim().is_empty()), vec2(120.0, 32.0)) {
            a = Answer::StartSharing { folders: folders.iter().map(|f| f.trim().to_string()).filter(|f| !f.is_empty()).collect(), writable: *writable };
        }
        if ui.button("Cancel").clicked() {
            a = Answer::Close;
        }
    });
    a
}

pub fn show(ctx: &Context, dialog: &mut Dialog, sharing: Option<&Sharing>) -> Answer {
    let r = Modal::new(Id::unique("dialog")).frame(Frame::window(&ctx.global_style()).inner_margin(Margin::same(20))).show(ctx, |ui| {
        ui.set_max_width(440.0);
        ui.spacing_mut().item_spacing.y = 8.0;
        match dialog {
            Dialog::Connection(f) => f.ui(ui),
            Dialog::Trust { host, profile, password } => {
                ui.heading(bold(format!("Do you trust {}?", host.host)));
                ui.label("You are connecting to this server for the first time. If you can, compare this fingerprint with the one shown on the server:");
                ui.add(Label::new(RichText::new(&host.fingerprint).monospace()).selectable(true).wrap());
                ui.add_space(6.0);
                let mut a = Answer::Open;
                ui.horizontal(|ui| {
                    if primary(ui, "Trust and connect", true, vec2(140.0, 32.0)) {
                        a = Answer::Trust(host.clone(), profile.clone(), password.clone());
                    }
                    if ui.button("Cancel").clicked() {
                        a = Answer::Close;
                    }
                });
                a
            }
            Dialog::NewFolder { name } => {
                ui.heading(bold("New folder"));
                let r = ui.add(TextEdit::singleline(name).hint_text("Folder name").desired_width(300.0).margin(Margin::symmetric(8, 7)));
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                if !enter {
                    r.request_focus();
                }
                let ok = !name.trim().is_empty();
                let mut a = Answer::Open;
                ui.horizontal(|ui| {
                    if primary(ui, "Create", ok, vec2(90.0, 32.0)) || enter && ok {
                        a = Answer::CreateFolder(name.trim().to_string());
                    }
                    if ui.button("Cancel").clicked() {
                        a = Answer::Close;
                    }
                });
                a
            }
            Dialog::Rename { entry, store, name } => {
                ui.heading(bold(format!("Rename \"{}\"", shown(&entry.name))));
                let r = ui.add(TextEdit::singleline(name).desired_width(380.0).margin(Margin::symmetric(8, 7)));
                let enter = r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                if !enter {
                    r.request_focus();
                }
                let new = name.trim();
                let valid = store.clean_name(new) == new;
                if !new.is_empty() && !valid {
                    ui.colored_label(colors(ui).bad, "This name cannot be used there.");
                }
                let ok = !new.is_empty() && valid && new != entry.name;
                let mut a = Answer::Open;
                ui.horizontal(|ui| {
                    if primary(ui, "Rename", ok, vec2(90.0, 32.0)) || enter && ok {
                        a = Answer::Rename(new.to_string());
                    }
                    if ui.button("Cancel").clicked() {
                        a = Answer::Close;
                    }
                });
                a
            }
            Dialog::Delete { items, recycle, .. } => {
                let what = match items.as_slice() {
                    [one] => format!("\"{}\"", shown(&one.name)),
                    many => count(many.len(), "item", "items"),
                };
                let folders = items.iter().any(|e| e.is_dir && !e.is_link);
                let bin = if cfg!(windows) { "Recycle Bin" } else { "trash" };
                ui.add(Label::new(if *recycle { bold(format!("Move {what} to the {bin}?")) } else { bold(format!("Delete {what} permanently?")) }.heading()).wrap());
                if !*recycle {
                    let all = if folders { "Everything inside is deleted too. " } else { "" };
                    ui.label(format!("{all}This cannot be undone."));
                }
                ui.add_space(6.0);
                let mut a = Answer::Open;
                ui.horizontal(|ui| {
                    let b = Button::new(RichText::new(format!("{}  Delete", icon::TRASH)).color(colors(ui).bad)).min_size(vec2(100.0, 32.0));
                    if ui.add(b).clicked() {
                        a = Answer::DeleteItems;
                    }
                    if ui.button("Cancel").clicked() {
                        a = Answer::Close;
                    }
                });
                a
            }
            Dialog::Deleting(d) => {
                ui.heading(bold("Deleting…"));
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(if d.is_cancelled() { "Stopping…".into() } else { format!("{} deleted", count(d.deleted(), "item", "items")) });
                });
                ui.ctx().request_repaint_after(std::time::Duration::from_millis(100));
                if ui.add_enabled(!d.is_cancelled(), Button::new("Stop")).clicked() { Answer::Close } else { Answer::Open }
            }
            Dialog::Properties { entry, store, counter } => {
                ui.set_min_width(380.0);
                details_ui(ui, entry, store.as_ref(), counter);
                ui.add_space(6.0);
                if ui.button("Close").clicked() || ui.input(|i| i.key_pressed(Key::Enter)) { Answer::Close } else { Answer::Open }
            }
            Dialog::Drop(d) => {
                let what = match d.paths.as_slice() {
                    [one] => format!("\"{}\"", one.file_name().unwrap_or(one.as_os_str()).to_string_lossy()),
                    many => count(many.len(), "item", "items"),
                };
                ui.heading(bold(format!("Copy {what} here?")));
                ui.label(format!("The copy goes into {}. The originals stay where they are.", d.title));
                ui.add_space(6.0);
                let mut a = Answer::Open;
                ui.horizontal(|ui| {
                    if primary(ui, "Copy here", true, vec2(110.0, 32.0)) {
                        a = Answer::CopyDropped;
                    }
                    if ui.button("Cancel").clicked() {
                        a = Answer::Close;
                    }
                });
                a
            }
            Dialog::Share { folders, writable, error } => share_ui(ui, folders, writable, error, sharing),
            Dialog::Quit => {
                ui.heading(bold("Stop the transfer and quit?"));
                ui.label("Files that are already copied stay. Copy the same items again later to continue with the rest.");
                let mut a = Answer::Open;
                ui.horizontal(|ui| {
                    if primary(ui, "Keep going", true, vec2(110.0, 32.0)) {
                        a = Answer::Close;
                    }
                    if ui.button("Stop and quit").clicked() {
                        a = Answer::Quit;
                    }
                });
                a
            }
        }
    });
    // A click outside must not throw away a half-filled form, but Escape may.
    if ctx.input(|i| i.key_pressed(Key::Escape)) && matches!(r.inner, Answer::Open) { Answer::Close } else { r.inner }
}
