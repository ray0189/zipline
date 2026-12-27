//! The list of running and finished transfers.

use super::theme::*;
use eframe::egui::*;
use egui_phosphor::regular as icon;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use zipline::engine::{Job, State};
use zipline::{fmt_bytes, fmt_secs};

pub struct Card {
    pub job: Arc<Job>,
    pub open: bool,
    /// The end of the job has been handled (folders refreshed, taskbar flashed).
    pub settled: bool,
    /// Folders with other contents afterwards, as store and path.
    pub touched: Vec<(String, String)>,
}

fn count(n: u64, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

fn status(j: &Job) -> String {
    let c = &j.count;
    let (files, bytes) = (c.files_done.load(Relaxed), c.bytes_done.load(Relaxed));
    let verb = if j.opts.move_files { "moved" } else { "copied" };
    match j.state() {
        State::Waiting => "Waiting for the transfer before it".into(),
        State::Cancelled => format!("Cancelled. {} {verb}", count(files, "file", "files")),
        State::Done => {
            let secs = j.elapsed().as_secs_f64();
            let mut parts = vec![];
            if files > 0 || c.same.load(Relaxed) == 0 {
                let took = if secs < 1.0 { "less than 1 s".into() } else { fmt_secs(secs.round() as u64) };
                parts.push(format!("{} {verb}, {} in {took}", count(files, "file", "files"), fmt_bytes(bytes)));
                if secs >= 0.5 && bytes > 0 {
                    parts.push(format!("{}/s", fmt_bytes((bytes as f64 / secs) as u64)));
                }
            }
            for (n, text) in [(c.same.load(Relaxed), "already up to date"), (c.kept.load(Relaxed), "existing files kept"), (c.links.load(Relaxed), "links ignored")] {
                if n > 0 {
                    parts.push(format!("{n} {text}"));
                }
            }
            parts.join("  ·  ")
        }
        State::Running => {
            let mut parts = vec![
                format!("{} of {}", fmt_bytes(bytes), fmt_bytes(c.bytes.load(Relaxed))),
                format!("{files} of {}", count(c.files.load(Relaxed), "file", "files")),
            ];
            if j.is_paused() {
                parts.push("Paused".into());
            } else {
                parts.push(format!("{}/s", fmt_bytes(j.speed() as u64)));
                if j.is_scanning() {
                    parts.push("still counting files".into());
                } else if let Some(t) = j.eta() {
                    parts.push(format!("{} left", fmt_secs(t.as_secs().max(1))));
                }
            }
            parts.join("  ·  ")
        }
    }
}

fn speed_graph(ui: &mut Ui, j: &Job) {
    let c = colors(ui);
    let speeds = j.speeds();
    if speeds.len() < 4 {
        return;
    }
    // Averaged over one second, since single samples jump around.
    let v: Vec<f32> = speeds.windows(4).map(|w| w.iter().sum::<f32>() / 4.0).collect();
    let top = v.iter().cloned().fold(1.0, f32::max);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 54.0), Sense::hover());
    let p = ui.painter_at(rect);
    let n = v.len().max(40) as f32 - 1.0;
    let at = |(i, s): (usize, &f32)| pos2(rect.left() + rect.width() * i as f32 / n, rect.bottom() - 1.0 - (rect.height() - 20.0) * s / top);
    p.hline(rect.x_range(), rect.bottom() - 0.5, Stroke::new(1.0, c.line));
    p.line(v.iter().enumerate().map(at).collect(), Stroke::new(2.0, c.accent));
    p.text(rect.left_top(), Align2::LEFT_TOP, format!("Speed, peak {}/s", fmt_bytes(top as u64)), FontId::proportional(12.5), c.muted);
}

