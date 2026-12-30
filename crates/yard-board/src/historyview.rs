//! The History tab (a day-by-day feed of episodes) and a task's strip (one bar
//! per run) with a card for the selected run.

use bar_anchor::look::Ink;
use bar_anchor::palette::{self, unit};
use bar_anchor::widgets;
use gtk::prelude::*;
use gtk::{cairo, glib};
use std::cell::{Cell, RefCell};
use std::collections::BTreeSet;
use std::f64::consts::PI;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use yard_core::history::{Episode, Lamp, RunRecord, RunShot, Trigger};
use yard_core::model::{duration, Outcome};
use yard_core::protocol::HistoryData;
use yard_core::size::human;

// The drawers' palette is resolved live per draw via `bar_anchor::look::Ink`.

pub enum Action {
    OpenStrip(String),
    Replay(RunRecord),
    OpenLog(RunRecord),
    OpenShot(RunRecord),
    CopyError(RunRecord),
}

/// A chip kind from yard-core ("ok", "warn", "bad") as a status class.
fn tone(kind: &str) -> &'static str {
    match kind {
        "ok" => "go",
        "warn" => "caution",
        "bad" => "stop",
        _ => "idle",
    }
}

fn mark_color(ink: &Ink, m: &str) -> (f64, f64, f64) {
    match m {
        "stop" => ink.stop,
        "retry" => ink.caution,
        "stopped" => ink.dim,
        _ => ink.go,
    }
}

/// The shape a state has besides its color.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Shape {
    Dot,
    /// A dot with a cross cut out of it: something failed.
    Cross,
    /// Worth a look.
    Triangle,
    /// Half failed, half ok: broken, then fixed.
    Halves,
    Ring,
}

/// A lamp whose state shows by shape and by name as well as by color.
pub(crate) fn state_lamp(color: fn(&Ink) -> (f64, f64, f64), shape: Shape, glow: bool, word: &str) -> gtk::DrawingArea {
    let a = gtk::DrawingArea::builder().accessible_role(gtk::AccessibleRole::Img).build();
    a.update_property(&[gtk::accessible::Property::Label(word)]);
    a.set_tooltip_text(Some(word));
    a.set_content_width(14);
    a.set_content_height(14);
    a.set_valign(gtk::Align::Center);
    a.set_draw_func(move |area, cr, w, h| {
        let ink = Ink::of(area);
        let c = color(&ink);
        let (cx, cy, r) = (w as f64 / 2.0, h as f64 / 2.0, 4.6);
        if glow {
            let g = cairo::RadialGradient::new(cx, cy, 0.0, cx, cy, r * 1.9);
            g.add_color_stop_rgba(0.0, c.0, c.1, c.2, 0.4);
            g.add_color_stop_rgba(1.0, c.0, c.1, c.2, 0.0);
            let _ = cr.set_source(&g);
            cr.arc(cx, cy, r * 1.9, 0.0, 2.0 * PI);
            let _ = cr.fill();
        }
        cr.set_source_rgb(c.0, c.1, c.2);
        match shape {
            Shape::Dot | Shape::Cross | Shape::Halves => {
                cr.arc(cx, cy, r, 0.0, 2.0 * PI);
                let _ = cr.fill();
            }
            Shape::Triangle => {
                cr.move_to(cx, cy - r - 0.4);
                cr.line_to(cx + r + 0.6, cy + r - 0.4);
                cr.line_to(cx - r - 0.6, cy + r - 0.4);
                cr.close_path();
                let _ = cr.fill();
            }
            Shape::Ring => {
                cr.set_line_width(2.0);
                cr.arc(cx, cy, r - 1.0, 0.0, 2.0 * PI);
                let _ = cr.stroke();
            }
        }
        if shape == Shape::Halves {
            cr.set_source_rgb(ink.stop.0, ink.stop.1, ink.stop.2);
            cr.arc(cx, cy, r, PI / 2.0, 1.5 * PI);
            let _ = cr.fill();
        }
        if shape == Shape::Cross {
            cross(cr, cx, cy, 2.0, ink.ink, 1.6);
        }
    });
    a
}

fn cross(cr: &cairo::Context, x: f64, y: f64, d: f64, c: (f64, f64, f64), width: f64) {
    cr.set_source_rgb(c.0, c.1, c.2);
    cr.set_line_width(width);
    for s in [1.0, -1.0] {
        cr.move_to(x - d, y - d * s);
        cr.line_to(x + d, y + d * s);
    }
    let _ = cr.stroke();
}

fn lamp_widget(lamp: Lamp) -> gtk::DrawingArea {
    let (c, shape): (fn(&Ink) -> (f64, f64, f64), Shape) = match lamp {
        Lamp::Go => (|i| i.go, Shape::Dot),
        Lamp::Stop => (|i| i.stop, Shape::Cross),
        Lamp::Fix => (|i| i.go, Shape::Halves),
        Lamp::Caution => (|i| i.caution, Shape::Triangle),
        Lamp::Missed => (|i| i.caution, Shape::Triangle),
        Lamp::Frost => (|i| i.frost, Shape::Ring),
    };
    state_lamp(c, shape, true, lamp.word())
}

