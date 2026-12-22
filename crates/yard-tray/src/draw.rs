//! Painting: palette, lamps, tiles, sparklines and gauges.

use bar_anchor::palette;
use eframe::egui::{self, pos2, vec2, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Stroke, StrokeKind};
use yard_core::manifest::Confirm;
use yard_core::model::{Phase, TaskView};
use yard_core::status;

pub const PANEL: Color32 = Color32::from_rgba_premultiplied(palette::PANEL.0, palette::PANEL.1, palette::PANEL.2, 245);
const fn color(c: palette::Rgb) -> Color32 {
    Color32::from_rgb(c.0, c.1, c.2)
}

pub const BORDER: Color32 = color(palette::BORDER);
pub const FG: Color32 = color(palette::FG);
pub const BRIGHT: Color32 = color(palette::BRIGHT);
pub const DIM: Color32 = color(palette::DIM);
pub const TILE: Color32 = color(palette::TILE);
pub const TILE_HOVER: Color32 = color(palette::TILE_HOVER);
pub const MENU: Color32 = color(palette::MENU);
pub const WELL: Color32 = color(palette::WELL);
pub const INK: Color32 = color(palette::INK);
pub const ACCENT: Color32 = color(palette::ACCENT);
pub const GO: Color32 = color(palette::GO);
pub const CAUTION: Color32 = color(palette::CAUTION);
pub const STOP: Color32 = color(palette::STOP);
pub const FROST: Color32 = color(palette::FROST);
pub const VIOLET: Color32 = color(palette::VIOLET);
pub const IDLE: Color32 = color(palette::IDLE);
pub const HINT: Color32 = color(palette::HINT);

/// Light red text on an error, as on the GTK board.
pub fn err_text() -> Color32 {
    let p = palette::active();
    color(palette::mix(p.stop, p.bright, 0.7))
}

/// The red well behind an error block in a log.
pub fn err_well() -> Color32 {
    let p = palette::active();
    color(palette::mix(p.well, p.stop, 0.25))
}

/// The fourth color a run's steps take, between frost and violet.
pub fn step_blue() -> Color32 {
    let p = palette::active();
    color(palette::mix(p.frost, p.violet, 0.5))
}

/// The shape a state has besides its color.
#[derive(Clone, Copy, PartialEq)]
pub enum Shape {
    Dot,
    /// A dot with a cross cut out of it: something failed.
    Cross,
    /// Worth a look.
    Triangle,
    /// Half failed, half ok: broken, then fixed.
    Halves,
    Ring,
}

/// A lamp whose state shows by shape as well as by color.
pub fn state_lamp(p: &egui::Painter, c: Pos2, col: Color32, shape: Shape, glow: bool) {
    let r = 4.6;
    if glow {
        for (i, k) in [2.2f32, 1.7, 1.3].iter().enumerate() {
            p.circle_filled(c, r * k, col.gamma_multiply(0.06 * (i as f32 + 1.0)));
        }
    }
    match shape {
        Shape::Dot | Shape::Cross | Shape::Halves => {
            p.circle_filled(c, r, col);
        }
        Shape::Triangle => {
            let pts = vec![c + vec2(0.0, -r - 0.4), c + vec2(r + 0.6, r - 0.4), c + vec2(-r - 0.6, r - 0.4)];
            p.add(egui::Shape::convex_polygon(pts, col, Stroke::NONE));
        }
        Shape::Ring => {
            p.circle_stroke(c, r - 1.0, Stroke::new(2.0, col));
        }
    }
    if shape == Shape::Halves {
        let n = 16;
        let mut pts = vec![c];
        for i in 0..=n {
            let a = std::f32::consts::FRAC_PI_2 + std::f32::consts::PI * (i as f32 / n as f32);
            pts.push(c + vec2(a.cos(), a.sin()) * r);
        }
        p.add(egui::Shape::convex_polygon(pts, STOP, Stroke::NONE));
    }
    if shape == Shape::Cross {
        cross(p, c, 2.0, Stroke::new(1.6, INK));
    }
}

