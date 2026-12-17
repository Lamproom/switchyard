//! The Overview tab under the whole main line: what needs you, the next
//! scheduled runs and the pinned tasks with their letters
//! (`yard_core::overview`).

use bar_anchor::widgets::{self, set_status};
use gtk::prelude::*;
use std::cell::RefCell;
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

pub struct OverviewView {
    pub root: gtk::ScrolledWindow,
    needs_box: gtk::Box,
    needs: gtk::Box,
    coming_box: gtk::Box,
    coming: gtk::Box,
    pinned_box: gtk::Box,
    pinned: gtk::FlowBox,
    quiet: gtk::Label,
    /// What is drawn, so a snapshot that changes nothing rebuilds nothing.
    shown: RefCell<Vec<String>>,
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

        let coming = gtk::Box::new(gtk::Orientation::Vertical, 3);
        let coming_box = gtk::Box::new(gtk::Orientation::Vertical, 6);
        coming_box.append(&section("COMING UP"));
        coming_box.append(&coming);
        coming_box.set_hexpand(true);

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

        let lower = gtk::Box::new(gtk::Orientation::Horizontal, 16);
        lower.set_homogeneous(true);
        lower.append(&coming_box);
        lower.append(&pinned_box);

        let quiet = widgets::label("Nothing needs you. Pin a task (`pin = 1`) to run it from here with a letter.", &["dim"]);
        quiet.set_wrap(true);
        quiet.set_xalign(0.0);

        let body = gtk::Box::new(gtk::Orientation::Vertical, 14);
        body.add_css_class("overview");
        body.append(&needs_box);
        body.append(&lower);
        body.append(&quiet);

        let root = gtk::ScrolledWindow::new();
        root.set_child(Some(&body));
        root.set_hscrollbar_policy(gtk::PolicyType::Never);
        root.set_propagate_natural_height(true);
        root.set_max_content_height(420);

        Rc::new(OverviewView {
            root,
            needs_box,
            needs,
            coming_box,
            coming,
            pinned_box,
            pinned,
            quiet,
            shown: RefCell::new(vec![]),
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

        let mut key: Vec<String> = needs.iter().map(|n| format!("n{}\u{1f}{}\u{1f}{}", n.id, n.label, n.why)).collect();
        key.extend(coming.iter().map(|t| format!("c{}\u{1f}{}\u{1f}{:?}", t.id, yard_core::status::name(t), t.next_label)));
        key.extend(pinned.iter().map(|(c, t)| format!("p{c}{}\u{1f}{}\u{1f}{:?}", t.id, t.label, crate::tile::status_of(t))));
        if *self.shown.borrow() == key {
            return hints;
        }
        *self.shown.borrow_mut() = key;

        widgets::clear(&self.needs);
        for n in &needs {
            self.needs.append(&self.need_row(n));
        }
        self.needs_box.set_visible(!needs.is_empty());

        widgets::clear(&self.coming);
        for t in &coming {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            let when = widgets::label(t.next_label.as_deref().unwrap_or(""), &["overview-when"]);
            when.set_width_chars(9);
            let what = widgets::label(&yard_core::status::name(t), &[]);
            what.set_ellipsize(gtk::pango::EllipsizeMode::End);
            what.set_hexpand(true);
            row.append(&when);
            row.append(&what);
            row.set_tooltip_text(t.schedule.as_deref());
            self.coming.append(&row);
        }
        self.coming_box.set_visible(!coming.is_empty());

        while let Some(c) = self.pinned.first_child() {
            self.pinned.remove(&c);
        }
        for (c, t) in &pinned {
            self.pinned.append(&self.pin_button(*c, t));
        }
        self.pinned_box.set_visible(!pinned.is_empty());
        // Half the width beside the schedule, all of it alone.
        self.pinned.set_max_children_per_line(if coming.is_empty() { 6 } else { 3 });

        self.quiet.set_visible(needs.is_empty() && pinned.is_empty());
        hints
    }

    fn need_row(&self, n: &Need) -> gtk::Widget {
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        row.add_css_class("need");
        let class = match n.kind {
            NeedKind::Failed => "stop",
            NeedKind::Missed => "violet",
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
        row.upcast()
    }

    fn pin_button(&self, c: char, t: &TaskView) -> gtk::Widget {
        let (id, label) = (t.id.as_str(), t.label.as_str());
        let b = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        b.add_css_class("pin");
        let lamp = widgets::label("●", &["lamp"]);
        set_status(&lamp, crate::tile::status_of(t));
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
        b.upcast()
    }
}
