//! The main line with places, as the GTK board draws it: the train becomes
//! depots (one card per place in use and one for here) with a dashed row
//! below for a job no place can take now, and the timeline one track per
//! place. `yard_core::line::plan` works out both; this paints them.

use crate::draw::{self, border, caution, dim, fg, frost, go, idle, ink, mono, stop, tile, well};
use eframe::egui::{self, pos2, vec2, Align2, Color32, CornerRadius, Painter, Rect, Sense, Shape, Stroke, StrokeKind};
use std::collections::HashSet;
use yard_core::line::{hidden_jobs_tooltip, BadgeTone, Bar, Depot, DepotJob, Lamp, Plan, RowKind, Track, TrackTarget, WAIT_ROW_H};
use yard_core::model::clock;

/// Depots side by side before they wrap.
const COLUMNS: usize = 3;
const GAP: f32 = 8.0;
const PAD_X: f32 = 9.0;
const HEAD_H: f32 = 18.0;
const JOB_H: f32 = 36.0;
const FOOT_H: f32 = 18.0;
/// The timeline's left column and the room right of the plot.
const LABEL_W: f32 = 96.0;
const RIGHT_PAD: f32 = 22.0;
const AXIS_H: f32 = 18.0;

fn lamp_color(l: Lamp) -> Color32 {
    match l {
        Lamp::Busy => caution(),
        Lamp::Down => stop(),
        Lamp::Idle => idle(),
    }
}

fn dashed(p: &Painter, r: Rect, c: Color32) {
    let pts = vec![r.left_top(), r.right_top(), r.right_bottom(), r.left_bottom(), r.left_top()];
    p.extend(Shape::dashed_line(&pts, Stroke::new(1.0, c), 3.0, 2.0));
}

fn hatch(p: &Painter, r: Rect, c: Color32, step: f32) {
    if r.width() < 1.0 {
        return;
    }
    p.rect_filled(r, CornerRadius::same(2), c.gamma_multiply(0.10));
    let hp = p.with_clip_rect(r.intersect(p.clip_rect()));
    let mut sx = r.left() - r.height();
    while sx < r.right() {
        hp.line_segment([pos2(sx, r.bottom()), pos2(sx + r.height(), r.top())], Stroke::new(1.0, c.gamma_multiply(0.45)));
        sx += step;
    }
}

/// How tall a depot is with its visible jobs, or its reason when down.
fn depot_h(p: &Painter, d: &Depot, expanded: bool, w: f32) -> f32 {
    let slice = d.slice(expanded);
    let has_foot = !d.ticks.is_empty() || !d.foot().0.is_empty();
    let mut h = 7.0 + HEAD_H + (slice.running.len() + slice.waiting.len()) as f32 * JOB_H + 8.0;
    if has_foot {
        h += FOOT_H;
    }
    if !slice.hidden_running.is_empty() {
        h += 15.0;
    }
    if !slice.hidden_waiting.is_empty() || (expanded && d.can_collapse()) {
        h += 15.0;
    }
    if let Some(down) = &d.down {
        let g = p.layout(down.reason.clone(), mono(11.5), stop(), w - 2.0 * PAD_X);
        h += 8.0 + g.size().y + 4.0 + down.when().lines().count() as f32 * 14.0;
    }
    h
}

/// The depots and, below them, the jobs that wait for no place. Returns the
/// task to open when a job, a failure or a waiting row was clicked.
pub fn depots(ui: &mut egui::Ui, plan: &Plan, expanded: &mut HashSet<String>) -> Option<String> {
    let mut open = None;
    let width = ui.available_width();
    let cols = plan.depots.len().clamp(1, COLUMNS);
    let card_w = (width - GAP * (cols - 1) as f32) / cols as f32;
    let painter = ui.painter().clone();
    for row in plan.depots.chunks(cols) {
        let h = row.iter().map(|d| depot_h(&painter, d, expanded.contains(&d.name), card_w)).fold(0.0, f32::max);
        let (rect, _) = ui.allocate_exact_size(vec2(width, h), Sense::hover());
        for (i, d) in row.iter().enumerate() {
            let r = Rect::from_min_size(pos2(rect.left() + i as f32 * (card_w + GAP), rect.top()), vec2(card_w, h));
            let is_expanded = expanded.contains(&d.name);
            let (clicked, toggle) = depot(ui, r, d, is_expanded);
            if toggle && !expanded.remove(&d.name) {
                expanded.insert(d.name.clone());
            }
            if let Some(id) = clicked {
                open = Some(id);
            }
        }
    }
    for s in &plan.stranded {
        let (r, resp) = ui.allocate_exact_size(vec2(width, 26.0), Sense::click());
        let p = ui.painter();
        dashed(p, r.shrink(0.5), stop().gamma_multiply(if resp.hovered() { 1.0 } else { 0.5 }));
        let mid = r.center().y;
        p.circle_stroke(pos2(r.left() + 13.0, mid), 4.0, Stroke::new(1.6, stop()));
        let mut x = r.left() + 25.0;
        for (text, color) in [(&s.what, fg()), (&s.from, dim()), (&s.waiting(), stop())] {
            let g = p.text(pos2(x, mid), Align2::LEFT_CENTER, text, mono(11.5), color);
            x = g.right() + 8.0;
        }
        let why = draw::ellipsize(p, &s.why, &mono(11.0), (r.right() - 9.0 - x).max(0.0));
        p.text(pos2(r.right() - 9.0, mid), Align2::RIGHT_CENTER, why, mono(11.0), dim());
        resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, s.detail.clone()));
        let resp = if resp.hovered() { resp.on_hover_text(&s.detail) } else { resp };
        if resp.clicked() {
            open = Some(s.id.clone());
        }
    }
    open
}

