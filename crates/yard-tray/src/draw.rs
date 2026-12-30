//! Painting: palette, lamps, tiles, sparklines and gauges.

use bar_anchor::palette;
use eframe::egui::{self, pos2, vec2, Align2, Color32, CornerRadius, FontId, Pos2, Rect, Stroke, StrokeKind};
use std::cell::RefCell;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};
use yard_core::manifest::Confirm;
use yard_core::model::{Phase, TaskView};
use yard_core::status;

const PALETTE_TTL: Duration = Duration::from_secs(1);

thread_local! {
    static FRAME_PALETTE: RefCell<Option<palette::Palette>> = const { RefCell::new(None) };
}

/// Refreshes the thread-local palette once per frame so draw helpers avoid
/// locking the global cache or polling `Instant::now()` on every widget.
pub fn begin_frame() -> palette::Palette {
    let p = cached_palette();
    FRAME_PALETTE.with(|slot| *slot.borrow_mut() = Some(p));
    p
}

fn cached_palette() -> palette::Palette {
    static CACHE: OnceLock<Mutex<(Instant, palette::Palette)>> = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new((Instant::now(), palette::active())));
    if let Ok(mut guard) = cache.lock() {
        if guard.0.elapsed() >= PALETTE_TTL {
            *guard = (Instant::now(), palette::active());
        }
        guard.1
    } else {
        palette::active()
    }
}

/// Active Lamproom palette, cached per frame and TTL-refreshed from disk.
pub fn active_palette() -> palette::Palette {
    FRAME_PALETTE.with(|slot| *slot.borrow()).unwrap_or_else(cached_palette)
}

pub fn color(c: palette::Rgb) -> Color32 {
    Color32::from_rgb(c.0, c.1, c.2)
}

pub fn panel() -> Color32 {
    let p = active_palette();
    let alpha = (p.panel_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
    Color32::from_rgba_unmultiplied(p.panel.0, p.panel.1, p.panel.2, alpha)
}
pub fn border() -> Color32 {
    color(active_palette().border)
}
pub fn fg() -> Color32 {
    color(active_palette().fg)
}
pub fn bright() -> Color32 {
    color(active_palette().bright)
}
pub fn dim() -> Color32 {
    color(active_palette().dim)
}
pub fn tile() -> Color32 {
    color(active_palette().tile)
}
pub fn tile_hover() -> Color32 {
    color(active_palette().tile_hover)
}
pub fn menu() -> Color32 {
    color(active_palette().menu)
}
pub fn well() -> Color32 {
    color(active_palette().well)
}
pub fn ink() -> Color32 {
    color(active_palette().ink)
}
pub fn accent() -> Color32 {
    color(active_palette().accent)
}
pub fn go() -> Color32 {
    color(active_palette().go)
}
pub fn caution() -> Color32 {
    color(active_palette().caution)
}
pub fn stop() -> Color32 {
    color(active_palette().stop)
}
pub fn frost() -> Color32 {
    color(active_palette().frost)
}
pub fn violet() -> Color32 {
    color(active_palette().violet)
}
pub fn idle() -> Color32 {
    color(active_palette().idle)
}
pub fn hint() -> Color32 {
    color(active_palette().hint)
}

/// Light red text on an error, as on the GTK board.
pub fn err_text() -> Color32 {
    let p = active_palette();
    color(palette::mix(p.stop, p.bright, 0.7))
}

/// The red well behind an error block in a log.
pub fn err_well() -> Color32 {
    let p = active_palette();
    color(palette::mix(p.well, p.stop, 0.25))
}

/// The fourth color a run's steps take, between frost and violet.
pub fn step_blue() -> Color32 {
    let p = active_palette();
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
        p.add(egui::Shape::convex_polygon(pts, stop(), Stroke::NONE));
    }
    if shape == Shape::Cross {
        cross(p, c, 2.0, Stroke::new(1.6, ink()));
    }
}

pub fn cross(p: &egui::Painter, c: Pos2, d: f32, s: Stroke) {
    p.line_segment([c + vec2(-d, -d), c + vec2(d, d)], s);
    p.line_segment([c + vec2(-d, d), c + vec2(d, -d)], s);
}

