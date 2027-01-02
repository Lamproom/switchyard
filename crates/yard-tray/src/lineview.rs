//! The main line strip, as the GTK board draws it: a header with the line's
//! memory and how long until it clears, then the train (the default) or the
//! timeline. The two-way switch in the header (or ctrl+l) flips between them.
//! With places configured, the train is depots and the timeline one track
//! per place (`depotview`). On the Overview it is full: always shown, the
//! train and the timeline together, with no switch.

use crate::draw::{self, border, caution, dim, fg, frost, go, mono, stop, tile, tile_hover};
use eframe::egui::{self, pos2, vec2, Align2, Color32, CornerRadius, Rect, Sense, Shape, Stroke, StrokeKind};
use std::collections::HashSet;
use yard_core::line::{self, Car, Plan, Row, RowKind};
use yard_core::model::{clock, Phase, Snapshot};
use yard_core::size::human;

const ROW_H: f32 = 16.0;
const AXIS_H: f32 = 16.0;
const LABEL_W: f32 = 220.0;
const RIGHT_PAD: f32 = 40.0;
/// The widest title that has to fit.
const MAIN_LINE: &str = "Main line idle";
const CAR_W: f32 = 150.0;
const CAR_H: f32 = 56.0;

/// Draws the strip when anything is on the line, or always when `full`;
/// returns the task to open when a car or a row was clicked.
pub fn show(
    ui: &mut egui::Ui,
    s: &Snapshot,
    now: f64,
    detail: &mut bool,
    expanded: &mut HashSet<String>,
    pulse: f32,
    full: bool,
) -> Option<String> {
    let m = &s.mainline;
    if !full && !line::visible(m, now) {
        return None;
    }
    let plan = line::plan(m, &s.tasks, &s.places, now);
    let depots = !plan.depots.is_empty();
    let tint = if plan.idle() {
        dim()
    } else if m.waiting_memory {
        stop()
    } else {
        caution()
    };
    let mut open = None;
    egui::Frame::new()
        .fill(if plan.idle() { fg().gamma_multiply(0.03) } else { tint.gamma_multiply(0.08) })
        .stroke(Stroke::new(1.0, tint.gamma_multiply(0.3)))
        .corner_radius(CornerRadius::same(9))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 8.0;
            header(ui, s, &plan, depots, detail, pulse, tint, !full);
            if full {
                let train = if depots {
                    crate::depotview::depots(ui, &plan, expanded)
                } else if plan.idle() {
                    None
                } else {
                    train(ui, &plan)
                };
                let chart = if !plan.tracks.is_empty() {
                    crate::depotview::tracks(ui, &plan, true)
                } else if !plan.rows.is_empty() {
                    timeline(ui, &plan, true)
                } else {
                    None
                };
                open = train.or(chart);
                return;
            }
            open = if *detail && !plan.tracks.is_empty() {
                crate::depotview::tracks(ui, &plan, false)
            } else if *detail {
                timeline(ui, &plan, false)
            } else if depots {
                crate::depotview::depots(ui, &plan, expanded)
            } else if plan.idle() {
                None
            } else {
                train(ui, &plan)
            };
        });
    open
}