fn draw_job(ui: &egui::Ui, p: &Painter, depot_name: &str, inner: Rect, y: f32, j: &DepotJob) -> Option<String> {
    let jr = Rect::from_min_size(pos2(inner.left(), y), vec2(inner.width(), JOB_H));
    let resp = ui.interact(jr, egui::Id::unique(("depot-job", depot_name, &j.id)), Sense::click());
    let what_c = if resp.hovered() {
        draw::accent()
    } else if j.waiting {
        fg()
    } else {
        draw::bright()
    };
    let rc = if j.long {
        stop()
    } else if j.overrun {
        caution()
    } else if j.waiting {
        dim()
    } else {
        fg()
    };
    let rg = p.text(pos2(jr.right(), jr.top() + 4.0), Align2::RIGHT_TOP, &j.right, mono(11.0), rc);
    let what = draw::ellipsize(p, &j.what, &mono(12.5), (rg.left() - 6.0 - jr.left()).max(0.0));
    p.text(pos2(jr.left(), jr.top() + 3.0), Align2::LEFT_TOP, what, mono(12.5), what_c);
    let from = draw::ellipsize(p, &j.from, &mono(10.5), jr.width());
    p.text(pos2(jr.left(), jr.top() + 19.0), Align2::LEFT_TOP, from, mono(10.5), dim());
    if !j.overrun {
        if let Some(f) = j.progress {
            draw::gauge(p, Rect::from_min_size(pos2(jr.left(), jr.top() + 33.0), vec2(jr.width(), 2.0)), f as f32, caution());
        }
    }
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, j.detail.clone()));
    let resp = if resp.hovered() { resp.on_hover_text(&j.detail) } else { resp };
    resp.clicked().then(|| j.id.clone())
}

fn toggle_row(ui: &egui::Ui, id: egui::Id, inner: Rect, y: f32, text: String, long: bool, tip: String) -> bool {
    let p = ui.painter();
    let tr = Rect::from_min_size(pos2(inner.left(), y), vec2(inner.width(), 15.0));
    let resp = ui.interact(tr, id, Sense::click());
    let color = if resp.hovered() {
        draw::accent()
    } else if long {
        stop()
    } else {
        dim()
    };
    p.text(pos2(inner.left(), y + 2.0), Align2::LEFT_TOP, &text, mono(10.5), color);
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::Role::Button, true, text.clone()));
    let resp = if resp.hovered() { resp.on_hover_text(tip) } else { resp };
    resp.clicked()
}

