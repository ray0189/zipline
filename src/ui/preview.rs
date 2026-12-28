//! Shows what is in a file without opening it: pictures, photos of cameras and text.

use super::{files::{Counter, details_ui}, theme::*};
use eframe::egui::*;
use egui_phosphor::regular as icon;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageReader};
use std::io::{Cursor, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};
use zipline::backend::{Entry, Store};

/// Larger pictures take too long to fetch.
const PICTURE: u64 = 80 << 20;
/// Photos of cameras have a smaller picture for previews near the start.
const RAW: u64 = 16 << 20;
const TEXT: u64 = 64 << 10;
/// Longest side in points on the graphics card.
const SIDE: u32 = 1920;
/// Whoever moves through a list with the arrow keys does not want to load everything on the way.
const REST: Duration = Duration::from_millis(120);

enum Loaded {
    Picture(ColorImage, (u32, u32)),
    Text(String, bool),
    Nothing(String),
}

enum Content {
    Waiting(Instant),
    Loading(Receiver<Loaded>),
    Picture(TextureHandle, (u32, u32)),
    Text(String, bool),
    Nothing(String),
}

pub struct Preview {
    entry: Entry,
    content: Content,
    stop: Arc<AtomicBool>,
}

impl Drop for Preview {
    fn drop(&mut self) {
        self.stop.store(true, Relaxed);
    }
}

/// Read up to `limit` bytes, unless nobody waits for them any more.
fn read(store: &Store, e: &Entry, limit: u64, stop: &AtomicBool) -> anyhow::Result<Vec<u8>> {
    let len = if e.size_unknown { limit } else { limit.min(e.size) };
    let mut out = vec![];
    if len == 0 {
        return Ok(out);
    }
    let mut from = store.open_read(&e.path, 0, len)?.take(len);
    while !stop.load(Relaxed) && from.by_ref().take(1 << 20).read_to_end(&mut out)? > 0 {}
    Ok(out)
}

fn reader(data: &[u8]) -> Option<ImageReader<Cursor<&[u8]>>> {
    let mut r = ImageReader::new(Cursor::new(data)).with_guessed_format().ok()?;
    // A small file can claim to be a gigantic picture.
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(600 << 20);
    r.limits(limits);
    Some(r)
}

/// `turned` is how the camera was held, if that is written somewhere else.
fn picture(data: &[u8], turned: Option<Orientation>) -> Option<Loaded> {
    let mut d = reader(data)?.into_decoder().ok()?;
    let turned = turned.unwrap_or(d.orientation().unwrap_or(Orientation::NoTransforms));
    let mut i = DynamicImage::from_decoder(d).ok()?;
    let long = i.width().max(i.height());
    let full = (i.width(), i.height());
    if long > SIDE {
        i = i.thumbnail(SIDE, SIDE);
    }
    i.apply_orientation(turned);
    let swapped = (i.width() > i.height()) != (full.0 > full.1);
    let i = i.into_rgba8();
    let size = [i.width() as usize, i.height() as usize];
    Some(Loaded::Picture(ColorImage::from_rgba_unmultiplied(size, i.as_raw()), if swapped { (full.1, full.0) } else { full }))
}

/// How the camera was held, from the start of a file in TIFF format, as most cameras write.
fn raw_orientation(d: &[u8]) -> Option<Orientation> {
    let little = d.starts_with(b"II");
    if !little && !d.starts_with(b"MM") {
        return None;
    }
    let two = |at: usize| d.get(at..at + 2).map(|b| { let b = [b[0], b[1]]; if little { u16::from_le_bytes(b) } else { u16::from_be_bytes(b) } });
    let four = |at: usize| Some(if little { two(at)? as usize | (two(at + 2)? as usize) << 16 } else { (two(at)? as usize) << 16 | two(at + 2)? as usize });
    let at = four(4)?;
    (0..two(at)? as usize).map(|i| at + 2 + i * 12).find(|&e| two(e) == Some(0x0112)).and_then(|e| Orientation::from_exif(two(e + 8)? as u8))
}

/// The largest picture inside of a photo in the format of a camera.
fn raw(data: &[u8]) -> Option<Loaded> {
    let starts = data.windows(3).enumerate().filter(|(_, w)| *w == [0xFF, 0xD8, 0xFF]).map(|(i, _)| i).take(24);
    let area = |i: usize| reader(&data[i..]).and_then(|r| r.into_dimensions().ok()).map(|(w, h)| w as u64 * h as u64);
    let mut found: Vec<(u64, usize)> = starts.filter_map(|i| Some((area(i)?, i))).collect();
    found.sort_unstable_by(|a, b| b.cmp(a));
    let turned = raw_orientation(data);
    // The raw data of some cameras looks like a picture as well, but cannot be shown.
    found.into_iter().filter(|f| f.0 > 100 * 100).find_map(|(_, i)| picture(&data[i..], turned))
}

