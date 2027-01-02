//! The main line with places. The train becomes depots: one card per place
//! in use and one for here, each with its jobs, a load meter and the hour's
//! runs as ticks, and a dashed row below for a job no place can take now.
//! The timeline becomes one track per place. `yard_core::line::plan` works
//! out both; this draws them.

use crate::lineview::OpenFn;
use bar_anchor::look::Ink;
use bar_anchor::widgets::{self, set_status, Status};
use gtk::cairo;
use gtk::prelude::*;
use std::cell::RefCell;
use std::collections::HashSet;
use std::rc::Rc;
use yard_core::line::{hidden_jobs_tooltip, BadgeTone, Bar, Depot, Lamp, Plan, RowKind, Stranded, Track, TrackHit, TrackTarget};
use yard_core::model::clock;

/// The timeline's left column (a track's name) and the room right of it.
pub const LABEL_W: f64 = 96.0;
pub const RIGHT_PAD: f64 = 22.0;
/// Where the tracks start, below the axis.
pub const TOP: f64 = 18.0;
/// Depots side by side before they wrap.
const COLUMNS: usize = 3;

struct JobW {
    root: gtk::Box,
    what: gtk::Label,
    right: gtk::Label,
    from: gtk::Label,
    bar: gtk::LevelBar,
}

struct DepotW {
    root: gtk::Box,
    lamp: gtk::Label,
    word: gtk::Label,
    meter: gtk::LevelBar,
    running_jobs: Vec<JobW>,
    more_running: Option<gtk::Label>,
    waiting_jobs: Vec<JobW>,
    more_waiting: Option<gtk::Label>,
    why: gtk::Label,
    why2: gtk::Label,
    ticks_box: gtk::Box,
    foot: gtk::Label,
    /// What clicking the foot opens: the failed run's task.
    foot_id: Rc<RefCell<Option<String>>>,
}

struct PlatformW {
    root: gtk::Box,
    waiting: gtk::Label,
    why: gtk::Label,
}

/// The depots and the platform below them.
pub struct Depots {
    pub root: gtk::Box,
    grid: gtk::Grid,
    platforms: gtk::Box,
    key: RefCell<Vec<String>>,
    depots: RefCell<Vec<DepotW>>,
    plats: RefCell<Vec<PlatformW>>,
    expanded: Rc<RefCell<HashSet<String>>>,
    on_toggle: Rc<RefCell<Option<Box<dyn Fn()>>>>,
    on_open: OpenFn,
}

/// Opens `id`'s log when `w` is clicked.
fn clickable(w: &impl IsA<gtk::Widget>, id: impl Fn() -> Option<String> + 'static, open: &OpenFn) {
    w.set_cursor_from_name(Some("pointer"));
    let click = gtk::GestureClick::new();
    let open = open.clone();
    click.connect_released(move |g, _, x, y| {
        if !g.widget().is_some_and(|w| w.contains(x, y)) {
            return;
        }
        if let (Some(id), Some(f)) = (id(), open.borrow().as_ref()) {
            f(id);
        }
    });
    w.add_controller(click);
}

fn toggle(w: &impl IsA<gtk::Widget>, class: &str, on: bool) {
    if on {
        w.add_css_class(class);
    } else {
        w.remove_css_class(class);
    }
}

fn lamp_status(l: Lamp) -> Status {
    match l {
        Lamp::Busy => Status::Caution,
        Lamp::Down => Status::Stop,
        Lamp::Idle => Status::Idle,
    }
}