fn depot(ui: &egui::Ui, r: Rect, d: &Depot, expanded: bool) -> (Option<String>, bool) {
    let p = ui.painter();
    let mut open = None;
    let mut toggle = false;
    let (fill, edge) = match (&d.down, d.lamp) {
        (Some(_), _) => (draw::lerp(tile(), stop(), 0.07), stop().gamma_multiply(0.6)),
        (None, Lamp::Busy) => (tile(), caution().gamma_multiply(0.55)),
        _ => (tile(), border()),
    };
    p.rect_filled(r, CornerRadius::same(8), fill);
    p.rect_stroke(r, CornerRadius::same(8), Stroke::new(1.0, edge), StrokeKind::Inside);
    let inner = Rect::from_min_max(pos2(r.left() + PAD_X, r.top() + 7.0), pos2(r.right() - PAD_X, r.bottom() - 7.0));
    let head_mid = inner.top() + HEAD_H / 2.0 - 2.0;
    p.circle_filled(pos2(inner.left() + 3.5, head_mid), 3.5, lamp_color(d.lamp));
    let mut right = inner.right();
    if d.down.is_none() {
        let m = Rect::from_min_size(pos2(right - 38.0, head_mid - 2.0), vec2(38.0, 4.0));
        draw::gauge(p, m, d.load as f32, caution());
        right = m.left() - 6.0;
    }
    if let Some((word, tone)) = d.badge() {
        let color = match tone {
            BadgeTone::Stop => stop(),
            BadgeTone::Caution => caution(),
            BadgeTone::Dim => dim(),
        };
        let g = p.text(pos2(right, head_mid), Align2::RIGHT_CENTER, word, mono(11.0), color);
        right = g.left() - 6.0;
    }
    let name = draw::ellipsize(p, &d.name, &mono(12.5), (right - inner.left() - 12.0).max(0.0));
    p.text(pos2(inner.left() + 12.0, head_mid), Align2::LEFT_CENTER, name, mono(12.5), fg());
    let head = Rect::from_min_max(inner.left_top(), pos2(inner.right(), inner.top() + HEAD_H));
    let head_resp = ui.interact(head, egui::Id::unique(("depot-head", &d.name)), Sense::hover());
    if head_resp.hovered() {
        let tip = match &d.down {
            Some(down) => format!("{} down: {}\n{}", d.name, down.reason, down.when()),
            None if d.running > 0 => format!("{}: {} running, {:.0}% busy", d.name, d.running, d.load * 100.0),
            None => format!("{}: {:.0}% busy", d.name, d.load * 100.0),
        };
        head_resp.on_hover_text(tip);
    }

    let slice = d.slice(expanded);
    let mut y = inner.top() + HEAD_H;
    for j in slice.running {
        if let Some(id) = draw_job(ui, p, &d.name, inner, y, j) {
            open = Some(id);
        }
        y += JOB_H;
    }
    if !slice.hidden_running.is_empty() {
        let tip = hidden_jobs_tooltip(slice.hidden_running, "click to expand");
        if toggle_row(
            ui,
            egui::Id::unique(("depot-more-run", &d.name)),
            inner,
            y,
            format!("+{} running", slice.hidden_running.len()),
            false,
            tip,
        ) {
            toggle = true;
        }
        y += 15.0;
    }
    for j in slice.waiting {
        if let Some(id) = draw_job(ui, p, &d.name, inner, y, j) {
            open = Some(id);
        }
        y += JOB_H;
    }
    if !slice.hidden_waiting.is_empty() {
        let long = slice.hidden_waiting.iter().any(|j| j.long);
        let tip = hidden_jobs_tooltip(slice.hidden_waiting, "click to expand");
        if toggle_row(
            ui,
            egui::Id::unique(("depot-more-wait", &d.name)),
            inner,
            y,
            format!("+{} waiting", slice.hidden_waiting.len()),
            long,
            tip,
        ) {
            toggle = true;
        }
        y += 15.0;
    } else if expanded && d.can_collapse() {
        if toggle_row(ui, egui::Id::unique(("depot-more-wait", &d.name)), inner, y, "show less".into(), false, "click to collapse".into()) {
            toggle = true;
        }
        y += 15.0;
    }
    if let Some(down) = &d.down {
        let g = p.layout(down.reason.clone(), mono(11.5), stop(), inner.width());
        let gh = g.size().y;
        p.galley(pos2(inner.left(), y + 8.0), g, stop());
        let mut wy = y + 8.0 + gh + 4.0;
        for l in down.when().lines() {
            p.text(pos2(inner.left(), wy), Align2::LEFT_TOP, l, mono(10.5), dim());
            wy += 14.0;
        }
    }
    // The foot: a tick per run of the hour, and the latest failure or the count.
    let (foot, bad) = d.foot();
    if !d.ticks.is_empty() || !foot.is_empty() {
        let foot_mid = inner.bottom() - FOOT_H / 2.0 + 2.0;
        for (i, k) in d.ticks.iter().enumerate() {
            let c = match k {
                RowKind::Ok => go(),
                RowKind::Failed => stop(),
                _ => idle(),
            };
            let t = Rect::from_min_size(pos2(inner.left() + i as f32 * 5.0, foot_mid - 5.0), vec2(3.0, 10.0));
            p.rect_filled(t, CornerRadius::same(1), c);
        }
        if !foot.is_empty() {
            // The default fonts have no ✕: the mark is drawn.
            let text = foot.trim_start_matches("✕ ");
            let mut g = p.text(pos2(inner.right(), foot_mid), Align2::RIGHT_CENTER, text, mono(10.5), if bad { stop() } else { dim() });
            if bad {
                draw::cross(p, pos2(g.left() - 9.0, foot_mid), 3.0, Stroke::new(1.4, stop()));
                g.min.x -= 14.0;
            }
            if let Some(f) = &d.failed {
                let resp = ui.interact(g.expand(2.0), egui::Id::unique(("depot-foot", &d.name)), Sense::click());
                if resp.on_hover_text(&f.detail).clicked() {
                    open = Some(f.id.clone());
                }
            }
        }
    }
    (open, toggle)
}

