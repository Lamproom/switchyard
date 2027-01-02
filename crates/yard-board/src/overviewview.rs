//! The Overview tab under the whole main line: what needs you, the next
//! scheduled runs and the pinned tasks with their letters
//! (`yard_core::overview`).

use bar_anchor::widgets::{self, set_status};
use gtk::prelude::*;
use std::cell::{Cell, RefCell};
use std::rc::Rc;
use yard_core::model::{Snapshot, TaskView};
use yard_core::overview::{self, Need, NeedKind};

/// What a click on the Overview asks the board for.
pub enum Action {
    /// A red task's log, which acknowledges it.
    Log(String),
    /// Run it, as its tile would.
    Run(String),
    /// Its variants menu.
    Menu(String),
    /// Copy `yard approve <id>`.
    Approve(String),
}

type ActFn = Rc<RefCell<Option<Box<dyn Fn(Action)>>>>;

struct NeedW {
    root: gtk::Box,
    what: gtk::Label,
    why: gtk::Label,
    last: RefCell<(String, String)>,
}

struct ComingW {
    root: gtk::Box,
    when: gtk::Label,
    what: gtk::Label,
    last: RefCell<(String, String, Option<String>)>,
}

struct PinW {
    lamp: gtk::Label,
    name: gtk::Label,
    last_status: Cell<bar_anchor::widgets::Status>,
    last_label: RefCell<String>,
}

pub struct OverviewView {
    pub root: gtk::ScrolledWindow,
    pub line_slot: gtk::Box,
    needs_box: gtk::Box,
    needs: gtk::Box,
    coming_box: gtk::Box,
    coming: gtk::Box,
    pinned_box: gtk::Box,
    pinned: gtk::FlowBox,
    quiet: gtk::Label,
    needs_key: RefCell<Vec<(String, NeedKind)>>,
    coming_key: RefCell<Vec<String>>,
    pinned_key: RefCell<Vec<(char, String)>>,
    needs_ws: RefCell<Vec<NeedW>>,
    coming_ws: RefCell<Vec<ComingW>>,
    pinned_ws: RefCell<Vec<PinW>>,
    on_action: ActFn,
}

fn section(text: &str) -> gtk::Label {
    let l = widgets::label(text, &["section"]);
    l.set_xalign(0.0);
    l
}

impl OverviewView {
    pub fn new() -> Rc<OverviewView> {
        let needs = gtk::Box::new(gtk::Orientation::Vertical, 4);
        let needs_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        needs_box.append(&section("NEEDS YOU"));
        needs_box.append(&needs);
        needs_box.set_visible(false);

        let coming = gtk::Box::new(gtk::Orientation::Vertical, 3);
        let coming_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        coming_box.append(&section("COMING UP"));
        coming_box.append(&coming);
        coming_box.set_hexpand(true);
        coming_box.set_visible(false);

        let pinned = gtk::FlowBox::new();
        pinned.set_selection_mode(gtk::SelectionMode::None);
        pinned.set_column_spacing(6);
        pinned.set_row_spacing(6);
        pinned.set_max_children_per_line(3);
        pinned.set_valign(gtk::Align::Start);
        pinned.set_focusable(false);
        let pinned_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        pinned_box.append(&section("PINNED"));
        pinned_box.append(&pinned);
        pinned_box.set_hexpand(true);
        pinned_box.set_visible(false);

        let lower = gtk::Box::new(gtk::Orientation::Horizontal, 16);
        lower.set_homogeneous(true);
        lower.append(&coming_box);
        lower.append(&pinned_box);

        let quiet = widgets::label("Nothing needs you. Pin a task (`pin = 1`) to run it from here with a letter.", &["dim"]);
        quiet.set_wrap(true);
        quiet.set_xalign(0.0);

        let line_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        line_slot.set_visible(false);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 14);
        body.add_css_class("overview");
        body.append(&needs_box);
        body.append(&line_slot);
        body.append(&lower);
        body.append(&quiet);

        let root = gtk::ScrolledWindow::new();
        root.set_child(Some(&body));
        root.set_hscrollbar_policy(gtk::PolicyType::Never);
        root.set_propagate_natural_height(true);
        root.set_vexpand(true);

