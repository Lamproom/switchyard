//! The Monitors chip of the Tasks tab: every machine's probes as lamps, this
//! machine's first, then each peer's (`yard_core::grid::monitors`).

use bar_anchor::widgets::{self, set_status, Status};
use gtk::prelude::*;
use std::cell::RefCell;
use yard_core::grid;
use yard_core::model::Snapshot;
use yard_core::probe::Status as ProbeStatus;

pub struct MonitorView {
    pub root: gtk::Box,
    /// What is drawn, so a snapshot that changes nothing rebuilds nothing.
    shown: RefCell<Vec<String>>,
}

/// A probe's lamp: green up, red down, amber held, grey before its first
/// check. A machine out of reach shows none of it as news.
pub fn status_of(s: ProbeStatus, unreachable: bool) -> Status {
    match s {
        _ if unreachable => Status::Idle,
        ProbeStatus::Up => Status::Go,
        ProbeStatus::Down => Status::Stop,
        ProbeStatus::Held => Status::Caution,
        ProbeStatus::Unknown => Status::Idle,
    }
}

impl MonitorView {
    pub fn new() -> MonitorView {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 12);
        root.add_css_class("monitors");
        root.set_visible(false);
        MonitorView { root, shown: RefCell::new(vec![]) }
    }

    pub fn update(&self, s: &Snapshot, now: f64) {
        let groups = grid::monitors(s);
        let mut key = vec![];
        for g in &groups {
            let link = g.link.map(|p| grid::link_words(p, now)).unwrap_or_default();
            key.push(format!("m{}\u{1f}{link}", g.machine));
            key.extend(g.probes.iter().map(|p| format!("p{}\u{1f}{}", p.id, yard_core::status::probe_line(p, now))));
        }
        if *self.shown.borrow() == key {
            return;
        }
        *self.shown.borrow_mut() = key;
        widgets::clear(&self.root);
        if groups.is_empty() {
            let l = widgets::label("No probes on any machine. Add a [probe.<id>] table to a file in tasks.d.", &["dim"]);
            l.set_wrap(true);
            l.set_xalign(0.0);
            self.root.append(&l);
            return;
        }
        for g in &groups {
            let section = gtk::Box::new(gtk::Orientation::Vertical, 3);
            if g.unreachable.is_some() {
                section.add_css_class("unreachable");
            }
            let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
            let name = if g.machine.is_empty() { "this machine".to_string() } else { g.machine.clone() };
            let title = widgets::label(&name.to_uppercase(), &["section"]);
            title.set_xalign(0.0);
            head.append(&title);
            if let Some(p) = g.link {
                let link = widgets::label(&grid::link_words(p, now), &["dim", "monitor-link"]);
                link.set_ellipsize(gtk::pango::EllipsizeMode::End);
                link.set_xalign(0.0);
                link.set_hexpand(true);
                head.append(&link);
            }
            section.append(&head);
            // What is wrong, a row each with room for why; the rest two by two.
            let bad: Vec<_> = g.probes.iter().filter(|p| matches!(p.status, ProbeStatus::Down | ProbeStatus::Held)).collect();
            let rows = gtk::FlowBox::new();
            rows.set_selection_mode(gtk::SelectionMode::None);
            rows.set_homogeneous(true);
            rows.set_min_children_per_line(1);
            rows.set_max_children_per_line(2);
            rows.set_column_spacing(12);
            rows.set_row_spacing(2);
            rows.set_focusable(false);
            for p in &bad {
                section.append(&row(&name, p, g.unreachable.is_some(), now));
            }
            for p in g.probes.iter().filter(|p| !bad.iter().any(|b| b.id == p.id)) {
                let r = row(&name, p, g.unreachable.is_some(), now);
                rows.append(&r);
                if let Some(fc) = r.parent() {
                    fc.set_focusable(false);
                }
            }
            section.append(&rows);
            self.root.append(&section);
        }
    }
}

/// One probe: its lamp, name and state in words, the details on hover.
fn row(machine: &str, p: &yard_core::model::ProbeView, unreachable: bool, now: f64) -> gtk::Box {
    let row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    row.add_css_class("monitor");
    let lamp = widgets::label("●", &["lamp"]);
    set_status(&lamp, status_of(p.status, unreachable));
    let name = if p.label.is_empty() { &p.id } else { &p.label };
    let label = widgets::label(name, &["monitor-name"]);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_xalign(0.0);
    let line = yard_core::status::probe_line(p, now);
    let words = widgets::label(&line, &["dim", "monitor-why"]);
    let bad = matches!(p.status, ProbeStatus::Down | ProbeStatus::Held);
    if bad && !unreachable {
        set_status(&words, status_of(p.status, false));
    }
    words.set_ellipsize(gtk::pango::EllipsizeMode::End);
    if bad {
        // Its name as wide as it is, why it failed taking the rest.
        words.set_xalign(0.0);
        words.set_hexpand(true);
    } else {
        label.set_hexpand(true);
    }
    row.append(&lamp);
    row.append(&label);
    row.append(&words);
    let tip = format!("{}\n{} {}\n{line}", p.id, p.kind, p.target);
    row.set_tooltip_text(Some(&match (p.reason.is_empty(), p.status) {
        (false, ProbeStatus::Up) => format!("{tip}\nlast failure: {}", p.reason),
        _ => tip,
    }));
    row.update_property(&[gtk::accessible::Property::Label(&format!("{machine}: {name}, {line}"))]);
    row
}
