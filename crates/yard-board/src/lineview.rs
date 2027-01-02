//! The main line strip: a header with the line's memory and how long until
//! it clears, then one of two views. The train (the default) is a row of
//! cars, the job on the line first and each waiting job after it. The
//! timeline draws the last hour of heavy runs and the projected queue. A
//! two-way switch in the header (or ctrl+l) flips between them. With places
//! configured, the train is depots and the timeline one track per place
//! (`depotview`). On the Overview it is full: always shown, the train and
//! the timeline together, with no switch.

use bar_anchor::look::Ink;
use bar_anchor::widgets::{self, set_status, Status};
use gtk::cairo;
use gtk::prelude::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use yard_core::line::{self, Car, Plan, Row, RowKind, TrackTarget};
use yard_core::model::{clock, Snapshot};
use yard_core::size::human;

const ROW_H: f64 = 16.0;
const AXIS_H: f64 = 16.0;
const LABEL_W: f64 = 230.0;
const RIGHT_PAD: f64 = 44.0;

/// The widest title that has to fit.
const MAIN_LINE: &str = "Main line idle";

pub(crate) type OpenFn = Rc<RefCell<Option<Box<dyn Fn(String)>>>>;

struct CarW {
    root: gtk::Box,
    what: gtk::Label,
    sub: gtk::Label,
    left: gtk::Label,
    right: gtk::Label,
    bar: gtk::LevelBar,
    last: RefCell<(String, String, String, String, bool, String, Option<i64>)>,
}

pub struct LineView {
    pub root: gtk::Overlay,
    strip: gtk::Box,
    lamp: gtk::Label,
    label: gtk::Label,
    gauge: gtk::LevelBar,
    text: gtk::Label,
    seg: gtk::Box,
    train_btn: gtk::Button,
    tl_btn: gtk::Button,
    cars_scroll: gtk::ScrolledWindow,
    cars: gtk::Box,
    depots: crate::depotview::Depots,
    /// The train is depots: places are configured.
    has_depots: Cell<bool>,
    notice: gtk::Label,
    legend: gtk::Label,
    car_ws: RefCell<Vec<CarW>>,
    car_key: RefCell<Vec<(String, Option<usize>)>>,
    timeline: gtk::Box,
    stats: gtk::Label,
    chart: gtk::DrawingArea,
    hover_tip: gtk::Label,
    hover_pos: Rc<Cell<Option<(f64, f64)>>>,
    hover_target: Rc<Cell<Option<TrackTarget>>>,
    hover_anchor: Rc<Cell<Option<(f64, f64, f64)>>>,
    plan: Rc<RefCell<Plan>>,
    detail: Cell<bool>,
    /// Nothing on the line: the train has no cars to show.
    idle: Cell<bool>,
    /// The timeline has rows or tracks to draw.
    has_timeline: Cell<bool>,
    /// The Overview's: shown idle or not, train and timeline at once.
    full: Cell<bool>,
    /// Minute bucket of the last idle render, to skip redundant 500ms ticks.
    last_idle_minute: Cell<Option<i64>>,
    last_head_key: RefCell<(String, String, bool, i64, bool)>,
    last_tl_key: RefCell<(String, String, String, i32)>,
    tl_dirty: Cell<bool>,
    on_open: OpenFn,
}