#[allow(clippy::too_many_arguments)]
fn header(ui: &mut egui::Ui, s: &Snapshot, plan: &Plan, depots: bool, detail: &mut bool, pulse: f32, tint: Color32, switch: bool) {
    let m = &s.mainline;
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 20.0), Sense::hover());
    let p = ui.painter().clone();
    let phase = if plan.idle() { Phase::Idle } else { Phase::Building };
    draw::lamp(&p, pos2(rect.left() + 4.0, rect.center().y), phase, pulse, 0.0, 1.0);
    let summary = plan.summary();
    let join = |a: String| if summary.is_empty() { a } else { format!("{a} · {summary}") };
    let head = plan.cars.first().map(|c| c.what.clone()).unwrap_or_default();
    let (title, right, frac, gauge_tip) = if plan.idle() {
        (MAIN_LINE.to_string(), plan.idle_summary(), None, None)
    } else if m.current.is_some() {
        if depots {
            let mut parts = vec![format!("{} running", plan.running())];
            let (frac, gtip) = match m.current_mem {
                Some(used) => {
                    parts.push(format!("here {}/{}", human(used), human(m.cap)));
                    (Some(used as f32 / m.cap.max(1) as f32), Some(format!("here memory: {} of {}", human(used), human(m.cap))))
                }
                None => (None, None),
            };
            if !summary.is_empty() {
                parts.push(summary.clone());
            }
            ("Main line".to_string(), parts.join(" · "), frac, gtip)
        } else {
            let used = m.current_mem.unwrap_or(0);
            ("Main line".to_string(), join(format!("{} of {}", human(used), human(m.cap))), Some(used as f32 / m.cap.max(1) as f32), None)
        }
    } else if m.waiting_memory {
        (
            format!("Main line: {head} waiting for memory"),
            join(format!("needs {} free, {} available", human(m.min_free), human(m.mem_available))),
            Some(1.0 - m.mem_available as f32 / m.mem_total.max(1) as f32),
            None,
        )
    } else {
        (format!("Main line: {head} next"), summary.clone(), None, None)
    };
    // The switch, right-aligned: [Train|Timeline]. The Overview shows both.
    let font = mono(11.0);
    let mut x = rect.right();
    let mut segs = vec![];
    for (name, on) in [("Timeline", true), ("Train", false)].into_iter().filter(|_| switch) {
        let w = p.layout_no_wrap(name.into(), font.clone(), fg()).size().x + 16.0;
        let r = Rect::from_min_max(pos2(x - w, rect.top()), pos2(x, rect.bottom()));
        segs.push((name, on, r));
        x -= w;
    }
    let seg_rect = Rect::from_min_max(pos2(x, rect.top()), pos2(rect.right(), rect.bottom()));
    if switch {
        p.rect_stroke(seg_rect, CornerRadius::same(6), Stroke::new(1.0, tint.gamma_multiply(0.35)), StrokeKind::Inside);
    }
    for (name, on, r) in segs {
        let resp =
            ui.interact(r, egui::Id::unique(("line-view", name)), Sense::click()).on_hover_text("ctrl+l switches the main line view");
        let active = *detail == on;
        resp.widget_info(|| egui::WidgetInfo::selected(egui::Role::RadioButton, true, active, name));
        if active {
            p.rect_filled(r.shrink(1.0), CornerRadius::same(5), tint.gamma_multiply(0.18));
        }
        let color = if active && plan.idle() {
            fg()
        } else if active {
            tint
        } else if resp.hovered() {
            fg()
        } else {
            dim()
        };
        p.text(r.center(), Align2::CENTER_CENTER, name, font.clone(), color);
        if resp.clicked() {
            *detail = on;
        }
    }
    // The stats give way first: the title keeps its words.
    let left = rect.left() + 16.0;
    let end = seg_rect.left() - 10.0;
    let width = |t: &str| p.layout_no_wrap(t.to_string(), mono(12.0), fg()).size().x;
    let gauge_w = if frac.is_some() { 100.0 } else { 0.0 };
    let title_w = width(&title).min(width(MAIN_LINE).max((end - left) * 0.5));
    let stats = draw::ellipsize(&p, &right, &mono(11.5), (end - left - title_w - gauge_w - 10.0).max(0.0));
    let rg = p.text(pos2(end, rect.center().y), Align2::RIGHT_CENTER, stats, mono(11.5), dim());
    let mut title_end = rg.left() - 10.0;
    if let Some(f) = frac {
        let g = Rect::from_min_size(pos2(rg.left() - 100.0, rect.center().y - 3.0), vec2(88.0, 6.0));
        draw::gauge(&p, g, f, tint);
        if let Some(tip) = gauge_tip {
            let gresp = ui.interact(g.expand(2.0), egui::Id::unique("line-mem-gauge"), Sense::hover());
            if gresp.hovered() {
                gresp.on_hover_text(tip);
            }
        }
        title_end = g.left() - 10.0;
    }
    let title = draw::ellipsize(&p, &title, &mono(12.0), (title_end - left).max(title_w));
    p.text(pos2(left, rect.center().y), Align2::LEFT_CENTER, title, mono(12.0), fg());
}

