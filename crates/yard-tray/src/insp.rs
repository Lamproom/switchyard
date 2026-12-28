//! The Inspection tab for the egui board: a row per repo, tag chips, and a
//! card per repo with its details and hold-to-confirm clean-up actions.

use crate::draw::*;
use crate::hist::elide;
use eframe::egui::{self, pos2, vec2, Align2, Color32, CornerRadius, Key, Rect, Role, Sense, Stroke, StrokeKind, WidgetInfo};
use std::rc::Rc;
use std::time::Instant;
use yard_core::inspect::{span, ActionKind, InspectionData, Lamp, Repo, Severity};
use yard_core::model::ago;
use yard_core::size::human;

const HOLD_MS: f32 = 1200.0;

pub enum Action {
    Act(String, ActionKind),
    Terminal(String),
    Editor(String),
}

struct Hold {
    dir: String,
    kind: ActionKind,
    started: Instant,
    key: Option<Key>,
}

#[derive(Default)]
pub struct InspState {
    pub data: Option<Rc<InspectionData>>,
    tag: Option<String>,
    pub selected: usize,
    expanded: Option<String>,
    /// The visible repos' dirs and indices, cached until data/filter/tag change.
    rows: Vec<String>,
    vis_indices: Vec<usize>,
    stats_cache: (usize, usize, usize, u64),
    hold: Option<Hold>,
    scroll_to_selected: bool,
    filter: String,
}

fn lamp_word(l: Lamp) -> &'static str {
    match l {
        Lamp::Act => "act on this",
        Lamp::Tidy => "tidy this",
        Lamp::Clear => "clear",
        Lamp::Quiet => "quiet",
    }
}

fn lamp(p: &egui::Painter, c: egui::Pos2, l: Lamp) {
    let (col, shape) = match l {
        Lamp::Act => (stop(), Shape::Cross),
        Lamp::Tidy => (caution(), Shape::Triangle),
        Lamp::Clear => (go(), Shape::Dot),
        Lamp::Quiet => (idle(), Shape::Ring),
    };
    state_lamp(p, c, col, shape, l != Lamp::Quiet);
}

fn sparkline(p: &egui::Painter, r: Rect, values: &[u32], labels: &[String]) {
    let n = values.len().max(2);
    let max = values.iter().copied().max().unwrap_or(0).max(1) as f32;
    let base = r.bottom() - 12.0;
    let step = (r.width() - 8.0) / (n - 1) as f32;
    let pts: Vec<egui::Pos2> = values
        .iter()
        .enumerate()
        .map(|(i, v)| pos2(r.left() + 4.0 + i as f32 * step, base - (*v as f32 / max) * (base - r.top() - 4.0)))
        .collect();
    p.line_segment([pos2(r.left() + 4.0, base), pos2(r.right() - 4.0, base)], Stroke::new(1.0, Color32::from_white_alpha(26)));
    if pts.len() >= 2 {
        let mut fill = vec![pos2(pts[0].x, base)];
        fill.extend(pts.iter().copied());
        fill.push(pos2(pts.last().unwrap().x, base));
        // The area is not convex in general; fill it a column at a time.
        for w in pts.windows(2) {
            p.add(egui::Shape::convex_polygon(
                vec![pos2(w[0].x, base), w[0], w[1], pos2(w[1].x, base)],
                frost().gamma_multiply(0.16),
                Stroke::NONE,
            ));
        }
        p.add(egui::Shape::line(pts.clone(), Stroke::new(1.6, frost())));
        p.circle_filled(*pts.last().unwrap(), 2.6, frost());
    }
    let names = ["J", "F", "M", "A", "M", "J", "J", "A", "S", "O", "N", "D"];
    for (i, l) in labels.iter().enumerate() {
        let m: usize = l.rsplit('-').next().and_then(|m| m.parse().ok()).unwrap_or(1);
        p.text(
            pos2(r.left() + 4.0 + i as f32 * step, r.bottom() - 4.0),
            Align2::CENTER_CENTER,
            names[m.clamp(1, 12) - 1],
            mono(8.5),
            dim(),
        );
    }
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.add_space(2.0);
    ui.label(egui::RichText::new(title).font(mono(9.5)).color(dim()));
}

