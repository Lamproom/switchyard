//! A task tile: lamp, name, subtitle, status line, progress, sparkline and
//! repo badges. Built once per task and updated in place from snapshots.

use bar_anchor::look::Ink;
use bar_anchor::motion::{Motion, Spring};
use bar_anchor::widgets::{self, set_status, Status};
use gtk::prelude::*;
use gtk::{cairo, glib};
use std::cell::{Cell, RefCell};
use std::f64::consts::PI;
use std::rc::Rc;
use yard_core::manifest::Confirm;
use yard_core::model::{duration, Phase, TaskView};
use yard_core::status;

/// The state a task's lamp, tile and sparkline show, as a bar-anchor status
/// class: a missed run outranks its phase.
pub fn status_of(v: &TaskView) -> Status {
    // Another machine out of reach: dimmed, never red.
    if v.unreachable.is_some() {
        return Status::Idle;
    }
    if status::overdue(v).is_some() {
        return Status::Violet;
    }
    match v.phase {
        Phase::Failed => Status::Stop,
        Phase::Building | Phase::Queued | Phase::Waiting => Status::Caution,
        Phase::Running => Status::Frost,
        Phase::Ok => Status::Go,
        Phase::Idle => Status::Idle,
    }
}

/// A target's state ("head", "behind") as a status class.
fn place_status(state: &str) -> Status {
    match state {
        "head" => Status::Go,
        "behind" | "head+dirty" => Status::Caution,
        "failed" => Status::Stop,
        _ => Status::Idle,
    }
}

pub struct Tile {
    pub id: String,
    pub spring: Spring,
    pub root: gtk::Box,
    lamp: gtk::DrawingArea,
    name: gtk::Label,
    hint: gtk::Label,
    sub: gtk::Label,
    status: gtk::Label,
    progress: gtk::DrawingArea,
    spark: widgets::Spark,
    badges: gtk::Box,
    /// The task's own target as a chip ("web ●", "deck 23▼").
    places: gtk::Box,
    pub view: RefCell<TaskView>,
    /// 0..1 while a hold-to-confirm press is in progress.
    pub hold: Cell<f64>,
    pub pulse: Cell<f64>,
}

fn rgba(w: &impl IsA<gtk::Widget>) -> (f64, f64, f64, f64) {
    let c = w.color();
    (c.red() as f64, c.green() as f64, c.blue() as f64, c.alpha() as f64)
}

impl Tile {
    pub fn new(view: &TaskView) -> Rc<Tile> {
        let root =
            gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(2).accessible_role(gtk::AccessibleRole::Button).build();
        root.add_css_class("tile");
        root.set_size_request(132, 84);

        let top = gtk::Box::new(gtk::Orientation::Horizontal, 7);
        let lamp = gtk::DrawingArea::new();
        lamp.set_content_width(16);
        lamp.set_content_height(16);
        lamp.add_css_class("lamp");
        lamp.set_valign(gtk::Align::Center);
        let name = gtk::Label::new(None);
        name.add_css_class("name");
        name.set_xalign(0.0);
        name.set_hexpand(true);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let hint = gtk::Label::new(None);
        hint.add_css_class("hint");
        hint.set_valign(gtk::Align::Center);
        hint.set_visible(false);
        top.append(&lamp);
        top.append(&name);
        top.append(&hint);

        let sub = gtk::Label::new(None);
        sub.add_css_class("sub");
        sub.set_xalign(0.0);
        sub.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let status = gtk::Label::new(None);
        status.add_css_class("status");
        status.set_xalign(0.0);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);

        let progress = gtk::DrawingArea::new();
        progress.set_content_height(3);
        progress.add_css_class("progress");
        progress.add_css_class("caution");
        progress.set_margin_top(4);
        progress.set_visible(false);

        // Memory over the run: the last 30 samples, new ones at the right.
        let spark = widgets::Spark::new(22);
        spark.set_slots(30);
        spark.widget().set_margin_top(3);
        spark.widget().set_visible(false);