impl LineView {
    pub fn new() -> Rc<LineView> {
        let strip = gtk::Box::new(gtk::Orientation::Vertical, 8);
        strip.add_css_class("strip");
        strip.add_css_class("mainline");

        let head = gtk::Box::new(gtk::Orientation::Horizontal, 9);
        let lamp = gtk::Label::new(Some("●"));
        lamp.add_css_class("lamp");
        lamp.add_css_class("caution");
        // The stats give way first: the title keeps "Main line idle".
        let title = widgets::label("", &[]);
        title.set_ellipsize(gtk::pango::EllipsizeMode::End);
        title.set_width_chars(MAIN_LINE.len() as i32);
        title.set_hexpand(true);
        let gauge = widgets::meter(0.0, false);
        gauge.add_css_class("caution");
        gauge.set_size_request(90, -1);
        gauge.set_visible(false);
        let text = widgets::label("", &["dim"]);
        text.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let seg = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        seg.add_css_class("seg");
        seg.set_valign(gtk::Align::Center);
        let train_btn = gtk::Button::with_label("Train");
        let tl_btn = gtk::Button::with_label("Timeline");
        for b in [&train_btn, &tl_btn] {
            b.set_focusable(false);
            b.set_tooltip_text(Some("ctrl+l switches the main line view"));
            b.update_property(&[gtk::accessible::Property::KeyShortcuts("Control+L")]);
            seg.append(b);
        }
        head.append(&lamp);
        head.append(&title);
        head.append(&gauge);
        head.append(&text);
        head.append(&seg);

        let cars = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        let cars_scroll = gtk::ScrolledWindow::new();
        cars_scroll.set_child(Some(&cars));
        cars_scroll.set_vscrollbar_policy(gtk::PolicyType::Never);
        cars_scroll.set_hscrollbar_policy(gtk::PolicyType::Automatic);
        cars_scroll.set_propagate_natural_height(true);

        let timeline = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let stats = widgets::label("", &["dim"]);
        stats.add_css_class("line-stats");
        let chart = gtk::DrawingArea::new();
        chart.set_hexpand(true);
        let hover_tip = widgets::label("", &["bar-tip"]);
        hover_tip.set_can_target(false);
        hover_tip.set_focusable(false);
        hover_tip.set_visible(false);
        hover_tip.set_halign(gtk::Align::Start);
        hover_tip.set_valign(gtk::Align::Start);
        hover_tip.set_xalign(0.0);
        hover_tip.set_wrap(true);
        hover_tip.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        hover_tip.set_max_width_chars(56);
        let legend = widgets::label(&rows_legend(), &["dim", "line-legend"]);
        let notice = widgets::label("", &["line-notice"]);
        notice.set_wrap(true);
        notice.set_visible(false);
        timeline.append(&notice);
        timeline.append(&stats);
        timeline.append(&chart);
        timeline.append(&legend);
        timeline.set_visible(false);

        strip.append(&head);
        let on_open: OpenFn = Rc::new(RefCell::new(None));
        let depots = crate::depotview::Depots::new(on_open.clone());
        depots.root.set_visible(false);
        strip.append(&cars_scroll);
        strip.append(&depots.root);
        strip.append(&timeline);

        let root = gtk::Overlay::new();
        root.set_visible(false);
        root.set_child(Some(&strip));
        root.add_overlay(&hover_tip);
        root.set_measure_overlay(&hover_tip, false);
        root.set_clip_overlay(&hover_tip, false);

        let v = Rc::new(LineView {
            root,
            strip,
            lamp,
            label: title,
            gauge,
            text,
            seg,
            train_btn,
            tl_btn,
            cars_scroll,
            cars,
            depots,
            has_depots: Cell::new(false),
            notice,
            legend,
            car_ws: RefCell::new(vec![]),
            car_key: RefCell::new(vec![]),
            timeline,
            stats,
            chart,
            hover_tip,
            hover_pos: Rc::new(Cell::new(None)),
            hover_target: Rc::new(Cell::new(None)),
            hover_anchor: Rc::new(Cell::new(None)),
            plan: Rc::new(RefCell::new(Plan::default())),
            detail: Cell::new(false),
            idle: Cell::new(false),
            has_timeline: Cell::new(false),
            full: Cell::new(false),
            last_idle_minute: Cell::new(None),
            last_head_key: RefCell::new((String::new(), String::new(), false, -1, false)),
            last_tl_key: RefCell::new((String::new(), String::new(), String::new(), -1)),
            tl_dirty: Cell::new(true),
            on_open,
        });
        v.wire();
        v.show_view();
        v
    }