/// What decides a depot's widgets: rebuilt when it changes, else only their
/// text is updated.
fn depot_key(d: &Depot, expanded: bool) -> String {
    let slice = d.slice(expanded);
    let run_ids: Vec<&str> = slice.running.iter().map(|j| j.id.as_str()).collect();
    let wait_ids: Vec<&str> = slice.waiting.iter().map(|j| j.id.as_str()).collect();
    let ticks: String = d
        .ticks
        .iter()
        .map(|k| match k {
            RowKind::Ok => 'o',
            RowKind::Failed => 'f',
            _ => 's',
        })
        .collect();
    let has_foot = !d.ticks.is_empty() || !d.foot().0.is_empty();
    format!(
        "{}|{}|{expanded}|{}|{}|{}|{}|{}|{has_foot}|{ticks}",
        d.name,
        d.down.is_some(),
        run_ids.join(","),
        slice.hidden_running.len(),
        wait_ids.join(","),
        slice.hidden_waiting.len(),
        d.can_collapse(),
    )
}

impl Depots {
    pub fn new(on_open: OpenFn) -> Depots {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("depots");
        let grid = gtk::Grid::new();
        grid.set_column_homogeneous(true);
        grid.set_column_spacing(8);
        grid.set_row_spacing(8);
        let platforms = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.append(&grid);
        root.append(&platforms);
        Depots {
            root,
            grid,
            platforms,
            key: RefCell::new(vec![]),
            depots: RefCell::new(vec![]),
            plats: RefCell::new(vec![]),
            expanded: Rc::new(RefCell::new(HashSet::new())),
            on_toggle: Rc::new(RefCell::new(None)),
            on_open,
        }
    }

    pub fn connect_toggle(&self, f: impl Fn() + 'static) {
        *self.on_toggle.borrow_mut() = Some(Box::new(f));
    }

    pub fn collapse_all(&self) {
        if !self.expanded.borrow().is_empty() {
            self.expanded.borrow_mut().clear();
            self.key.borrow_mut().clear();
        }
    }

    fn is_expanded(&self, name: &str) -> bool {
        self.expanded.borrow().contains(name)
    }

    pub fn update(&self, p: &Plan) {
        let depot_keys: Vec<String> = p.depots.iter().map(|d| depot_key(d, self.is_expanded(&d.name))).collect();
        let plat_keys: Vec<String> = p.stranded.iter().map(|s| format!("wait {}", s.id)).collect();
        let mut combined = depot_keys.clone();
        combined.extend(plat_keys.iter().cloned());
        if *self.key.borrow() != combined {
            let old_depots_len = self.depots.borrow().len();
            let old_plats_len = self.plats.borrow().len();
            let old_cols = old_depots_len.clamp(1, COLUMNS);
            let new_cols = p.depots.len().clamp(1, COLUMNS);
            let old_keys = self.key.borrow();
            let can_patch_depots = old_depots_len == p.depots.len()
                && old_cols == new_cols
                && old_plats_len == p.stranded.len()
                && old_keys.len() == combined.len()
                && old_keys[old_depots_len..] == plat_keys[..];
            if can_patch_depots {
                let mut ws = self.depots.borrow_mut();
                for (i, (d, new_k)) in p.depots.iter().zip(&depot_keys).enumerate() {
                    if old_keys[i] != *new_k {
                        self.grid.remove(&ws[i].root);
                        let w = self.depot_widget(d, self.is_expanded(&d.name));
                        self.grid.attach(&w.root, (i % new_cols) as i32, (i / new_cols) as i32, 1, 1);
                        ws[i] = w;
                    }
                }
            } else {
                drop(old_keys);
                self.rebuild(p);
                *self.key.borrow_mut() = combined;
                for (d, w) in p.depots.iter().zip(self.depots.borrow().iter()) {
                    fill_depot(d, w, self.is_expanded(&d.name));
                }
                for (s, w) in p.stranded.iter().zip(self.plats.borrow().iter()) {
                    w.waiting.set_text(&s.waiting());
                    w.why.set_text(&s.why);
                    w.root.set_tooltip_text(Some(&s.detail));
                }
                return;
            }
            drop(old_keys);
            *self.key.borrow_mut() = combined;
        }
        for (d, w) in p.depots.iter().zip(self.depots.borrow().iter()) {
            fill_depot(d, w, self.is_expanded(&d.name));
        }
        for (s, w) in p.stranded.iter().zip(self.plats.borrow().iter()) {
            let waiting = s.waiting();
            if w.waiting.text().as_str() != waiting {
                w.waiting.set_text(&waiting);
            }
            if w.why.text().as_str() != s.why {
                w.why.set_text(&s.why);
            }
            if w.root.tooltip_text().as_deref() != Some(s.detail.as_str()) {
                w.root.set_tooltip_text(Some(&s.detail));
            }
        }
    }

