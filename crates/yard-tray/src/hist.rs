//! The History tab and run strips for the egui board.

use crate::draw::*;
use eframe::egui::{self, pos2, vec2, Align2, Color32, CornerRadius, Rect, Role, Sense, Stroke, StrokeKind, WidgetInfo};
use std::collections::{BTreeSet, HashMap};
use std::rc::Rc;
use yard_core::history::{marks_spoken, Episode, Lamp, RunRecord, Trigger};
use yard_core::model::{duration, Outcome};
use yard_core::protocol::HistoryData;
use yard_core::size::human;

pub enum Action {
    OpenStrip(String),
    Replay(RunRecord),
    OpenLog(RunRecord),
    OpenShot(RunRecord),
    CopyError(RunRecord),
}

#[derive(Default)]
pub struct HistState {
    pub data: Option<Rc<HistoryData>>,
    /// Episodes by their key, since a new run shifts every place in the feed.
    expanded: BTreeSet<String>,
    selected: Option<String>,
    /// Scroll the selected episode into view.
    reveal: bool,
    pub strip_task: Option<String>,
    strip_cache: Vec<RunRecord>,
    strip_callout: Option<String>,
    shot_exists: HashMap<String, bool>,
    /// The selected run's number.
    strip_sel: Option<u64>,
}

fn mark_color(m: &str) -> Color32 {
    match m {
        "stop" => stop(),
        "retry" => caution(),
        "stopped" => dim(),
        _ => go(),
    }
}

pub fn lamp(p: &egui::Painter, c: egui::Pos2, l: &Lamp) {
    let (col, shape) = match l {
        Lamp::Go => (go(), Shape::Dot),
        Lamp::Stop => (stop(), Shape::Cross),
        Lamp::Fix => (go(), Shape::Halves),
        Lamp::Caution => (caution(), Shape::Triangle),
        Lamp::Missed => (caution(), Shape::Triangle),
        Lamp::Frost => (frost(), Shape::Ring),
    };
    state_lamp(p, c, col, shape, true);
}

impl HistState {
    pub fn set(&mut self, d: HistoryData) {
        yard_core::history::set_local_offset(d.offset);
        self.shot_exists.clear();
        self.data = Some(Rc::new(d));
        self.rebuild_strip_cache();
        if self.strip_task.is_some() {
            self.strip_sel =
                self.strip_sel.filter(|s| self.strip_cache.iter().any(|r| r.run == *s)).or(self.strip_cache.last().map(|r| r.run));
        }
    }

    pub fn clear_cache(&mut self) {
        self.data = None;
        self.strip_cache.clear();
        self.strip_callout = None;
        self.shot_exists.clear();
    }

    fn rebuild_strip_cache(&mut self) {
        let (Some(t), Some(d)) = (&self.strip_task, &self.data) else {
            self.strip_cache.clear();
            self.strip_callout = None;
            return;
        };
        let mut runs: Vec<RunRecord> = d.records.iter().filter(|r| &r.task == t && r.outcome != Outcome::Missed).cloned().collect();
        let start = runs.len().saturating_sub(60);
        if start > 0 {
            runs.drain(..start);
        }
        self.strip_callout = d
            .days
            .iter()
            .flat_map(|day| day.episodes.iter())
            .find(|e| &e.task == t && e.chip.as_ref().is_some_and(|(_, k)| k == "warn" || k == "bad"))
            .map(|e| format!("▲ {} · {}", e.chip.as_ref().unwrap().0, e.when));
        self.strip_cache = runs;
    }

    fn iter_episodes(&self) -> impl Iterator<Item = &Episode> {
        self.data.iter().flat_map(|d| d.days.iter().flat_map(|day| day.episodes.iter()))
    }

    /// The selected episode's place; the first when there is none.
    fn pos(&self) -> usize {
        self.iter_episodes().position(|e| Some(e.key()) == self.selected).unwrap_or(0)
    }

    pub fn selected_task(&self) -> Option<String> {
        let idx = self.pos();
        self.iter_episodes().nth(idx).map(|e| e.task.clone())
    }

    pub fn move_sel(&mut self, d: i64) {
        let count = self.iter_episodes().count();
        if count == 0 {
            return;
        }
        let i = (self.pos() as i64 + d).clamp(0, count as i64 - 1) as usize;
        let next = self.iter_episodes().nth(i).map(Episode::key);
        self.selected = next;
        self.reveal = true;
    }

