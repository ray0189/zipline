//! One side of the window: a place, a folder and its files.

use super::{Action, theme::*};
use eframe::egui::*;
use egui_extras::{Column, TableBuilder};
use egui_phosphor::regular as icon;
use std::collections::HashSet;
use std::sync::mpsc::Receiver;
use zipline::backend::{Entry, Store};
use zipline::fmt_bytes;
use zipline::profile::{Kind, Profile};

#[derive(Clone, Copy, PartialEq)]
pub enum Sort {
    Name,
    Size,
    Date,
}

/// Result of listing a folder in the background.
pub struct Listing {
    pub store: Store,
    pub conn: Option<Profile>,
    pub dir: String,
    pub entries: Vec<Entry>,
    /// The connection has just been made, as opposed to used again.
    pub fresh: bool,
}

pub struct Failed {
    pub error: anyhow::Error,
    /// Set if connecting failed, as opposed to opening a folder.
    pub conn: Option<(Profile, String)>,
}

pub struct Pane {
    pub side: usize,
    pub store: Option<Store>,
    /// `None` is this computer.
    pub conn: Option<Profile>,
    pub dir: String,
    pub address: String,
    pub entries: Vec<Entry>,
    pub selected: HashSet<String>,
    anchor: usize,
    sort: (Sort, bool),
    pub error: Option<String>,
    pub loading: Option<Receiver<Result<Listing, Failed>>>,
    /// Paths to select once the folder has loaded, used for files dropped onto the window.
    pub select_next: Vec<String>,
}

pub fn kind_icon(k: Option<Kind>) -> &'static str {
    match k {
        None => icon::DESKTOP,
        Some(Kind::Zipline) => icon::LIGHTNING,
        Some(Kind::Sftp) => icon::TERMINAL_WINDOW,
        Some(Kind::Smb) => icon::NETWORK,
        Some(Kind::S3 | Kind::WebDav) => icon::CLOUD,
        Some(Kind::Http) => icon::LINK,
        Some(Kind::Ftp | Kind::Ftps | Kind::FtpsImplicit) => icon::HARD_DRIVES,
    }
}

fn file_icon(name: &str) -> &'static str {
    let ext = name.rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default();
    match ext.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "bmp" | "svg" | "raw" | "tif" | "tiff" => icon::FILE_IMAGE,
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "wmv" => icon::FILE_VIDEO,
        "mp3" | "flac" | "wav" | "ogg" | "m4a" | "aac" => icon::FILE_AUDIO,
        "zip" | "7z" | "rar" | "gz" | "tar" | "xz" | "zst" | "iso" => icon::FILE_ZIP,
        "txt" | "md" | "pdf" | "doc" | "docx" | "log" => icon::FILE_TEXT,
        "rs" | "py" | "js" | "ts" | "c" | "cpp" | "h" | "json" | "toml" | "html" | "css" => icon::FILE_CODE,
        _ => icon::FILE,
    }
}

fn fmt_date(t: i64) -> String {
    use time::{OffsetDateTime, UtcOffset, macros::format_description};
    let Ok(utc) = OffsetDateTime::from_unix_timestamp(t) else { return String::new() };
    // Servers can send dates at the very end of the calendar.
    let local = utc.checked_to_offset(UtcOffset::local_offset_at(utc).unwrap_or(UtcOffset::UTC)).unwrap_or(utc);
    local.format(format_description!("[day padding:none] [month repr:short] [year] [hour]:[minute]")).unwrap_or_default()
}

impl Pane {
    pub fn new(side: usize) -> Self {
        Self {
            side,
            store: None,
            conn: None,
            dir: String::new(),
            address: String::new(),
            entries: vec![],
            selected: HashSet::new(),
            anchor: 0,
            sort: (Sort::Name, true),
            error: None,
            loading: None,
            select_next: vec![],
        }
    }

    pub fn place(&self) -> String {
        self.conn.as_ref().map(|c| c.title()).unwrap_or("This PC".into())
    }

    pub fn show_listing(&mut self, l: Listing) {
        let same_folder = self.dir == l.dir && self.conn.as_ref().map(|c| &c.id) == l.conn.as_ref().map(|c| &c.id);
        self.store = Some(l.store);
        self.conn = l.conn;
        self.dir = l.dir;
        self.address = self.dir.clone();
        self.entries = l.entries;
        self.error = None;
        self.anchor = 0;
        if same_folder {
            let still: HashSet<&String> = self.entries.iter().map(|e| &e.path).collect();
            self.selected.retain(|p| still.contains(p));
        } else {
            self.selected.clear();
        }
        self.selected.extend(self.select_next.drain(..));
        self.apply_sort();
        // A web link has exactly one file, so there is nothing to choose.
        if self.conn.as_ref().is_some_and(|c| c.kind == Kind::Http) {
            self.selected.extend(self.entries.iter().map(|e| e.path.clone()));
        }
    }