/// A bar per run: the worse it went, the taller.
fn marks_widget(marks: &[String]) -> gtk::DrawingArea {
    let a = gtk::DrawingArea::builder().accessible_role(gtk::AccessibleRole::Img).build();
    let spoken = yard_core::history::marks_spoken(marks);
    a.update_property(&[gtk::accessible::Property::Label(&spoken)]);
    a.set_tooltip_text(Some(&spoken));
    let marks = marks.to_vec();
    a.set_content_width((marks.len() as i32 * 10).max(10));
    a.set_content_height(14);
    a.set_halign(gtk::Align::Start);
    a.set_draw_func(move |area, cr, _, h| {
        let ink = Ink::of(area);
        for (i, m) in marks.iter().enumerate() {
            let c = mark_color(&ink, m);
            cr.set_source_rgb(c.0, c.1, c.2);
            let tall = h as f64 * mark_height(m);
            crate::tile::rounded(cr, i as f64 * 10.0, h as f64 - tall, 7.0, tall, 2.0);
            let _ = cr.fill();
            if m == "stop" {
                cross(cr, i as f64 * 10.0 + 3.5, h as f64 / 2.0, 1.8, ink.ink, 1.4);
            }
        }
    });
    a
}

fn mark_height(m: &str) -> f64 {
    match m {
        "stop" => 1.0,
        "retry" => 0.75,
        _ => 0.5,
    }
}

const FEED_PAGE: usize = 60;

struct EpisodeRow {
    root: gtk::Box,
    more_slot: gtk::Box,
    more_built: Cell<bool>,
    key: String,
    ep: Episode,
}

pub struct HistoryView {
    pub feed_root: gtk::Box,
    stats: gtk::Box,
    feed: gtk::Box,
    feed_scroller: gtk::ScrolledWindow,
    pub strip_root: gtk::Box,
    strip_title: gtk::Label,
    strip_sub: gtk::Label,
    strip_callout: gtk::Label,
    strip_lamp: gtk::Box,
    strip_area: gtk::DrawingArea,
    card: gtk::Box,
    pub data: RefCell<Option<Rc<HistoryData>>>,
    /// Episodes by their key, since a new run shifts every place in the feed.
    expanded: RefCell<BTreeSet<String>>,
    selected: RefCell<Option<String>>,
    sel_idx: Cell<Option<usize>>,
    shown_limit: Cell<usize>,
    rows: RefCell<Vec<EpisodeRow>>,
    pub strip_task: RefCell<Option<String>>,
    strip_cache: RefCell<Vec<RunRecord>>,
    /// The selected run's number.
    strip_sel: Cell<Option<u64>>,
    shot_gen: Cell<u64>,
    on_action: RefCell<Option<Rc<dyn Fn(Action)>>>,
}

impl HistoryView {
    pub fn new() -> Rc<HistoryView> {
        let feed_root = gtk::Box::new(gtk::Orientation::Vertical, 10);
        let stats = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        stats.set_homogeneous(true);
        let feed = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let feed_scroller = gtk::ScrolledWindow::new();
        feed_scroller.set_child(Some(&feed));
        feed_scroller.set_hscrollbar_policy(gtk::PolicyType::Never);
        feed_scroller.set_propagate_natural_height(true);
        feed_scroller.set_max_content_height(520);
        feed_root.append(&stats);
        feed_root.append(&feed_scroller);

        let strip_root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let strip_lamp = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let strip_title = widgets::label("", &["hist-name"]);
        strip_title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let strip_sub = widgets::label("", &["dim"]);
        let strip_callout = widgets::label("", &["hist-callout"]);
        strip_callout.set_hexpand(true);
        strip_callout.set_xalign(1.0);
        strip_callout.set_ellipsize(gtk::pango::EllipsizeMode::End);
        head.append(&strip_lamp);
        head.append(&strip_title);
        head.append(&strip_sub);
        head.append(&strip_callout);
        let strip_area = gtk::DrawingArea::builder().accessible_role(gtk::AccessibleRole::Img).build();
        strip_area.set_content_height(150);
        strip_area.set_hexpand(true);
        let card = gtk::Box::new(gtk::Orientation::Vertical, 8);
        card.add_css_class("hist-card");
        strip_root.append(&head);
        strip_root.append(&strip_area);
        strip_root.append(&card);

        let v = Rc::new(HistoryView {
            feed_root,
            stats,
            feed,
            feed_scroller,
            strip_root,
            strip_title,
            strip_sub,
            strip_callout,
            strip_lamp,
            strip_area,
            card,
            data: RefCell::new(None),
            expanded: RefCell::new(BTreeSet::new()),
            selected: RefCell::new(None),
            sel_idx: Cell::new(None),
            shown_limit: Cell::new(FEED_PAGE),
            rows: RefCell::new(vec![]),
            strip_task: RefCell::new(None),
            strip_cache: RefCell::new(vec![]),
            strip_sel: Cell::new(None),
            shot_gen: Cell::new(0),
            on_action: RefCell::new(None),
        });
        v.wire();
        v
    }