    fn rebuild(&self, p: &Plan) {
        while let Some(c) = self.grid.first_child() {
            self.grid.remove(&c);
        }
        widgets::clear(&self.platforms);
        let cols = p.depots.len().clamp(1, COLUMNS);
        let mut ws = vec![];
        for (i, d) in p.depots.iter().enumerate() {
            let w = self.depot_widget(d, self.is_expanded(&d.name));
            self.grid.attach(&w.root, (i % cols) as i32, (i / cols) as i32, 1, 1);
            ws.push(w);
        }
        *self.depots.borrow_mut() = ws;
        let plats: Vec<PlatformW> = p.stranded.iter().map(|s| self.platform_widget(s)).collect();
        for w in &plats {
            self.platforms.append(&w.root);
        }
        *self.plats.borrow_mut() = plats;
    }

    fn toggle_label(&self, name: &str, text: &str) -> gtk::Label {
        let l = widgets::label(text, &["depot-more"]);
        l.set_xalign(0.0);
        l.set_cursor_from_name(Some("pointer"));
        l.set_accessible_role(gtk::AccessibleRole::Button);
        let click = gtk::GestureClick::new();
        let expanded = self.expanded.clone();
        let on_toggle = self.on_toggle.clone();
        let name = name.to_string();
        click.connect_released(move |g, _, x, y| {
            if !g.widget().is_some_and(|w| w.contains(x, y)) {
                return;
            }
            {
                let mut set = expanded.borrow_mut();
                if !set.remove(&name) {
                    set.insert(name.clone());
                }
            }
            if let Some(f) = on_toggle.borrow().as_ref() {
                f();
            }
        });
        l.add_controller(click);
        l
    }

    fn job_widget(&self, j: &yard_core::line::DepotJob) -> JobW {
        let jr = gtk::Box::builder().orientation(gtk::Orientation::Vertical).accessible_role(gtk::AccessibleRole::Button).build();
        jr.add_css_class("depot-job");
        toggle(&jr, "waiting", j.waiting);
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let what = widgets::label("", &["job-what"]);
        what.set_hexpand(true);
        what.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let right = widgets::label("", &["job-right"]);
        top.append(&what);
        top.append(&right);
        let from = widgets::label("", &["dim", "job-from"]);
        from.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let bar = widgets::meter(0.0, false);
        bar.add_css_class("caution");
        bar.add_css_class("job-bar");
        jr.append(&top);
        jr.append(&from);
        jr.append(&bar);
        let id = j.id.clone();
        clickable(&jr, move || Some(id.clone()), &self.on_open);
        JobW { root: jr, what, right, from, bar }
    }