fn train(ui: &mut egui::Ui, plan: &Plan) -> Option<String> {
    let mut open = None;
    egui::ScrollArea::horizontal().id_salt("line-cars").show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 0.0;
            for (i, c) in plan.cars.iter().enumerate() {
                if i > 0 {
                    let (r, _) = ui.allocate_exact_size(vec2(12.0, CAR_H), Sense::hover());
                    ui.painter().line_segment([r.left_center(), r.right_center()], Stroke::new(2.0, border()));
                }
                let (r, resp) = ui.allocate_exact_size(vec2(CAR_W, CAR_H), Sense::click());
                car(ui.painter(), r, c, resp.hovered());
                resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, c.detail()));
                let resp = if resp.hovered() { resp.on_hover_text(format!("{}\nclick for its log", c.detail())) } else { resp };
                if resp.clicked() {
                    open = Some(c.id.clone());
                }
            }
        });
    });
    open
}

fn car(p: &egui::Painter, r: Rect, c: &Car, hover: bool) {
    let edge = if hover {
        draw::accent()
    } else if c.place.is_none() {
        caution().gamma_multiply(0.7)
    } else {
        border()
    };
    p.rect_filled(r, CornerRadius::same(7), if hover { tile_hover() } else { tile() });
    p.rect_stroke(r, CornerRadius::same(7), Stroke::new(1.0, edge), StrokeKind::Inside);
    let inner = r.shrink2(vec2(9.0, 6.0));
    let w = inner.width();
    let what = draw::ellipsize(p, &c.what, &mono(12.0), w);
    p.text(inner.left_top(), Align2::LEFT_TOP, what, mono(12.0), fg());
    let sub = draw::ellipsize(p, &c.subtitle(), &mono(10.5), w);
    p.text(inner.left_top() + vec2(0.0, 16.0), Align2::LEFT_TOP, sub, mono(10.5), dim());
    let (l, rt) = c.meta();
    let y = inner.top() + 31.0;
    p.text(pos2(inner.left(), y), Align2::LEFT_TOP, l, mono(10.5), if c.long_wait() { stop() } else { fg() });
    p.text(pos2(inner.right(), y), Align2::RIGHT_TOP, rt, mono(10.5), dim());
    if let Some(f) = c.progress() {
        let g = Rect::from_min_size(pos2(inner.left(), inner.bottom() - 2.0), vec2(w, 3.0));
        draw::gauge(p, g, f as f32, caution());
    }
}

fn row_detail(r: &Row) -> String {
    let wait = if r.waited() >= 1.0 { format!("waited {}", clock(r.waited())) } else { "no wait".into() };
    let run = match r.kind {
        RowKind::Ok => format!("ran {}", clock(r.end - r.start)),
        RowKind::Failed => format!("failed after {}", clock(r.end - r.start)),
        RowKind::Stopped => format!("stopped after {}", clock(r.end - r.start)),
        RowKind::Running => format!("running {}, done in ~{}", clock(-r.start), line::approx(r.end)),
        RowKind::Next => format!("starts in ~{}, takes ~{}", line::approx(r.start), line::approx(r.end - r.start)),
    };
    let guess = if r.guessed { "\nno clean run yet: its length is a guess" } else { "" };
    format!("{}\n{wait} · {run}{guess}\nclick for its log", r.label)
}

fn dashed(p: &egui::Painter, r: Rect, c: Color32) {
    let pts = vec![r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom(), r.left_top()];
    p.extend(Shape::dashed_line(&pts, Stroke::new(1.0, c), 3.0, 2.0));
}

