//! The list of files, for an open folder and for search results.

use super::{Action, theme::*};
use eframe::egui::*;
use egui_extras::{Column, TableBody, TableBuilder};
use egui_phosphor::regular as icon;
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};
use zipline::backend::{Entry, Store};
use zipline::fmt_bytes;
use zipline::search::Search;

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
    pub counter: Counter,
    /// Only names, for the view with columns.
    pub compact: bool,
}

/// Knows what is inside of folders the mouse has rested on.
#[derive(Default)]
pub struct Counter {
    known: HashMap<String, Contents>,
    /// The folder that is being counted, while the mouse is on it.
    now: Option<(String, Search)>,
}

impl Counter {
    #[cfg(test)]
    pub fn known(&self, path: &str) -> Option<Contents> {
        self.known.get(path).copied()
    }

    /// What is inside of a folder, and whether that is all. Starts counting if nobody has yet.
    pub fn look(&mut self, path: &str, store: &Store, ctx: &Context) -> (Contents, bool) {
        if let Some(c) = self.known.get(path) {
            return (*c, true);
        }
        if self.now.as_ref().is_none_or(|c| c.0 != path) {
            let ctx = ctx.clone();
            self.now = Some((path.into(), Search::measure(store.clone(), path.into(), move || ctx.request_repaint())));
        }
        let s = &self.now.as_ref().unwrap().1;
        let done = s.is_done();
        // The folder itself does not count.
        let c = Contents { files: s.files(), folders: (s.folders() + s.skipped()).saturating_sub(1), bytes: s.bytes(), skipped: s.skipped() };
        if done {
            self.known.insert(path.into(), c);
            self.now = None;
        } else {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        (c, done)
    }
}

/// What is possible in the open folder.
#[derive(Clone, Copy)]
pub struct Can {
    pub paste: bool,
    /// Rename and delete.
    pub change: bool,
    /// What is deleted goes to the Recycle Bin.
    pub recycle: bool,
}

#[derive(Clone, Copy)]
pub struct Contents {
    pub files: usize,
    pub folders: usize,
    pub bytes: u64,
    /// Folders that could not be opened, so there is more than this.
    pub skipped: usize,
}

/// Macs and Windows shares replace characters that Windows does not allow by others that no font has.
pub fn shown(name: &str) -> Cow<'_, str> {
    let real = |c: char| match c as u32 {
        n @ 0xF020..=0xF029 => ['"', '*', ':', '<', '>', '?', '\\', '|', ' ', '.'][n as usize - 0xF020],
        _ => c,
    };
    if name.chars().any(|c| real(c) != c) { name.chars().map(real).collect::<String>().into() } else { name.into() }
}

/// `rw-r--r--`
fn fmt_mode(mode: u32) -> String {
    (0..9).map(|i| if mode & (0o400 >> i) != 0 { ['r', 'w', 'x'][i % 3] } else { '-' }).collect()
}