/// The timeline with one track per place: what was hovered says its job,
/// a click opens its log.
pub fn tracks(ui: &mut egui::Ui, plan: &Plan, full: bool) -> Option<String> {
    for n in &plan.notices {
        ui.label(egui::RichText::new(n).font(mono(11.0)).color(stop()));
    }
    ui.label(egui::RichText::new(if full { plan.wait_stats() } else { plan.stats() }).font(mono(11.0)).color(dim()));
    let h = AXIS_H + plan.tracks_height() as f32 + 4.0;
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
    let p = ui.painter().with_clip_rect(rect);
    let font = mono(10.5);
    let (a, b) = plan.span();
    let plot = (rect.width() - LABEL_W - RIGHT_PAD).max(40.0);
    let x = |t: f64| rect.left() + LABEL_W + ((t.clamp(a, b) - a) / (b - a)) as f32 * plot;
    let top = rect.top() + AXIS_H;
    let bottom = top + plan.tracks_height() as f32;
    for (t, l) in plan.ticks() {
        let tx = x(t);
        if t != 0.0 {
            p.line_segment([pos2(tx, top - 4.0), pos2(tx, bottom)], Stroke::new(1.0, Color32::from_white_alpha(15)));
        }
        p.text(pos2(tx, top - 6.0), Align2::CENTER_BOTTOM, l, font.clone(), if t == 0.0 { caution() } else { dim() });
    }
    let right = rect.right() - RIGHT_PAD + 4.0;
    let (layout, wait_top) = plan.track_layout();
    let hit = resp.hover_pos().and_then(|pos| {
        if pos.x < rect.left() + LABEL_W - 2.0 {
            return plan.track_overflow_hit_at((pos.y - top) as f64);
        }
        let t = a + ((pos.x - rect.left() - LABEL_W) / plot) as f64 * (b - a);
        plan.track_hit_at(t, (pos.y - top) as f64, 3.0 * (b - a) / plot as f64)
    });
    let hovered = hit.as_ref().map(|h| h.target);
    for (ti, (tr, (tt, th))) in plan.tracks.iter().zip(layout).enumerate() {
        track(&p, plan, &x, a, ti, tr, top + tt as f32, th as f32, rect.left(), right, hovered);
    }
    for (i, s) in plan.stranded.iter().enumerate() {
        let mid = top + wait_top as f32 + i as f32 * WAIT_ROW_H as f32 + WAIT_ROW_H as f32 / 2.0;
        if i == 0 {
            p.text(pos2(rect.left() + 16.0, mid), Align2::LEFT_CENTER, "waiting", mono(11.0), dim());
        }
        hatch(&p, Rect::from_min_max(pos2(x(-s.waited), mid - 3.5), pos2(x(0.0), mid + 3.5)), stop(), 4.0);
        let what = if s.from.is_empty() { s.what.clone() } else { s.from.clone() };
        p.text(pos2(x(0.0) + 6.0, mid), Align2::LEFT_CENTER, format!("{what} {}, no place", clock(s.waited)), font.clone(), stop());
    }
    let nx = x(0.0);
    p.line_segment([pos2(nx, top - 4.0), pos2(nx, bottom)], Stroke::new(1.0, caution().gamma_multiply(0.9)));
    ui.label(
        egui::RichText::new("solid: ran   dashed: projected   × failed   red hatch: place down   hover a bar for its job")
            .font(mono(10.5))
            .color(dim()),
    );

    if let Some(h) = &hit {
        egui::Tooltip::for_widget(&resp).at_pointer().show(|ui| {
            ui.label(&h.detail);
        });
    }
    if resp.clicked() {
        return hit.and_then(|h| h.task_id);
    }
    None
}