    fn apply_sort(&mut self) {
        let (by, up) = self.sort;
        self.entries.sort_by(|a, b| {
            let name = || a.name.to_lowercase().cmp(&b.name.to_lowercase());
            let o = match by {
                Sort::Name => name(),
                Sort::Size => a.size.cmp(&b.size).then_with(name),
                Sort::Date => a.mtime.cmp(&b.mtime).then_with(name),
            };
            // Folders stay on top either way.
            b.is_dir.cmp(&a.is_dir).then(if up { o } else { o.reverse() })
        });
    }

    pub fn chosen(&self) -> Vec<Entry> {
        self.entries.iter().filter(|e| self.selected.contains(&e.path)).cloned().collect()
    }

    /// Where copies go: the selected folder if there is exactly one, else the open folder.
    pub fn target(&self) -> String {
        match self.chosen().as_slice() {
            [one] if one.is_dir => one.path.clone(),
            _ => self.dir.clone(),
        }
    }

    fn click(&mut self, i: usize, visible: &[usize], m: Modifiers) {
        let path = self.entries[visible[i]].path.clone();
        if m.shift {
            let (a, b) = (self.anchor.min(i), self.anchor.max(i));
            if !m.command {
                self.selected.clear();
            }
            self.selected.extend(visible[a..=b.min(visible.len() - 1)].iter().map(|&k| self.entries[k].path.clone()));
            return;
        }
        self.anchor = i;
        if m.command {
            if !self.selected.remove(&path) {
                self.selected.insert(path);
            }
        } else {
            let only = self.selected.len() == 1 && self.selected.contains(&path);
            self.selected.clear();
            if !only {
                self.selected.insert(path);
            }
        }
    }

    pub fn ui(&mut self, ui: &mut Ui, connections: &[Profile], show_hidden: bool, actions: &mut Vec<Action>) {
        let side = self.side;
        ui.push_id(side, |ui| {
            card(ui).show(ui, |ui| {
                ui.set_min_size(ui.available_size());
                self.header(ui, connections, actions);
                self.address_bar(ui, actions);
                ui.add_space(2.0);
                self.files(ui, show_hidden, actions);
            });
        });
    }

    fn header(&mut self, ui: &mut Ui, connections: &[Profile], actions: &mut Vec<Action>) {
        let side = self.side;
        ui.horizontal(|ui| {
            ui.label(bold(if side == 0 { "From" } else { "To" }).size(17.0));
            ui.add_space(4.0);
            let title = format!("{}  {}  {}", kind_icon(self.conn.as_ref().map(|c| c.kind)), self.place(), icon::CARET_DOWN);
            let r = ui.menu_button(title, |ui| {
                ui.set_min_width(260.0);
                if ui.button(format!("{}  This PC", icon::DESKTOP)).clicked() {
                    actions.push(Action::ThisPc(side));
                    ui.close();
                }
                for c in connections {
                    ui.horizontal(|ui| {
                        let w = ui.available_width() - 40.0;
                        let b = Button::new(format!("{}  {}", kind_icon(Some(c.kind)), c.title())).truncate().min_size(vec2(w.max(180.0), 30.0));
                        if ui.add(b).clicked() {
                            actions.push(Action::Connect(side, c.clone(), None));
                            ui.close();
                        }
                        if icon_button(ui, icon::PENCIL_SIMPLE, &format!("Edit {}", c.title()), true) {
                            actions.push(Action::Edit(side, c.clone()));
                            ui.close();
                        }
                    });
                }
                ui.separator();
                if ui.button(format!("{}  Add a PC, server or cloud…", icon::PLUS)).clicked() {
                    actions.push(Action::Edit(side, Profile { kind: Kind::Zipline, ..Default::default() }));
                    ui.close();
                }
            });
            r.response.on_hover_text("Choose a computer, server or cloud");
            if self.loading.is_some() {
                ui.spinner();
            }
        });
    }