    pub fn toggle_selected(&mut self) {
        let idx = self.pos();
        let key = self.iter_episodes().nth(idx).map(Episode::key);
        if let Some(key) = key {
            self.toggle(key);
        }
    }

    fn toggle(&mut self, key: String) {
        if !self.expanded.remove(&key) {
            self.expanded.insert(key.clone());
        }
        self.selected = Some(key);
        self.reveal = true;
    }

    pub fn open_strip(&mut self, task: &str) {
        self.strip_task = Some(task.to_string());
        self.rebuild_strip_cache();
        self.strip_sel = self.strip_cache.last().map(|r| r.run);
    }

    pub fn step_run(&mut self, d: i64) {
        let len = self.strip_cache.len();
        if len == 0 {
            return;
        }
        let cur = self.strip_sel.and_then(|s| self.strip_cache.iter().position(|r| r.run == s)).unwrap_or(len - 1);
        let i = (cur as i64 + d).clamp(0, len as i64 - 1);
        self.strip_sel = self.strip_cache.get(i as usize).map(|r| r.run);
    }

    pub fn selected_run(&self) -> Option<RunRecord> {
        let run = self.strip_sel?;
        self.strip_cache.iter().find(|r| r.run == run).cloned()
    }

    /// The feed: the week's numbers, then episodes by day.
    pub fn feed(&mut self, ui: &mut egui::Ui, max_h: f32) -> Option<Action> {
        let Some(d) = self.data.clone() else {
            ui.label(egui::RichText::new("Loading history…").color(dim()));
            return None;
        };
        let w = &d.week;
        let stats: Vec<(String, String, bool)> = vec![
            (duration(w.building_secs), "building this week".into(), false),
            (duration(w.waiting_secs), "waiting on the main line".into(), false),
            match &w.flakiest {
                Some((t, n)) => (t.clone(), format!("flakiest: {n} retries"), true),
                None => (format!("{} of {}", w.runs - w.failures, w.runs), "runs passed".into(), false),
            },
            match &w.slower {
                Some((t, g)) => (format!("+{:.0}%", g * 100.0), format!("{t}, slower lately"), true),
                None => ("steady".into(), "no task got slower".into(), false),
            },
        ];
        ui.horizontal(|ui| {
            let gap = 8.0;
            let bw = (ui.available_width() - gap * 3.0) / 4.0;
            ui.spacing_mut().item_spacing.x = gap;
            for (v, k, warn) in stats {
                let (r, _) = ui.allocate_exact_size(vec2(bw, 44.0), Sense::hover());
                let p = ui.painter();
                p.rect_filled(r, CornerRadius::same(10), tile());
                let v = elide(p, &v, mono(14.0), bw - 20.0);
                p.text(pos2(r.left() + 10.0, r.top() + 15.0), Align2::LEFT_CENTER, v, mono(14.0), if warn { caution() } else { fg() });
                let k = elide(p, &k, mono(10.5), bw - 20.0);
                p.text(pos2(r.left() + 10.0, r.top() + 32.0), Align2::LEFT_CENTER, k, mono(10.5), dim());
            }
        });
        if d.records.is_empty() {
            ui.add_space(20.0);
            ui.label(egui::RichText::new("Nothing has run yet. Finished runs show up here, folded into episodes by day.").color(dim()));
            return None;
        }
        let mut act = None;
        let mut toggle = None;
        let rows: usize = d.days.iter().map(|day| day.episodes.len()).sum();
        let est: f32 = d.days.len() as f32 * 26.0 + rows as f32 * 46.0 + self.expanded.len() as f32 * 60.0;
        let h = est.min(max_h - 60.0);
        let pos = self.pos();
        let reveal = std::mem::take(&mut self.reveal);
        egui::ScrollArea::vertical().min_scrolled_height(h).max_height(h).auto_shrink([false, false]).show(ui, |ui| {
            let mut idx = 0usize;
            for day in &d.days {
                ui.add_space(4.0);
                ui.label(egui::RichText::new(&day.label).font(mono(10.5)).color(dim()));
                for e in &day.episodes {
                    let ekey = e.key();
                    let open = self.expanded.contains(&ekey);
                    let h = if open { 104.0 } else { 42.0 };
                    let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
                    let picked = idx == pos;
                    if reveal && picked {
                        resp.scroll_to_me(None);
                    }
                    if !ui.clip_rect().intersects(r) && !resp.clicked() {
                        idx += 1;
                        continue;
                    }
                    resp.widget_info(|| {
                        let spoken = format!("{}, {}, {}, {}, {}", e.who, e.lamp.word(), e.what, marks_spoken(&e.marks), e.when);
                        WidgetInfo::selected(Role::Button, true, picked, spoken)
                    });
                    let p = ui.painter();
                    if resp.hovered() || idx == pos || open {
                        p.rect_filled(r, CornerRadius::same(8), tile());
                    }
                    let y = r.top() + 13.0;
                    lamp(p, pos2(r.left() + 12.0, y + 3.0), &e.lamp);
                    let who = elide(p, &e.who, mono(12.5), 110.0);
                    p.text(pos2(r.left() + 26.0, y + 3.0), Align2::LEFT_CENTER, who, mono(12.5), bright());
                    let tx = r.left() + 146.0;
                    let when_r = p.text(pos2(r.right() - 8.0, y), Align2::RIGHT_CENTER, &e.when, mono(11.0), dim());
                    let room = when_r.left() - tx - 10.0;
                    let what_r = p.text(pos2(tx, y), Align2::LEFT_CENTER, elide(p, &e.what, mono(12.5), room), mono(12.5), fg());
                    if let Some((t, k)) = &e.chip {
                        let col = match k.as_str() {
                            "bad" => stop(),
                            "ok" => go(),
                            _ => caution(),
                        };
                        let g = p.layout_no_wrap(t.clone(), mono(10.5), col);
                        let cr = Rect::from_min_size(pos2(what_r.right() + 8.0, y - 8.0), g.size() + vec2(10.0, 2.0));
                        if cr.right() < when_r.left() - 4.0 {
                            p.rect_stroke(cr, CornerRadius::same(5), Stroke::new(1.0, col.gamma_multiply(0.5)), StrokeKind::Inside);
                            p.galley(cr.min + vec2(5.0, 1.0), g, col);
                        }
                    }
                    p.text(pos2(tx, y + 17.0), Align2::LEFT_CENTER, elide(p, &e.sub, mono(11.0), r.right() - tx - 10.0), mono(11.0), dim());
                    if open {
                        let my = r.top() + 50.0;
                        for (i, m) in e.marks.iter().enumerate() {
                            // The worse it went, the taller.
                            let tall = match m.as_str() {
                                "stop" => 14.0,
                                "retry" => 10.5,
                                _ => 7.0,
                            };
                            let mr = Rect::from_min_size(pos2(tx + i as f32 * 10.0, my + 14.0 - tall), vec2(7.0, tall));
                            p.rect_filled(mr, CornerRadius::same(2), mark_color(m));
                            if m == "stop" {
                                cross(p, mr.center(), 1.8, Stroke::new(1.4, ink()));
                            }
                        }
                        p.text(
                            pos2(tx, my + 26.0),
                            Align2::LEFT_CENTER,
                            elide(p, &e.detail, mono(11.0), r.right() - tx - 10.0),
                            mono(11.0),
                            dim(),
                        );
                        let label = format!("o  open {}'s runs", e.who);
                        let g = p.layout_no_wrap(label.clone(), mono(11.0), fg());
                        let br = Rect::from_min_size(pos2(tx, my + 36.0), g.size() + vec2(14.0, 6.0));
                        p.rect_stroke(br, CornerRadius::same(6), Stroke::new(1.0, border()), StrokeKind::Inside);
                        p.galley(br.min + vec2(7.0, 3.0), g, fg());
                        if resp.clicked() && resp.interact_pointer_pos().is_some_and(|pt| br.contains(pt)) {
                            act = Some(Action::OpenStrip(e.task.clone()));
                        } else if resp.clicked() {
                            toggle = Some(ekey);
                        }
                    } else if resp.clicked() {
                        toggle = Some(ekey);
                    }
                    idx += 1;
                }
            }
        });
        if let Some(k) = toggle {
            self.toggle(k);
        }
        act
    }