    fn wire(self: &Rc<Self>) {
        let w = Rc::downgrade(self);
        self.depots.connect_toggle(move || {
            if let Some(v) = w.upgrade() {
                v.depots.update(&v.plan.borrow());
            }
        });
        let w = Rc::downgrade(self);
        self.train_btn.connect_clicked(move |_| {
            if let Some(v) = w.upgrade() {
                v.set_detail(false);
            }
        });
        let w = Rc::downgrade(self);
        self.tl_btn.connect_clicked(move |_| {
            if let Some(v) = w.upgrade() {
                v.set_detail(true);
            }
        });
        let plan = self.plan.clone();
        let hover_target = self.hover_target.clone();
        self.chart.set_draw_func(move |area, cr, w, h| {
            let ink = Ink::of(area);
            let p = plan.borrow();
            if p.tracks.is_empty() {
                draw_chart(&p, cr, w as f64, h as f64, &ink)
            } else {
                crate::depotview::draw(&p, cr, w as f64, hover_target.get(), &ink)
            }
        });
        let motion = gtk::EventControllerMotion::new();
        let w = Rc::downgrade(self);
        motion.connect_enter(move |_, x, y| {
            if let Some(v) = w.upgrade() {
                v.hover_pos.set(Some((x, y)));
                v.update_hover();
            }
        });
        let w = Rc::downgrade(self);
        motion.connect_motion(move |_, x, y| {
            if let Some(v) = w.upgrade() {
                v.hover_pos.set(Some((x, y)));
                v.update_hover();
            }
        });
        let w = Rc::downgrade(self);
        motion.connect_leave(move |_| {
            if let Some(v) = w.upgrade() {
                v.clear_hover();
            }
        });
        self.chart.add_controller(motion);
        let tip = self.hover_tip.clone();
        let chart = self.chart.clone();
        let anchor = self.hover_anchor.clone();
        self.root.connect_get_child_position(move |overlay, widget| {
            if widget != &tip {
                return None;
            }
            let (cx, bar_top, bar_bot) = anchor.get()?;
            let pt_top = chart.compute_point(overlay, &gtk::graphene::Point::new(cx as f32, bar_top as f32))?;
            let pt_bot = chart.compute_point(overlay, &gtk::graphene::Point::new(cx as f32, bar_bot as f32))?;
            let ov_w = overlay.width();
            let ov_h = overlay.height();
            let (min_w, nat_w, _, _) = tip.measure(gtk::Orientation::Horizontal, -1);
            let tip_w = nat_w.min((ov_w - 8).max(min_w)).max(min_w).max(1);
            let (min_h, nat_h, _, _) = tip.measure(gtk::Orientation::Vertical, tip_w);
            let tip_h = nat_h.max(min_h).max(1);
            let tx = (pt_top.x().round() as i32 - tip_w / 2).clamp(4, (ov_w - tip_w - 4).max(4));
            let above = pt_top.y().round() as i32 - tip_h - 8;
            let below = pt_bot.y().round() as i32 + 8;
            let ty = if above >= 2 {
                above
            } else if below + tip_h <= ov_h - 2 {
                below
            } else {
                above.max(2)
            };
            Some(gtk::gdk::Rectangle::new(tx, ty, tip_w, tip_h))
        });
        let click = gtk::GestureClick::new();
        let plan = self.plan.clone();
        let open = self.on_open.clone();
        click.connect_released(move |g, _, x, y| {
            let p = plan.borrow();
            let id = if p.tracks.is_empty() {
                row_at(&p, y).map(|r| r.id.clone())
            } else {
                let w = g.widget().map(|w| w.width() as f64).unwrap_or(0.0);
                crate::depotview::hit_at(&p, w, x, y).and_then(|h| h.task_id)
            };
            drop(p);
            if let (Some(id), Some(f)) = (id, open.borrow().as_ref()) {
                f(id);
            }
        });
        self.chart.add_controller(click);
    }

    fn update_hover(&self) {
        let Some((x, y)) = self.hover_pos.get() else {
            self.hide_hover();
            return;
        };
        let p = self.plan.borrow();
        let hit = if p.tracks.is_empty() {
            row_at(&p, y).map(|r| {
                let row_idx = ((y - AXIS_H) / ROW_H).floor();
                let top = AXIS_H + row_idx * ROW_H;
                (None, true, row_detail(r), (x, top, top + ROW_H))
            })
        } else {
            crate::depotview::hit_at(&p, self.chart.width() as f64, x, y).map(|h| {
                let (top, bot) = crate::depotview::target_y(&p, h.target).unwrap_or((y, y));
                (Some(h.target), h.task_id.is_some(), h.detail, (x, top, bot))
            })
        };
        drop(p);
        let Some((target, clickable, text, anchor)) = hit else {
            self.hide_hover();
            return;
        };
        let prev_target = self.hover_target.replace(target);
        let prev_anchor = self.hover_anchor.replace(Some(anchor));
        if self.hover_tip.text().as_str() != text {
            self.hover_tip.set_text(&text);
        }
        if !self.hover_tip.get_visible() {
            self.hover_tip.set_visible(true);
        }
        if prev_anchor != Some(anchor) || prev_target != target {
            self.root.queue_allocate();
        }
        self.chart.set_cursor_from_name(clickable.then_some("pointer"));
        if prev_target != target {
            self.chart.queue_draw();
        }
    }