    fn depot_widget(&self, d: &Depot, expanded: bool) -> DepotW {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 0);
        root.add_css_class("depot");
        let head = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        head.add_css_class("depot-head");
        let lamp = widgets::label("●", &["lamp"]);
        let name = widgets::label(&d.name, &["depot-name"]);
        name.set_hexpand(true);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let word = widgets::label("", &["depot-word"]);
        let meter = widgets::meter(0.0, false);
        meter.add_css_class("caution");
        meter.add_css_class("depot-load");
        meter.set_size_request(38, -1);
        meter.set_valign(gtk::Align::Center);
        head.append(&lamp);
        head.append(&name);
        head.append(&word);
        head.append(&meter);
        root.append(&head);
        let slice = d.slice(expanded);
        let mut running_jobs = vec![];
        for j in slice.running {
            let jw = self.job_widget(j);
            root.append(&jw.root);
            running_jobs.push(jw);
        }
        let more_running = (!slice.hidden_running.is_empty()).then(|| {
            let l = self.toggle_label(&d.name, "");
            root.append(&l);
            l
        });
        let mut waiting_jobs = vec![];
        for j in slice.waiting {
            let jw = self.job_widget(j);
            root.append(&jw.root);
            waiting_jobs.push(jw);
        }
        let more_waiting = if !slice.hidden_waiting.is_empty() {
            let l = self.toggle_label(&d.name, "");
            root.append(&l);
            Some(l)
        } else if expanded && d.can_collapse() {
            let l = self.toggle_label(&d.name, "show less");
            l.set_tooltip_text(Some("click to collapse"));
            root.append(&l);
            Some(l)
        } else {
            None
        };
        let why = widgets::label("", &["depot-why"]);
        why.set_wrap(true);
        why.set_wrap_mode(gtk::pango::WrapMode::WordChar);
        let why2 = widgets::label("", &["dim", "depot-why2"]);
        root.append(&why);
        root.append(&why2);
        let fill = gtk::Box::new(gtk::Orientation::Vertical, 0);
        fill.set_vexpand(true);
        root.append(&fill);
        let ticks_box = gtk::Box::new(gtk::Orientation::Horizontal, 2);
        ticks_box.add_css_class("depot-ticks");
        for k in &d.ticks {
            let t = gtk::Box::new(gtk::Orientation::Horizontal, 0);
            t.add_css_class("tick");
            t.set_valign(gtk::Align::Center);
            match k {
                RowKind::Failed => t.add_css_class("failed"),
                RowKind::Ok => {}
                _ => t.add_css_class("stopped"),
            }
            ticks_box.append(&t);
        }
        let foot = widgets::label("", &["depot-foot"]);
        foot.set_hexpand(true);
        foot.set_xalign(1.0);
        ticks_box.append(&foot);
        root.append(&ticks_box);
        let foot_id: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        let fid = foot_id.clone();
        clickable(&foot, move || fid.borrow().clone(), &self.on_open);
        DepotW { root, lamp, word, meter, running_jobs, more_running, waiting_jobs, more_waiting, why, why2, ticks_box, foot, foot_id }
    }

    fn platform_widget(&self, s: &Stranded) -> PlatformW {
        let root =
            gtk::Box::builder().orientation(gtk::Orientation::Horizontal).spacing(8).accessible_role(gtk::AccessibleRole::Button).build();
        root.add_css_class("platform");
        let ring = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        ring.add_css_class("ring");
        ring.set_valign(gtk::Align::Center);
        let what = widgets::label(&s.what, &["job-what"]);
        let from = widgets::label(&s.from, &["dim"]);
        let waiting = widgets::label("", &["waiting-for"]);
        let why = widgets::label("", &["dim", "platform-why"]);
        why.set_hexpand(true);
        why.set_xalign(1.0);
        why.set_ellipsize(gtk::pango::EllipsizeMode::Start);
        for w in [&what, &from, &waiting] {
            w.set_ellipsize(gtk::pango::EllipsizeMode::End);
        }
        root.append(&ring);
        root.append(&what);
        root.append(&from);
        root.append(&waiting);
        root.append(&why);
        let id = s.id.clone();
        clickable(&root, move || Some(id.clone()), &self.on_open);
        PlatformW { root, waiting, why }
    }
}

