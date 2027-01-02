//! The Overview tab under the whole main line, as the GTK board draws it:
//! what needs you, the next scheduled runs and the pinned tasks with their
//! letters (`yard_core::overview`).

use crate::draw::{border, bright, caution, dim, fg, frost, hint, mono, phase_color, state_lamp, stop, tile, tile_hover, Shape};
use eframe::egui::{self, pos2, vec2, Align2, CornerRadius, Rect, Role, Sense, Stroke, StrokeKind, WidgetInfo};
use yard_core::model::{Snapshot, TaskView};
use yard_core::overview::{self, Need, NeedKind};
use yard_core::status;

/// What a click on the Overview asks the board for.
pub enum Action {
    /// A red task's log, which acknowledges it.
    Log(String),
    /// Run it, as its tile would.
    Run(String),
    /// Its variants menu.
    Menu(String),
    /// Copy `yard approve <id>`.
    Approve(String),
}

fn section(ui: &mut egui::Ui, text: &str) {
    ui.label(egui::RichText::new(text).font(mono(10.0)).color(dim()));
}

/// Draws the Overview; returns the pinned tasks' letters and what was clicked.
pub fn view(
    ui: &mut egui::Ui,
    s: &Snapshot,
    now: f64,
    max_h: f32,
    mainline: impl FnOnce(&mut egui::Ui) -> Option<String>,
) -> (Vec<(char, String)>, Option<Action>) {
    let needs = overview::needs(s, now);
    let coming = overview::coming(s);
    let pinned = overview::pinned(s);
    let hints = pinned.iter().map(|(c, t)| (*c, t.id.clone())).collect();
    let mut act = None;
    egui::ScrollArea::vertical().id_salt("overview").max_height(max_h).auto_shrink([false, true]).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        if !needs.is_empty() {
            section(ui, "NEEDS YOU");
            for n in &needs {
                if let Some(a) = need_row(ui, n) {
                    act = Some(a);
                }
            }
            ui.add_space(4.0);
        }
        if let Some(id) = mainline(ui) {
            act = Some(Action::Log(id));
        }
        ui.add_space(4.0);
        let mut pins = |ui: &mut egui::Ui| {
            section(ui, "PINNED");
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
                for (c, t) in &pinned {
                    if let Some(a) = pin_chip(ui, *c, t) {
                        act = Some(a);
                    }
                }
            });
        };
        match (coming.is_empty(), pinned.is_empty()) {
            (false, false) => {
                ui.columns(2, |cols| {
                    coming_list(&mut cols[0], &coming);
                    pins(&mut cols[1]);
                });
            }
            (false, true) => coming_list(ui, &coming),
            (true, false) => pins(ui),
            (true, true) => {}
        }
        if needs.is_empty() && pinned.is_empty() {
            ui.label(
                egui::RichText::new("Nothing needs you. Pin a task (`pin = 1`) to run it from here with a letter.")
                    .font(mono(12.0))
                    .color(dim()),
            );
        }
    });
    (hints, act)
}

fn need_row(ui: &mut egui::Ui, n: &Need) -> Option<Action> {
    let tint = match n.kind {
        NeedKind::Failed => stop(),
        NeedKind::Missed => caution(),
        NeedKind::Approval => caution(),
    };
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 40.0), Sense::hover());
    // Named for its task: by its place in the list, a click would land on
    // whatever had moved there since the press.
    let resp = ui.interact(rect, egui::Id::unique(("need", &n.id, n.action())), Sense::click());
    let act_word = if n.kind == NeedKind::Approval { "copy yard approve" } else { n.action() };
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("{}, {}: {act_word}", n.label, n.why)));
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(8), if resp.hovered() { tile_hover() } else { tile() });
    p.rect_stroke(rect, CornerRadius::same(8), Stroke::new(1.0, tint.gamma_multiply(0.6)), StrokeKind::Inside);
    // Drawn, not typed: the font may lack ✕ and ▲. History's shapes.
    let shape = match n.kind {
        NeedKind::Failed => Shape::Cross,
        NeedKind::Missed => Shape::Triangle,
        NeedKind::Approval => Shape::Ring,
    };
    state_lamp(p, pos2(rect.left() + 16.0, rect.center().y), tint, shape, false);
    let right = p.text(pos2(rect.right() - 10.0, rect.center().y), Align2::RIGHT_CENTER, act_word, mono(11.5), dim());
    let left = rect.left() + 32.0;
    let room = (right.left() - left - 10.0).max(20.0);
    let what = crate::draw::ellipsize(p, &n.label, &mono(12.5), room);
    p.text(pos2(left, rect.top() + 13.0), Align2::LEFT_CENTER, what, mono(12.5), bright());
    let why = crate::draw::ellipsize(p, &n.why, &mono(11.5), room);
    p.text(pos2(left, rect.top() + 28.0), Align2::LEFT_CENTER, why, mono(11.5), dim());
    resp.clicked().then(|| match n.kind {
        NeedKind::Failed => Action::Log(n.id.clone()),
        NeedKind::Missed => Action::Run(n.id.clone()),
        NeedKind::Approval => Action::Approve(n.id.clone()),
    })
}

fn coming_list(ui: &mut egui::Ui, coming: &[&TaskView]) {
    section(ui, "COMING UP");
    for t in coming {
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 16.0), Sense::hover());
        let p = ui.painter();
        let when = t.next_label.clone().unwrap_or_default();
        p.text(pos2(rect.left(), rect.center().y), Align2::LEFT_CENTER, &when, mono(12.0), frost());
        let what = crate::draw::ellipsize(p, &yard_core::status::name(t), &mono(12.0), (rect.width() - 84.0).max(20.0));
        p.text(pos2(rect.left() + 80.0, rect.center().y), Align2::LEFT_CENTER, what, mono(12.0), fg());
        if resp.hovered() {
            if let Some(sch) = &t.schedule {
                resp.on_hover_text(sch);
            }
        }
    }
}

fn pin_chip(ui: &mut egui::Ui, c: char, t: &TaskView) -> Option<Action> {
    let font = mono(12.0);
    let name = ui.painter().layout_no_wrap(t.label.clone(), font.clone(), fg());
    let key = ui.painter().layout_no_wrap(c.to_string(), mono(10.5), bright());
    let size = vec2(8.0 + key.size().x + 10.0 + 6.0 + name.size().x + 18.0, 24.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let resp = ui.interact(rect, egui::Id::unique(("pin", &t.id)), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("Run {}", t.label)));
    let p = ui.painter();
    p.rect_filled(rect, CornerRadius::same(7), if resp.hovered() { tile_hover() } else { tile() });
    p.rect_stroke(rect, CornerRadius::same(7), Stroke::new(1.0, border()), StrokeKind::Inside);
    let kr = Rect::from_min_size(pos2(rect.left() + 6.0, rect.center().y - 8.0), vec2(key.size().x + 10.0, 16.0));
    p.rect_filled(kr, CornerRadius::same(4), hint());
    p.galley(pos2(kr.left() + 5.0, kr.center().y - key.size().y / 2.0), key, bright());
    p.galley(pos2(kr.right() + 6.0, rect.center().y - name.size().y / 2.0), name, fg());
    let lamp = if status::overdue(t).is_some() { caution() } else { phase_color(t.phase) };
    p.circle_filled(pos2(rect.right() - 9.0, rect.center().y), 3.0, lamp);
    if resp.secondary_clicked() {
        return Some(Action::Menu(t.id.clone()));
    }
    resp.clicked().then(|| Action::Run(t.id.clone()))
}