    fn address_bar(&mut self, ui: &mut Ui, actions: &mut Vec<Action>) {
        let side = self.side;
        ui.horizontal(|ui| {
            let parent = self.store.as_ref().and_then(|s| s.parent(&self.dir));
            if icon_button(ui, icon::ARROW_UP, "Up one folder", parent.is_some()) {
                actions.push(Action::Open(side, parent.unwrap()));
            }
            let hint = if self.conn.is_none() { "Type a folder, \\\\server\\share or a web link" } else { "Type a folder" };
            let edit = TextEdit::singleline(&mut self.address).hint_text(hint).desired_width(ui.available_width() - 90.0).margin(Margin::symmetric(8, 7));
            let r = ui.add(edit);
            if r.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
                actions.push(Action::Go(side, self.address.trim().to_string()));
            }
            if icon_button(ui, icon::ARROW_CLOCKWISE, "Refresh", self.store.is_some()) {
                actions.push(Action::Open(side, self.dir.clone()));
            }
            let can_create = self.store.is_some() && !(self.conn.is_none() && self.dir.is_empty()) && self.conn.as_ref().is_none_or(|c| c.kind != Kind::Http);
            if icon_button(ui, icon::FOLDER_PLUS, "New folder", can_create) {
                actions.push(Action::NewFolder(side));
            }
        });
    }

    fn files(&mut self, ui: &mut Ui, show_hidden: bool, actions: &mut Vec<Action>) {
        let c = colors(ui);
        if let Some(e) = &self.error {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(c.bad, icon::WARNING_CIRCLE);
                ui.colored_label(c.bad, e);
            });
        }
        let visible: Vec<usize> = (0..self.entries.len()).filter(|&i| show_hidden || !self.entries[i].hidden).collect();
        if visible.is_empty() {
            if self.loading.is_none() && self.error.is_none() {
                ui.add_space(24.0);
                ui.vertical_centered(|ui| ui.weak("This folder is empty"));
            }
            return;
        }
        let mut clicked = None;
        let mut resort = None;
        let wide = ui.available_width() > 430.0;
        let mut table = TableBuilder::new(ui)
            .id_salt("files")
            .sense(Sense::click())
            .auto_shrink(false)
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::remainder().at_least(120.0).clip(true))
            .column(Column::exact(80.0));
        if wide {
            table = table.column(Column::exact(140.0));
        }
        table
            .header(26.0, |mut h| {
                let columns = [("Name", Sort::Name), ("Size", Sort::Size), ("Modified", Sort::Date)];
                for (label, by) in columns.into_iter().take(if wide { 3 } else { 2 }) {
                    h.col(|ui| {
                        let mark = match self.sort {
                            (s, true) if s == by => icon::CARET_UP,
                            (s, false) if s == by => icon::CARET_DOWN,
                            _ => "",
                        };
                        let text = RichText::new(format!("{label} {mark}")).small().color(c.muted);
                        if ui.add(Button::new(text).frame(false)).on_hover_text("Click to sort").clicked() {
                            resort = Some(by);
                        }
                    });
                }
            })
            .body(|body| {
                body.rows(28.0, visible.len(), |mut row| {
                    let i = row.index();
                    let e = &self.entries[visible[i]];
                    row.set_selected(self.selected.contains(&e.path));
                    row.col(|ui| {
                        ui.add_space(4.0);
                        let (ic, color) = if e.is_dir { (icon::FOLDER, c.folder) } else { (file_icon(&e.name), c.muted) };
                        ui.label(RichText::new(ic).size(17.0).color(color));
                        let name = if e.is_link { format!("{} (link)", e.name) } else { e.name.clone() };
                        ui.add(Label::new(name).truncate());
                    });
                    row.col(|ui| {
                        if !e.is_dir {
                            ui.weak(if e.size_unknown { "unknown".into() } else { fmt_bytes(e.size) });
                        }
                    });
                    if wide {
                        row.col(|ui| {
                            ui.weak(e.mtime.map(fmt_date).unwrap_or_default());
                        });
                    }
                    let r = row.response();
                    r.widget_info(|| WidgetInfo::selected(Role::ListBoxOption, true, self.selected.contains(&e.path), &e.name));
                    if r.double_clicked() && e.is_dir {
                        actions.push(Action::Open(self.side, e.path.clone()));
                    } else if r.clicked() {
                        clicked = Some((i, r.ctx.input(|i| i.modifiers)));
                    }
                });
            });
        if let Some((i, m)) = clicked {
            self.click(i, &visible, m);
        }
        if let Some(by) = resort {
            // Biggest and newest first is what people look for.
            self.sort = if self.sort.0 == by { (by, !self.sort.1) } else { (by, by == Sort::Name) };
            self.apply_sort();
        }
        let no_focus = ui.memory(|m| m.focused().is_none());
        if self.side == 0 && no_focus && ui.input_mut(|i| i.consume_key(Modifiers::COMMAND, Key::A)) {
            self.selected = visible.iter().map(|&i| self.entries[i].path.clone()).collect();
        }
    }
}
