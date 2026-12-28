//! The Monitors chip of the Tasks tab: every machine's probes as lamps, this
//! machine first, then each peer's (`yard_core::grid::monitors`).

use crate::draw::*;
use eframe::egui::{self, pos2, vec2, Align2, Color32, Sense, WidgetInfo};
use yard_core::grid;
use yard_core::model::{ProbeView, Snapshot};
use yard_core::probe::Status;

/// A probe's lamp: green up, red down, amber held, grey before its first
/// check or while its machine is out of reach.
fn color(s: Status, unreachable: bool) -> Color32 {
    match s {
        _ if unreachable => idle(),
        Status::Up => go(),
        Status::Down => stop(),
        Status::Held => caution(),
        Status::Unknown => idle(),
    }
}

pub fn view(ui: &mut egui::Ui, s: &Snapshot, now: f64, max_h: f32) {
    let groups = grid::monitors(s);
    if groups.is_empty() {
        ui.add_space(30.0);
        ui.vertical_centered(|ui| {
            ui.label(egui::RichText::new("No probes on any machine. Add a [probe.<id>] table to a file in tasks.d.").color(dim()))
        });
        ui.add_space(30.0);
        return;
    }
    egui::ScrollArea::vertical().id_salt("monitors").max_height(max_h).auto_shrink([false, true]).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 2.0;
        for g in &groups {
            let far = g.unreachable.is_some();
            let o = if far { 0.45 } else { 1.0 };
            let name = if g.machine.is_empty() { "this machine".to_string() } else { g.machine.clone() };
            ui.horizontal(|ui| {
                ui.label(egui::RichText::new(name.to_uppercase()).font(mono(10.0)).color(dim().gamma_multiply(o)));
                if let Some(p) = g.link {
                    ui.label(egui::RichText::new(grid::link_words(p, now)).font(mono(11.0)).color(dim().gamma_multiply(o)));
                }
            });
            // What is wrong, a row each with room for why; the rest two by two.
            let bad = |p: &&&ProbeView| matches!(p.status, Status::Down | Status::Held);
            for p in g.probes.iter().filter(bad) {
                row(ui, &name, p, far, now, ui.available_width());
            }
            let rest: Vec<&&ProbeView> = g.probes.iter().filter(|p| !bad(p)).collect();
            let w = (ui.available_width() - 12.0) / 2.0;
            for pair in rest.chunks(2) {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 12.0;
                    for p in pair {
                        row(ui, &name, p, far, now, w);
                    }
                });
            }
            ui.add_space(10.0);
        }
    });
}

fn row(ui: &mut egui::Ui, machine: &str, p: &ProbeView, far: bool, now: f64, w: f32) {
    let (rect, resp) = ui.allocate_exact_size(vec2(w, 20.0), Sense::hover());
    let o = if far { 0.45 } else { 1.0 };
    let painter = ui.painter();
    let y = rect.center().y;
    painter.circle_filled(pos2(rect.left() + 6.0, y), 3.5, color(p.status, far).gamma_multiply(o));
    let name = if p.label.is_empty() { &p.id } else { &p.label };
    let line = yard_core::status::probe_line(p, now);
    let bad = matches!(p.status, Status::Down | Status::Held) && !far;
    let font = mono(12.0);
    let name_w = painter.layout_no_wrap(name.clone(), font.clone(), fg()).size().x.min(w * 0.45);
    let shown = ellipsize(painter, name, &font, name_w + 1.0);
    painter.text(pos2(rect.left() + 16.0, y), Align2::LEFT_CENTER, shown, font, fg().gamma_multiply(o));
    let why_font = mono(11.0);
    let why_color = if bad { color(p.status, false) } else { dim() }.gamma_multiply(o);
    if bad {
        let left = rect.left() + 16.0 + name_w + 10.0;
        let text = ellipsize(painter, &line, &why_font, rect.right() - left);
        painter.text(pos2(left, y), Align2::LEFT_CENTER, text, why_font, why_color);
    } else {
        let text = ellipsize(painter, &line, &why_font, w * 0.4);
        painter.text(pos2(rect.right(), y), Align2::RIGHT_CENTER, text, why_font, why_color);
    }
    resp.widget_info(|| WidgetInfo::labeled(egui::Role::Label, true, format!("{machine}: {name}, {line}")));
    if resp.hovered() {
        let mut tip = format!("{}\n{} {}\n{line}", p.id, p.kind, p.target);
        if p.status == Status::Up && !p.reason.is_empty() {
            tip.push_str(&format!("\nlast failure: {}", p.reason));
        }
        resp.on_hover_text(tip);
    }
}