fn chip(ui: &mut egui::Ui, text: &str, col: Color32) {
    let g = ui.painter().layout_no_wrap(text.to_string(), mono(10.5), col);
    let (r, _) = ui.allocate_exact_size(g.size() + vec2(10.0, 4.0), Sense::hover());
    ui.painter().rect_stroke(r, CornerRadius::same(5), Stroke::new(1.0, col.gamma_multiply(0.5)), StrokeKind::Inside);
    ui.painter().galley(r.min + vec2(5.0, 2.0), g, col);
}

impl InspState {
    pub fn set(&mut self, d: InspectionData) {
        // The selection follows its repo, wherever the list puts it now.
        let dir = self.selected_dir();
        let act_n = d.repos.iter().filter(|r| r.lamp == Lamp::Act).count();
        let tidy_n = d.repos.iter().filter(|r| r.lamp == Lamp::Tidy).count();
        let wt: usize = d.repos.iter().map(|r| r.status.worktrees.iter().filter(|w| w.merged && w.dirty == 0).count()).sum();
        let out: u64 = d.repos.iter().filter_map(|r| r.signals.as_ref()).flat_map(|s| s.output.iter().map(|o| o.bytes)).sum();
        self.stats_cache = (act_n, tidy_n, wt, out);
        self.data = Some(Rc::new(d));
        self.rebuild_visible();
        if let Some(target) = dir {
            if let Some(i) = self.rows.iter().position(|r| *r == target) {
                self.selected = i;
            }
        }
    }

    pub fn clear_cache(&mut self) {
        self.cancel_hold();
        self.data = None;
        self.rows.clear();
        self.vis_indices.clear();
    }

    fn rebuild_visible(&mut self) {
        let Some(d) = self.data.as_ref() else {
            self.rows.clear();
            self.vis_indices.clear();
            return;
        };
        let mut vis = vec![];
        let mut rows = vec![];
        for (i, r) in d.repos.iter().enumerate() {
            if yard_core::inspect::matches(r, &self.filter) && self.tag.as_ref().is_none_or(|t| r.tags.contains(t)) {
                vis.push(i);
                rows.push(r.dir.clone());
            }
        }
        self.vis_indices = vis;
        self.rows = rows;
    }

    pub fn clear_tag(&mut self) -> bool {
        let had = self.tag.take().is_some();
        if had {
            self.selected = 0;
            self.rebuild_visible();
        }
        had
    }

    pub fn move_sel(&mut self, d: i64) {
        if self.rows.is_empty() {
            return;
        }
        self.selected = (self.selected as i64 + d).clamp(0, self.rows.len() as i64 - 1) as usize;
        self.scroll_to_selected = true;
    }

    pub fn toggle(&mut self) {
        let dir = self.rows.get(self.selected).cloned();
        self.expanded = if self.expanded == dir { None } else { dir };
        self.scroll_to_selected = true;
    }

    pub fn selected_dir(&self) -> Option<String> {
        self.rows.get(self.selected).cloned()
    }

    pub fn holding(&self) -> bool {
        self.hold.is_some()
    }

    /// An action key went down: starts the hold for the open card's action.
    pub fn key_down(&mut self, key: Key, c: char) {
        let Some(dir) = self.selected_dir().filter(|d| self.expanded.as_ref() == Some(d)) else { return };
        let kind = self
            .data
            .as_ref()
            .and_then(|d| d.repos.iter().find(|r| r.dir == dir))
            .and_then(|r| r.actions.iter().find(|a| a.key == c))
            .map(|a| a.kind);
        if let Some(kind) = kind {
            self.hold = Some(Hold { dir, kind, started: Instant::now(), key: Some(key) });
        }
    }