fn text(data: &[u8], cut: bool) -> Option<Loaded> {
    let wide = |from: fn([u8; 2]) -> u16| String::from_utf16_lossy(&data[2..].as_chunks().0.iter().map(|&b| from(b)).collect::<Vec<u16>>());
    let t = match data {
        [0xFF, 0xFE, ..] => wide(u16::from_le_bytes),
        [0xFE, 0xFF, ..] => wide(u16::from_be_bytes),
        _ if data.contains(&0) => return None,
        _ => String::from_utf8_lossy(data.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(data)).into_owned(),
    };
    let strange = t.chars().filter(|&c| c == '\u{FFFD}' || c.is_control() && !matches!(c, '\n' | '\r' | '\t')).count();
    (strange * 20 <= t.chars().count()).then_some(Loaded::Text(t, cut))
}

fn load(store: &Store, e: &Entry, stop: &AtomicBool) -> Loaded {
    let nothing = |why: &str| Loaded::Nothing(why.into());
    let ending = e.name.rsplit_once('.').map(|(_, x)| x.to_ascii_lowercase()).unwrap_or_default();
    let failed = |x: anyhow::Error| Loaded::Nothing(format!("{x:#}"));
    match ending.as_str() {
        "jpg" | "jpeg" | "png" | "gif" | "webp" | "bmp" | "tif" | "tiff" => {
            if e.size > PICTURE {
                return nothing("This picture is too large for a preview");
            }
            read(store, e, PICTURE, stop).map_or_else(failed, |d| picture(&d, None).unwrap_or_else(|| nothing("This picture cannot be shown")))
        }
        "arw" | "cr2" | "cr3" | "nef" | "dng" | "raf" | "orf" | "rw2" | "pef" | "srw" => {
            read(store, e, RAW, stop).map_or_else(failed, |d| raw(&d).unwrap_or_else(|| nothing("This photo has no picture for a preview")))
        }
        "mp4" | "mov" | "mkv" | "avi" | "webm" | "wmv" | "mp3" | "flac" | "wav" | "m4a" | "zip" | "7z" | "rar" | "iso" | "exe" | "dll" | "pdf" | "heic" | "docx" | "xlsx" | "pptx" => {
            nothing("There is no preview for this type of file")
        }
        _ => read(store, e, TEXT, stop).map_or_else(failed, |d| {
            let cut = e.size > d.len() as u64;
            if d.is_empty() { nothing("This file is empty") } else { text(&d, cut).unwrap_or_else(|| nothing("There is no preview for this type of file")) }
        }),
    }
}

impl Preview {
    pub fn new(entry: Entry) -> Self {
        Self { entry, content: Content::Waiting(Instant::now()), stop: Default::default() }
    }

    /// Whether it shows this file as it is now.
    pub fn is_of(&self, e: &Entry) -> bool {
        self.entry.path == e.path && self.entry.size == e.size && self.entry.mtime == e.mtime
    }

    #[cfg(test)]
    pub fn describe(&self) -> String {
        match &self.content {
            Content::Waiting(_) | Content::Loading(_) => String::new(),
            Content::Picture(_, (w, h)) => format!("picture {w}x{h}"),
            Content::Text(t, _) => format!("text {t}"),
            Content::Nothing(why) => why.clone(),
        }
    }

    fn step(&mut self, ctx: &Context, store: &Store) {
        match &self.content {
            Content::Waiting(since) if since.elapsed() < REST => ctx.request_repaint_after(REST),
            Content::Waiting(_) => {
                let (tx, rx) = channel();
                let (store, e, stop, ctx) = (store.clone(), self.entry.clone(), self.stop.clone(), ctx.clone());
                std::thread::spawn(move || {
                    let l = catch_unwind(AssertUnwindSafe(|| load(&store, &e, &stop)));
                    let _ = tx.send(l.unwrap_or_else(|_| Loaded::Nothing("This file cannot be shown".into())));
                    ctx.request_repaint();
                });
                self.content = Content::Loading(rx);
            }
            Content::Loading(rx) => {
                if let Ok(l) = rx.try_recv() {
                    self.content = match l {
                        Loaded::Picture(i, size) => Content::Picture(ctx.load_texture("preview", i, TextureOptions::LINEAR), size),
                        Loaded::Text(t, cut) => Content::Text(t, cut),
                        Loaded::Nothing(why) => Content::Nothing(why),
                    };
                }
            }
            _ => {}
        }
    }