        let badges = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        badges.set_margin_top(3);
        badges.set_visible(false);

        let places = gtk::Box::new(gtk::Orientation::Horizontal, 4);
        places.set_margin_top(3);
        places.set_visible(false);

        root.append(&top);
        root.append(&sub);
        root.append(&status);
        root.append(&progress);
        root.append(spark.widget());
        root.append(&badges);
        root.append(&places);

        let spring = Spring::new(&root, Motion::ROW);
        let tile = Rc::new(Tile {
            id: view.id.clone(),
            spring,
            root,
            lamp,
            name,
            hint,
            sub,
            status,
            progress,
            spark,
            badges,
            places,
            view: RefCell::new(view.clone()),
            hold: Cell::new(0.0),
            pulse: Cell::new(0.0),
        });
        tile.install_drawing();
        tile
    }

    fn install_drawing(self: &Rc<Self>) {
        let weak = Rc::downgrade(self);
        self.lamp.set_draw_func(move |area, cr, w, h| {
            let Some(t) = weak.upgrade() else { return };
            let phase = t.view.borrow().phase;
            let (r, g, b, _) = rgba(area);
            let (cx, cy) = (w as f64 / 2.0, h as f64 / 2.0);
            let rad = 4.6;
            let pulse = t.pulse.get();
            let lit = !matches!(phase, Phase::Idle);
            let alpha = if matches!(phase, Phase::Building | Phase::Waiting) { 0.55 + 0.45 * pulse } else { 1.0 };
            let overdue = status::overdue(&t.view.borrow()).is_some();
            if overdue {
                // A shape of its own: not red, and not the amber of a build.
                cr.set_source_rgba(r, g, b, 1.0);
                cr.move_to(cx, cy - rad - 0.4);
                cr.line_to(cx + rad + 0.6, cy + rad - 0.4);
                cr.line_to(cx - rad - 0.6, cy + rad - 0.4);
                cr.close_path();
                let _ = cr.fill();
            } else if phase == Phase::Queued {
                cr.set_source_rgba(r, g, b, 1.0);
                cr.set_line_width(1.8);
                cr.arc(cx, cy, rad - 0.9, 0.0, 2.0 * PI);
                let _ = cr.stroke();
            } else {
                if lit {
                    let glow = cairo::RadialGradient::new(cx, cy, 0.0, cx, cy, rad * 1.9);
                    glow.add_color_stop_rgba(0.0, r, g, b, 0.45 * alpha);
                    glow.add_color_stop_rgba(1.0, r, g, b, 0.0);
                    let _ = cr.set_source(&glow);
                    cr.arc(cx, cy, rad * 1.9, 0.0, 2.0 * PI);
                    let _ = cr.fill();
                }
                cr.set_source_rgba(r, g, b, alpha);
                cr.arc(cx, cy, rad, 0.0, 2.0 * PI);
                let _ = cr.fill();
            }
            let hold = t.hold.get();
            if hold > 0.0 {
                cr.set_source_rgba(r, g, b, 1.0);
                cr.set_line_width(2.0);
                cr.arc(cx, cy, rad + 2.6, -PI / 2.0, -PI / 2.0 + 2.0 * PI * hold);
                let _ = cr.stroke();
            }
        });

        let weak = Rc::downgrade(self);
        self.progress.set_draw_func(move |area, cr, w, h| {
            let Some(t) = weak.upgrade() else { return };
            let (r, g, b, _) = rgba(area);
            let (w, h) = (w as f64, h as f64);
            let bright = Ink::of(area).bright;
            cr.set_source_rgba(bright.0, bright.1, bright.2, 0.08);
            rounded(cr, 0.0, 0.0, w, h, h / 2.0);
            let _ = cr.fill();
            let frac = t.progress_fraction();
            match frac {
                Some(f) => {
                    cr.set_source_rgba(r, g, b, 0.95);
                    rounded(cr, 0.0, 0.0, (w * f).max(h), h, h / 2.0);
                    let _ = cr.fill();
                }
                None => {
                    // Unknown length: a sliding segment.
                    let seg = w * 0.28;
                    let x = (w + seg) * t.pulse_phase() - seg;
                    cr.set_source_rgba(r, g, b, 0.9);
                    rounded(cr, x.max(0.0), 0.0, seg.min(w - x.max(0.0)).max(0.0), h, h / 2.0);
                    let _ = cr.fill();
                }
            }
        });
    }

    fn pulse_phase(&self) -> f64 {
        let t = glib::monotonic_time() as f64 / 1e6;
        (t / 1.6).fract()
    }

    fn progress_fraction(&self) -> Option<f64> {
        let v = self.view.borrow();
        let now = crate::board::now_corrected();
        let typical = v.typical?;
        if typical <= 1.0 {
            return None;
        }
        Some(((now - v.since) / typical).clamp(0.02, 0.97))
    }

    pub fn widget(&self) -> &Spring {
        &self.spring
    }

    pub fn set_hint(&self, h: Option<char>) {
        match h {
            Some(c) => {
                self.hint.set_text(&c.to_string());
                self.root.update_property(&[gtk::accessible::Property::KeyShortcuts(&c.to_string())]);
                self.hint.set_visible(true);
            }
            None => self.hint.set_visible(false),
        }
    }

    pub fn set_selected(&self, on: bool) {
        self.root.update_state(&[gtk::accessible::State::Selected(Some(on))]);
        if on {
            self.root.add_css_class("selected");
        } else {
            self.root.remove_css_class("selected");
        }
    }

    /// Advances the pulse and redraws animated parts. Returns true while the
    /// tile has something moving.
    pub fn animate(&self) -> bool {
        let phase = self.view.borrow().phase;
        let moving = matches!(phase, Phase::Building | Phase::Waiting) || self.hold.get() > 0.0;
        if moving {
            let t = glib::monotonic_time() as f64 / 1e6;
            self.pulse.set(0.5 + 0.5 * (t * std::f64::consts::TAU / 1.4).sin());
            self.lamp.queue_draw();
        }
        if self.progress.is_visible() {
            self.progress.queue_draw();
        }
        moving
    }

    pub fn redraw_lamp(&self) {
        self.lamp.queue_draw();
    }

    pub fn update(&self, v: &TaskView, now: f64) {
        *self.view.borrow_mut() = v.clone();
        let tone = status_of(v);
        set_status(&self.root, tone);
        set_status(&self.lamp, tone);
        self.spark.set_status(tone);
        if matches!(v.phase, Phase::Queued | Phase::Waiting) {
            self.root.add_css_class("waiting");
        } else {
            self.root.remove_css_class("waiting");
        }
        if v.unreachable.is_some() {
            self.root.add_css_class("unreachable");
        } else {
            self.root.remove_css_class("unreachable");
        }
        if v.machine.is_some() {
            self.root.add_css_class("peer");
        }
        if v.stale && v.phase == Phase::Idle {
            self.root.add_css_class("stale");
        } else {
            self.root.remove_css_class("stale");
        }
        self.name.set_text(&v.label);
        self.sub.set_text(&status::subtitle(v));
        self.status.set_text(&status::status_line(v, now));
        self.root.set_tooltip_text(Some(&tooltip(v)));
        self.root.update_property(&[
            gtk::accessible::Property::Label(&status::spoken(v, now)),
            gtk::accessible::Property::Description(&v.description),
        ]);
        let building = v.phase == Phase::Building;
        self.progress.set_visible(building);
        let show_spark = matches!(v.phase, Phase::Building | Phase::Running) && v.mem_history.len() >= 2;
        self.spark.widget().set_visible(show_spark);
        let mem: Vec<f64> = v.mem_history.iter().map(|m| *m as f64).collect();
        self.spark.set(&mem, None);
        self.progress.queue_draw();
        self.lamp.queue_draw();
        self.update_badges(v);
        self.update_places(v, now);
    }

    /// The place this task fills, as a chip; the tile's edge takes its state
    /// while the task itself has nothing louder to say.
    fn update_places(&self, v: &TaskView, now: f64) {
        widgets::clear(&self.places);
        let target = status::tile_target(v);
        if let Some(t) = target {
            let l = gtk::Label::new(Some(&t.chip()));
            l.add_css_class("badge");
            l.add_css_class("place");
            set_status(&l, place_status(t.state()));
            l.set_tooltip_text(Some(&t.detail(now)));
            self.places.append(&l);
        }
        self.places.set_visible(target.is_some());
        let edge = status::target_edge(v);
        for c in ["target-behind", "target-failed"] {
            self.root.remove_css_class(c);
        }
        if !edge.is_empty() {
            self.root.add_css_class(&format!("target-{edge}"));
        }
    }

    fn update_badges(&self, v: &TaskView) {
        widgets::clear(&self.badges);
        let mut any = false;
        let add = |text: String, class: Option<&str>| {
            let l = gtk::Label::new(Some(&text));
            l.add_css_class("badge");
            if let Some(c) = class {
                l.add_css_class(c);
            }
            self.badges.append(&l);
        };
        if let Some(g) = &v.git {
            if g.dirty > 0 {
                add(format!("● {}", g.dirty), Some("caution"));
                any = true;
            }
            if g.ahead > 0 {
                add(format!("↑{}", g.ahead), Some("go"));
                any = true;
            }
            if g.behind > 0 {
                add(format!("↓{}", g.behind), Some("caution"));
                any = true;
            }
            if any && !g.branch.is_empty() && g.branch != "main" && g.branch != "master" {
                add(g.branch.clone(), None);
            }
        }
        if v.watched {
            // systemd runs it; Switchyard only watches.
            add("systemd".into(), None);
            any = true;
        }
        if v.confirm == Confirm::Hold {
            add("hold".into(), Some("caution"));
            any = true;
        } else if v.confirm == Confirm::Type {
            add("type to confirm".into(), Some("caution"));
            any = true;
        }
        self.badges.set_visible(any);
    }
}