    /// A key came up. True when it ended a hold early.
    pub fn key_up(&mut self, key: Key) -> bool {
        let mine = self.hold.as_ref().is_some_and(|h| h.key == Some(key));
        mine && self.cancel_hold()
    }

    pub fn cancel_hold(&mut self) -> bool {
        self.hold.take().is_some()
    }

    /// Fires a hold that has run its course.
    pub fn check_hold(&mut self) -> Option<Action> {
        let done = self.hold.as_ref().is_some_and(|h| h.started.elapsed().as_secs_f32() * 1000.0 >= HOLD_MS);
        if !done {
            return None;
        }
        let h = self.hold.take()?;
        Some(Action::Act(h.dir, h.kind))
    }

    fn progress(&self, dir: &str, kind: ActionKind) -> f32 {
        match &self.hold {
            Some(h) if h.dir == dir && h.kind == kind => (h.started.elapsed().as_secs_f32() * 1000.0 / HOLD_MS).min(1.0),
            _ => 0.0,
        }
    }

    pub fn view(&mut self, ui: &mut egui::Ui, max_h: f32, filter: &str, now: f64) -> Option<Action> {
        if self.filter != filter {
            self.filter = filter.to_string();
            self.selected = 0;
            self.rebuild_visible();
        }
        let Some(d) = self.data.clone() else {
            ui.label(egui::RichText::new("Reading your repos…").color(dim()));
            return None;
        };
        let (act_n, tidy_n, wt, out) = self.stats_cache;
        let stats = [
            (act_n.to_string(), "to act on", if act_n > 0 { stop() } else { fg() }),
            (tidy_n.to_string(), "to tidy", if tidy_n > 0 { caution() } else { fg() }),
            (wt.to_string(), "merged worktrees", fg()),
            (human(out), "build output", fg()),
        ];
        ui.horizontal(|ui| {
            let gap = 8.0;
            let bw = (ui.available_width() - gap * 3.0) / 4.0;
            ui.spacing_mut().item_spacing.x = gap;
            for (v, k, col) in stats {
                let (r, _) = ui.allocate_exact_size(vec2(bw, 44.0), Sense::hover());
                let p = ui.painter();
                p.rect_filled(r, CornerRadius::same(10), tile());
                p.text(pos2(r.left() + 10.0, r.top() + 15.0), Align2::LEFT_CENTER, v, mono(14.0), col);
                p.text(pos2(r.left() + 10.0, r.top() + 32.0), Align2::LEFT_CENTER, k, mono(10.5), dim());
            }
        });
        // Tag chips.
        let mut tag_changed = false;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(5.0, 5.0);
            for t in std::iter::once("all").chain(d.tags.iter().map(|(t, _)| t.as_str())) {
                let on = if t == "all" { self.tag.is_none() } else { self.tag.as_deref() == Some(t) };
                let g = ui.painter().layout_no_wrap(t.to_string(), mono(11.0), if on { fg() } else { dim() });
                let (r, resp) = ui.allocate_exact_size(g.size() + vec2(16.0, 4.0), Sense::click());
                let p = ui.painter();
                if on {
                    p.rect_filled(r, CornerRadius::same(7), tile_hover());
                }
                p.rect_stroke(r, CornerRadius::same(7), Stroke::new(1.0, if on { accent() } else { border() }), StrokeKind::Inside);
                p.galley(r.min + vec2(8.0, 2.0), g, if on || resp.hovered() { fg() } else { dim() });
                resp.widget_info(|| WidgetInfo::selected(Role::RadioButton, true, on, t));
                if resp.clicked() {
                    self.tag = (t != "all").then(|| t.to_string());
                    self.selected = 0;
                    tag_changed = true;
                }
            }
        });
        if tag_changed {
            self.rebuild_visible();
        }

        if self.vis_indices.is_empty() {
            let text = if d.repos.is_empty() {
                if d.scanning {
                    "Reading your repos…"
                } else {
                    "No git repos under inspection.roots. Point it at a folder of repos, like \"~/code/*\"."
                }
            } else {
                "No repo matches the filter."
            };
            ui.add_space(10.0);
            ui.label(egui::RichText::new(text).color(dim()));
            return None;
        }
        if self.selected >= self.vis_indices.len() {
            self.selected = self.vis_indices.len() - 1;
        }
        let mut action = None;
        let mut clicked = None;
        let h = (max_h - 110.0).max(200.0);
        let vis = self.vis_indices.clone();
        egui::ScrollArea::vertical().max_height(h).auto_shrink([false, true]).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 2.0;
            let mut group: Option<&str> = None;
            for (i, &ri) in vis.iter().enumerate() {
                let r = &d.repos[ri];
                if group != Some(r.group.as_str()) {
                    group = Some(r.group.as_str());
                    if !r.group.is_empty() {
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new(r.group.to_uppercase()).font(mono(10.5)).color(dim()));
                    }
                }
                let open = self.expanded.as_deref() == Some(r.dir.as_str());
                let selected = i == self.selected;
                let frame = egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(8, 6))
                    .corner_radius(CornerRadius::same(8))
                    .fill(if selected || open { tile() } else { Color32::TRANSPARENT });
                let resp = frame.show(ui, |ui| {
                    ui.set_width(ui.available_width());
                    let (line, line_resp) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::click());
                    if ui.clip_rect().intersects(line) || line_resp.clicked() {
                        line_resp.widget_info(|| {
                            let spoken = format!("{}, {}, {}", r.name, lamp_word(r.lamp), r.headline);
                            WidgetInfo::selected(Role::Button, true, selected, &spoken)
                        });
                        let p = ui.painter();
                        let y = line.top() + 9.0;
                        lamp(p, pos2(line.left() + 6.0, y + 4.0), r.lamp);
                        p.text(
                            pos2(line.left() + 20.0, y + 4.0),
                            Align2::LEFT_CENTER,
                            elide(p, &r.name, mono(12.5), 150.0),
                            mono(12.5),
                            bright(),
                        );
                        let tx = line.left() + 180.0;
                        let when = r.status.last_commit.map(|t| span(now - t)).unwrap_or_default();
                        let wr = p.text(pos2(line.right(), y), Align2::RIGHT_CENTER, when, mono(11.0), dim());
                        let head_col = if r.lamp == Lamp::Quiet { dim() } else { fg() };
                        p.text(
                            pos2(tx, y),
                            Align2::LEFT_CENTER,
                            elide(p, &r.headline, mono(12.5), wr.left() - tx - 10.0),
                            mono(12.5),
                            head_col,
                        );
                        p.text(pos2(tx, y + 17.0), Align2::LEFT_CENTER, elide(p, &r.sub, mono(11.0), line.right() - tx), mono(11.0), dim());
                    }
                    if line_resp.clicked() {
                        clicked = Some(i);
                    }
                    if open {
                        if let Some(a) = self.card(ui, r, now) {
                            action = Some(a);
                        }
                    }
                });
                if selected && self.scroll_to_selected {
                    resp.response.scroll_to_me(None);
                    self.scroll_to_selected = false;
                }
            }
        });
        if let Some(i) = clicked {
            self.selected = i;
            self.toggle();
        }
        action
    }

    fn card(&mut self, ui: &mut egui::Ui, r: &Repo, now: f64) -> Option<Action> {
        let mut action = None;
        let s = &r.status;
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.add_space(12.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 3.0;
                section(ui, "NOW");
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(5.0, 4.0);
                    chip(ui, &s.branch, fg());
                    for f in &r.findings {
                        let col = match f.severity {
                            Severity::Act => stop(),
                            Severity::Tidy => caution(),
                            _ => fg(),
                        };
                        chip(ui, &f.text, col);
                    }
                    if s.dirty == 0 {
                        chip(ui, "clean", go());
                    }
                    if s.has_remotes && s.unpushed == 0 && s.ahead == 0 {
                        chip(ui, "pushed", go());
                    }
                });
                for w in &s.worktrees {
                    let name = std::path::Path::new(&w.path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
                    let mut t = format!("worktree {name} · {}", w.branch.as_deref().unwrap_or("detached"));
                    if w.merged {
                        t.push_str(" · merged");
                    }
                    t.push_str(&if w.dirty > 0 { format!(" · {} uncommitted", w.dirty) } else { " · clean".into() });
                    if w.temp {
                        t.push_str(" · in a temp folder");
                    }
                    if let Some(lc) = w.last_commit {
                        t.push_str(&format!(" · last commit {}", ago(now - lc)));
                    }
                    ui.label(egui::RichText::new(t).font(mono(11.0)).color(dim()));
                }
                if let Some(sig) = &r.signals {
                    if !sig.hotspots.is_empty() {
                        section(ui, "HOTSPOTS · CHANGES · FIXES");
                        for h in sig.hotspots.iter().take(6) {
                            let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 15.0), Sense::hover());
                            let p = ui.painter();
                            p.text(pos2(row.right(), row.center().y), Align2::RIGHT_CENTER, h.fixes.to_string(), mono(11.0), caution());
                            p.text(
                                pos2(row.right() - 34.0, row.center().y),
                                Align2::RIGHT_CENTER,
                                h.changes.to_string(),
                                mono(11.0),
                                dim(),
                            );
                            let room = row.width() - 80.0;
                            p.text(row.left_center(), Align2::LEFT_CENTER, elide_start(p, &h.file, mono(11.0), room), mono(11.0), fg());
                        }
                    }
                    if sig.months.iter().any(|m| m.commits > 0) {
                        section(ui, "RHYTHM · COMMITS PER MONTH");
                        ui.horizontal(|ui| {
                            let (sr, _) = ui.allocate_exact_size(vec2(250.0, 46.0), Sense::hover());
                            let vals: Vec<u32> = sig.months.iter().map(|m| m.commits).collect();
                            let labels: Vec<String> = sig.months.iter().map(|m| m.label.clone()).collect();
                            sparkline(ui.painter(), sr, &vals, &labels);
                            ui.label(egui::RichText::new(format!("{} commits in the window", sig.commits)).font(mono(11.0)).color(dim()));
                        });
                    }
                    let humans = sig.authors.iter().filter(|a| !a.bot).count();
                    let others = sig.authors.iter().any(|a| !a.me);
                    if humans > 1 || (r.mine && others) {
                        section(ui, if humans > 1 { "PEOPLE" } else { "CONTRIBUTORS" });
                        let total: u32 = sig.authors.iter().map(|a| a.commits).sum::<u32>().max(1);
                        for a in sig.authors.iter().take(6) {
                            let tag = if a.me {
                                " (you)"
                            } else if a.bot && !a.name.ends_with("[bot]") {
                                " [bot]"
                            } else {
                                ""
                            };
                            let t = format!(
                                "{}{tag} · {} commits, {}% · {} in 6 months · last {}",
                                a.name,
                                a.commits,
                                a.commits * 100 / total,
                                a.recent,
                                ago(now - a.last)
                            );
                            let col = if !a.me && r.mine && a.month > 0 { caution() } else { fg() };
                            ui.label(egui::RichText::new(t).font(mono(11.0)).color(col));
                        }
                        if let Some(top) = sig.authors.first().filter(|a| humans > 1 && a.recent == 0 && !a.bot) {
                            ui.label(
                                egui::RichText::new(format!("{} wrote the most and has no commits in six months.", top.name))
                                    .font(mono(11.0))
                                    .color(caution()),
                            );
                        }
                    }
                    if !sig.firefights.is_empty() {
                        section(ui, &format!("FIREFIGHTING · {} THIS YEAR", sig.firefights.len()));
                        for f in sig.firefights.iter().take(3) {
                            let p = ui.painter();
                            let t = elide(p, f, mono(11.0), ui.available_width());
                            ui.label(egui::RichText::new(t).font(mono(11.0)).color(dim()));
                        }
                    }
                    if !sig.output.is_empty() {
                        section(ui, "BUILD OUTPUT");
                        let parts: Vec<String> = sig.output.iter().map(|o| format!("{} {}", o.dir, human(o.bytes))).collect();
                        ui.label(egui::RichText::new(parts.join(" · ")).font(mono(11.0)).color(dim()));
                    }
                }
                ui.add_space(4.0);
                for a in &r.actions {
                    let text = format!("{}  {} · hold", a.key, a.label);
                    let g = ui.painter().layout_no_wrap(text, mono(11.5), caution());
                    let (br, resp) = ui.allocate_exact_size(g.size() + vec2(18.0, 10.0), Sense::click_and_drag());
                    resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, format!("{}, hold", a.label)));
                    let p = ui.painter();
                    if resp.hovered() {
                        p.rect_filled(br, CornerRadius::same(7), caution().gamma_multiply(0.08));
                    }
                    p.rect_stroke(br, CornerRadius::same(7), Stroke::new(1.0, caution().gamma_multiply(0.5)), StrokeKind::Inside);
                    p.galley(br.min + vec2(9.0, 4.0), g, caution());
                    let frac = self.progress(&r.dir, a.kind);
                    if frac > 0.0 {
                        let bar = Rect::from_min_size(pos2(br.left() + 4.0, br.bottom() - 3.0), vec2((br.width() - 8.0) * frac, 2.0));
                        p.rect_filled(bar, CornerRadius::same(1), caution());
                    }
                    // Mouse: press and hold on the button.
                    let mine = self.hold.as_ref().is_some_and(|h| h.dir == r.dir && h.kind == a.kind && h.key.is_none());
                    let (pressed, down) = ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down()));
                    if resp.is_pointer_button_down_on() && down && resp.contains_pointer() {
                        if pressed {
                            self.hold = Some(Hold { dir: r.dir.clone(), kind: a.kind, started: Instant::now(), key: None });
                        }
                    } else if mine {
                        self.hold = None;
                    }
                }
                ui.horizontal(|ui| {
                    for (label, which) in [("t  terminal", 0), ("e  editor", 1)] {
                        let g = ui.painter().layout_no_wrap(label.to_string(), mono(11.5), fg());
                        let (br, resp) = ui.allocate_exact_size(g.size() + vec2(18.0, 10.0), Sense::click());
                        resp.widget_info(|| WidgetInfo::labeled(Role::Button, true, label));
                        let p = ui.painter();
                        p.rect_stroke(br, CornerRadius::same(7), Stroke::new(1.0, border()), StrokeKind::Inside);
                        p.galley(br.min + vec2(9.0, 4.0), g, fg());
                        if resp.clicked() {
                            action = Some(if which == 0 { Action::Terminal(r.dir.clone()) } else { Action::Editor(r.dir.clone()) });
                        }
                    }
                });
            });
        });
        action
    }
}

/// Like `elide`, but keeps the end: the file name matters more than the path.
fn elide_start(p: &egui::Painter, text: &str, font: egui::FontId, max: f32) -> String {
    let width = |s: &str| p.layout_no_wrap(s.to_string(), font.clone(), fg()).size().x;
    if width(text) <= max {
        return text.to_string();
    }
    let boundaries: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    if boundaries.len() <= 1 {
        return text.to_string();
    }
    let (mut lo, mut hi, mut best) = (1usize, boundaries.len() - 1, boundaries.len() - 1);
    let mut scratch = String::with_capacity(text.len() + 4);
    while lo <= hi {
        let mid = lo + (hi - lo) / 2;
        scratch.clear();
        scratch.push('…');
        scratch.push_str(&text[boundaries[mid]..]);
        if width(&scratch) <= max {
            best = mid;
            if mid == 1 {
                break;
            }
            hi = mid - 1;
        } else {
            lo = mid + 1;
        }
    }
    scratch.clear();
    scratch.push('…');
    scratch.push_str(&text[boundaries[best]..]);
    scratch
}