    pub fn connect_action(&self, f: impl Fn(Action) + 'static) {
        *self.on_action.borrow_mut() = Some(Rc::new(f));
    }

    fn act(&self, a: Action) {
        let cb = self.on_action.borrow().clone();
        if let Some(cb) = cb {
            cb(a);
        }
    }

    fn wire(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        self.strip_area.set_draw_func(move |area, cr, wd, ht| {
            if let Some(v) = w.upgrade() {
                v.draw_strip(area, cr, wd as f64, ht as f64);
            }
        });
        let click = gtk::GestureClick::new();
        let w = Rc::downgrade(self);
        click.connect_pressed(move |_, _, x, _| {
            let Some(v) = w.upgrade() else { return };
            let n = v.strip_runs().len();
            if n == 0 {
                return;
            }
            let wd = v.strip_area.width() as f64;
            let (left, right) = (34.0, 10.0);
            let i = (((x - left) / ((wd - left - right) / n as f64)).floor() as isize).clamp(0, n as isize - 1) as usize;
            v.select_run(Some(i));
        });
        self.strip_area.add_controller(click);
    }

    pub fn set_data(self: &Rc<Self>, d: HistoryData) {
        yard_core::history::set_local_offset(d.offset);
        *self.data.borrow_mut() = Some(Rc::new(d));
        self.rebuild_strip_cache();
        self.render_feed();
        if self.strip_task.borrow().is_some() {
            self.render_strip_head();
            let sel = self.strip_pos().or(self.strip_cache.borrow().len().checked_sub(1));
            self.select_run(sel);
        }
    }

    /// Drops cached history records and widgets while the drawer stays hidden.
    pub fn clear_cache(&self) {
        self.shot_gen.set(self.shot_gen.get().wrapping_add(1));
        *self.data.borrow_mut() = None;
        self.strip_cache.borrow_mut().clear();
        self.rows.borrow_mut().clear();
        self.sel_idx.set(None);
        self.shown_limit.set(FEED_PAGE);
        widgets::clear(&self.stats);
        widgets::clear(&self.feed);
        widgets::clear(&self.card);
    }

    fn rebuild_strip_cache(&self) {
        let task = self.strip_task.borrow().clone();
        let data = self.data.borrow();
        let (Some(task), Some(d)) = (task, data.as_ref()) else {
            self.strip_cache.borrow_mut().clear();
            return;
        };
        let mut runs: Vec<RunRecord> = d.records.iter().filter(|r| r.task == task && r.outcome != Outcome::Missed).cloned().collect();
        let start = runs.len().saturating_sub(60);
        if start > 0 {
            runs.drain(..start);
        }
        *self.strip_cache.borrow_mut() = runs;
    }