/// The label a running bar carries inside it, when it is wide enough.
fn inside(p: &Painter, x: &impl Fn(f64) -> f32, b: &Bar) -> Option<String> {
    if b.row.kind != RowKind::Running {
        return None;
    }
    let w = p.layout_no_wrap(b.row.label.clone(), mono(10.0), ink()).size().x;
    (w <= x(0.0) - x(b.row.start) - 18.0).then(|| b.row.label.clone())
}

#[allow(clippy::too_many_arguments)]
fn track(
    p: &Painter,
    plan: &Plan,
    x: &impl Fn(f64) -> f32,
    a: f64,
    ti: usize,
    tr: &Track,
    top: f32,
    h: f32,
    left: f32,
    right: f32,
    hovered: Option<TrackTarget>,
) {
    let bed = Rect::from_min_max(pos2(left + LABEL_W - 2.0, top), pos2(right, top + h));
    p.rect_filled(bed, CornerRadius::same(5), well().gamma_multiply(0.55));
    p.circle_filled(pos2(left + 7.0, top + 10.5), 3.6, lamp_color(tr.lamp));
    p.text(pos2(left + 16.0, top + 10.5), Align2::LEFT_CENTER, &tr.name, mono(12.0), if tr.lamp == Lamp::Down { stop() } else { fg() });
    if let Some((word, bad)) = &tr.word {
        p.text(pos2(left + 16.0, top + 24.0), Align2::LEFT_CENTER, word, mono(10.5), if *bad { stop() } else { caution() });
    }
    if let Some((lbl, bad)) = tr.overflow_label() {
        let color = if bad {
            stop()
        } else if hovered == Some(TrackTarget::Overflow(ti)) {
            draw::accent()
        } else {
            dim()
        };
        let oy = if tr.word.is_some() { top + 37.0 } else { top + 24.0 };
        p.text(pos2(left + 16.0, oy), Align2::LEFT_CENTER, lbl, mono(10.0), color);
    }
    for d in &tr.downs {
        hatch(p, Rect::from_min_max(pos2(x(d.0), top + 3.0), pos2(x(d.1), top + h - 3.0)), stop(), 5.0);
    }
    for (bi, b) in tr.bars.iter().enumerate() {
        let is_hovered = hovered == Some(TrackTarget::Bar(ti, bi));
        let mid = plan.line_mid(top as f64, b.line) as f32;
        let (r0, r1) = (x(b.row.start), x(b.row.end).max(x(b.row.start) + 2.0));
        let bar = |x0: f32, x1: f32| Rect::from_min_max(pos2(x0, mid - 5.5), pos2(x1.max(x0 + 2.0), mid + 5.5));
        match b.row.kind {
            RowKind::Ok => {
                p.rect_filled(bar(r0, r1), CornerRadius::same(2), go());
            }
            RowKind::Failed => {
                p.rect_filled(bar(r0, r1), CornerRadius::same(2), stop());
                draw::cross(p, pos2(r1 + 7.0, mid), 3.0, Stroke::new(1.6, stop()));
            }
            RowKind::Stopped => {
                p.rect_filled(bar(r0, r1), CornerRadius::same(2), dim());
            }
            RowKind::Running => {
                p.rect_filled(bar(r0, x(0.0)), CornerRadius::same(2), caution());
                dashed(p, bar(x(0.0), r1), caution());
            }
            RowKind::Next if is_hovered => {
                let br = bar(r0, r1);
                p.rect_filled(br, CornerRadius::same(2), frost().gamma_multiply(0.25));
                p.rect_stroke(br, CornerRadius::same(2), Stroke::new(1.5, frost()), StrokeKind::Inside);
            }
            RowKind::Next => dashed(p, bar(r0, r1), frost()),
        }
        if is_hovered && b.row.kind != RowKind::Next {
            let br = bar(r0, r1).expand(0.5);
            p.rect_stroke(br, CornerRadius::same(2), Stroke::new(1.5, draw::bright().gamma_multiply(0.9)), StrokeKind::Outside);
        }
        let clipped = b.row.start < a;
        if clipped {
            // It began before the window: a small arrow at the edge.
            let c = if b.row.kind == RowKind::Next { frost() } else { ink() };
            p.add(Shape::convex_polygon(vec![pos2(r0 + 3.0, mid), pos2(r0 + 7.0, mid - 3.0), pos2(r0 + 7.0, mid + 3.0)], c, Stroke::NONE));
        }
        if let Some(lbl) = inside(p, x, b) {
            p.text(pos2(r0 + if clipped { 13.0 } else { 5.0 }, mid), Align2::LEFT_CENTER, lbl, mono(10.0), ink());
        }
    }
}
