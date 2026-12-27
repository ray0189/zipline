#![windows_subsystem = "windows"]
//! Desktop app. Looks like a file manager: select, copy, open another folder, paste.

mod ui;

use eframe::egui::ViewportBuilder;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: ViewportBuilder::default()
            .with_title("Zipline")
            .with_inner_size([1180.0, 780.0])
            .with_min_inner_size([860.0, 560.0])
            .with_icon(ui::theme::icon()),
        ..Default::default()
    };
    eframe::run_native(
        "Zipline",
        options,
        Box::new(|cc| {
            ui::theme::apply(&cc.egui_ctx);
            Ok(Box::new(ui::App::new(cc.egui_ctx.clone())))
        }),
    )
}