/// Everything known about an entry, line by line.
fn details(e: &Entry, inside: Option<(Contents, bool)>) -> Vec<(&'static str, String)> {
    let size = |n: u64| if n < 1000 { fmt_bytes(n) } else { format!("{} ({})", fmt_bytes(n), count(n as usize, "byte", "bytes")) };
    let mut l = vec![("Type", kind(e))];
    match inside {
        Some((c, done)) => {
            let more = if !done { " so far…" } else if c.skipped > 0 { " or more" } else { "" };
            l.push(("Size", if done { size(c.bytes) + more } else { fmt_bytes(c.bytes) + more }));
            l.push(("Contains", format!("{}, {}", count(c.files, "file", "files"), count(c.folders, "folder", "folders"))));
            if c.skipped > 0 {
                l.push(("Not counted", format!("{} that could not be opened", count(c.skipped, "folder", "folders"))));
            }
        }
        None if e.is_dir || e.is_link => {}
        None => l.push(("Size", if e.size_unknown { "unknown".into() } else { size(e.size) })),
    }
    l.extend(e.mtime.map(|t| ("Modified", fmt_date(t))).filter(|d| !d.1.is_empty()));
    l.extend(e.mode.map(|m| ("Permissions", fmt_mode(m))));
    if e.hidden {
        l.push(("Hidden", "yes".into()));
    }
    l.push(("Location", e.path.clone()));
    l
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

/// The name of an entry, and everything known about it. Folders are only counted with a `store`.
pub fn details_ui(ui: &mut Ui, e: &Entry, store: Option<&Store>, counter: &mut Counter) {
    let muted = colors(ui).muted;
    let inside = store.filter(|_| e.is_dir && !e.is_link).map(|s| counter.look(&e.path, s, ui.ctx()));
    ui.add(Label::new(bold(shown(&e.name))).wrap());
    ui.add_space(2.0);
    Grid::new("details").num_columns(2).spacing([12.0, 4.0]).show(ui, |ui| {
        for (what, value) in details(e, inside) {
            ui.label(RichText::new(what).small().color(muted));
            ui.scope(|ui| {
                ui.set_max_width(320.0);
                ui.add(Label::new(RichText::new(shown(&value)).small()).wrap());
            });
            ui.end_row();
        }
    });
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
            counter: Counter::default(),
            compact: false,
        };
        l.arrange();
        l
    }

    /// Show a newer listing of the same folder. Selection and scroll position stay.
    pub fn refresh(&mut self, entries: Vec<Entry>) {
        let old = std::mem::replace(&mut self.entries, entries);
        self.counter = Counter::default();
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

    pub fn has_one(&self) -> bool {
        self.selected.len() == 1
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

    /// Somebody is typing the start of a name, which can have spaces.
    pub fn is_typing(&self) -> bool {
        self.typed.1.is_some_and(|t| t.elapsed() < Duration::from_secs(1))
    }

    /// The only selected entry.
    pub fn single(&self) -> Option<&Entry> {
        self.selected.iter().next().filter(|_| self.selected.len() == 1).map(|&i| &self.entries[i])
    }

    /// Show it as a column next to the open folder. `way` is the entry that leads there. Returns the entry
    /// that was clicked.
    pub fn side_ui(&mut self, ui: &mut Ui, way: Option<&str>) -> Option<Entry> {
        let c = colors(ui);
        let mut area = ScrollArea::vertical().id_salt("side").auto_shrink(false);
        // Scrolled to where it was as the open folder, or else to the way.
        match self.scroll.take() {
            Some(Scroll::To(y)) if y > 0.0 => area = area.vertical_scroll_offset(y),
            Some(_) => {
                let at = self.rows.iter().position(|&i| Some(self.entries[i].path.as_str()) == way).unwrap_or(0) as f32 * PITCH;
                area = area.vertical_scroll_offset((at - ui.available_height() / 2.0).max(0.0));
            }
            None => {}
        }
        let mut clicked = None;
        ui.spacing_mut().item_spacing.y = PITCH - ROW;
        let out = area.show_rows(ui, ROW, self.rows.len(), |ui, range| {
            for &i in &self.rows[range] {
                let e = &self.entries[i];
                let (rect, r) = ui.allocate_exact_size(vec2(ui.available_width(), ROW), Sense::click());
                r.widget_info(|| WidgetInfo::selected(Role::ListBoxOption, true, way == Some(e.path.as_str()), &e.name));
                if way == Some(e.path.as_str()) {
                    ui.painter().rect_filled(rect, 4, c.selected.gamma_multiply(0.6));
                } else if r.hovered() {
                    ui.painter().rect_filled(rect, 4, c.hover);
                }
                ui.scope_builder(UiBuilder::new().max_rect(rect.shrink2(vec2(4.0, 0.0))).layout(Layout::left_to_right(Align::Center)), |ui| {
                    let (ic, color) = if e.is_dir { (icon::FOLDER, c.folder) } else { (file_icon(&e.name), c.muted) };
                    ui.label(RichText::new(ic).size(17.0).color(color));
                    ui.add(Label::new(shown(&e.name)).truncate().selectable(false).show_tooltip_when_elided(false));
                });
                if r.on_hover_text(shown(&e.name)).clicked() {
                    clicked = Some(e.clone());
                }
            }
        });
        self.offset = out.state.clamped_offset().y;
        clicked
    }

    /// What Enter does with the selection.
    pub fn open_selected(&self, actions: &mut Vec<Action>) {
        if let [one] = self.chosen().as_slice() {
            actions.push(if one.is_dir { Action::Open(one.path.clone()) } else { Action::OpenFile(one.path.clone()) });
        }
    }

    /// `folder` names the folder of a search result. Folders are only counted with a `store`.
    pub fn ui(&mut self, ui: &mut Ui, store: Option<&Store>, can: Can, folder: impl Fn(&Entry) -> String, actions: &mut Vec<Action>) {
        let Can { paste: can_paste, change: can_change, recycle: can_recycle } = can;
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
        if !self.compact {
            columns.push(("Date modified", Sort::Date));
        }
        if !self.compact && width > if self.is_results { 760.0 } else { 540.0 } {
            columns.push(("Type", Sort::Type));
        }
        if !self.compact {
            columns.push(("Size", Sort::Size));
        }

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
        let mut hovered = false;
        self.focused = None;
        let compact = self.compact;
        let show = |body: TableBody<'_>| {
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
                                if compact && e.is_dir {
                                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                                        ui.label(RichText::new(icon::CARET_RIGHT).size(12.0).color(c.muted));
                                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                            ui.add(Label::new(shown(&e.name)).truncate().show_tooltip_when_elided(false));
                                        });
                                    });
                                } else {
                                    ui.add(Label::new(shown(&e.name)).truncate().show_tooltip_when_elided(false));
                                }
                            }
                            Sort::Folder => {
                                let f = folder(e);
                                ui.add(Label::new(RichText::new(&f).color(c.muted)).truncate().show_tooltip_when_elided(false));
                            }
                            Sort::Date => {
                                ui.weak(e.mtime.map(fmt_date).unwrap_or_default());
                            }
                            Sort::Type => {
                                ui.add(Label::new(RichText::new(kind(e)).color(c.muted)).truncate().show_tooltip_when_elided(false));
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
                        actions.push(if e.is_dir { Action::Open(e.path.clone()) } else { Action::OpenFile(e.path.clone()) });
                    } else if r.clicked() {
                        clicked = Some((i, r.ctx.input(|i| i.modifiers)));
                    } else if r.secondary_clicked() {
                        menu_on = Some(i);
                    }
                    Tooltip::for_enabled(&r).at_pointer().gap(16.0).width(420.0).show(|ui| {
                        hovered = true;
                        details_ui(ui, e, store, &mut self.counter);
                    });
                    r.context_menu(|ui| {
                        // The entry under the mouse is selected by the time the menu is used.
                        let one = !self.selected.contains(&i) || self.selected.len() == 1;
                        menu_item(ui, icon::EYE, "Quick preview", one, Action::Preview, actions);
                        menu_item(ui, icon::FOLDER_OPEN, "Open", true, if e.is_dir { Action::Open(e.path.clone()) } else { Action::OpenFile(e.path.clone()) }, actions);
                        if self.is_results {
                            menu_item(ui, icon::MAP_PIN, "Open file location", true, Action::Location(e.path.clone()), actions);
                        }
                        ui.separator();
                        menu_item(ui, icon::SCISSORS, "Cut", true, Action::Cut, actions);
                        menu_item(ui, icon::COPY, "Copy", true, Action::Copy, actions);
                        menu_item(ui, icon::CLIPBOARD, "Paste", can_paste, Action::Paste, actions);
                        ui.separator();
                        menu_item(ui, icon::PENCIL_SIMPLE, "Rename", can_change && one, Action::Rename, actions);
                        menu_item(ui, icon::TRASH, "Delete", can_change, Action::Delete { forever: false }, actions);
                        if can_recycle {
                            menu_item(ui, icon::X, "Delete permanently", can_change, Action::Delete { forever: true }, actions);
                        }
                        ui.separator();
                        menu_item(ui, icon::FOLDER_PLUS, "New folder", can_paste, Action::NewFolder, actions);
                        menu_item(ui, icon::LINK, "Copy path", true, Action::CopyPath, actions);
                        menu_item(ui, icon::INFO, "Properties", one, Action::Properties, actions);
                    });
                });
        };
        let out = if compact {
            table.body(show)
        } else {
            table.header(26.0, |mut h| {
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
                .body(show)
        };
        self.offset = out.state.clamped_offset().y;
        if !hovered {
            self.counter.now = None;
        }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn details_say_everything_that_is_known() {
        let e = Entry { name: "a.jpg".into(), path: "/x/a.jpg".into(), size: 2_500_000, mode: Some(0o640), ..Default::default() };
        let l = details(&e, None);
        let get = |what: &str| l.iter().find(|d| d.0 == what).map(|d| d.1.clone());
        assert_eq!(get("Type").unwrap(), "JPG file");
        assert!(get("Size").unwrap().ends_with("(2,500,000 bytes)"));
        assert_eq!((get("Permissions").unwrap().as_str(), get("Modified")), ("rw-r-----", None));
        let dir = Entry { name: "d".into(), path: "/d".into(), is_dir: true, ..Default::default() };
        let c = Contents { files: 1, folders: 1234, bytes: 10, skipped: 2 };
        let l = details(&dir, Some((c, true)));
        assert!(l.contains(&("Contains", "1 file, 1,234 folders".into())) && l[1].1.ends_with("or more"));
        assert_eq!(details(&dir, None).len(), 2, "a folder that is not counted shows no size");
        assert_eq!((shown("iPhone\u{f028}").as_ref(), shown("a\u{f022}b").as_ref(), shown("plain").as_ref()), ("iPhone ", "a:b", "plain"));
    }
}