    fn hide_hover(&self) {
        let prev_target = self.hover_target.replace(None);
        self.hover_anchor.set(None);
        if self.hover_tip.get_visible() {
            self.hover_tip.set_visible(false);
        }
        self.chart.set_cursor_from_name(None);
        if prev_target.is_some() {
            self.chart.queue_draw();
        }
    }

    fn clear_hover(&self) {
        self.hover_pos.set(None);
        self.hide_hover();
    }

    /// Called with a task id when a car or a timeline row is clicked.
    pub fn connect_open(&self, f: impl Fn(String) + 'static) {
        *self.on_open.borrow_mut() = Some(Box::new(f));
    }

    pub fn toggle(&self) {
        self.set_detail(!self.detail.get());
    }

    pub fn collapse_all(&self) {
        self.depots.collapse_all();
    }

    fn set_detail(&self, on: bool) {
        self.detail.set(on);
        self.show_view();
    }

    /// Whether the strip itself is marked visible, regardless of parent slot state.
    pub fn is_shown(&self) -> bool {
        self.root.get_visible()
    }

    /// The Overview's strip: both views, shown while the line is idle too.
    pub fn set_full(&self, on: bool) {
        if self.full.replace(on) != on {
            self.last_idle_minute.set(None);
            self.tl_dirty.set(true);
            self.show_view();
        }
    }

    fn show_view(&self) {
        let full = self.full.get();
        let on = self.detail.get();
        let depots = self.has_depots.get();
        let train = full || !on;
        let show_tl = if full { self.has_timeline.get() } else { on };
        self.seg.set_visible(!full);
        self.cars_scroll.set_visible(train && !self.idle.get() && !depots);
        self.depots.root.set_visible(train && depots);
        self.timeline.set_visible(show_tl);
        if !show_tl {
            self.clear_hover();
        }
        if show_tl && self.tl_dirty.replace(false) {
            let p = self.plan.borrow();
            self.flush_timeline(&p);
        }
        for (b, active) in [(&self.train_btn, !on), (&self.tl_btn, on)] {
            let pressed = if active { gtk::AccessibleTristate::True } else { gtk::AccessibleTristate::False };
            b.update_state(&[gtk::accessible::State::Pressed(pressed)]);
            if active {
                b.add_css_class("active");
            } else {
                b.remove_css_class("active");
            }
        }
    }

    /// Periodic tick update: skips rebuilding when the main line is idle and
    /// neither the minute nor strip visibility changed.
    pub fn update_tick(&self, s: &Snapshot, now: f64) {
        let should_show = self.full.get() || line::visible(&s.mainline, now);
        if !should_show {
            if self.is_shown() {
                self.clear_hover();
                self.root.set_visible(false);
            }
            return;
        }
        let minute = (now / 60.0).floor() as i64;
        if self.idle.get() && self.plan.borrow().idle() && self.is_shown() && self.last_idle_minute.get() == Some(minute) {
            return;
        }
        self.update(s, now);
    }