fn fill_job(j: &yard_core::line::DepotJob, jw: &JobW) {
    jw.what.set_text(&j.what);
    jw.right.set_text(&j.right);
    jw.from.set_text(&j.from);
    jw.from.set_visible(!j.from.is_empty());
    toggle(&jw.root, "long", j.long);
    toggle(&jw.root, "overrun", j.overrun);
    toggle(&jw.right, "dim", j.waiting && !j.long);
    jw.root.set_tooltip_text(Some(&j.detail));
    jw.root.update_property(&[gtk::accessible::Property::Label(&j.detail)]);
    let show_bar = !j.overrun && j.progress.is_some();
    jw.bar.set_visible(show_bar);
    if show_bar {
        widgets::set_meter(&jw.bar, j.progress.unwrap_or(0.0), false);
    }
}

fn fill_depot(d: &Depot, w: &DepotW, expanded: bool) {
    set_status(&w.lamp, lamp_status(d.lamp));
    toggle(&w.root, "busy", d.lamp == Lamp::Busy);
    toggle(&w.root, "down", d.down.is_some());
    match d.badge() {
        Some((text, tone)) => {
            w.word.set_text(&text);
            w.word.set_visible(true);
            toggle(&w.word, "stop", tone == BadgeTone::Stop);
            toggle(&w.word, "caution", tone == BadgeTone::Caution);
            toggle(&w.word, "dim", tone == BadgeTone::Dim);
        }
        None => w.word.set_visible(false),
    }
    w.meter.set_visible(d.down.is_none());
    widgets::set_meter(&w.meter, d.load, false);
    let tip = match &d.down {
        Some(down) => format!("{} down: {}\n{}", d.name, down.reason, down.when()),
        None if d.running > 0 => {
            format!("{}: {} running, {:.0}% busy", if d.here { "here" } else { d.name.as_str() }, d.running, d.load * 100.0)
        }
        None => format!("{}: {:.0}% busy", if d.here { "here" } else { d.name.as_str() }, d.load * 100.0),
    };
    w.root.set_tooltip_text(Some(&tip));
    let slice = d.slice(expanded);
    for (j, jw) in slice.running.iter().zip(w.running_jobs.iter()) {
        fill_job(j, jw);
    }
    if let Some(l) = &w.more_running {
        l.set_text(&format!("+{} running", slice.hidden_running.len()));
        l.set_tooltip_text(Some(&hidden_jobs_tooltip(slice.hidden_running, "click to expand")));
    }
    for (j, jw) in slice.waiting.iter().zip(w.waiting_jobs.iter()) {
        fill_job(j, jw);
    }
    if let Some(l) = &w.more_waiting {
        if !slice.hidden_waiting.is_empty() {
            l.set_text(&format!("+{} waiting", slice.hidden_waiting.len()));
            toggle(l, "long", slice.hidden_waiting.iter().any(|j| j.long));
            l.set_tooltip_text(Some(&hidden_jobs_tooltip(slice.hidden_waiting, "click to expand")));
        }
    }
    w.why.set_visible(d.down.is_some());
    w.why2.set_visible(d.down.is_some());
    if let Some(down) = &d.down {
        w.why.set_text(&down.reason);
        w.why2.set_text(&down.when());
    }
    let (foot, bad) = d.foot();
    w.foot.set_text(&foot);
    toggle(&w.foot, "stop", bad);
    toggle(&w.foot, "dim", !bad);
    w.foot.set_tooltip_text(d.failed.as_ref().map(|f| f.detail.as_str()));
    *w.foot_id.borrow_mut() = d.failed.as_ref().map(|f| f.id.clone());
    w.ticks_box.set_visible(!d.ticks.is_empty() || !foot.is_empty());
}

fn set(cr: &cairo::Context, c: (f64, f64, f64), a: f64) {
    cr.set_source_rgba(c.0, c.1, c.2, a);
}

/// How wide the plot is in a chart `w` wide.
fn plot_w(w: f64) -> f64 {
    (w - LABEL_W - RIGHT_PAD).max(40.0)
}

/// The timeline's x for `t` seconds from now, in a chart `w` wide.
fn xf(p: &Plan, w: f64) -> impl Fn(f64) -> f64 {
    let (a, b) = p.span();
    let plot = plot_w(w);
    move |t: f64| LABEL_W + (t.clamp(a, b) - a) / (b - a) * plot
}