pub fn cross(p: &egui::Painter, c: Pos2, d: f32, s: Stroke) {
    p.line_segment([c + vec2(-d, -d), c + vec2(d, d)], s);
    p.line_segment([c + vec2(-d, d), c + vec2(d, -d)], s);
}

pub fn phase_color(p: Phase) -> Color32 {
    match p {
        Phase::Failed => STOP,
        Phase::Building | Phase::Queued | Phase::Waiting => CAUTION,
        Phase::Running => FROST,
        Phase::Ok => GO,
        Phase::Idle => IDLE,
    }
}

pub fn mono(size: f32) -> FontId {
    FontId::monospace(size)
}

/// A lamp with a soft glow; `pulse` 0..1 dims it for building tasks; `hold`
/// draws the hold-to-confirm ring.
pub fn lamp(p: &egui::Painter, c: Pos2, phase: Phase, pulse: f32, hold: f32, opacity: f32) {
    let color = phase_color(phase);
    let r = 4.6;
    let alpha = if matches!(phase, Phase::Building | Phase::Waiting) { 0.55 + 0.45 * pulse } else { 1.0 } * opacity;
    if phase == Phase::Queued {
        p.circle_stroke(c, r - 0.9, Stroke::new(1.8, color.gamma_multiply(opacity)));
    } else {
        if phase != Phase::Idle {
            for (i, k) in [2.2f32, 1.7, 1.3].iter().enumerate() {
                p.circle_filled(c, r * k, color.gamma_multiply(0.06 * (i as f32 + 1.0) * alpha));
            }
        }
        p.circle_filled(c, r, color.gamma_multiply(alpha));
    }
    if hold > 0.0 {
        let n = 40;
        let pts: Vec<Pos2> = (0..=((n as f32 * hold) as usize))
            .map(|i| {
                let a = -std::f32::consts::FRAC_PI_2 + std::f32::consts::TAU * (i as f32 / n as f32);
                c + vec2(a.cos(), a.sin()) * (r + 3.0)
            })
            .collect();
        p.add(egui::Shape::line(pts, Stroke::new(2.0, color)));
    }
}

pub fn ellipsize(p: &egui::Painter, text: &str, font: &FontId, max: f32) -> String {
    let width = |s: &str| p.layout_no_wrap(s.to_string(), font.clone(), FG).size().x;
    if width(text) <= max {
        return text.to_string();
    }
    let mut chars: Vec<char> = text.chars().collect();
    while !chars.is_empty() && width(&format!("{}…", chars.iter().collect::<String>())) > max {
        chars.pop();
    }
    format!("{}…", chars.iter().collect::<String>())
}

pub struct TileLook {
    pub hover: bool,
    pub selected: bool,
    pub hint: Option<char>,
    pub pulse: f32,
    pub hold: f32,
    pub opacity: f32,
    pub now: f64,
}