    pub fn update(&self, s: &Snapshot, now: f64) {
        let m = &s.mainline;
        if !self.full.get() && !line::visible(m, now) {
            self.clear_hover();
            self.root.set_visible(false);
            return;
        }
        self.root.set_visible(true);

        let plan = line::plan(m, &s.tasks, &s.places, now);
        self.last_idle_minute.set(plan.idle().then_some((now / 60.0).floor() as i64));
        let depots = !plan.depots.is_empty();
        let drawn = !plan.rows.is_empty() || !plan.tracks.is_empty();
        if plan.idle() != self.idle.get() || depots != self.has_depots.get() || drawn != self.has_timeline.get() {
            self.idle.set(plan.idle());
            self.has_depots.set(depots);
            self.has_timeline.set(drawn);
            self.show_view();
        }
        set_status(&self.lamp, if plan.idle() { Status::Idle } else { Status::Caution });
        // A strip in caution while the line works, in stop while it waits for
        // memory, and plain while it is idle.
        for (class, on) in
            [("idle", plan.idle()), ("caution", !plan.idle() && !m.waiting_memory), ("stop", !plan.idle() && m.waiting_memory)]
        {
            if on {
                self.strip.add_css_class(class);
            } else {
                self.strip.remove_css_class(class);
            }
        }
        let summary = plan.summary();
        let join = |a: String| if summary.is_empty() { a } else { format!("{a} · {summary}") };
        let head = || plan.cars.first().map(|c| c.what.clone()).unwrap_or_default();
        let (title_s, stats_s, meter_frac, gauge_tip) = if plan.idle() {
            (MAIN_LINE.to_string(), plan.idle_summary(), None, None)
        } else if m.current.is_some() {
            if depots {
                let mut parts = vec![format!("{} running", plan.running())];
                let (frac, gtip) = match m.current_mem {
                    Some(used) => {
                        parts.push(format!("here {}/{}", human(used), human(m.cap)));
                        (Some(used as f64 / m.cap.max(1) as f64), Some(format!("here memory: {} of {}", human(used), human(m.cap))))
                    }
                    None => (None, None),
                };
                if !summary.is_empty() {
                    parts.push(summary);
                }
                ("Main line".to_string(), parts.join(" · "), frac, gtip)
            } else {
                let used = m.current_mem.unwrap_or(0);
                (
                    "Main line".to_string(),
                    join(format!("{} of {}", human(used), human(m.cap))),
                    Some(used as f64 / m.cap.max(1) as f64),
                    None,
                )
            }
        } else if m.waiting_memory {
            (
                format!("Main line: {} waiting for memory", head()),
                join(format!("needs {} free, {} available", human(m.min_free), human(m.mem_available))),
                Some(1.0 - (m.mem_available as f64 / m.mem_total.max(1) as f64)),
                None,
            )
        } else {
            (format!("Main line: {} next", head()), summary, None, None)
        };
        let frac_bucket = meter_frac.map(|f| (f * 200.0).round() as i64).unwrap_or(-1);
        let head_key = (title_s, stats_s, meter_frac.is_some(), frac_bucket, plan.idle());
        {
            let mut prev = self.last_head_key.borrow_mut();
            if *prev != head_key {
                if prev.0 != head_key.0 {
                    self.label.set_text(&head_key.0);
                }
                if prev.1 != head_key.1 {
                    self.set_stats(&head_key.1);
                }
                if prev.2 != head_key.2 {
                    self.gauge.set_visible(head_key.2);
                }
                if let Some(f) = meter_frac {
                    if prev.3 != head_key.3 {
                        widgets::set_meter(&self.gauge, f, false);
                    }
                }
                *prev = head_key;
            }
        }
        self.gauge.set_tooltip_text(gauge_tip.as_deref());
        if depots {
            self.depots.update(&plan);
        } else {
            self.render_cars(&plan.cars);
        }
        let tl_visible = if self.full.get() { drawn } else { self.detail.get() };
        if tl_visible {
            self.tl_dirty.set(false);
            self.flush_timeline(&plan);
        } else {
            self.tl_dirty.set(true);
        }
        *self.plan.borrow_mut() = plan;
        if tl_visible && self.hover_pos.get().is_some() {
            self.update_hover();
        }
    }

    fn flush_timeline(&self, plan: &Plan) {
        let stats = if self.full.get() { plan.wait_stats() } else { plan.stats() };
        let notice = plan.notices.join("\n");
        let legend = if plan.tracks.is_empty() { rows_legend() } else { TRACKS_LEGEND.to_string() };
        let h =
            (if plan.tracks.is_empty() { AXIS_H + plan.rows.len() as f64 * ROW_H + 4.0 } else { crate::depotview::height(plan) }) as i32;
        let key = (stats, notice, legend, h);
        let mut prev = self.last_tl_key.borrow_mut();
        if prev.0 != key.0 {
            self.stats.set_text(&key.0);
        }
        if prev.1 != key.1 {
            self.notice.set_text(&key.1);
            self.notice.set_visible(!key.1.is_empty());
        }
        if prev.2 != key.2 {
            self.legend.set_text(&key.2);
        }
        if prev.3 != key.3 {
            self.chart.set_content_height(key.3);
        }
        *prev = key;
        self.chart.queue_draw();
    }

    fn set_stats(&self, text: &str) {
        self.text.set_text(text);
        self.text.set_tooltip_text(Some(text));
    }