    /// Fill the space with the contents, and the details below.
    pub fn ui(&mut self, ui: &mut Ui, store: Option<&Store>, count_in: Option<&Store>, counter: &mut Counter) {
        let is_file = !self.entry.is_dir;
        if let Some(s) = store.filter(|_| is_file) {
            self.step(ui.ctx(), s);
        }
        let muted = colors(ui).muted;
        let room = vec2(ui.available_width(), (ui.available_height() - 190.0).max(80.0));
        let sign = |ui: &mut Ui, sign: &str, text: &str| {
            let (area, _) = ui.allocate_exact_size(vec2(room.x, room.y.min(180.0)), Sense::hover());
            ui.painter().text(area.center() - vec2(0.0, 14.0), Align2::CENTER_CENTER, sign, FontId::proportional(56.0), muted);
            ui.painter().text(area.center() + vec2(0.0, 38.0), Align2::CENTER_CENTER, text, TextStyle::Small.resolve(ui.style()), muted);
        };
        match &self.content {
            _ if !is_file => sign(ui, icon::FOLDER, ""),
            Content::Waiting(_) | Content::Loading(_) => {
                let (area, _) = ui.allocate_exact_size(vec2(room.x, room.y.min(180.0)), Sense::hover());
                Spinner::new().paint_at(ui, Rect::from_center_size(area.center(), Vec2::splat(28.0)));
            }
            Content::Picture(t, _) => {
                let size = t.resolution_vec2();
                let size = size * (room.x / size.x).min(room.y / size.y).min(1.0);
                ui.vertical_centered(|ui| ui.add(Image::new((t.id(), size))));
            }
            Content::Text(t, cut) => {
                ScrollArea::both().id_salt("text").max_height(room.y).auto_shrink([false, true]).show(ui, |ui| {
                    ui.add(Label::new(RichText::new(t).monospace().size(12.0)).extend().selectable(true));
                    if *cut {
                        ui.weak("Only the beginning is shown.");
                    }
                });
            }
            Content::Nothing(why) => sign(ui, icon::FILE, why),
        }
        ui.add_space(8.0);
        ScrollArea::vertical().id_salt("about").auto_shrink([false, true]).show(ui, |ui| {
            details_ui(ui, &self.entry, count_in, counter);
            if let Content::Picture(_, (w, h)) = &self.content {
                ui.label(RichText::new(format!("{w} × {h} pixels")).small().color(muted));
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageFormat, RgbImage};

    fn jpeg(w: u32, h: u32) -> Vec<u8> {
        let mut out = Cursor::new(vec![]);
        RgbImage::from_fn(w, h, |x, _| image::Rgb([x as u8, 90, 10])).write_to(&mut out, ImageFormat::Jpeg).unwrap();
        out.into_inner()
    }

    #[test]
    fn camera_photos_show_their_largest_picture_the_right_way_up() {
        // One entry: the camera was held upright (6).
        let mut d = b"II*\0\x08\0\0\0\x01\0\x12\x01\x03\0\x01\0\0\0\x06\0\0\0\0\0\0\0".to_vec();
        d.extend(jpeg(160, 120));
        d.extend([7; 500]);
        d.extend(jpeg(600, 400));
        d.extend([0xFF, 0xD8, 0xFF, 1, 2, 3]);
        let Some(Loaded::Picture(i, size)) = raw(&d) else { panic!("no picture") };
        assert_eq!((i.resolution(), size), ([400, 600], (400, 600)));
        assert!(raw(&[1; 1000]).is_none());
    }

    #[test]
    fn large_pictures_become_smaller_but_keep_their_size_in_the_details() {
        let Some(Loaded::Picture(i, size)) = picture(&jpeg(4000, 1000), None) else { panic!("no picture") };
        assert_eq!((i.resolution(), size), ([1920, 480], (4000, 1000)));
        assert!(picture(b"no picture", None).is_none());
    }

    #[test]
    fn text_is_told_apart_from_other_files() {
        let get = |d: &[u8]| match text(d, false) {
            Some(Loaded::Text(t, _)) => Some(t),
            _ => None,
        };
        assert_eq!(get("häuser\n".as_bytes()).unwrap(), "häuser\n");
        assert_eq!(get(b"\xFF\xFEh\0i\0").unwrap(), "hi");
        assert!(get(b"MZ\0\x01").is_none() && get(&[0x93, 0x01, 0x88, 0x02, 0xFE]).is_none());
    }
}