    /// One task's runs as bars, and a card for the selected one.
    pub fn strip(&mut self, ui: &mut egui::Ui, now: f64) -> Option<Action> {
        let task = self.strip_task.clone()?;
        let label = self.strip_cache.last().map(|r| r.label.clone()).unwrap_or(task);
        let callout = self.strip_callout.clone();
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(14.0, 18.0), Sense::hover());
            let l = match self.strip_cache.last().map(|r| r.outcome) {
                Some(Outcome::Failed) => Lamp::Stop,
                _ => Lamp::Go,
            };
            lamp(ui.painter(), r.center(), &l);
            ui.label(egui::RichText::new(&label).font(mono(14.0)).color(fg()).strong());
            ui.label(egui::RichText::new(format!("{} runs", self.strip_cache.len())).font(mono(11.5)).color(dim()));
            if let Some(c) = callout {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(c).font(mono(11.5)).color(caution()));
                });
            }
        });
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 150.0), Sense::click());
        let p = ui.painter();
        let (left, right, top, base) = (rect.left() + 34.0, rect.right() - 10.0, rect.top() + 8.0, rect.bottom() - 22.0);
        if self.strip_cache.is_empty() {
            return None;
        }
        let runs = &self.strip_cache;
        let max = runs.iter().map(|r| r.work_secs()).fold(60.0f64, f64::max) * 1.15;
        let y = |s: f64| base - ((s / max) as f32) * (base - top);
        let step_min = ((max / 60.0) / 3.0).ceil().max(1.0);
        let mut m = step_min;
        while m * 60.0 < max {
            p.line_segment([pos2(left, y(m * 60.0)), pos2(right, y(m * 60.0))], Stroke::new(1.0, Color32::from_white_alpha(14)));
            p.text(pos2(rect.left() + 2.0, y(m * 60.0)), Align2::LEFT_CENTER, format!("{m}m"), mono(10.0), dim());
            m += step_min;
        }
        let mut ok: Vec<f64> = runs.iter().filter(|r| r.outcome == Outcome::Ok).map(|r| r.work_secs()).collect();
        ok.sort_by(|a, b| a.partial_cmp(b).unwrap());
        if ok.len() >= 4 {
            let (lo, hi) = (ok[ok.len() / 4], ok[ok.len() * 3 / 4]);
            p.rect_filled(
                Rect::from_min_max(pos2(left, y(hi)), pos2(right, y(lo).max(y(hi) + 2.0))),
                CornerRadius::ZERO,
                frost().gamma_multiply(0.12),
            );
        }
        let step = (right - left) / runs.len() as f32;
        let mut last_day = String::new();
        for (i, r) in runs.iter().enumerate() {
            let x = left + i as f32 * step;
            let day = yard_core::history::short_day(r.ended, now);
            if day != last_day {
                p.line_segment([pos2(x - 0.5, top), pos2(x - 0.5, base + 4.0)], Stroke::new(1.0, Color32::from_white_alpha(18)));
                p.text(pos2(x + 2.0, base + 12.0), Align2::LEFT_CENTER, &day, mono(10.0), dim());
                last_day = day;
            }
            let bw = (step * 0.64).max(2.0);
            let br = Rect::from_min_max(pos2(x + (step - bw) / 2.0, y(r.work_secs())), pos2(x + (step + bw) / 2.0, base));
            p.rect_filled(br, CornerRadius::same(2), mark_color(r.mark()));
            // Not by color alone: a cross over a failure, a dot over a retry.
            let at = pos2(x + step / 2.0, (y(r.work_secs()) - 6.0).max(top));
            match r.mark() {
                "stop" => cross(p, at, 2.2, Stroke::new(1.6, stop())),
                "retry" => {
                    p.circle_filled(at, 2.0, caution());
                }
                _ => {}
            }
        }
        p.line_segment([pos2(left, base), pos2(right, base)], Stroke::new(1.0, Color32::from_white_alpha(46)));
        if let Some(i) = self.strip_sel.and_then(|s| runs.iter().position(|r| r.run == s)) {
            let sr = Rect::from_min_size(pos2(left + i as f32 * step, top - 2.0), vec2(step, base - top + 4.0));
            p.rect_stroke(sr, CornerRadius::same(3), Stroke::new(1.5, frost()), StrokeKind::Outside);
        }
        resp.widget_info(|| {
            let marks: Vec<String> = runs.iter().map(|r| r.mark().to_string()).collect();
            WidgetInfo::labeled(Role::Image, true, format!("{label}: {}", marks_spoken(&marks)))
        });
        if resp.clicked() {
            if let Some(pt) = resp.interact_pointer_pos() {
                let i = (((pt.x - left) / step).floor() as i64).clamp(0, runs.len() as i64 - 1) as usize;
                self.strip_sel = Some(runs[i].run);
            }
        }
        Self::card(ui, self.strip_sel, &self.strip_cache, &mut self.shot_exists, now)
    }

    fn card(
        ui: &mut egui::Ui,
        strip_sel: Option<u64>,
        runs: &[RunRecord],
        shot_exists: &mut HashMap<String, bool>,
        now: f64,
    ) -> Option<Action> {
        let run = strip_sel?;
        let r = runs.iter().find(|r| r.run == run)?;
        let mut act = None;
        egui::Frame::new().fill(tile()).corner_radius(CornerRadius::same(11)).inner_margin(egui::Margin::same(11)).show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            ui.horizontal(|ui| {
                let (lr, _) = ui.allocate_exact_size(vec2(14.0, 18.0), Sense::hover());
                let l = match (r.outcome, r.retried()) {
                    (Outcome::Failed, _) => Lamp::Stop,
                    (_, true) => Lamp::Caution,
                    (Outcome::Stopped, _) => Lamp::Frost,
                    _ => Lamp::Go,
                };
                lamp(ui.painter(), lr.center(), &l);
                ui.label(egui::RichText::new(format!("{} · run {}", r.label, r.run % 100_000)).font(mono(12.5)).color(fg()).strong());
                ui.label(
                    egui::RichText::new(format!(
                        "{} {}",
                        yard_core::history::short_day(r.ended, now),
                        yard_core::history::clock_time(r.started)
                    ))
                    .font(mono(11.5))
                    .color(dim()),
                );
                let (txt, col) = match r.outcome {
                    Outcome::Ok => (format!("ok in {}", duration(r.work_secs())), go()),
                    Outcome::Failed => (format!("failed after {}", duration(r.work_secs())), stop()),
                    Outcome::Stopped | Outcome::Missed => {
                        (format!("ran {}, stopped", duration(r.run_secs.max(r.ended - r.started))), caution())
                    }
                };
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.label(egui::RichText::new(txt).font(mono(11.0)).color(col));
                });
            });
            if !r.steps.is_empty() {
                let (br, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
                let p = ui.painter();
                let total: f64 = r.steps.iter().map(|s| s.secs.max(0.5)).sum();
                let n = r.steps.len();
                let mut x = br.left();
                let palette = [frost(), go(), violet(), step_blue()];
                for (i, s) in r.steps.iter().enumerate() {
                    let w = ((s.secs.max(0.5) / total) as f32) * (br.width() - 2.0 * (n as f32 - 1.0));
                    let c = if r.outcome == Outcome::Failed && i == n - 1 {
                        stop()
                    } else if s.attempts > 1 {
                        caution()
                    } else {
                        palette[i % palette.len()]
                    };
                    let sr = Rect::from_min_size(pos2(x, br.top()), vec2(w, br.height()));
                    p.rect_filled(sr, CornerRadius::same(5), c);
                    let text = if s.attempts > 1 {
                        format!("{} (try {}) {}", s.name, s.attempts, duration(s.secs))
                    } else {
                        format!("{} {}", s.name, duration(s.secs))
                    };
                    let g = p.layout_no_wrap(text, mono(11.0), ink());
                    if g.size().x + 12.0 < w {
                        p.galley(pos2(sr.left() + 7.0, sr.center().y - g.size().y / 2.0), g, ink());
                    }
                    x += w + 2.0;
                }
            }
            if let Some(e) = &r.error {
                egui::Frame::new()
                    .fill(stop().gamma_multiply(0.18))
                    .corner_radius(CornerRadius::same(6))
                    .inner_margin(egui::Margin::symmetric(8, 5))
                    .show(ui, |ui| {
                        ui.label(egui::RichText::new(&e.text).font(mono(11.5)).color(err_text()));
                    });
            }
            let usual = {
                let mut v: Vec<f64> = runs.iter().filter(|x| x.outcome == Outcome::Ok && x.run != r.run).map(|x| x.work_secs()).collect();
                v.sort_by(|a, b| a.partial_cmp(b).unwrap());
                v.get(v.len() / 2).copied()
            };
            let mut facts: Vec<(String, String)> = vec![];
            match (r.outcome, usual) {
                (Outcome::Ok, Some(u)) if u > 1.0 => {
                    let g = r.work_secs() / u - 1.0;
                    facts.push((
                        if g.abs() < 0.1 {
                            "usual pace".into()
                        } else {
                            format!("{}{:.0}% vs usual", if g > 0.0 { "+" } else { "" }, g * 100.0)
                        },
                        format!("usual is {}", duration(u)),
                    ));
                }
                (Outcome::Failed, _) => {
                    if let Some(g) =
                        runs.iter().rev().filter(|x| x.ended < r.ended).find(|x| x.outcome == Outcome::Ok).and_then(|g| g.git.clone())
                    {
                        facts.push(("first red after".into(), format!("{} on {}", &g.sha[..g.sha.len().min(7)], g.branch)));
                    }
                }
                _ => {}
            }
            if let Some(pk) = r.peak_mem {
                facts.push((
                    format!("{} peak", human(pk)),
                    r.mem_cap.map(|c| format!("of the {} cap", r.cap_words(c))).unwrap_or_else(|| "no cap".into()),
                ));
            }
            facts.push(match r.trigger {
                Trigger::Schedule if r.queued_secs >= 1.0 => {
                    ("scheduled".into(), format!("queued {}", yard_core::model::clock(r.queued_secs)))
                }
                Trigger::Schedule => ("scheduled".into(), "started on its own".into()),
                Trigger::Timer => ("timer".into(), "run by systemd".into()),
                Trigger::Mark => ("marked".into(), "done outside switchyard".into()),
                Trigger::Manual => (format!("queued {}", yard_core::model::clock(r.queued_secs)), "on the main line".into()),
            });
            if let Some(g) = &r.git {
                facts.push((g.sha[..g.sha.len().min(7)].to_string(), g.branch.clone()));
            }
            ui.horizontal(|ui| {
                let w = (ui.available_width() - 8.0 * (facts.len() as f32 - 1.0)) / facts.len() as f32;
                for (b, k) in facts {
                    ui.vertical(|ui| {
                        ui.set_width(w);
                        ui.label(egui::RichText::new(b).font(mono(12.5)).color(fg()));
                        ui.label(egui::RichText::new(k).font(mono(10.5)).color(dim()));
                    });
                }
            });
            if let Some(shot) = &r.shot {
                let full = std::path::Path::new(&shot.path);
                let name = full.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| yard_core::paths::tilde(full));
                let title = shot.id.map(|id| format!("lineside #{id}")).unwrap_or_else(|| "run shot".into());
                let exists = *shot_exists.entry(shot.path.clone()).or_insert_with(|| full.is_file());
                let text = if exists { format!("{title} · {name}") } else { format!("{title} · {name} (missing)") };
                if ui
                    .add(
                        egui::Button::new(egui::RichText::new(text).font(mono(11.5)).color(fg()))
                            .fill(Color32::TRANSPARENT)
                            .stroke(Stroke::new(1.0, border()))
                            .corner_radius(CornerRadius::same(7)),
                    )
                    .on_hover_text(yard_core::paths::tilde(full))
                    .clicked()
                {
                    act = Some(Action::OpenShot(r.clone()));
                }
            }
            ui.horizontal(|ui| {
                let btn = |ui: &mut egui::Ui, text: &str, primary: bool| {
                    ui.add(
                        egui::Button::new(egui::RichText::new(text).font(mono(11.5)).color(if primary { ink() } else { fg() }))
                            .fill(if primary { frost() } else { Color32::TRANSPARENT })
                            .stroke(Stroke::new(1.0, if primary { frost() } else { border() }))
                            .corner_radius(CornerRadius::same(7)),
                    )
                    .clicked()
                };
                if r.error.is_some() && btn(ui, "y  copy error", true) {
                    act = Some(Action::CopyError(r.clone()));
                }
                if btn(ui, "r  replay", r.error.is_none()) {
                    act = Some(Action::Replay(r.clone()));
                }
                if r.log.is_some() && btn(ui, "l  open this run's log", false) {
                    act = Some(Action::OpenLog(r.clone()));
                }
                if r.shot.is_some() && btn(ui, "s  open shot", false) {
                    act = Some(Action::OpenShot(r.clone()));
                }
            });
        });
        act
    }
}

pub fn elide(p: &egui::Painter, text: &str, font: egui::FontId, max: f32) -> String {
    crate::draw::ellipsize(p, text, &font, max)
}
