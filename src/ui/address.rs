//! The address bar: the way to the open folder as buttons, or a text field to type into.

use super::{Action, theme::*};
use eframe::egui::*;
use egui_phosphor::regular as icon;

#[derive(Default)]
pub struct AddressBar {
    /// What is being typed. `None` shows the buttons.
    text: Option<String>,
    just_opened: bool,
}

/// Tells screen readers the name of a text field that has no label.
pub fn named(text: &str, name: &str) -> WidgetInfo {
    WidgetInfo { label: Some(name.into()), ..WidgetInfo::text_edit(true, text, text, "") }
}

impl AddressBar {
    pub fn edit(&mut self, dir: &str) {
        self.text = Some(dir.to_string());
        self.just_opened = true;
    }

    /// `crumbs` are the names and paths of the folders from the first to the open one.
    pub fn ui(&mut self, ui: &mut Ui, width: f32, first_icon: &str, crumbs: &[(String, String)], is_local: bool, actions: &mut Vec<Action>) {
        if let Some(text) = &mut self.text {
            let hint = if is_local { "Type a folder, \\\\server\\share or a web link" } else { "Type a folder" };
            let mut out = TextEdit::singleline(text).hint_text(hint).desired_width(width).margin(Margin::symmetric(8, 7)).show(ui);
            let r = &out.response;
            r.widget_info(|| named(text, "Address"));
            if std::mem::take(&mut self.just_opened) {
                r.request_focus();
                let all = text::CCursorRange::two(text::CCursor::new(0), text::CCursor::new(text.chars().count()));
                out.state.cursor.set_char_range(Some(all));
                out.state.store(ui.ctx(), r.id);
            } else if r.lost_focus() {
                if ui.input(|i| i.key_pressed(Key::Enter)) {
                    actions.push(Action::Go(text.trim().to_string()));
                }
                self.text = None;
            }
            return;
        }
        let c = colors(ui);
        let (rect, bar) = ui.allocate_exact_size(vec2(width, 32.0), Sense::click());
        bar.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Type an address"));
        let line = if bar.hovered() { c.muted } else { c.line };
        ui.painter().rect(rect, 6, c.field, Stroke::new(1.0, line), StrokeKind::Inside);
        if bar.on_hover_cursor(CursorIcon::Text).clicked() {
            self.edit(crumbs.last().map(|(_, path)| path.as_str()).unwrap_or_default());
            return;
        }

        // The last folders matter most, so the first ones make room for them.
        let font = TextStyle::Button.resolve(ui.style());
        let measure = |s: &str| ui.painter().layout_no_wrap(s.to_string(), font.clone(), c.text).size().x + 28.0;
        let mut room = width - 80.0;
        let mut from = crumbs.len();
        while from > 0 {
            room -= measure(&crumbs[from - 1].0);
            if room < 0.0 && from < crumbs.len() {
                break;
            }
            from -= 1;
        }
        let inner = rect.shrink2(vec2(8.0, 1.0));
        // A child of its own, so that the bar keeps its width however short the way is.
        let ui = &mut ui.new_child(UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)));
        ui.set_clip_rect(inner.intersect(ui.clip_rect()));
        ui.spacing_mut().item_spacing.x = 1.0;
        ui.spacing_mut().button_padding = vec2(5.0, 3.0);
        ui.label(RichText::new(first_icon).size(16.0).color(c.accent));
        if from > 0 {
            let r = ui.add(Button::new("…").frame_when_inactive(false));
            r.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Folders further up"));
            Popup::menu(&r).show(|ui| {
                for (name, path) in &crumbs[..from] {
                    if ui.button(name).clicked() {
                        actions.push(Action::Open(path.clone()));
                    }
                }
            });
        }
        for (i, (name, path)) in crumbs.iter().enumerate().skip(from) {
            if i > 0 {
                ui.label(RichText::new(icon::CARET_RIGHT).size(11.0).color(c.muted));
            }
            let r = ui.add(Button::new(name).frame_when_inactive(false).truncate());
            r.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("Go to {name}")));
            if r.clicked() {
                actions.push(Action::Open(path.clone()));
            }
        }
    }
}