/// What is under the pointer at (`x`, `y`) in a chart `w` wide.
pub fn hit_at(p: &Plan, w: f64, x: f64, y: f64) -> Option<TrackHit> {
    let (a, b) = p.span();
    let plot = plot_w(w);
    if x < LABEL_W - 2.0 {
        return p.track_overflow_hit_at(y - TOP);
    }
    let t = a + (x - LABEL_W) / plot * (b - a);
    p.track_hit_at(t, y - TOP, 3.0 * (b - a) / plot)
}

/// The vertical bounds `(top, bottom)` of a hovered target in chart coordinates.
pub fn target_y(p: &Plan, target: TrackTarget) -> Option<(f64, f64)> {
    let (layout, wait_top) = p.track_layout();
    match target {
        TrackTarget::Bar(ti, bi) => {
            let tr = p.tracks.get(ti)?;
            let b = tr.bars.get(bi)?;
            let (tt, _) = *layout.get(ti)?;
            let mid = TOP + p.line_mid(tt, b.line);
            Some((mid - 5.5, mid + 5.5))
        }
        TrackTarget::Down(ti, _) => {
            let (tt, th) = *layout.get(ti)?;
            Some((TOP + tt + 3.0, TOP + tt + th - 3.0))
        }
        TrackTarget::Stranded(si) => {
            if si >= p.stranded.len() {
                return None;
            }
            let top = TOP + wait_top + si as f64 * line_h();
            Some((top, top + line_h()))
        }
        TrackTarget::Overflow(ti) => {
            let (tt, th) = *layout.get(ti)?;
            Some((TOP + tt + 20.0, TOP + tt + th - 2.0))
        }
    }
}

/// How tall the chart is.
pub fn height(p: &Plan) -> f64 {
    TOP + p.tracks_height() + 4.0
}

fn hatch(cr: &cairo::Context, c: (f64, f64, f64), x0: f64, x1: f64, top: f64, ht: f64, step: f64) {
    if x1 - x0 < 1.0 {
        return;
    }
    set(cr, c, 0.10);
    cr.rectangle(x0, top, x1 - x0, ht);
    let _ = cr.fill();
    let _ = cr.save();
    cr.rectangle(x0, top, x1 - x0, ht);
    cr.clip();
    set(cr, c, 0.45);
    let mut sx = x0 - ht;
    while sx < x1 {
        cr.move_to(sx, top + ht);
        cr.line_to(sx + ht, top);
        sx += step;
    }
    let _ = cr.stroke();
    let _ = cr.restore();
}

fn text_w(cr: &cairo::Context, s: &str) -> f64 {
    cr.text_extents(s).map(|e| e.x_advance()).unwrap_or(0.0)
}

fn show(cr: &cairo::Context, x: f64, y: f64, s: &str) {
    cr.move_to(x, y);
    let _ = cr.show_text(s);
}

/// The label a running bar carries inside it, when it is wide enough.
fn inside(cr: &cairo::Context, x: &impl Fn(f64) -> f64, b: &Bar) -> Option<String> {
    if b.row.kind != RowKind::Running {
        return None;
    }
    let label = b.row.label.clone();
    let room = x(0.0) - x(b.row.start) - 18.0;
    cr.set_font_size(10.0);
    let fits = text_w(cr, &label) <= room;
    cr.set_font_size(10.5);
    fits.then_some(label)
}

