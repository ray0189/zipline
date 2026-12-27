//! The list of files, for an open folder and for search results.

use super::{Action, theme::*};
use eframe::egui::*;
use egui_extras::{Column, TableBuilder};
use egui_phosphor::regular as icon;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use zipline::backend::Entry;
use zipline::fmt_bytes;

#[derive(Clone, Copy, PartialEq)]
pub enum Sort {
    Name,
    Folder,
    Date,
    Type,
    Size,
}

const ROW: f32 = 28.0;
/// From one row to the next, with the space around the cells.
const PITCH: f32 = 32.0;

enum Scroll {
    /// Back to where the list was before.
    To(f32),
    /// Just far enough to see this entry.
    Entry(usize),
}

pub struct FileList {
    entries: Vec<Entry>,
    /// Indexes of the entries that are shown, in order.
    rows: Vec<usize>,
    selected: HashSet<usize>,
    /// Where a selection with Shift starts, and the entry that was touched last.
    anchor: Option<usize>,
    cursor: Option<usize>,
    pub sort: (Sort, bool),
    pub show_hidden: bool,
    /// Search results say in which folder each one is.
    is_results: bool,
    scroll: Option<Scroll>,
    pub offset: f32,
    page: usize,
    typed: (String, Option<Instant>),
    /// The row that the Tab key or a screen reader has reached.
    pub focused: Option<Id>,
}

fn extension(name: &str) -> String {
    name.rsplit_once('.').filter(|(stem, _)| !stem.is_empty()).map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default()
}

fn file_icon(name: &str) -> &'static str {
    match extension(name).as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "heic" | "bmp" | "svg" | "raw" | "tif" | "tiff" => icon::FILE_IMAGE,
        "mp4" | "mkv" | "mov" | "avi" | "webm" | "wmv" => icon::FILE_VIDEO,
        "mp3" | "flac" | "wav" | "ogg" | "m4a" | "aac" => icon::FILE_AUDIO,
        "zip" | "7z" | "rar" | "gz" | "tar" | "xz" | "zst" | "iso" => icon::FILE_ZIP,
        "txt" | "md" | "pdf" | "doc" | "docx" | "log" => icon::FILE_TEXT,
        "rs" | "py" | "js" | "ts" | "c" | "cpp" | "h" | "json" | "toml" | "html" | "css" => icon::FILE_CODE,
        _ => icon::FILE,
    }
}

fn kind(e: &Entry) -> String {
    match extension(&e.name) {
        _ if e.is_link => "Link".into(),
        _ if e.is_dir => "Folder".into(),
        x if x.is_empty() || x.len() > 8 => "File".into(),
        x => format!("{} file", x.to_uppercase()),
    }
}

fn fmt_date(t: i64) -> String {
    use time::{OffsetDateTime, UtcOffset, macros::format_description};
    let Ok(utc) = OffsetDateTime::from_unix_timestamp(t) else { return String::new() };
    // Servers can send dates at the very end of the calendar.
    let local = utc.checked_to_offset(UtcOffset::local_offset_at(utc).unwrap_or(UtcOffset::UTC)).unwrap_or(utc);
    local.format(format_description!("[day padding:none] [month repr:short] [year] [hour]:[minute]")).unwrap_or_default()
}

pub fn count(n: usize, one: &str, many: &str) -> String {
    let digits = n.to_string();
    let mut s = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            s.push(',');
        }
        s.push(c);
    }
    format!("{s} {}", if n == 1 { one } else { many })
}

impl FileList {
    pub fn new(entries: Vec<Entry>, sort: (Sort, bool), show_hidden: bool, is_results: bool) -> Self {
        let mut l = Self {
            entries,
            rows: vec![],
            selected: HashSet::new(),
            anchor: None,
            cursor: None,
            sort,
            show_hidden,
            is_results,
            scroll: Some(Scroll::To(0.0)),
            offset: 0.0,
            page: 10,
            typed: Default::default(),
            focused: None,
        };
        l.arrange();
        l
    }