fn tooltip(v: &TaskView) -> String {
    let mut lines = vec![yard_core::status::name(v)];
    if v.machine.is_some() {
        // What it last heard, and how to act on it from here.
        if let Some(at) = v.unreachable {
            lines.push(format!(
                "unreachable since {}: this is what it last showed",
                yard_core::schedule::next_label(at, crate::board::now_corrected())
            ));
        }
        if let Some(s) = &v.schedule {
            lines.push(format!("runs {s}"));
        }
        lines.push("run, stop and acknowledge go over its attended link, which may need a grant".into());
        return lines.join("\n");
    }
    if let Some(m) = &v.message {
        lines.push(m.clone());
    }
    if let Some(e) = &v.error {
        lines.push(e.text.clone());
    }
    if let Some(o) = status::overdue(v) {
        lines.push(format!("{}: {}", status::missed(o), o.why));
    }
    if let Some(t) = v.typical {
        lines.push(format!("usually builds in {}", duration(t)));
    }
    if v.heavy {
        lines.push("heavy: builds on the main line".into());
    }
    lines.push(v.command.clone());
    lines.join("\n")
}

pub fn rounded(cr: &cairo::Context, x: f64, y: f64, w: f64, h: f64, r: f64) {
    let r = r.min(w / 2.0).min(h / 2.0).max(0.0);
    cr.new_sub_path();
    cr.arc(x + w - r, y + r, r, -PI / 2.0, 0.0);
    cr.arc(x + w - r, y + h - r, r, 0.0, PI / 2.0);
    cr.arc(x + r, y + h - r, r, PI / 2.0, PI);
    cr.arc(x + r, y + r, r, PI, 1.5 * PI);
    cr.close_path();
}