pub fn draw(p: &Plan, cr: &cairo::Context, w: f64, hovered: Option<TrackTarget>, ink: &Ink) {
    let x = xf(p, w);
    let (a, _) = p.span();
    let (layout, wait_top) = p.track_layout();
    let bottom = TOP + p.tracks_height();
    cr.select_font_face("monospace", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
    cr.set_font_size(10.5);
    cr.set_line_width(1.0);
    for (t, l) in p.ticks() {
        let tx = x(t).round() + 0.5;
        if t != 0.0 {
            set(cr, ink.bright, 0.06);
            cr.move_to(tx, TOP - 4.0);
            cr.line_to(tx, bottom);
            let _ = cr.stroke();
        }
        set(cr, if t == 0.0 { ink.caution } else { ink.dim }, 1.0);
        show(cr, tx - text_w(cr, &l) / 2.0, TOP - 7.0, &l);
    }
    let plot_r = w - RIGHT_PAD + 4.0;
    for (ti, (tr, (top, h))) in p.tracks.iter().zip(layout).enumerate() {
        draw_track(p, cr, &x, a, ti, tr, TOP + top, h, plot_r, hovered, ink);
    }
    for (i, s) in p.stranded.iter().enumerate() {
        let top = TOP + wait_top + i as f64 * line_h();
        let mid = top + line_h() / 2.0;
        if i == 0 {
            set(cr, ink.dim, 1.0);
            cr.set_font_size(11.0);
            show(cr, 16.0, mid + 4.0, "waiting");
            cr.set_font_size(10.5);
        }
        hatch(cr, ink.stop, x(-s.waited), x(0.0), mid - 3.5, 7.0, 4.0);
        set(cr, ink.stop, 1.0);
        let what = if s.from.is_empty() { s.what.clone() } else { s.from.clone() };
        show(cr, x(0.0) + 6.0, mid + 3.5, &format!("{what} {}, no place", clock(s.waited)));
    }
    let nx = x(0.0).round() + 0.5;
    set(cr, ink.caution, 0.9);
    cr.move_to(nx, TOP - 4.0);
    cr.line_to(nx, bottom);
    let _ = cr.stroke();
}

/// A failure's mark: a small red ✕ centred on (x, y), drawn so no font
/// needs the glyph.
fn cross(cr: &cairo::Context, x: f64, y: f64, stop: (f64, f64, f64)) {
    set(cr, stop, 1.0);
    cr.set_line_width(1.6);
    for (dx, dy) in [(1.0, 1.0), (1.0, -1.0)] {
        cr.move_to(x - 3.0 * dx, y - 3.0 * dy);
        cr.line_to(x + 3.0 * dx, y + 3.0 * dy);
    }
    let _ = cr.stroke();
    cr.set_line_width(1.0);
}

fn line_h() -> f64 {
    yard_core::line::WAIT_ROW_H
}

#[allow(clippy::too_many_arguments)]
fn draw_track(
    p: &Plan,
    cr: &cairo::Context,
    x: &impl Fn(f64) -> f64,
    a: f64,
    ti: usize,
    tr: &Track,
    top: f64,
    h: f64,
    right: f64,
    hovered: Option<TrackTarget>,
    ink: &Ink,
) {
    set(cr, ink.well, 0.55);
    crate::tile::rounded(cr, LABEL_W - 2.0, top, right - LABEL_W + 2.0, h, 5.0);
    let _ = cr.fill();
    let lamp = match tr.lamp {
        Lamp::Busy => ink.caution,
        Lamp::Down => ink.stop,
        Lamp::Idle => ink.idle,
    };
    set(cr, lamp, 1.0);
    cr.arc(7.0, top + 10.5, 3.6, 0.0, std::f64::consts::TAU);
    let _ = cr.fill();
    cr.select_font_face("monospace", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
    cr.set_font_size(12.0);
    set(cr, if tr.lamp == Lamp::Down { ink.stop } else { ink.fg }, 1.0);
    show(cr, 16.0, top + 14.5, &tr.name);
    cr.select_font_face("monospace", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
    cr.set_font_size(10.5);
    if let Some((word, bad)) = &tr.word {
        set(cr, if *bad { ink.stop } else { ink.caution }, 1.0);
        show(cr, 16.0, top + 27.5, word);
    }
    if let Some((lbl, bad)) = tr.overflow_label() {
        let color = if bad {
            ink.stop
        } else if hovered == Some(TrackTarget::Overflow(ti)) {
            ink.accent
        } else {
            ink.dim
        };
        cr.set_font_size(10.0);
        set(cr, color, 1.0);
        show(cr, 16.0, if tr.word.is_some() { top + 40.5 } else { top + 27.5 }, &lbl);
        cr.set_font_size(10.5);
    }
    for d in &tr.downs {
        hatch(cr, ink.stop, x(d.0), x(d.1), top + 3.0, h - 6.0, 5.0);
    }
    for (bi, b) in tr.bars.iter().enumerate() {
        let is_hovered = hovered == Some(TrackTarget::Bar(ti, bi));
        let mid = p.line_mid(top, b.line);
        let (bt, ht) = (mid - 5.5, 11.0);
        let (r0, r1) = (x(b.row.start), x(b.row.end).max(x(b.row.start) + 2.0));
        let solid = |c, x0: f64, x1: f64| {
            set(cr, c, 1.0);
            crate::tile::rounded(cr, x0, bt, (x1 - x0).max(2.0), ht, 2.0);
            let _ = cr.fill();
        };
        let dashed = |c, x0: f64, x1: f64| {
            set(cr, c, 0.9);
            cr.set_dash(&[3.0, 2.0], 0.0);
            crate::tile::rounded(cr, x0 + 0.5, bt + 0.5, (x1 - x0 - 1.0).max(2.0), ht - 1.0, 2.0);
            let _ = cr.stroke();
            cr.set_dash(&[], 0.0);
        };
        match b.row.kind {
            RowKind::Ok => solid(ink.go, r0, r1),
            RowKind::Failed => {
                solid(ink.stop, r0, r1);
                cross(cr, r1 + 7.0, mid, ink.stop);
            }
            RowKind::Stopped => solid(ink.dim, r0, r1),
            RowKind::Running => {
                solid(ink.caution, r0, x(0.0));
                dashed(ink.caution, x(0.0), r1);
            }
            RowKind::Next if is_hovered => {
                set(cr, ink.frost, 0.25);
                crate::tile::rounded(cr, r0, bt, (r1 - r0).max(2.0), ht, 2.0);
                let _ = cr.fill();
                set(cr, ink.frost, 1.0);
                cr.set_line_width(1.5);
                crate::tile::rounded(cr, r0 + 0.5, bt + 0.5, (r1 - r0 - 1.0).max(2.0), ht - 1.0, 2.0);
                let _ = cr.stroke();
                cr.set_line_width(1.0);
            }
            RowKind::Next => dashed(ink.frost, r0, r1),
        }
        if is_hovered && b.row.kind != RowKind::Next {
            set(cr, ink.bright, 0.9);
            cr.set_line_width(1.5);
            crate::tile::rounded(cr, r0 - 0.5, bt - 0.5, (r1 - r0 + 1.0).max(3.0), ht + 1.0, 2.5);
            let _ = cr.stroke();
            cr.set_line_width(1.0);
        }
        let clipped = b.row.start < a;
        if clipped {
            set(cr, if b.row.kind == RowKind::Next { ink.frost } else { ink.ink }, 1.0);
            cr.set_font_size(10.0);
            show(cr, r0 + 2.0, mid + 3.5, "◂");
            cr.set_font_size(10.5);
        }
        if let Some(lbl) = inside(cr, x, b) {
            cr.select_font_face("monospace", cairo::FontSlant::Normal, cairo::FontWeight::Bold);
            cr.set_font_size(10.0);
            set(cr, ink.ink, 1.0);
            show(cr, r0 + if clipped { 13.0 } else { 5.0 }, mid + 3.5, &lbl);
            cr.select_font_face("monospace", cairo::FontSlant::Normal, cairo::FontWeight::Normal);
            cr.set_font_size(10.5);
        }
    }
}