        Rc::new(OverviewView {
            root,
            line_slot,
            needs_box,
            needs,
            coming_box,
            coming,
            pinned_box,
            pinned,
            quiet,
            needs_key: RefCell::new(vec![]),
            coming_key: RefCell::new(vec![]),
            pinned_key: RefCell::new(vec![]),
            needs_ws: RefCell::new(vec![]),
            coming_ws: RefCell::new(vec![]),
            pinned_ws: RefCell::new(vec![]),
            on_action: Rc::new(RefCell::new(None)),
        })
    }

    pub fn connect_action(&self, f: impl Fn(Action) + 'static) {
        *self.on_action.borrow_mut() = Some(Box::new(f));
    }

    /// Redraws from the snapshot; returns the letters of the pinned tasks.
    pub fn update(&self, s: &Snapshot, now: f64) -> Vec<(char, String)> {
        let needs = overview::needs(s, now);
        let coming = overview::coming(s);
        let pinned = overview::pinned(s);
        let hints: Vec<(char, String)> = pinned.iter().map(|(c, t)| (*c, t.id.clone())).collect();

        let nkey: Vec<(String, NeedKind)> = needs.iter().map(|n| (n.id.clone(), n.kind)).collect();
        if *self.needs_key.borrow() != nkey {
            widgets::clear(&self.needs);
            let ws: Vec<NeedW> = needs.iter().map(|n| self.need_row(n)).collect();
            for w in &ws {
                self.needs.append(&w.root);
            }
            *self.needs_ws.borrow_mut() = ws;
            *self.needs_key.borrow_mut() = nkey;
            self.needs_box.set_visible(!needs.is_empty());
        } else {
            for (n, w) in needs.iter().zip(self.needs_ws.borrow().iter()) {
                let mut last = w.last.borrow_mut();
                let label_changed = last.0 != n.label;
                let why_changed = last.1 != n.why;
                if label_changed {
                    w.what.set_text(&n.label);
                    last.0.clone_from(&n.label);
                }
                if why_changed {
                    w.why.set_text(&n.why);
                    w.root.set_tooltip_text(Some(&n.why));
                    last.1.clone_from(&n.why);
                }
                if label_changed || why_changed {
                    w.root.update_property(&[gtk::accessible::Property::Label(&format!("{}, {}: {}", n.label, n.why, n.action()))]);
                }
            }
        }

        let ckey: Vec<String> = coming.iter().map(|t| t.id.clone()).collect();
        if *self.coming_key.borrow() != ckey {
            widgets::clear(&self.coming);
            let mut ws = vec![];
            for t in &coming {
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
                let when_s = t.next_label.as_deref().unwrap_or("").to_string();
                let when = widgets::label(&when_s, &["overview-when"]);
                when.set_width_chars(9);
                let name = yard_core::status::name(t);
                let what = widgets::label(&name, &[]);
                what.set_ellipsize(gtk::pango::EllipsizeMode::End);
                what.set_hexpand(true);
                row.append(&when);
                row.append(&what);
                row.set_tooltip_text(t.schedule.as_deref());
                self.coming.append(&row);
                ws.push(ComingW { root: row, when, what, last: RefCell::new((when_s, name, t.schedule.clone())) });
            }
            *self.coming_ws.borrow_mut() = ws;
            *self.coming_key.borrow_mut() = ckey;
            self.coming_box.set_visible(!coming.is_empty());
        } else {
            for (t, w) in coming.iter().zip(self.coming_ws.borrow().iter()) {
                let when_s = t.next_label.as_deref().unwrap_or("");
                let name = yard_core::status::name(t);
                let mut last = w.last.borrow_mut();
                if last.0 != when_s {
                    w.when.set_text(when_s);
                    last.0 = when_s.to_string();
                }
                if last.1 != name {
                    w.what.set_text(&name);
                    last.1 = name;
                }
                if last.2 != t.schedule {
                    w.root.set_tooltip_text(t.schedule.as_deref());
                    last.2.clone_from(&t.schedule);
                }
            }
        }

        if *self.pinned_key.borrow() != hints {
            while let Some(c) = self.pinned.first_child() {
                self.pinned.remove(&c);
            }
            let mut ws = vec![];
            for (c, t) in &pinned {
                let (w, pw) = self.pin_button(*c, t);
                self.pinned.append(&w);
                ws.push(pw);
            }
            *self.pinned_ws.borrow_mut() = ws;
            *self.pinned_key.borrow_mut() = hints.clone();
            self.pinned_box.set_visible(!pinned.is_empty());
            // Half the width beside the schedule, all of it alone.
            self.pinned.set_max_children_per_line(if coming.is_empty() { 6 } else { 3 });
        } else {
            for ((_, t), pw) in pinned.iter().zip(self.pinned_ws.borrow().iter()) {
                let st = crate::tile::status_of(t);
                if pw.last_status.replace(st) != st {
                    set_status(&pw.lamp, st);
                }
                if *pw.last_label.borrow() != t.label {
                    pw.name.set_text(&t.label);
                    *pw.last_label.borrow_mut() = t.label.clone();
                }
            }
            let cols = if coming.is_empty() { 6 } else { 3 };
            if self.pinned.max_children_per_line() != cols {
                self.pinned.set_max_children_per_line(cols);
            }
        }

        self.quiet.set_visible(needs.is_empty() && pinned.is_empty());
        hints
    }

    fn need_row(&self, n: &Need) -> NeedW {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.add_css_class("need");
        let class = match n.kind {
            NeedKind::Failed => "stop",
            NeedKind::Missed => "caution",
            NeedKind::Approval => "caution",
        };
        row.add_css_class(class);
        let mark = widgets::label(n.mark(), &["need-mark", class]);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 1);
        text.set_hexpand(true);
        let what = widgets::label(&n.label, &["need-what"]);
        what.set_ellipsize(gtk::pango::EllipsizeMode::End);
        let why = widgets::label(&n.why, &["dim", "need-why"]);
        why.set_ellipsize(gtk::pango::EllipsizeMode::End);
        text.append(&what);
        text.append(&why);
        let act = widgets::label(if n.kind == NeedKind::Approval { "copy yard approve" } else { n.action() }, &["dim", "need-act"]);
        row.append(&mark);
        row.append(&text);
        row.append(&act);
        row.set_cursor_from_name(Some("pointer"));
        row.set_accessible_role(gtk::AccessibleRole::Button);
        row.update_property(&[gtk::accessible::Property::Label(&format!("{}, {}: {}", n.label, n.why, n.action()))]);
        row.set_tooltip_text(Some(&n.why));
        let click = gtk::GestureClick::new();
        let id = n.id.clone();
        let kind = n.kind;
        let on = self.on_action.clone();
        click.connect_released(move |g, _, x, y| {
            if !g.widget().is_some_and(|w| w.contains(x, y)) {
                return;
            }
            let a = match kind {
                NeedKind::Failed => Action::Log(id.clone()),
                NeedKind::Missed => Action::Run(id.clone()),
                NeedKind::Approval => Action::Approve(id.clone()),
            };
            if let Some(f) = on.borrow().as_ref() {
                f(a);
            }
        });
        row.add_controller(click);
        NeedW { root: row, what, why, last: RefCell::new((n.label.clone(), n.why.clone())) }
    }

    fn pin_button(&self, c: char, t: &TaskView) -> (gtk::Widget, PinW) {
        let (id, label) = (t.id.as_str(), t.label.as_str());
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        b.add_css_class("pin");
        let st = crate::tile::status_of(t);
        let lamp = widgets::label("●", &["lamp"]);
        set_status(&lamp, st);
        let hint = widgets::label(&c.to_string(), &["hint"]);
        let name = widgets::label(label, &[]);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        name.set_max_width_chars(18);
        b.append(&hint);
        b.append(&name);
        b.append(&lamp);
        b.set_cursor_from_name(Some("pointer"));
        b.set_tooltip_text(Some(label));
        b.set_accessible_role(gtk::AccessibleRole::Button);
        b.update_property(&[
            gtk::accessible::Property::Label(&format!("Run {label}")),
            gtk::accessible::Property::KeyShortcuts(&c.to_string()),
        ]);
        let click = gtk::GestureClick::new();
        click.set_button(0);
        let id = id.to_string();
        let on = self.on_action.clone();
        click.connect_released(move |g, _, x, y| {
            if !g.widget().is_some_and(|w| w.contains(x, y)) {
                return;
            }
            let a = if g.current_button() == 3 { Action::Menu(id.clone()) } else { Action::Run(id.clone()) };
            if let Some(f) = on.borrow().as_ref() {
                f(a);
            }
        });
        b.add_controller(click);
        (b.upcast(), PinW { lamp, name, last_status: Cell::new(st), last_label: RefCell::new(label.to_string()) })
    }
}
