//! Fonts, colours and a few shared widgets.

use eframe::egui::*;
use std::sync::Arc;

pub struct Palette {
    pub accent: Color32,
    pub page: Color32,
    pub card: Color32,
    pub field: Color32,
    pub line: Color32,
    pub text: Color32,
    pub muted: Color32,
    pub selected: Color32,
    pub hover: Color32,
    pub good: Color32,
    pub bad: Color32,
    pub folder: Color32,
}

const LIGHT: Palette = Palette {
    accent: Color32::from_rgb(0x0B, 0x6B, 0x5E),
    page: Color32::from_rgb(0xEF, 0xF2, 0xF1),
    card: Color32::from_rgb(0xFF, 0xFF, 0xFF),
    field: Color32::from_rgb(0xF5, 0xF7, 0xF6),
    line: Color32::from_rgb(0xD5, 0xDC, 0xDA),
    text: Color32::from_rgb(0x1B, 0x24, 0x22),
    muted: Color32::from_rgb(0x5C, 0x69, 0x66),
    selected: Color32::from_rgb(0xD2, 0xEB, 0xE5),
    hover: Color32::from_rgb(0xE9, 0xEF, 0xED),
    good: Color32::from_rgb(0x1E, 0x7A, 0x44),
    bad: Color32::from_rgb(0xB4, 0x2B, 0x26),
    folder: Color32::from_rgb(0xB9, 0x7A, 0x0E),
};

const DARK: Palette = Palette {
    accent: Color32::from_rgb(0x1F, 0x8A, 0x7A),
    page: Color32::from_rgb(0x14, 0x19, 0x18),
    card: Color32::from_rgb(0x1D, 0x24, 0x22),
    field: Color32::from_rgb(0x16, 0x1C, 0x1B),
    line: Color32::from_rgb(0x34, 0x3E, 0x3B),
    text: Color32::from_rgb(0xE4, 0xEB, 0xE9),
    muted: Color32::from_rgb(0x9A, 0xA8, 0xA4),
    selected: Color32::from_rgb(0x1D, 0x47, 0x40),
    hover: Color32::from_rgb(0x28, 0x31, 0x2F),
    good: Color32::from_rgb(0x6C, 0xCB, 0x8E),
    bad: Color32::from_rgb(0xF0, 0x8A, 0x80),
    folder: Color32::from_rgb(0xE0, 0xAE, 0x4F),
};

pub fn colors(ui: &Ui) -> &'static Palette {
    if ui.visuals().dark_mode { &DARK } else { &LIGHT }
}