fn timeline(ui: &mut egui::Ui, plan: &Plan, full: bool) -> Option<String> {
    ui.label(egui::RichText::new(if full { plan.wait_stats() } else { plan.stats() }).font(mono(11.0)).color(dim()));
    let h = AXIS_H + plan.rows.len() as f32 * ROW_H + 4.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
    let p = ui.painter().with_clip_rect(rect);
    let (a, b) = plan.span();
    let plot = (rect.width() - LABEL_W - RIGHT_PAD).max(40.0);
    let x = |t: f64| rect.left() + LABEL_W + ((t.clamp(a, b) - a) / (b - a)) as f32 * plot;
    let top = rect.top() + AXIS_H;
    let bottom = top + plan.rows.len() as f32 * ROW_H;
    let font = mono(10.5);
    for (t, l) in plan.ticks() {
        let tx = x(t);
        if t != 0.0 {
            p.line_segment([pos2(tx, top - 2.0), pos2(tx, bottom)], Stroke::new(1.0, Color32::from_white_alpha(15)));
        }
        p.text(pos2(tx, top - 4.0), Align2::CENTER_BOTTOM, l, font.clone(), if t == 0.0 { caution() } else { dim() });
    }
    for (i, r) in plan.rows.iter().enumerate() {
        let mid = top + i as f32 * ROW_H + ROW_H / 2.0;
        let label = draw::ellipsize(&p, &r.label, &font, LABEL_W - 14.0);
        p.text(
            pos2(rect.left() + LABEL_W - 10.0, mid),
            Align2::RIGHT_CENTER,
            label,
            font.clone(),
            if r.kind == RowKind::Next { dim() } else { fg() },
        );
        let (w0, w1) = (x(r.asked), x(r.start.min(0.0)));
        if r.waited() >= 1.0 && w1 - w0 >= 1.0 {
            let wr = Rect::from_min_max(pos2(w0, mid - 3.5), pos2(w1, mid + 3.5));
            p.rect_filled(wr, CornerRadius::ZERO, caution().gamma_multiply(0.12));
            let hp = p.with_clip_rect(wr);
            let mut sx = w0 - 7.0;
            while sx < w1 {
                hp.line_segment([pos2(sx, wr.bottom()), pos2(sx + 7.0, wr.top())], Stroke::new(1.0, caution().gamma_multiply(0.45)));
                sx += 4.0;
            }
        }
        let (r0, r1) = (x(r.start), x(r.end).max(x(r.start) + 2.0));
        let bar = |x0: f32, x1: f32| Rect::from_min_max(pos2(x0, mid - 5.0), pos2(x1.max(x0 + 2.0), mid + 5.0));
        match r.kind {
            RowKind::Ok => {
                p.rect_filled(bar(r0, r1), CornerRadius::same(2), go());
            }
            RowKind::Failed => {
                p.rect_filled(bar(r0, r1), CornerRadius::same(2), stop());
            }
            RowKind::Stopped => {
                p.rect_filled(bar(r0, r1), CornerRadius::same(2), dim());
            }
            RowKind::Running => {
                p.rect_filled(bar(r0, x(0.0)), CornerRadius::same(2), caution());
                dashed(&p, bar(x(0.0), r1), caution());
            }
            RowKind::Next => dashed(&p, bar(r0, r1), frost()),
        }
        if r.guessed {
            p.text(pos2(r1 + 4.0, mid), Align2::LEFT_CENTER, "?", font.clone(), dim());
        }
    }
    let nx = x(0.0);
    p.line_segment([pos2(nx, top - 2.0), pos2(nx, bottom)], Stroke::new(1.0, caution().gamma_multiply(0.9)));
    let legend =
        format!("hatched: waiting   solid: ran   dashed: projected   ?: no clean run yet, {} guessed", line::approx(line::GUESS_SECS));
    ui.label(egui::RichText::new(legend).font(mono(10.5)).color(dim()));

    let hovered = resp.hover_pos().and_then(|pos| {
        let i = ((pos.y - top) / ROW_H).floor();
        (i >= 0.0).then(|| plan.rows.get(i as usize)).flatten()
    });
    let id = hovered.map(|r| r.id.clone());
    if let Some(r) = hovered {
        egui::Tooltip::for_widget(&resp).at_pointer().show(|ui| {
            ui.label(row_detail(r));
        });
    }
    if resp.clicked() {
        return id;
    }
    None
}
