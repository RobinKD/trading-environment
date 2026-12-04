//! Small egui widgets shared by the panels.

use egui::{Color32, RichText, Sense, Stroke, Ui};

use crate::linking::LinkGroup;

/// Badge colour of delayed market data.
pub const DELAYED: Color32 = Color32::from_rgb(255, 152, 0);
/// Badge colour of frozen market data.
pub const FROZEN: Color32 = Color32::from_rgb(120, 144, 156);
/// Error text colour.
pub const ERROR: Color32 = Color32::from_rgb(239, 83, 80);
/// Up / down colours (change columns).
pub const UP: Color32 = Color32::from_rgb(38, 166, 154);
pub const DOWN: Color32 = Color32::from_rgb(239, 83, 80);

/// A small coloured label in a frame.
pub fn badge(ui: &mut Ui, text: &str, color: Color32) -> egui::Response {
    egui::Frame::new()
        .fill(color.gamma_multiply(0.25))
        .stroke(Stroke::new(1.0, color))
        .corner_radius(3.0)
        .inner_margin(egui::Margin::symmetric(5, 1))
        .show(ui, |ui| {
            ui.label(RichText::new(text).color(color).small().strong())
        })
        .response
}

/// The link-group chip: a small coloured square (hollow when unlinked) that opens a menu of
/// groups. Returns `true` if the group changed.
pub fn link_chip(ui: &mut Ui, group: &mut LinkGroup) -> bool {
    let size = egui::vec2(14.0, 14.0);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    let painter = ui.painter();
    let r = rect.shrink(1.5);
    match group.color() {
        Some(c) => {
            painter.rect_filled(r, 2.0, c);
        }
        None => {
            painter.rect_stroke(
                r,
                2.0,
                Stroke::new(1.0, ui.visuals().weak_text_color()),
                egui::StrokeKind::Inside,
            );
        }
    }
    if resp.hovered() {
        painter.rect_stroke(
            rect,
            2.0,
            Stroke::new(1.0, ui.visuals().strong_text_color()),
            egui::StrokeKind::Inside,
        );
    }
    let mut changed = false;
    let resp = resp.on_hover_text(format!("Symbol link: {} (click to change)", group.label()));
    egui::Popup::menu(&resp).show(|ui| {
        for g in LinkGroup::ALL {
            // The default fonts have no square glyphs: colour the text instead.
            let text = match g.color() {
                Some(c) => RichText::new(g.label()).color(c).strong(),
                None => RichText::new(g.label()),
            };
            if ui.selectable_label(*group == g, text).clicked() {
                changed = *group != g;
                *group = g;
                ui.close();
            }
        }
    });
    changed
}