    fn render_cars(&self, cars: &[Car]) {
        let key: Vec<(String, Option<usize>)> = cars.iter().map(|c| (c.id.clone(), c.place)).collect();
        if *self.car_key.borrow() != key {
            widgets::clear(&self.cars);
            let mut ws = vec![];
            for (i, c) in cars.iter().enumerate() {
                if i > 0 {
                    let coupler = gtk::Box::new(gtk::Orientation::Horizontal, 0);
                    coupler.add_css_class("coupler");
                    coupler.set_valign(gtk::Align::Center);
                    self.cars.append(&coupler);
                }
                let w = self.car_widget(c);
                self.cars.append(&w.root);
                ws.push(w);
            }
            *self.car_ws.borrow_mut() = ws;
            *self.car_key.borrow_mut() = key;
        }
        for (c, w) in cars.iter().zip(self.car_ws.borrow().iter()) {
            let sub = c.subtitle();
            let (l, r) = c.meta();
            let long = c.long_wait();
            let detail = c.detail();
            let prog = c.progress();
            let pb = prog.map(|f| (f * 200.0).round() as i64);
            let mut prev = w.last.borrow_mut();
            if prev.0 != c.what {
                w.what.set_text(&c.what);
                prev.0.clone_from(&c.what);
            }
            if prev.1 != sub {
                w.sub.set_text(&sub);
                prev.1 = sub;
            }
            if prev.2 != l {
                w.left.set_text(&l);
                prev.2 = l;
            }
            if prev.3 != r {
                w.right.set_text(&r);
                prev.3 = r;
            }
            if prev.4 != long {
                if long {
                    w.root.add_css_class("long");
                } else {
                    w.root.remove_css_class("long");
                }
                prev.4 = long;
            }
            if prev.5 != detail {
                w.root.set_tooltip_text(Some(&format!("{detail}\nclick for its log")));
                w.root.update_property(&[gtk::accessible::Property::Label(&detail)]);
                prev.5 = detail;
            }
            if prev.6 != pb {
                if prev.6.is_some() != pb.is_some() {
                    w.bar.set_visible(pb.is_some());
                }
                if let Some(f) = prog {
                    widgets::set_meter(&w.bar, f, false);
                }
                prev.6 = pb;
            }
        }
    }

    fn car_widget(&self, c: &Car) -> CarW {
        let root =
            gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(1).accessible_role(gtk::AccessibleRole::Button).build();
        root.add_css_class("car");
        if c.place.is_none() {
            root.add_css_class("engine");
        }
        root.set_cursor_from_name(Some("pointer"));
        let what = widgets::label("", &["car-what"]);
        what.set_ellipsize(gtk::pango::EllipsizeMode::End);
        what.set_max_width_chars(20);
        let sub = widgets::label("", &["dim"]);
        sub.add_css_class("car-sub");
        sub.set_ellipsize(gtk::pango::EllipsizeMode::End);
        sub.set_max_width_chars(22);
        let meta = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        meta.add_css_class("car-meta");
        let left = widgets::label("", &["waited"]);
        left.set_hexpand(true);
        let right = widgets::label("", &["dim"]);
        meta.append(&left);
        meta.append(&right);
        let bar = widgets::meter(0.0, false);
        bar.add_css_class("caution");
        bar.add_css_class("car-bar");
        bar.set_visible(false);
        root.append(&what);
        root.append(&sub);
        root.append(&meta);
        root.append(&bar);
        let click = gtk::GestureClick::new();
        let id = c.id.clone();
        let open = self.on_open.clone();
        click.connect_released(move |g, _, x, y| {
            if !g.widget().is_some_and(|w| w.contains(x, y)) {
                return;
            }
            if let Some(f) = open.borrow().as_ref() {
                f(id.clone());
            }
        });
        root.add_controller(click);
        CarW {
            root,
            what,
            sub,
            left,
            right,
            bar,
            last: RefCell::new((String::new(), String::new(), String::new(), String::new(), false, String::new(), None)),
        }
    }
}

fn rows_legend() -> String {
    format!("hatched: waiting   solid: ran   dashed: projected   ?: no clean run yet, {} guessed", line::approx(line::GUESS_SECS))
}

const TRACKS_LEGEND: &str = "solid: ran   dashed: projected   ✕ failed   red hatch: place down   hover a bar for its job";