/// Paints one tile into `rect`.
pub fn tile(p: &egui::Painter, rect: Rect, v: &TaskView, look: &TileLook) {
    let o = look.opacity;
    let pc = phase_color(v.phase);
    let overdue = status::overdue(v).is_some();
    let bg = if v.phase == Phase::Failed {
        lerp(TILE, STOP, palette::FAILED_TINT as f32)
    } else if look.hover {
        TILE_HOVER
    } else {
        TILE
    };
    p.rect_filled(rect, CornerRadius::same(11), bg.gamma_multiply(o));
    // A target behind or failed takes the edge while the task itself is quiet.
    let edge = status::target_edge(v);
    let border = if look.selected {
        ACCENT
    } else if !edge.is_empty() {
        place_color(edge).gamma_multiply(0.7)
    } else {
        match v.phase {
            _ if overdue => VIOLET.gamma_multiply(0.55),
            Phase::Idle => Color32::TRANSPARENT,
            Phase::Queued | Phase::Waiting => pc.gamma_multiply(0.3),
            _ => pc.gamma_multiply(0.5),
        }
    };
    if border != Color32::TRANSPARENT {
        p.rect_stroke(
            rect,
            CornerRadius::same(11),
            Stroke::new(if look.selected { 2.0 } else { 1.0 }, border.gamma_multiply(o)),
            StrokeKind::Inside,
        );
    }
    let inner = rect.shrink2(vec2(10.0, 9.0));
    let mut y = inner.top() + 8.0;
    if overdue {
        // A shape of its own: not red, and not the amber of a build.
        state_lamp(p, pos2(inner.left() + 5.0, y), VIOLET.gamma_multiply(o), Shape::Triangle, false);
    } else {
        lamp(p, pos2(inner.left() + 5.0, y), v.phase, look.pulse, look.hold, o);
    }
    let name_font = FontId::new(13.5, egui::FontFamily::Monospace);
    let hint_w = if look.hint.is_some() { 20.0 } else { 0.0 };
    let name = ellipsize(p, &v.label, &name_font, inner.width() - 18.0 - hint_w);
    p.text(pos2(inner.left() + 16.0, y), Align2::LEFT_CENTER, name, name_font, FG.gamma_multiply(o));
    if let Some(h) = look.hint {
        let r = Rect::from_center_size(pos2(inner.right() - 7.0, y), vec2(15.0, 16.0));
        // Neutral: amber is for building.
        p.rect_filled(r, CornerRadius::same(4), HINT.gamma_multiply(o));
        p.text(r.center(), Align2::CENTER_CENTER, h.to_string(), mono(10.5), BRIGHT.gamma_multiply(o));
    }
    y += 17.0;
    let sub_font = mono(10.5);
    let sub = status::subtitle(v);
    p.text(pos2(inner.left(), y), Align2::LEFT_CENTER, ellipsize(p, &sub, &sub_font, inner.width()), sub_font, DIM.gamma_multiply(o));
    y += 16.0;
    let st_color = match v.phase {
        _ if overdue => FG,
        Phase::Idle => DIM,
        _ => pc,
    };
    let st_font = mono(11.5);
    p.text(
        pos2(inner.left(), y),
        Align2::LEFT_CENTER,
        ellipsize(p, &status::status_line(v, look.now), &st_font, inner.width()),
        st_font,
        st_color.gamma_multiply(o),
    );
    y += 11.0;
    if v.phase == Phase::Building {
        let bar = Rect::from_min_size(pos2(inner.left(), y), vec2(inner.width(), 3.0));
        p.rect_filled(bar, CornerRadius::same(1), Color32::from_white_alpha(20).gamma_multiply(o));
        let frac = match v.typical {
            Some(t) if t > 1.0 => ((look.now - v.since) / t).clamp(0.02, 0.97) as f32,
            _ => {
                // Unknown length: a sliding segment.
                let t = (look.now / 1.6).fract() as f32;
                let seg = 0.28;
                let x0 = (t * (1.0 + seg) - seg).max(0.0);
                let x1 = (t * (1.0 + seg)).min(1.0);
                let r =
                    Rect::from_min_max(pos2(bar.left() + bar.width() * x0, bar.top()), pos2(bar.left() + bar.width() * x1, bar.bottom()));
                p.rect_filled(r, CornerRadius::same(1), CAUTION.gamma_multiply(o));
                -1.0
            }
        };
        if frac >= 0.0 {
            let r = Rect::from_min_size(bar.min, vec2(bar.width() * frac, 3.0));
            p.rect_filled(r, CornerRadius::same(1), CAUTION.gamma_multiply(o));
        }
        y += 6.0;
    }
    if matches!(v.phase, Phase::Building | Phase::Running) && v.mem_history.len() >= 2 {
        let area = Rect::from_min_size(pos2(inner.left(), y + 2.0), vec2(inner.width(), 20.0));
        spark(p, area, &v.mem_history, pc, o);
    }
    if v.confirm != Confirm::None && v.phase == Phase::Idle {
        let label = if v.confirm == Confirm::Hold { "hold" } else { "type to confirm" };
        let f = mono(10.0);
        let w = p.layout_no_wrap(label.to_string(), f.clone(), FG).size().x + 10.0;
        let r = Rect::from_min_size(pos2(inner.left(), inner.bottom() - 15.0), vec2(w, 15.0));
        p.rect_stroke(r, CornerRadius::same(4), Stroke::new(1.0, CAUTION.gamma_multiply(0.5 * o)), StrokeKind::Inside);
        p.text(r.center(), Align2::CENTER_CENTER, label, f, CAUTION.gamma_multiply(o));
    }
    place(p, inner, v, o);
}