/// Returns `false` once the card should disappear.
fn card_ui(ui: &mut Ui, card_state: &mut Card, retry: &mut Vec<Card>) -> bool {
    let c = colors(ui);
    let mut keep = true;
    let j = card_state.job.clone();
    let failed = j.failure_count();
    card(ui).inner_margin(Margin::symmetric(12, 9)).show(ui, |ui| {
        ui.set_width(ui.available_width());
        ui.horizontal(|ui| {
            let (ic, color) = match j.state() {
                State::Waiting => (icon::CLOCK, c.muted),
                State::Running if j.is_paused() => (icon::PAUSE, c.muted),
                State::Running => (icon::ARROW_RIGHT, c.accent),
                State::Cancelled => (icon::X, c.muted),
                State::Done if failed > 0 => (icon::WARNING_CIRCLE, c.bad),
                State::Done => (icon::CHECK_CIRCLE, c.good),
            };
            ui.label(RichText::new(ic).size(18.0).color(color));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if j.is_finished() {
                    if icon_button(ui, icon::X, "Remove from list", true) {
                        keep = false;
                    }
                    if failed > 0 && ui.button("Retry failed").clicked() {
                        retry.push(Card { job: j.retry_failed(), open: false, settled: false, touched: card_state.touched.clone() });
                        keep = false;
                    }
                } else {
                    if icon_button(ui, icon::X, "Cancel", !j.is_cancelled()) {
                        j.cancel();
                    }
                    let (ic, label) = if j.is_paused() { (icon::PLAY, "Resume") } else { (icon::PAUSE, "Pause") };
                    if icon_button(ui, ic, label, true) {
                        j.set_paused(!j.is_paused());
                    }
                }
                let (ic, label) = if card_state.open { (icon::CARET_UP, "Hide details") } else { (icon::CARET_DOWN, "Show details") };
                if icon_button(ui, ic, label, true) {
                    card_state.open = !card_state.open;
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.add(Label::new(bold(&j.title)).truncate());
                    ui.add(Label::new(RichText::new(format!("to {}", if j.to.is_empty() { "/" } else { &j.to })).color(c.muted)).truncate());
                });
            });
        });
        if !j.is_finished() {
            let p = j.progress();
            let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 8.0), Sense::hover());
            ui.painter().rect_filled(r, 4, c.line);
            let done = Rect::from_min_size(r.min, vec2(r.width() * p, r.height()));
            ui.painter().rect_filled(done, 4, if j.is_paused() { c.muted } else { c.accent });
        }
        ui.horizontal_wrapped(|ui| {
            if j.state() == State::Running {
                ui.label(bold(format!("{:.0}%", j.progress() * 100.0)));
            }
            ui.label(RichText::new(status(&j)).color(c.muted));
            if failed > 0 {
                ui.colored_label(c.bad, format!("{failed} failed"));
            }
        });
        if card_state.open {
            ui.add_space(2.0);
            speed_graph(ui, &j);
            for a in j.active().iter().take(8) {
                ui.horizontal(|ui| {
                    let pct = if a.size > 0 { a.done as f32 / a.size as f32 } else { 0.0 };
                    let note = if a.checking { "checking".into() } else { format!("{:.0}%", pct * 100.0) };
                    ui.add_sized([64.0, 18.0], Label::new(RichText::new(note).small().color(c.muted)));
                    ui.add(Label::new(RichText::new(&a.name).small()).truncate());
                });
            }
            let failures = j.failures();
            for f in failures.iter().take(100) {
                ui.add(Label::new(RichText::new(&f.path).small()).truncate()).on_hover_text(&f.path);
                ui.label(RichText::new(&f.reason).small().color(c.bad));
            }
            if failures.len() > 100 {
                ui.weak(format!("and {} more", failures.len() - 100));
            }
        }
    });
    keep
}

pub fn ui(ui: &mut Ui, cards: &mut Vec<Card>) {
    let c = colors(ui);
    ui.set_min_height(ui.available_height());
    ui.horizontal(|ui| {
        ui.label(bold("Transfers").size(15.0));
        if cards.is_empty() {
            ui.weak("Nothing is being copied. Select files, press Copy, open another folder and press Paste.");
        }
        if cards.iter().any(|c| c.job.is_finished()) {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add(Button::new(RichText::new("Clear finished").color(c.muted)).frame(false)).clicked() {
                    cards.retain(|c| !c.job.is_finished());
                }
            });
        }
    });
    if cards.is_empty() {
        return;
    }
    let mut retry = vec![];
    ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
        let mut i = 0;
        while i < cards.len() {
            let keep = ui.push_id(Arc::as_ptr(&cards[i].job) as usize, |ui| card_ui(ui, &mut cards[i], &mut retry)).inner;
            if keep { i += 1 } else { drop(cards.remove(i)) }
        }
    });
    for card in retry {
        cards.insert(0, card);
    }
}