pub fn phase_color(p: Phase) -> Color32 {
    match p {
        Phase::Failed => stop(),
        Phase::Building | Phase::Queued | Phase::Waiting => caution(),
        Phase::Running => frost(),
        Phase::Ok => go(),
        Phase::Idle => idle(),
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
    if max <= 0.0 || text.is_empty() {
        return String::new();
    }
    let width = |s: &str| p.layout_no_wrap(s.to_string(), font.clone(), fg()).size().x;
    if width(text) <= max {
        return text.to_string();
    }
    let boundaries: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    let (mut lo, mut hi, mut best) = (0usize, boundaries.len(), 0usize);
    let mut scratch = String::with_capacity(text.len() + 4);
    while lo < hi {
        let mid = lo + (hi - lo).div_ceil(2);
        let byte_end = if mid == boundaries.len() { text.len() } else { boundaries[mid] };
        scratch.clear();
        scratch.push_str(&text[..byte_end]);
        scratch.push('…');
        if width(&scratch) <= max {
            best = byte_end;
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    scratch.clear();
    scratch.push_str(&text[..best]);
    scratch.push('…');
    scratch
}

/// Single-pass ellipsized galley using egui's built-in truncation.
pub fn ellipsize_galley(p: &egui::Painter, text: &str, font: FontId, color: Color32, max: f32) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::single_section(text.to_string(), egui::TextFormat { font_id: font, color, ..Default::default() });
    job.wrap = egui::text::TextWrapping { max_width: max.max(0.0), max_rows: 1, break_anywhere: true, overflow_character: Some('…') };
    p.layout_job(job)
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
pub fn draw_tile(p: &egui::Painter, rect: Rect, v: &TaskView, look: &TileLook) {
    let o = look.opacity;
    let pc = phase_color(v.phase);
    let overdue = status::overdue(v).is_some();
    let bg = if v.phase == Phase::Failed {
        lerp(tile(), stop(), palette::FAILED_TINT as f32)
    } else if look.hover {
        tile_hover()
    } else {
        tile()
    };
    p.rect_filled(rect, CornerRadius::same(11), bg.gamma_multiply(o));
    // A target behind or failed takes the edge while the task itself is quiet.
    let edge = status::target_edge(v);
    let border = if look.selected {
        accent()
    } else if !edge.is_empty() {
        place_color(edge).gamma_multiply(0.7)
    } else {
        match v.phase {
            _ if overdue => caution().gamma_multiply(0.55),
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
        // The amber of anything that wants a look, in a shape no build has.
        state_lamp(p, pos2(inner.left() + 5.0, y), caution().gamma_multiply(o), Shape::Triangle, false);
    } else {
        lamp(p, pos2(inner.left() + 5.0, y), v.phase, look.pulse, look.hold, o);
    }
    let name_font = FontId::new(13.5, egui::FontFamily::Monospace);
    let hint_w = if look.hint.is_some() { 20.0 } else { 0.0 };
    let name_g = ellipsize_galley(p, &v.label, name_font, fg().gamma_multiply(o), inner.width() - 18.0 - hint_w);
    p.galley(pos2(inner.left() + 16.0, y - name_g.size().y / 2.0), name_g, fg().gamma_multiply(o));
    if let Some(h) = look.hint {
        let r = Rect::from_center_size(pos2(inner.right() - 7.0, y), vec2(15.0, 16.0));
        // Neutral: amber is for building.
        p.rect_filled(r, CornerRadius::same(4), hint().gamma_multiply(o));
        p.text(r.center(), Align2::CENTER_CENTER, h.to_string(), mono(10.5), bright().gamma_multiply(o));
    }
    y += 17.0;
    let sub_font = mono(10.5);
    let sub = status::subtitle(v);
    let sub_c = dim().gamma_multiply(o);
    let sub_g = ellipsize_galley(p, &sub, sub_font, sub_c, inner.width());
    p.galley(pos2(inner.left(), y - sub_g.size().y / 2.0), sub_g, sub_c);
    y += 16.0;
    let st_color = match v.phase {
        _ if overdue => fg(),
        Phase::Idle => dim(),
        _ => pc,
    };
    let st_c = st_color.gamma_multiply(o);
    let st_g = ellipsize_galley(p, &status::status_line(v, look.now), mono(11.5), st_c, inner.width());
    p.galley(pos2(inner.left(), y - st_g.size().y / 2.0), st_g, st_c);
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
                p.rect_filled(r, CornerRadius::same(1), caution().gamma_multiply(o));
                -1.0
            }
        };
        if frac >= 0.0 {
            let r = Rect::from_min_size(bar.min, vec2(bar.width() * frac, 3.0));
            p.rect_filled(r, CornerRadius::same(1), caution().gamma_multiply(o));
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
        let w = p.layout_no_wrap(label.to_string(), f.clone(), fg()).size().x + 10.0;
        let r = Rect::from_min_size(pos2(inner.left(), inner.bottom() - 15.0), vec2(w, 15.0));
        p.rect_stroke(r, CornerRadius::same(4), Stroke::new(1.0, caution().gamma_multiply(0.5 * o)), StrokeKind::Inside);
        p.text(r.center(), Align2::CENTER_CENTER, label, f, caution().gamma_multiply(o));
    }
    place(p, inner, v, o);
}

fn place_color(state: &str) -> Color32 {
    match state {
        "failed" => stop(),
        "behind" | "head+dirty" => caution(),
        "head" => go(),
        _ => dim(),
    }
}

/// The task's own target as a chip at the tile's bottom right ("web ●").
fn place(p: &egui::Painter, inner: Rect, v: &TaskView, o: f32) {
    let Some(t) = status::tile_target(v) else { return };
    let f = mono(10.0);
    let c = place_color(t.state());
    let g = ellipsize_galley(p, &t.chip().replace('✕', "×"), f, c.gamma_multiply(o), inner.width() * 0.65 - 10.0);
    let w = g.size().x + 10.0;
    let r = Rect::from_min_size(pos2(inner.right() - w, inner.bottom() - 15.0), vec2(w, 15.0));
    p.rect_stroke(r, CornerRadius::same(4), Stroke::new(1.0, c.gamma_multiply(0.5 * o)), StrokeKind::Inside);
    p.galley(r.center() - g.size() / 2.0, g, c.gamma_multiply(o));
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
    let last_pt = *pts.last().unwrap();
    let mut fill = Vec::with_capacity(pts.len() + 2);
    fill.extend_from_slice(&pts);
    fill.push(pos2(last_pt.x, area.bottom()));
    fill.push(pos2(pts[0].x, area.bottom()));
    p.add(egui::Shape::convex_polygon(fill, color.gamma_multiply(0.14 * o), Stroke::NONE));
    p.add(egui::Shape::line(pts, Stroke::new(1.5, color.gamma_multiply(o))));
    p.circle_filled(last_pt, 2.4, color.gamma_multiply(o));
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