    pub fn render_feed(self: &Rc<Self>) {
        widgets::clear(&self.stats);
        widgets::clear(&self.feed);
        self.sel_idx.set(None);
        let data = self.data.borrow().clone();
        let Some(d) = data else {
            self.feed.append(&widgets::label("Loading history…", &["dim"]));
            self.rows.borrow_mut().clear();
            return;
        };
        let w = &d.week;
        let stat = |v: &str, k: &str, warn: bool| {
            let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
            b.add_css_class("hist-stat");
            let l = widgets::label(v, &["v"]);
            if warn {
                l.add_css_class("caution");
            }
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let k = widgets::label(k, &["k"]);
            k.set_ellipsize(gtk::pango::EllipsizeMode::End);
            b.append(&l);
            b.append(&k);
            b
        };
        self.stats.append(&stat(&duration(w.building_secs), "building this week", false));
        self.stats.append(&stat(&duration(w.waiting_secs), "waiting on the main line", false));
        match &w.flakiest {
            Some((t, n)) => self.stats.append(&stat(t, &format!("flakiest: {n} retries"), true)),
            None => self.stats.append(&stat(&format!("{} of {}", w.runs - w.failures, w.runs), "runs passed", false)),
        }
        match &w.slower {
            Some((t, g)) => self.stats.append(&stat(&format!("+{:.0}%", g * 100.0), &format!("{t}, slower lately"), true)),
            None => self.stats.append(&stat("steady", "no task got slower", false)),
        }
        if d.records.is_empty() {
            let l = widgets::label("Nothing has run yet. Finished runs show up here, folded into episodes by day.", &["dim"]);
            l.set_wrap(true);
            l.set_margin_top(20);
            self.feed.append(&l);
            self.rows.borrow_mut().clear();
            return;
        }
        let limit = self.shown_limit.get();
        let total: usize = d.days.iter().map(|day| day.episodes.len()).sum();
        let mut shown = 0usize;
        let mut rows = vec![];
        'outer: for day in &d.days {
            if day.episodes.is_empty() {
                continue;
            }
            if shown >= limit {
                break;
            }
            let l = widgets::label(&day.label, &["hist-day"]);
            self.feed.append(&l);
            for e in &day.episodes {
                if shown >= limit {
                    break 'outer;
                }
                let row = self.episode_row(e);
                self.feed.append(&row.root);
                rows.push(row);
                shown += 1;
            }
        }
        if total > shown {
            let rem = total - shown;
            let btn = gtk::Button::with_label(&format!(
                "Show {} more episode{}",
                rem.min(FEED_PAGE),
                if rem.min(FEED_PAGE) == 1 { "" } else { "s" }
            ));
            btn.set_focusable(false);
            btn.add_css_class("flat-chip");
            btn.set_halign(gtk::Align::Center);
            btn.set_margin_top(8);
            let w = Rc::downgrade(self);
            btn.connect_clicked(move |_| {
                if let Some(v) = w.upgrade() {
                    v.shown_limit.set(v.shown_limit.get() + FEED_PAGE);
                    v.render_feed();
                }
            });
            self.feed.append(&btn);
        }
        *self.rows.borrow_mut() = rows;
        self.highlight();
    }

    fn fill_more(self: &Rc<Self>, more: &gtk::Box, e: &Episode) {
        more.append(&marks_widget(&e.marks));
        let det = widgets::label(&e.detail, &["dim"]);
        det.set_wrap(true);
        more.append(&det);
        let btn = gtk::Button::with_label(&format!("o  open {}'s runs", e.who));
        btn.set_focusable(false);
        crate::board::name_key_button(&btn, &format!("o  open {}'s runs", e.who));
        btn.set_halign(gtk::Align::Start);
        btn.add_css_class("flat-chip");
        let w = Rc::downgrade(self);
        let task = e.task.clone();
        btn.connect_clicked(move |_| {
            if let Some(v) = w.upgrade() {
                v.act(Action::OpenStrip(task.clone()));
            }
        });
        more.append(&btn);
    }

    fn episode_row(self: &Rc<Self>, e: &Episode) -> EpisodeRow {
        let outer = gtk::Box::new(gtk::Orientation::Vertical, 4);
        outer.add_css_class("row");
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        line.append(&lamp_widget(e.lamp.clone()));
        let who = widgets::label(&e.who, &["who"]);
        who.set_width_chars(13);
        who.set_max_width_chars(13);
        who.set_ellipsize(gtk::pango::EllipsizeMode::End);
        line.append(&who);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 0);
        text.set_hexpand(true);
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let what = widgets::label(&e.what, &["what"]);
        what.set_ellipsize(gtk::pango::EllipsizeMode::End);
        top.append(&what);
        if let Some((t, k)) = &e.chip {
            let c = widgets::label(t, &["badge"]);
            c.add_css_class(tone(k));
            top.append(&c);
        }
        text.append(&top);
        let sub = widgets::label(&e.sub, &["dim"]);
        sub.set_ellipsize(gtk::pango::EllipsizeMode::End);
        text.append(&sub);
        line.append(&text);
        let when = widgets::label(&e.when, &["dim"]);
        when.set_valign(gtk::Align::Start);
        line.append(&when);
        outer.append(&line);
        let more_slot = gtk::Box::new(gtk::Orientation::Vertical, 4);
        more_slot.set_margin_start(24);
        let is_open = self.expanded.borrow().contains(&e.key());
        let more_built = Cell::new(is_open);
        if is_open {
            self.fill_more(&more_slot, e);
        }
        more_slot.set_visible(is_open);
        outer.append(&more_slot);
        let click = gtk::GestureClick::new();
        let w = Rc::downgrade(self);
        let key = e.key();
        click.connect_released(move |g, _, x, y| {
            if let Some(v) = w.upgrade().filter(|_| g.widget().is_some_and(|w| w.contains(x, y))) {
                *v.selected.borrow_mut() = Some(key.clone());
                v.toggle_selected();
            }
        });
        line.add_controller(click);
        EpisodeRow { root: outer, more_slot, more_built, key: e.key(), ep: e.clone() }
    }

    pub fn toggle_selected(self: &Rc<Self>) {
        let pos = self.pos();
        let Some(key) = self.rows.borrow().get(pos).map(|r| r.ep.key()) else { return };
        let open = {
            let mut ex = self.expanded.borrow_mut();
            if ex.remove(&key) {
                false
            } else {
                ex.insert(key.clone());
                true
            }
        };
        *self.selected.borrow_mut() = Some(key);
        let need_build = {
            let rows = self.rows.borrow();
            rows.get(pos).map(|r| (r.more_slot.clone(), r.more_built.get(), r.ep.clone()))
        };
        if let Some((slot, built, ep)) = need_build {
            if open && !built {
                self.fill_more(&slot, &ep);
                if let Some(r) = self.rows.borrow().get(pos) {
                    r.more_built.set(true);
                }
            }
            slot.set_visible(open);
        }
        self.highlight();
        let w = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(v) = w.upgrade() {
                v.reveal_selected();
            }
        });
    }

    /// The selected episode's place; the first when there is none.
    fn pos(&self) -> usize {
        let sel = self.selected.borrow();
        self.rows.borrow().iter().position(|r| Some(r.key.as_str()) == sel.as_deref()).unwrap_or(0)
    }

    pub fn move_sel(&self, d: i32) {
        let n = self.rows.borrow().len() as i32;
        if n == 0 {
            return;
        }
        let i = (self.pos() as i32 + d).clamp(0, n - 1) as usize;
        let key = self.rows.borrow()[i].key.clone();
        *self.selected.borrow_mut() = Some(key);
        self.highlight();
        self.reveal_selected();
    }

    fn reveal_selected(&self) {
        if let Some(row) = self.rows.borrow().get(self.pos()) {
            crate::board::reveal(&self.feed_scroller, &row.root, &self.feed);
        }
    }

    fn highlight(&self) {
        let pos = self.pos();
        let rows = self.rows.borrow();
        let prev = self.sel_idx.replace((!rows.is_empty()).then_some(pos));
        if prev == Some(pos) && !rows.is_empty() {
            return;
        }
        if let Some(p) = prev.and_then(|i| rows.get(i)) {
            p.root.remove_css_class("selected");
        }
        if let Some(cur) = rows.get(pos) {
            cur.root.add_css_class("selected");
        }
    }

    pub fn selected_task(&self) -> Option<String> {
        self.rows.borrow().get(self.pos()).map(|r| r.ep.task.clone())
    }

    pub fn reset_scroll(&self) {
        self.feed_scroller.vadjustment().set_value(0.0);
    }

    // ------------------------------------------------------------- strip

    fn strip_runs(&self) -> std::cell::Ref<'_, [RunRecord]> {
        std::cell::Ref::map(self.strip_cache.borrow(), Vec::as_slice)
    }

    pub fn open_strip(self: &Rc<Self>, task: &str) {
        *self.strip_task.borrow_mut() = Some(task.to_string());
        self.rebuild_strip_cache();
        self.render_strip_head();
        self.select_run(self.strip_runs().len().checked_sub(1));
    }

    /// What is said over a task's runs: its name, how many, and how the last
    /// one went.
    fn render_strip_head(&self) {
        let Some(task) = self.strip_task.borrow().clone() else { return };
        let (len, label_text, days, lamp, spoken) = {
            let runs = self.strip_runs();
            let label_text = runs.last().map(|r| r.label.clone()).unwrap_or_else(|| task.to_string());
            let days = runs.first().map(|r| ((runs.last().unwrap().ended - r.started) / 86400.0).ceil().max(1.0) as u32).unwrap_or(0);
            let lamp = match runs.last().map(|r| r.outcome) {
                Some(Outcome::Failed) => Lamp::Stop,
                Some(_) => Lamp::Go,
                None => Lamp::Frost,
            };
            let marks: Vec<String> = runs.iter().map(|r| r.mark().to_string()).collect();
            let spoken = format!("{label_text}: {}", yard_core::history::marks_spoken(&marks));
            (runs.len(), label_text, days, lamp, spoken)
        };
        self.strip_title.set_text(&label_text);
        self.strip_sub.set_text(&format!("{len} runs over {days} day{}", if days == 1 { "" } else { "s" }));
        widgets::clear(&self.strip_lamp);
        self.strip_lamp.append(&lamp_widget(lamp));
        self.strip_area.update_property(&[gtk::accessible::Property::Label(&spoken)]);
        let callout = self
            .data
            .borrow()
            .as_ref()
            .and_then(|d| {
                d.days
                    .iter()
                    .flat_map(|day| day.episodes.iter())
                    .find(|e| e.task == task && e.chip.as_ref().is_some_and(|(_, k)| k == "warn" || k == "bad"))
                    .map(|e| format!("▲ {} · {}", e.chip.as_ref().unwrap().0, e.when))
            })
            .unwrap_or_default();
        self.strip_callout.set_text(&callout);
    }

    pub fn step_run(self: &Rc<Self>, d: i32) {
        let n = self.strip_runs().len() as i32;
        if n == 0 {
            return;
        }
        let cur = self.strip_pos().map(|s| s as i32).unwrap_or(n - 1);
        self.select_run(Some((cur + d).clamp(0, n - 1) as usize));
    }

    /// Where the selected run is among the strip's bars.
    fn strip_pos(&self) -> Option<usize> {
        let run = self.strip_sel.get()?;
        self.strip_runs().iter().position(|r| r.run == run)
    }

    pub fn selected_run(&self) -> Option<RunRecord> {
        let run = self.strip_sel.get()?;
        self.strip_runs().iter().find(|r| r.run == run).cloned()
    }

    fn select_run(self: &Rc<Self>, i: Option<usize>) {
        self.strip_sel.set(i.and_then(|i| self.strip_runs().get(i).map(|r| r.run)));
        self.strip_area.queue_draw();
        self.render_card();
    }

    fn draw_strip(&self, area: &gtk::DrawingArea, cr: &cairo::Context, w: f64, h: f64) {
        let ink = Ink::of(area);
        let runs = self.strip_runs();
        let (left, right, top, base) = (34.0, 10.0, 8.0, h - 22.0);
        if runs.is_empty() {
            return;
        }
        let max = runs.iter().map(|r| r.work_secs()).fold(60.0f64, f64::max) * 1.15;
        let y = |s: f64| base - (s / max) * (base - top);
        // Grid lines on whole minutes.
        let step_min = ((max / 60.0) / 3.0).ceil().max(1.0);
        cr.set_line_width(1.0);
        let mut m = step_min;
        while m * 60.0 < max {
            cr.set_source_rgba(ink.bright.0, ink.bright.1, ink.bright.2, 0.06);
            cr.move_to(left, y(m * 60.0).round() + 0.5);
            cr.line_to(w - right, y(m * 60.0).round() + 0.5);
            let _ = cr.stroke();
            cr.set_source_rgb(ink.dim.0, ink.dim.1, ink.dim.2);
            cr.set_font_size(10.0);
            cr.move_to(2.0, y(m * 60.0) + 3.0);
            let _ = cr.show_text(&format!("{m}m"));
            m += step_min;
        }
        // The usual time: the middle half of passing runs.
        let mut ok: Vec<f64> = runs.iter().filter(|r| r.outcome == Outcome::Ok).map(|r| r.work_secs()).collect();
        ok.sort_by(|a, b| a.partial_cmp(b).unwrap());
        if ok.len() >= 4 {
            let (lo, hi) = (ok[ok.len() / 4], ok[ok.len() * 3 / 4]);
            cr.set_source_rgba(ink.frost.0, ink.frost.1, ink.frost.2, 0.12);
            cr.rectangle(left, y(hi), w - left - right, (y(lo) - y(hi)).max(2.0));
            let _ = cr.fill();
        }
        let step = (w - left - right) / runs.len() as f64;
        let mut last_day = String::new();
        for (i, r) in runs.iter().enumerate() {
            let x = left + i as f64 * step;
            let day = day_name(r.ended);
            if day != last_day {
                cr.set_source_rgba(ink.bright.0, ink.bright.1, ink.bright.2, 0.07);
                cr.move_to(x.round() - 0.5, top);
                cr.line_to(x.round() - 0.5, base + 4.0);
                let _ = cr.stroke();
                cr.set_source_rgb(ink.dim.0, ink.dim.1, ink.dim.2);
                cr.move_to(x + 2.0, base + 16.0);
                let _ = cr.show_text(&day);
                last_day = day;
            }
            let c = mark_color(&ink, r.mark());
            cr.set_source_rgb(c.0, c.1, c.2);
            let bw = (step * 0.64).max(2.0);
            crate::tile::rounded(cr, x + (step - bw) / 2.0, y(r.work_secs()), bw, base - y(r.work_secs()), 2.0);
            let _ = cr.fill();
            // Not by color alone: a cross over a failure, a dot over a retry.
            let (mx, my) = (x + step / 2.0, (y(r.work_secs()) - 6.0).max(top));
            match r.mark() {
                "stop" => cross(cr, mx, my, 2.2, ink.stop, 1.6),
                "retry" => {
                    cr.arc(mx, my, 2.0, 0.0, 2.0 * PI);
                    let _ = cr.fill();
                }
                _ => {}
            }
        }
        cr.set_source_rgba(ink.bright.0, ink.bright.1, ink.bright.2, 0.18);
        cr.move_to(left, base + 0.5);
        cr.line_to(w - right, base + 0.5);
        let _ = cr.stroke();
        if let Some(i) = self.strip_pos() {
            cr.set_source_rgb(ink.frost.0, ink.frost.1, ink.frost.2);
            cr.set_line_width(1.5);
            crate::tile::rounded(cr, left + i as f64 * step, top - 2.0, step, base - top + 4.0, 3.0);
            let _ = cr.stroke();
        }
    }

    fn render_card(self: &Rc<Self>) {
        // Cancel any in-flight thumbnail decode from the previously selected run.
        self.shot_gen.set(self.shot_gen.get().wrapping_add(1));
        widgets::clear(&self.card);
        let Some(r) = self.selected_run() else {
            self.card.append(&widgets::label("No runs yet.", &["dim"]));
            return;
        };
        let runs = self.strip_runs();
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        let lamp = match (r.outcome, r.retried()) {
            (Outcome::Failed, _) => Lamp::Stop,
            (_, true) => Lamp::Caution,
            (Outcome::Stopped, _) => Lamp::Frost,
            _ => Lamp::Go,
        };
        top.append(&lamp_widget(lamp));
        top.append(&widgets::label(&format!("{} · run {}", r.label, r.run % 100_000), &["who"]));
        let when = widgets::label(&format!("{} {}", day_name(r.ended), yard_core::history::clock_time(r.started)), &["dim"]);
        when.set_hexpand(true);
        top.append(&when);
        let (txt, kind) = match r.outcome {
            Outcome::Ok => (format!("ok in {}", duration(r.work_secs())), "go"),
            Outcome::Failed => (format!("failed after {}", duration(r.work_secs())), "stop"),
            Outcome::Stopped | Outcome::Missed => (format!("ran {}, stopped", duration(r.run_secs.max(r.ended - r.started))), "caution"),
        };
        let chip = widgets::label(&txt, &["badge"]);
        chip.add_css_class(kind);
        top.append(&chip);
        self.card.append(&top);

        // Where the time went.
        let steps = r.steps.clone();
        if !steps.is_empty() {
            let bar = gtk::DrawingArea::new();
            bar.set_content_height(22);
            bar.set_hexpand(true);
            let failed = r.outcome == Outcome::Failed;
            bar.set_draw_func(move |area, cr, w, h| {
                let ink = Ink::of(area);
                let total: f64 = steps.iter().map(|s| s.secs.max(0.5)).sum();
                let mut x = 0.0;
                let mix_fv = palette::mix(
                    ((ink.frost.0 * 255.0).round() as u8, (ink.frost.1 * 255.0).round() as u8, (ink.frost.2 * 255.0).round() as u8),
                    ((ink.violet.0 * 255.0).round() as u8, (ink.violet.1 * 255.0).round() as u8, (ink.violet.2 * 255.0).round() as u8),
                    0.5,
                );
                let palette = [ink.frost, ink.go, ink.violet, unit(mix_fv)];
                let n = steps.len();
                for (i, s) in steps.iter().enumerate() {
                    let sw = (s.secs.max(0.5) / total) * (w as f64 - 2.0 * (n as f64 - 1.0));
                    let c = if failed && i == n - 1 {
                        ink.stop
                    } else if s.attempts > 1 {
                        ink.caution
                    } else {
                        palette[i % palette.len()]
                    };
                    cr.set_source_rgb(c.0, c.1, c.2);
                    crate::tile::rounded(cr, x, 0.0, sw, h as f64, 5.0);
                    let _ = cr.fill();
                    let text = if s.attempts > 1 {
                        format!("{} (try {}) {}", s.name, s.attempts, duration(s.secs))
                    } else {
                        format!("{} {}", s.name, duration(s.secs))
                    };
                    cr.set_source_rgb(ink.ink.0, ink.ink.1, ink.ink.2);
                    cr.set_font_size(11.0);
                    if let Ok(ext) = cr.text_extents(&text) {
                        if ext.width() + 12.0 < sw {
                            cr.move_to(x + 7.0, h as f64 / 2.0 + 4.0);
                            let _ = cr.show_text(&text);
                        }
                    }
                    x += sw + 2.0;
                }
            });
            self.card.append(&bar);
        }
        if let Some(e) = &r.error {
            let l = widgets::label(&e.text, &["hist-err"]);
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            self.card.append(&l);
        }

        // Three facts.
        let usual = {
            let mut v: Vec<f64> = runs.iter().filter(|x| x.outcome == Outcome::Ok && x.run != r.run).map(|x| x.work_secs()).collect();
            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
            v.get(v.len() / 2).copied()
        };
        let pace = match (r.outcome, usual) {
            (Outcome::Ok, Some(u)) if u > 1.0 => {
                let g = r.work_secs() / u - 1.0;
                if g.abs() < 0.1 {
                    ("usual pace".to_string(), format!("usual is {}", duration(u)))
                } else {
                    (format!("{}{:.0}% vs usual", if g > 0.0 { "+" } else { "" }, g * 100.0), format!("usual is {}", duration(u)))
                }
            }
            (Outcome::Failed, _) => {
                let last_green = runs.iter().rev().filter(|x| x.ended < r.ended).find(|x| x.outcome == Outcome::Ok);
                match last_green.and_then(|g| g.git.as_ref()) {
                    Some(g) => ("first red after".to_string(), format!("{} on {}", &g.sha[..g.sha.len().min(7)], g.branch)),
                    None => ("failed".to_string(), r.message.clone().unwrap_or_default()),
                }
            }
            _ => ("".to_string(), String::new()),
        };
        let mem = match (r.peak_mem, r.mem_cap) {
            (Some(p), Some(c)) => (format!("{} peak", human(p)), format!("of the {} cap", r.cap_words(c))),
            (Some(p), None) => (format!("{} peak", human(p)), "no cap".to_string()),
            _ => ("".to_string(), String::new()),
        };
        let queue = match r.trigger {
            Trigger::Schedule if r.queued_secs >= 1.0 => {
                ("scheduled".to_string(), format!("queued {}", yard_core::model::clock(r.queued_secs)))
            }
            Trigger::Schedule => ("scheduled".to_string(), "started on its own".to_string()),
            Trigger::Timer => ("timer".to_string(), "run by systemd".to_string()),
            Trigger::Mark => ("marked".to_string(), "done outside switchyard".to_string()),
            Trigger::Manual => (format!("queued {}", yard_core::model::clock(r.queued_secs)), "on the main line".to_string()),
        };
        let git = r
            .git
            .as_ref()
            .map(|g| {
                (
                    g.sha[..g.sha.len().min(7)].to_string(),
                    if g.dirty > 0 { format!("{} · {} dirty", g.branch, g.dirty) } else { g.branch.clone() },
                )
            })
            .unwrap_or_default();
        let facts = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        facts.set_homogeneous(true);
        for (b, k) in [pace, mem, queue, git] {
            if b.is_empty() {
                continue;
            }
            let f = gtk::Box::new(gtk::Orientation::Vertical, 0);
            f.add_css_class("hist-fact");
            let l = widgets::label(&b, &["b"]);
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let s = widgets::label(&k, &["dim"]);
            s.set_ellipsize(gtk::pango::EllipsizeMode::End);
            f.append(&l);
            f.append(&s);
            facts.append(&f);
        }
        self.card.append(&facts);

        if let Some(shot) = &r.shot {
            let full = Path::new(&shot.path).to_path_buf();
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            let thumb_slot = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            row.append(&thumb_slot);
            let text = gtk::Box::new(gtk::Orientation::Vertical, 2);
            text.set_hexpand(true);
            text.set_valign(gtk::Align::Center);
            let title_text = shot.id.map(|id| format!("lineside #{id}")).unwrap_or_else(|| "run shot".into());
            let title = widgets::label(&title_text, &["b"]);
            title.set_xalign(0.0);
            let name = full.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| yard_core::paths::tilde(&full));
            let sub = widgets::label(&name, &["dim"]);
            sub.set_xalign(0.0);
            sub.set_ellipsize(gtk::pango::EllipsizeMode::End);
            text.append(&title);
            text.append(&sub);
            row.append(&text);
            let btn = gtk::Button::new();
            btn.set_child(Some(&row));
            btn.set_focusable(false);
            btn.set_cursor_from_name(Some("pointer"));
            btn.add_css_class("hist-shot");
            btn.set_tooltip_text(Some(&yard_core::paths::tilde(&full)));
            btn.update_property(&[gtk::accessible::Property::Label(&format!("open shot {title_text}"))]);
            let w = Rc::downgrade(self);
            let r = r.clone();
            btn.connect_clicked(move |_| {
                if let Some(v) = w.upgrade() {
                    v.act(Action::OpenShot(r.clone()));
                }
            });
            self.card.append(&btn);
            // Load thumbnail bytes off the GTK main thread.
            let gen = self.shot_gen.get().wrapping_add(1);
            self.shot_gen.set(gen);
            let shot_c = shot.clone();
            let (tx, rx) = async_channel::bounded::<(bool, Option<Vec<u8>>)>(1);
            std::thread::spawn(move || {
                let exists = Path::new(&shot_c.path).is_file();
                let bytes = shot_preview_path(&shot_c).and_then(|p| std::fs::read(p).ok());
                let _ = tx.send_blocking((exists, bytes));
            });
            let w = Rc::downgrade(self);
            glib::spawn_future_local(async move {
                let Ok((exists, bytes)) = rx.recv().await else { return };
                let Some(v) = w.upgrade() else { return };
                if v.shot_gen.get() != gen {
                    return;
                }
                if !exists {
                    sub.set_text(&format!("{name} (missing)"));
                }
                if let Some(bytes) = bytes {
                    let gbytes = glib::Bytes::from_owned(bytes);
                    if let Ok(tex) = gtk::gdk::Texture::from_bytes(&gbytes) {
                        let pic = gtk::Picture::for_paintable(&tex);
                        pic.set_content_fit(gtk::ContentFit::Cover);
                        pic.set_can_shrink(true);
                        pic.set_size_request(112, 63);
                        pic.add_css_class("hist-shot-thumb");
                        thumb_slot.append(&pic);
                    }
                }
            });
        }

        let btns = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        btns.add_css_class("actions");
        let mk = |text: &str, primary: bool, a: fn(RunRecord) -> Action| {
            let b = gtk::Button::with_label(text);
            b.set_focusable(false);
            crate::board::name_key_button(&b, text);
            if primary {
                b.add_css_class("primary");
            }
            let w = Rc::downgrade(self);
            let r = r.clone();
            b.connect_clicked(move |_| {
                if let Some(v) = w.upgrade() {
                    v.act(a(r.clone()));
                }
            });
            b
        };
        if r.error.is_some() {
            btns.append(&mk("y  copy error", true, Action::CopyError));
        } else {
            btns.append(&mk("r  replay", true, Action::Replay));
        }
        if r.log.is_some() {
            btns.append(&mk("l  open this run's log", false, Action::OpenLog));
        }
        if r.shot.is_some() {
            btns.append(&mk("s  open shot", false, Action::OpenShot));
        }
        if r.error.is_some() {
            btns.append(&mk("r  replay", false, Action::Replay));
        }
        self.card.append(&btns);
    }
}

fn shot_preview_path(shot: &RunShot) -> Option<PathBuf> {
    if let Some(id) = shot.id {
        let cache = std::env::var_os("XDG_CACHE_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| yard_core::paths::home().join(".cache"));
        let thumb = cache.join("lineside").join("thumbs").join(format!("{id}.png"));
        if thumb.is_file() {
            return Some(thumb);
        }
    }
    let full = Path::new(&shot.path);
    full.is_file().then(|| full.to_path_buf())
}

fn day_name(t: f64) -> String {
    yard_core::history::short_day(t, crate::board::now_corrected())
}