fn row_at(p: &Plan, y: f64) -> Option<&Row> {
    if y < AXIS_H {
        return None;
    }
    p.rows.get(((y - AXIS_H) / ROW_H) as usize)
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

fn set(cr: &cairo::Context, c: (f64, f64, f64), a: f64) {
    cr.set_source_rgba(c.0, c.1, c.2, a);
}

fn draw_chart(p: &Plan, cr: &cairo::Context, w: f64, _h: f64, ink: &Ink) {
    if p.rows.is_empty() {
        return;
    }
    let (a, b) = p.span();
    let plot = (w - LABEL_W - RIGHT_PAD).max(40.0);
    let x = |t: f64| LABEL_W + (t.clamp(a, b) - a) / (b - a) * plot;
    let bottom = AXIS_H + p.rows.len() as f64 * ROW_H;
    cr.select_font_face("monospace", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
    cr.set_font_size(10.5);
    cr.set_line_width(1.0);
    for (t, l) in p.ticks() {
        let tx = x(t).round() + 0.5;
        cr.set_source_rgba(ink.bright.0, ink.bright.1, ink.bright.2, if t == 0.0 { 0.0 } else { 0.06 });
        cr.move_to(tx, AXIS_H - 2.0);
        cr.line_to(tx, bottom);
        let _ = cr.stroke();
        set(cr, if t == 0.0 { ink.caution } else { ink.dim }, 1.0);
        let width = cr.text_extents(&l).map(|e| e.width()).unwrap_or(0.0);
        cr.move_to(tx - width / 2.0, AXIS_H - 5.0);
        let _ = cr.show_text(&l);
    }
    for (i, r) in p.rows.iter().enumerate() {
        let y = AXIS_H + i as f64 * ROW_H;
        let mid = y + ROW_H / 2.0;
        // The label, right-aligned against the plot and cut to fit.
        let mut text = r.label.clone();
        if text.chars().count() > 32 {
            text = text.chars().take(31).collect::<String>() + "…";
        }
        set(cr, if r.kind == RowKind::Next { ink.dim } else { ink.fg }, 1.0);
        let width = cr.text_extents(&text).map(|e| e.width()).unwrap_or(0.0);
        cr.move_to(LABEL_W - 10.0 - width, mid + 3.5);
        let _ = cr.show_text(&text);
        // The wait: hatched from asked until it started (or until now).
        let (w0, w1) = (x(r.asked), x(r.start.min(0.0)));
        if r.waited() >= 1.0 && w1 - w0 >= 1.0 {
            let (top, ht) = (mid - 3.5, 7.0);
            set(cr, ink.caution, 0.12);
            cr.rectangle(w0, top, w1 - w0, ht);
            let _ = cr.fill();
            let _ = cr.save();
            cr.rectangle(w0, top, w1 - w0, ht);
            cr.clip();
            set(cr, ink.caution, 0.45);
            let mut sx = w0 - ht;
            while sx < w1 {
                cr.move_to(sx, top + ht);
                cr.line_to(sx + ht, top);
                sx += 4.0;
            }
            let _ = cr.stroke();
            let _ = cr.restore();
        }
        // The run itself.
        let (top, ht) = (mid - 5.0, 10.0);
        let (r0, r1) = (x(r.start), x(r.end).max(x(r.start) + 2.0));
        let solid = |cr: &cairo::Context, c, x0: f64, x1: f64| {
            set(cr, c, 1.0);
            crate::tile::rounded(cr, x0, top, (x1 - x0).max(2.0), ht, 2.0);
            let _ = cr.fill();
        };
        let dashed = |cr: &cairo::Context, c, x0: f64, x1: f64| {
            set(cr, c, 0.9);
            cr.set_dash(&[3.0, 2.0], 0.0);
            crate::tile::rounded(cr, x0 + 0.5, top + 0.5, (x1 - x0 - 1.0).max(2.0), ht - 1.0, 2.0);
            let _ = cr.stroke();
            cr.set_dash(&[], 0.0);
        };
        match r.kind {
            RowKind::Ok => solid(cr, ink.go, r0, r1),
            RowKind::Failed => {
                solid(cr, ink.stop, r0, r1);
            }
            RowKind::Stopped => solid(cr, ink.dim, r0, r1),
            RowKind::Running => {
                let now = x(0.0);
                solid(cr, ink.caution, r0, now);
                dashed(cr, ink.caution, now, r1);
            }
            RowKind::Next => dashed(cr, ink.frost, r0, r1),
        }
        if r.guessed {
            set(cr, ink.dim, 1.0);
            cr.move_to(r1 + 4.0, mid + 3.5);
            let _ = cr.show_text("?");
        }
    }
    // Now.
    let nx = x(0.0).round() + 0.5;
    set(cr, ink.caution, 0.9);
    cr.move_to(nx, AXIS_H - 2.0);
    cr.line_to(nx, bottom);
    let _ = cr.stroke();
}