pub fn apply(ctx: &Context) {
    let mut fonts = FontDefinitions::default();
    // The Windows interface fonts, so the app looks at home. The built-in font is the fallback.
    let windir = std::env::var("WINDIR").unwrap_or(r"C:\Windows".into());
    let mut bold = vec![];
    for (name, file) in [("segoe", "segoeui.ttf"), ("segoe-bold", "seguisb.ttf")] {
        if let Ok(data) = std::fs::read(format!(r"{windir}\Fonts\{file}")) {
            fonts.font_data.insert(name.into(), Arc::new(FontData::from_owned(data)));
            if name == "segoe" {
                fonts.families.get_mut(&FontFamily::Proportional).unwrap().insert(0, name.into());
            } else {
                bold.push(name.to_string());
            }
        }
    }
    egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
    bold.extend(fonts.families[&FontFamily::Proportional].iter().cloned());
    fonts.families.insert(FontFamily::Name("bold".into()), bold);
    ctx.set_fonts(fonts);

    for (theme, p) in [(Theme::Light, &LIGHT), (Theme::Dark, &DARK)] {
        ctx.style_mut_of(theme, |s| {
            for (style, size) in [(TextStyle::Body, 14.0), (TextStyle::Button, 14.0), (TextStyle::Small, 12.5), (TextStyle::Heading, 19.0)] {
                s.text_styles.insert(style, FontId::proportional(size));
            }
            s.spacing.item_spacing = vec2(8.0, 6.0);
            s.spacing.button_padding = vec2(10.0, 5.0);
            s.spacing.interact_size.y = 30.0;
            s.spacing.menu_margin = Margin::same(6);
            s.interaction.selectable_labels = false;
            let v = &mut s.visuals;
            v.panel_fill = p.page;
            v.window_fill = p.card;
            v.window_stroke = Stroke::new(1.0, p.line);
            v.window_corner_radius = CornerRadius::same(10);
            v.menu_corner_radius = CornerRadius::same(8);
            v.extreme_bg_color = p.field;
            v.text_edit_bg_color = Some(p.field);
            v.weak_text_color = Some(p.muted);
            v.selection.bg_fill = p.selected;
            v.selection.stroke = Stroke::new(1.0, p.text);
            v.error_fg_color = p.bad;
            v.hyperlink_color = p.accent;
            v.slider_trailing_fill = true;
            let w = &mut v.widgets;
            let set = |w: &mut style::WidgetVisuals, fill, line| {
                w.bg_fill = fill;
                w.weak_bg_fill = fill;
                w.bg_stroke = Stroke::new(1.0, line);
                w.fg_stroke = Stroke::new(1.0, p.text);
                w.corner_radius = CornerRadius::same(6);
                w.expansion = 0.0;
            };
            set(&mut w.noninteractive, p.card, p.line);
            set(&mut w.inactive, p.card, p.line);
            set(&mut w.hovered, p.hover, p.muted);
            set(&mut w.active, p.selected, p.accent);
            set(&mut w.open, p.hover, p.muted);
        });
    }
}

pub fn bold(text: impl Into<String>) -> RichText {
    RichText::new(text).family(FontFamily::Name("bold".into()))
}

pub fn card(ui: &Ui) -> Frame {
    let c = colors(ui);
    Frame::new().fill(c.card).stroke(Stroke::new(1.0, c.line)).corner_radius(10).inner_margin(Margin::same(12))
}

/// A square button that only shows an icon. `label` is the tooltip and what screen readers say.
pub fn icon_button(ui: &mut Ui, icon: &str, label: &str, enabled: bool) -> bool {
    let r = ui.add_enabled(enabled, Button::new(RichText::new(icon).size(16.0)).min_size(vec2(32.0, 30.0)));
    r.widget_info(|| WidgetInfo::labeled(Role::Button, enabled, label));
    r.on_hover_text(label).clicked()
}

/// The one button that matters most on a screen.
pub fn primary(ui: &mut Ui, text: &str, enabled: bool, size: Vec2) -> bool {
    let c = colors(ui);
    let b = Button::new(bold(text).color(Color32::WHITE)).fill(c.accent).stroke(Stroke::NONE).corner_radius(8).min_size(size);
    ui.add_enabled(enabled, b).clicked()
}

/// Two lightning-like arrows on a rounded square, drawn in code so there is no image file to ship.
pub fn icon() -> IconData {
    const N: usize = 64;
    let mut rgba = vec![0u8; N * N * 4];
    for y in 0..N {
        for x in 0..N {
            let (fx, fy) = (x as f32 + 0.5, y as f32 + 0.5);
            let corner = |v: f32| (14.0 - v).max(v - 50.0).max(0.0);
            let edge = 14.0 - (corner(fx).powi(2) + corner(fy).powi(2)).sqrt();
            let arrow = |cx: f32| {
                let d = (fx - cx) + (fy - 32.0).abs();
                (0.0..9.0).contains(&d) && (fy - 32.0).abs() < 16.0
            };
            let color = if arrow(26.0) || arrow(42.0) { [255, 255, 255] } else { [0x0B, 0x6B, 0x5E] };
            let i = (y * N + x) * 4;
            rgba[i..i + 3].copy_from_slice(&color);
            rgba[i + 3] = (edge.clamp(0.0, 1.0) * 255.0) as u8;
        }
    }
    IconData { rgba, width: N as u32, height: N as u32 }
}
