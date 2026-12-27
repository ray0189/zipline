//! The list on the left: folders of this computer, drives, and other computers.

use super::{Action, files::menu_item, theme::*};
use eframe::egui::*;
use egui_phosphor::regular as icon;
use std::net::IpAddr;
use zipline::backend::Entry;
use zipline::profile::{Kind, Profile};

pub struct Place {
    icon: &'static str,
    name: &'static str,
    path: String,
}

/// A computer on the local network that shares a folder.
// Nothing looks for them yet, so the list stays empty.
#[cfg_attr(not(test), allow(dead_code))]
pub struct Nearby {
    pub name: String,
    pub address: IpAddr,
    pub port: u16,
    pub windows: bool,
}

impl Nearby {
    /// The connection to it, which only lacks the code.
    pub fn profile(&self) -> Profile {
        let port = if self.port == Kind::Zipline.default_port() { 0 } else { self.port };
        Profile { kind: Kind::Zipline, name: self.name.clone(), host: self.address.to_string(), port, ..Default::default() }
    }

    pub fn is_saved(&self, connections: &[Profile]) -> bool {
        let port = |p: &Profile| if p.port == 0 { p.kind.default_port() } else { p.port };
        connections.iter().any(|c| c.kind == Kind::Zipline && c.host.trim() == self.address.to_string() && port(c) == self.port)
    }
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

/// The folder of the user, or nothing if the system does not say.
pub fn home() -> String {
    ["USERPROFILE", "HOME"].into_iter().filter_map(|v| std::env::var(v).ok()).find(|h| !h.is_empty()).unwrap_or_default()
}

/// Where Windows keeps a folder such as the desktop. It can be anywhere, for example in OneDrive.
#[cfg(windows)]
fn known_folder(name: &str) -> Option<String> {
    use std::ffi::c_void;
    #[repr(C)]
    struct Guid(u32, u16, u16, [u8; 8]);
    #[link(name = "shell32")]
    unsafe extern "system" {
        fn SHGetKnownFolderPath(id: *const Guid, flags: u32, token: *mut c_void, path: *mut *mut u16) -> i32;
    }
    #[link(name = "ole32")]
    unsafe extern "system" {
        fn CoTaskMemFree(p: *const c_void);
    }
    let id = match name {
        "Desktop" => Guid(0xB4BFCC3A, 0xDB2C, 0x424C, [0xB0, 0x29, 0x7F, 0xE9, 0x9A, 0x87, 0xC6, 0x41]),
        "Downloads" => Guid(0x374DE290, 0x123F, 0x4565, [0x91, 0x64, 0x39, 0xC4, 0x92, 0x5E, 0x46, 0x7B]),
        "Documents" => Guid(0xFDD39AD0, 0x238F, 0x46AF, [0xAD, 0xB4, 0x6C, 0x85, 0x48, 0x03, 0x69, 0xC7]),
        "Pictures" => Guid(0x33E28130, 0x4E1E, 0x4676, [0x83, 0x5A, 0x98, 0x39, 0x5C, 0x3B, 0xC3, 0xBB]),
        "Music" => Guid(0x4BD8D571, 0x6D19, 0x48D3, [0xBE, 0x97, 0x42, 0x22, 0x20, 0x08, 0x0E, 0x43]),
        "Videos" => Guid(0x18989B1D, 0x99B5, 0x455B, [0x84, 0x1C, 0xAB, 0x7C, 0x74, 0xE4, 0xDD, 0xFC]),
        _ => return None,
    };
    let mut p = std::ptr::null_mut();
    // SAFETY: on success `p` is a string that ends with a zero. It has to be freed in any case.
    unsafe {
        let path = (SHGetKnownFolderPath(&id, 0, std::ptr::null_mut(), &mut p) >= 0 && !p.is_null()).then(|| {
            let len = (0..).take_while(|&i| *p.add(i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
        });
        CoTaskMemFree(p as _);
        path
    }
}

/// Other systems keep these folders, whose names depend on the language, in a small text file.
#[cfg(not(windows))]
fn known_folder(name: &str) -> Option<String> {
    let home = home();
    let dirs = std::fs::read_to_string(format!("{home}/.config/user-dirs.dirs")).unwrap_or_default();
    let key = format!("XDG_{}_DIR=", if name == "Downloads" { "DOWNLOAD".into() } else { name.to_uppercase() });
    let set = dirs.lines().find_map(|l| l.trim().strip_prefix(&key)).map(|v| v.trim_matches('"').replace("$HOME", &home));
    // An entry that is just the home folder means that there is no such folder.
    Some(set.unwrap_or(format!("{home}/{name}"))).filter(|p| p.trim_end_matches('/') != home)
}

/// The folders people use most, as far as they exist.
pub fn quick_places() -> Vec<Place> {
    let all = [
        (icon::MONITOR, "Desktop"),
        (icon::DOWNLOAD_SIMPLE, "Downloads"),
        (icon::FILE_TEXT, "Documents"),
        (icon::IMAGE, "Pictures"),
        (icon::MUSIC_NOTES, "Music"),
        (icon::FILM_STRIP, "Videos"),
    ];
    let mut v = vec![];
    for (icon, name) in all {
        // Network folders can take long to answer when the server is off, so those are not checked.
        if let Some(path) = known_folder(name).filter(|p| !p.is_empty() && (p.starts_with(r"\\") || std::path::Path::new(p).is_dir())) {
            v.push(Place { icon, name, path });
        }
    }
    v
}

fn inside(dir: &str, place: &str) -> bool {
    let norm = |s: &str| format!("{}/", s.replace('\\', "/").trim_end_matches('/')).to_lowercase();
    norm(dir).starts_with(&norm(place))
}

fn heading(ui: &mut Ui, text: &str) {
    ui.add_space(8.0);
    ui.label(RichText::new(text).small().color(colors(ui).muted));
}

fn row(ui: &mut Ui, ic: &str, name: &str, on: bool, indent: f32) -> Response {
    let c = colors(ui);
    let r = ui
        .horizontal(|ui| {
            ui.add_space(indent);
            ui.with_layout(Layout::top_down_justified(Align::LEFT), |ui| {
                let text = format!("{ic}   {name}");
                let b = Button::new(text).truncate().frame_when_inactive(on).min_size(vec2(0.0, 30.0)).stroke(Stroke::NONE);
                ui.add(if on { b.fill(c.selected) } else { b })
            })
            .inner
        })
        .inner;
    r.widget_info(|| WidgetInfo::selected(Role::Button, true, on, name));
    r
}

/// `dir` is the open folder and `conn` the connection it is on.
#[allow(clippy::too_many_arguments)]
pub fn ui(ui: &mut Ui, quick: &[Place], drives: &[Entry], connections: &[Profile], nearby: &[Nearby], conn: Option<&Profile>, dir: &str, actions: &mut Vec<Action>) {
    // Only one line is marked: the closest place that contains the open folder.
    let paths = quick.iter().map(|p| p.path.as_str()).chain(drives.iter().map(|d| d.path.as_str()));
    let current = paths.filter(|p| conn.is_none() && !dir.is_empty() && inside(dir, p)).max_by_key(|p| p.len());
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        for p in quick {
            if row(ui, p.icon, p.name, current == Some(&p.path), 0.0).on_hover_text(&p.path).clicked() {
                actions.push(Action::Local(p.path.clone()));
            }
        }
        ui.add_space(8.0);
        if row(ui, icon::DESKTOP, "This PC", conn.is_none() && dir.is_empty(), 0.0).clicked() {
            actions.push(Action::Local(String::new()));
        }
        for d in drives {
            if row(ui, icon::HARD_DRIVE, &d.name, current == Some(&d.path), 14.0).clicked() {
                actions.push(Action::Local(d.path.clone()));
            }
        }
        heading(ui, "Other computers and servers");
        for c in connections {
            let title = c.title();
            let r = row(ui, kind_icon(Some(c.kind)), &title, conn.is_some_and(|o| o.id == c.id), 0.0);
            if r.clicked() {
                actions.push(Action::Connect(c.clone(), None));
            }
            r.context_menu(|ui| {
                menu_item(ui, icon::FOLDER_OPEN, "Open", true, Action::Connect(c.clone(), None), actions);
                menu_item(ui, icon::PENCIL_SIMPLE, "Edit", true, Action::Edit(c.clone()), actions);
                menu_item(ui, icon::TRASH, "Remove", true, Action::Remove(c.id.clone()), actions);
            });
            r.on_hover_text(format!("{title}\nRight-click to edit or remove"));
        }
        if row(ui, icon::PLUS, "Add a PC, server or cloud…", false, 0.0).clicked() {
            actions.push(Action::Edit(Profile { kind: Kind::Zipline, ..Default::default() }));
        }
        let new: Vec<_> = nearby.iter().filter(|n| !n.is_saved(connections)).collect();
        if !new.is_empty() {
            heading(ui, "On your network");
        }
        for n in new {
            let ic = if n.windows { icon::WINDOWS_LOGO } else { icon::LINUX_LOGO };
            if row(ui, ic, &n.name, false, 0.0).on_hover_text(format!("{}\nClick to connect. You need the code it shows.", n.address)).clicked() {
                actions.push(Action::Edit(n.profile()));
            }
        }
    });
}