fn place_color(state: &str) -> Color32 {
    match state {
        "failed" => STOP,
        "behind" | "head+dirty" => CAUTION,
        "head" => GO,
        _ => DIM,
    }
}

/// The task's own target as a chip at the tile's bottom right ("web ●").
fn place(p: &egui::Painter, inner: Rect, v: &TaskView, o: f32) {
    let Some(t) = status::tile_target(v) else { return };
    let f = mono(10.0);
    // egui's fonts lack the heavier cross.
    let text = ellipsize(p, &t.chip().replace('✕', "×"), &f, inner.width() * 0.65 - 10.0);
    let w = p.layout_no_wrap(text.clone(), f.clone(), FG).size().x + 10.0;
    let c = place_color(t.state());
    let r = Rect::from_min_size(pos2(inner.right() - w, inner.bottom() - 15.0), vec2(w, 15.0));
    p.rect_stroke(r, CornerRadius::same(4), Stroke::new(1.0, c.gamma_multiply(0.5 * o)), StrokeKind::Inside);
    p.text(r.center(), Align2::CENTER_CENTER, text, f, c.gamma_multiply(o));
}

pub fn spark(p: &egui::Painter, area: Rect, data: &[u64], color: Color32, o: f32) {
    let max = data.iter().copied().max().unwrap_or(1).max(1) as f32 * 1.15;
    let n = data.len().max(30);
    let step = area.width() / (n - 1) as f32;
    let x0 = area.right() - step * (data.len() - 1) as f32;
    let pts: Vec<Pos2> = data
        .iter()
        .enumerate()
        .map(|(i, v)| pos2(x0 + step * i as f32, area.bottom() - 1.0 - (*v as f32 / max) * (area.height() - 3.0)))
        .collect();
    let mut fill = pts.clone();
    fill.push(pos2(pts.last().unwrap().x, area.bottom()));
    fill.push(pos2(pts[0].x, area.bottom()));
    p.add(egui::Shape::convex_polygon(fill, color.gamma_multiply(0.14 * o), Stroke::NONE));
    p.add(egui::Shape::line(pts.clone(), Stroke::new(1.5, color.gamma_multiply(o))));
    p.circle_filled(*pts.last().unwrap(), 2.4, color.gamma_multiply(o));
}

pub fn gauge(p: &egui::Painter, r: Rect, frac: f32, color: Color32) {
    p.rect_filled(r, CornerRadius::same(3), Color32::from_white_alpha(26));
    let f = Rect::from_min_size(r.min, vec2((r.width() * frac.clamp(0.0, 1.0)).max(r.height()), r.height()));
    p.rect_filled(f, CornerRadius::same(3), color);
}

pub fn lerp(a: Color32, b: Color32, t: f32) -> Color32 {
    let m = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t) as u8;
    Color32::from_rgba_unmultiplied(m(a.r(), b.r()), m(a.g(), b.g()), m(a.b(), b.b()), m(a.a(), b.a()))
}

pub fn ease_out(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}