    /// Show a newer listing of the same folder. Selection and scroll position stay.
    pub fn refresh(&mut self, entries: Vec<Entry>) {
        let old = std::mem::replace(&mut self.entries, entries);
        if !self.selected.is_empty() || self.cursor.is_some() {
            let now: HashMap<&str, usize> = self.entries.iter().enumerate().map(|(i, e)| (e.path.as_str(), i)).collect();
            let find = |i: usize| now.get(old[i].path.as_str()).copied();
            self.selected = self.selected.iter().filter_map(|&i| find(i)).collect();
            self.anchor = self.anchor.and_then(find);
            self.cursor = self.cursor.and_then(find);
        }
        self.arrange();
    }

    /// Add more search results.
    pub fn add(&mut self, more: Vec<Entry>) {
        if !more.is_empty() {
            self.entries.extend(more);
            self.arrange();
        }
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    /// All names in the folder, shown or not.
    pub fn names(&self) -> impl Iterator<Item = &str> {
        self.entries.iter().map(|e| e.name.as_str())
    }

    /// Sort and filter again.
    pub fn arrange(&mut self) {
        let (by, up) = self.sort;
        let e = &self.entries;
        let mut keys: Vec<(usize, String, String)> = (0..e.len())
            .filter(|&i| self.show_hidden || !e[i].hidden)
            .map(|i| {
                let first = match by {
                    Sort::Type => kind(&e[i]).to_lowercase(),
                    Sort::Folder => e[i].path[..e[i].path.len().saturating_sub(e[i].name.len())].to_lowercase(),
                    _ => String::new(),
                };
                (i, first, e[i].name.to_lowercase())
            })
            .collect();
        keys.sort_by(|a, b| {
            let (x, y) = (&e[a.0], &e[b.0]);
            let o = match by {
                Sort::Size => x.size.cmp(&y.size),
                Sort::Date => x.mtime.cmp(&y.mtime),
                _ => a.1.cmp(&b.1),
            };
            let o = o.then_with(|| a.2.cmp(&b.2)).then_with(|| x.path.cmp(&y.path));
            // Folders stay on top either way.
            y.is_dir.cmp(&x.is_dir).then(if up { o } else { o.reverse() })
        });
        self.rows = keys.into_iter().map(|k| k.0).collect();
        // Nothing that cannot be seen may be selected, or it would be copied by surprise.
        if !self.show_hidden {
            self.selected.retain(|&i| !e[i].hidden);
        }
    }

    pub fn chosen(&self) -> Vec<Entry> {
        self.rows.iter().filter(|i| self.selected.contains(i)).map(|&i| self.entries[i].clone()).collect()
    }

    pub fn has_selection(&self) -> bool {
        !self.selected.is_empty()
    }

    pub fn select_all(&mut self) {
        self.selected = self.rows.iter().copied().collect();
    }

    pub fn clear_selection(&mut self) {
        self.selected.clear();
    }

    /// Select these entries and make them visible.
    pub fn select_paths(&mut self, paths: &[String], scroll: bool) {
        let wanted: HashSet<&String> = paths.iter().collect();
        self.selected = self.rows.iter().copied().filter(|&i| wanted.contains(&self.entries[i].path)).collect();
        self.cursor = self.rows.iter().copied().find(|i| self.selected.contains(i));
        self.anchor = self.cursor;
        if scroll && let Some(i) = self.cursor {
            self.scroll = Some(Scroll::Entry(i));
        }
    }

    pub fn scroll_to(&mut self, offset: f32) {
        self.scroll = Some(Scroll::To(offset));
    }

    /// What is in the list, for the line below it.
    pub fn summary(&self) -> String {
        let mut s = count(self.rows.len(), "item", "items");
        if !self.selected.is_empty() {
            s += &format!("  ·  {} selected", self.selected.len());
            let chosen = || self.selected.iter().map(|&i| &self.entries[i]);
            if !chosen().any(|e| e.is_dir) {
                s += &format!(", {}", fmt_bytes(chosen().map(|e| e.size).sum()));
            }
        }
        s
    }

    fn click(&mut self, i: usize, shift: bool, add: bool) {
        self.cursor = Some(i);
        if shift {
            let row = |i: usize| self.rows.iter().position(|&r| r == i);
            let to = row(i).unwrap_or(0);
            let from = self.anchor.and_then(row).unwrap_or(to);
            if !add {
                self.selected.clear();
            }
            self.selected.extend(&self.rows[from.min(to)..=from.max(to)]);
            return;
        }
        self.anchor = Some(i);
        if !add {
            self.selected.clear();
        }
        if !self.selected.remove(&i) {
            self.selected.insert(i);
        }
    }

    /// Move through the list with the keyboard. Returns whether the key was used.
    pub fn key(&mut self, key: Key, shift: bool) -> bool {
        let last = self.rows.len().saturating_sub(1);
        let at = self.cursor.and_then(|c| self.rows.iter().position(|&r| r == c));
        let to = match key {
            Key::ArrowDown => at.map_or(0, |a| (a + 1).min(last)),
            Key::ArrowUp => at.map_or(0, |a| a.saturating_sub(1)),
            Key::PageDown => (at.unwrap_or(0) + self.page).min(last),
            Key::PageUp => at.unwrap_or(0).saturating_sub(self.page),
            Key::Home => 0,
            Key::End => last,
            _ => return false,
        };
        if let Some(&i) = self.rows.get(to) {
            self.click(i, shift, false);
            self.scroll = Some(Scroll::Entry(i));
        }
        true
    }

    /// Jump to the first name that starts with what was typed.
    pub fn type_to_select(&mut self, text: &str) {
        let (typed, since) = &mut self.typed;
        if since.is_none_or(|t| t.elapsed() > Duration::from_secs(1)) {
            typed.clear();
        }
        *since = Some(Instant::now());
        typed.push_str(&text.to_lowercase());
        let hit = self.rows.iter().copied().find(|&i| self.entries[i].name.to_lowercase().starts_with(typed.as_str()));
        if let Some(i) = hit {
            self.click(i, false, false);
            self.scroll = Some(Scroll::Entry(i));
        }
    }

    /// What Enter does with the selection.
    pub fn open_selected(&self, actions: &mut Vec<Action>) {
        if let [one] = self.chosen().as_slice() {
            actions.push(if one.is_dir { Action::Open(one.path.clone()) } else { Action::OpenFile });
        }
    }

    /// `folder` names the folder of a search result.
    pub fn ui(&mut self, ui: &mut Ui, can_paste: bool, folder: impl Fn(&Entry) -> String, actions: &mut Vec<Action>) {
        let c = colors(ui);
        let area = ui.available_rect_before_wrap();
        // Below the rows, so it only gets the clicks that hit none of them.
        let empty = ui.interact(area, ui.scope_id().with("empty"), Sense::click());
        if empty.clicked() {
            self.selected.clear();
        }
        empty.context_menu(|ui| {
            menu_item(ui, icon::CLIPBOARD, "Paste", can_paste, Action::Paste, actions);
            menu_item(ui, icon::FOLDER_PLUS, "New folder", can_paste, Action::NewFolder, actions);
            menu_item(ui, icon::ARROW_CLOCKWISE, "Refresh", true, Action::Refresh, actions);
            menu_item(ui, icon::CHECKS, "Select all", !self.rows.is_empty(), Action::SelectAll, actions);
        });

        let width = ui.available_width();
        let mut columns = vec![("Name", Sort::Name)];
        if self.is_results {
            columns.push(("Folder", Sort::Folder));
        }
        columns.push(("Date modified", Sort::Date));
        if width > if self.is_results { 760.0 } else { 540.0 } {
            columns.push(("Type", Sort::Type));
        }
        columns.push(("Size", Sort::Size));

        self.page = ((area.height() - 30.0) / PITCH).max(1.0) as usize;
        let mut table = TableBuilder::new(ui)
            .id_salt("files")
            .sense(Sense::click())
            .auto_shrink(false)
            .min_scrolled_height(40.0)
            .animate_scrolling(false)
            .cell_layout(Layout::left_to_right(Align::Center));
        for (_, by) in &columns {
            table = table.column(match by {
                Sort::Name => Column::remainder().at_least(120.0).clip(true),
                Sort::Folder => Column::exact((width * 0.26).clamp(120.0, 340.0)).clip(true),
                Sort::Date => Column::exact(140.0),
                Sort::Type => Column::exact(110.0).clip(true),
                Sort::Size => Column::exact(84.0),
            });
        }
        table = match self.scroll.take() {
            Some(Scroll::To(y)) => table.vertical_scroll_offset(y),
            Some(Scroll::Entry(i)) => match self.rows.iter().position(|&r| r == i) {
                Some(row) => table.scroll_to_row(row, None),
                None => table,
            },
            None => table,
        };
        let (mut clicked, mut menu_on, mut resort) = (None, None, None);
        self.focused = None;
        let out = table
            .header(26.0, |mut h| {
                for &(label, by) in &columns {
                    h.col(|ui| {
                        let mark = match self.sort {
                            (s, true) if s == by => icon::CARET_UP,
                            (s, false) if s == by => icon::CARET_DOWN,
                            _ => "",
                        };
                        let text = RichText::new(format!("{label} {mark}")).small().color(c.muted);
                        let layout = if by == Sort::Size { Layout::right_to_left(Align::Center) } else { Layout::left_to_right(Align::Center) };
                        ui.with_layout(layout, |ui| {
                            if ui.add(Button::new(text).frame(false)).on_hover_text("Click to sort").clicked() {
                                resort = Some(by);
                            }
                        });
                    });
                }
            })
            .body(|body| {
                body.rows(ROW, self.rows.len(), |mut row| {
                    let i = self.rows[row.index()];
                    let e = &self.entries[i];
                    row.set_selected(self.selected.contains(&i));
                    for &(_, by) in &columns {
                        row.col(|ui| match by {
                            Sort::Name => {
                                ui.add_space(4.0);
                                let (ic, color) = if e.is_dir { (icon::FOLDER, c.folder) } else { (file_icon(&e.name), c.muted) };
                                ui.label(RichText::new(ic).size(17.0).color(color));
                                ui.add(Label::new(&e.name).truncate());
                            }
                            Sort::Folder => {
                                let f = folder(e);
                                ui.add(Label::new(RichText::new(&f).color(c.muted)).truncate());
                            }
                            Sort::Date => {
                                ui.weak(e.mtime.map(fmt_date).unwrap_or_default());
                            }
                            Sort::Type => {
                                ui.add(Label::new(RichText::new(kind(e)).color(c.muted)).truncate());
                            }
                            Sort::Size => {
                                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                    ui.add_space(4.0);
                                    if !e.is_dir {
                                        ui.weak(if e.size_unknown { "unknown".into() } else { fmt_bytes(e.size) });
                                    }
                                });
                            }
                        });
                    }
                    let r = row.response();
                    r.widget_info(|| WidgetInfo::selected(Role::ListBoxOption, true, self.selected.contains(&i), &e.name));
                    if r.has_focus() {
                        self.focused = Some(r.id);
                    }
                    if r.double_clicked() {
                        actions.push(if e.is_dir { Action::Open(e.path.clone()) } else { Action::OpenFile });
                    } else if r.clicked() {
                        clicked = Some((i, r.ctx.input(|i| i.modifiers)));
                    } else if r.secondary_clicked() {
                        menu_on = Some(i);
                    }
                    r.context_menu(|ui| {
                        menu_item(ui, icon::FOLDER_OPEN, "Open", e.is_dir, Action::Open(e.path.clone()), actions);
                        if self.is_results {
                            menu_item(ui, icon::MAP_PIN, "Open file location", true, Action::Location(e.path.clone()), actions);
                        }
                        ui.separator();
                        menu_item(ui, icon::COPY, "Copy", true, Action::Copy, actions);
                        menu_item(ui, icon::SCISSORS, "Cut", true, Action::Cut, actions);
                        menu_item(ui, icon::CLIPBOARD, "Paste", can_paste, Action::Paste, actions);
                        ui.separator();
                        menu_item(ui, icon::FOLDER_PLUS, "New folder", can_paste, Action::NewFolder, actions);
                    });
                });
            });
        self.offset = out.state.clamped_offset().y;
        if let Some((i, m)) = clicked {
            self.click(i, m.shift, m.command);
        }
        // The menu is about everything that is selected, so it starts with the item under it.
        if let Some(i) = menu_on.filter(|i| !self.selected.contains(i)) {
            self.click(i, false, false);
        }
        if let Some(by) = resort {
            // Biggest and newest first is what people look for.
            self.sort = if self.sort.0 == by { (by, !self.sort.1) } else { (by, !matches!(by, Sort::Size | Sort::Date)) };
            self.arrange();
        }
    }
}

pub fn menu_item(ui: &mut Ui, icon: &str, label: &str, enabled: bool, action: Action, actions: &mut Vec<Action>) {
    ui.set_min_width(190.0);
    let r = ui.add_enabled(enabled, Button::new(format!("{icon}   {label}")));
    r.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
    if r.clicked() {
        actions.push(action);
        ui.close();
    }
}
