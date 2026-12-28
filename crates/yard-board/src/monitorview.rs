//! The Monitors chip of the Tasks tab: every machine's probes as lamps, this
//! machine's first, then each peer's (`yard_core::grid::monitors`).

use bar_anchor::widgets::{self, set_status, Status};
use gtk::prelude::*;
use std::cell::RefCell;
use yard_core::grid;
use yard_core::model::Snapshot;
use yard_core::probe::Status as ProbeStatus;

struct ProbeW {
    root: gtk::Box,
    lamp: gtk::Label,
    words: gtk::Label,
    last_line: RefCell<String>,
    last_tip: RefCell<String>,
}

struct GroupW {
    link: Option<gtk::Label>,
    last_link: RefCell<String>,
    probes: Vec<ProbeW>,
}

pub struct MonitorView {
    pub root: gtk::Box,
    /// Structural key of groups/probes, rebuilt only when membership, link presence, labels, or bucket changes.
    struct_key: RefCell<Vec<(String, bool, bool, Vec<String>, Vec<String>)>>,
    groups_w: RefCell<Vec<GroupW>>,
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
        MonitorView { root, struct_key: RefCell::new(vec![]), groups_w: RefCell::new(vec![]) }
    }

    pub fn update(&self, s: &Snapshot, now: f64) {
        let groups = grid::monitors(s);
        let skey: Vec<(String, bool, bool, Vec<String>, Vec<String>)> = groups
            .iter()
            .map(|g| {
                let mut bad_ids = vec![];
                let mut good_ids = vec![];
                for p in &g.probes {
                    let entry = format!("{}:{:?}:{}", p.id, p.status, p.label);
                    if matches!(p.status, ProbeStatus::Down | ProbeStatus::Held) {
                        bad_ids.push(entry);
                    } else {
                        good_ids.push(entry);
                    }
                }
                (g.machine.clone(), g.unreachable.is_some(), g.link.is_some(), bad_ids, good_ids)
            })
            .collect();
        let needs_rebuild = *self.struct_key.borrow() != skey || (groups.is_empty() && self.root.first_child().is_none());
        if needs_rebuild {
            *self.struct_key.borrow_mut() = skey;
            widgets::clear(&self.root);
            self.groups_w.borrow_mut().clear();
            if groups.is_empty() {
                let l = widgets::label("No probes on any machine. Add a [probe.<id>] table to a file in tasks.d.", &["dim"]);
                l.set_wrap(true);
                l.set_xalign(0.0);
                self.root.append(&l);
                return;
            }
            let mut gw = vec![];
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
                let link_lbl = g.link.map(|_| {
                    let link = widgets::label("", &["dim", "monitor-link"]);
                    link.set_ellipsize(gtk::pango::EllipsizeMode::End);
                    link.set_xalign(0.0);
                    link.set_hexpand(true);
                    head.append(&link);
                    link
                });
                section.append(&head);
                let mut probes_w = vec![];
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
                    let pw = row_widget(p, g.unreachable.is_some());
                    section.append(&pw.root);
                    probes_w.push(pw);
                }
                for p in g.probes.iter().filter(|p| !bad.iter().any(|b| b.id == p.id)) {
                    let pw = row_widget(p, g.unreachable.is_some());
                    rows.append(&pw.root);
                    if let Some(fc) = pw.root.parent() {
                        fc.set_focusable(false);
                    }
                    probes_w.push(pw);
                }
                section.append(&rows);
                self.root.append(&section);
                gw.push(GroupW { link: link_lbl, last_link: RefCell::new(String::new()), probes: probes_w });
            }
            *self.groups_w.borrow_mut() = gw;
        }
        for (g, gw) in groups.iter().zip(self.groups_w.borrow().iter()) {
            let name = if g.machine.is_empty() { "this machine" } else { g.machine.as_str() };
            if let (Some(p), Some(link_w)) = (g.link, &gw.link) {
                let lw = grid::link_words(p, now);
                if *gw.last_link.borrow() != lw {
                    link_w.set_text(&lw);
                    *gw.last_link.borrow_mut() = lw;
                }
            }
            let ordered = g
                .probes
                .iter()
                .filter(|p| matches!(p.status, ProbeStatus::Down | ProbeStatus::Held))
                .chain(g.probes.iter().filter(|p| !matches!(p.status, ProbeStatus::Down | ProbeStatus::Held)));
            for (p, pw) in ordered.zip(&gw.probes) {
                let line = yard_core::status::probe_line(p, now);
                if *pw.last_line.borrow() != line {
                    pw.words.set_text(&line);
                    let pname = if p.label.is_empty() { &p.id } else { &p.label };
                    pw.root.update_property(&[gtk::accessible::Property::Label(&format!("{name}: {pname}, {line}"))]);
                    *pw.last_line.borrow_mut() = line.clone();
                }
                let tip = format!("{}\n{} {}\n{line}", p.id, p.kind, p.target);
                let tip = match (p.reason.is_empty(), p.status) {
                    (false, ProbeStatus::Up) => format!("{tip}\nlast failure: {}", p.reason),
                    _ => tip,
                };
                if *pw.last_tip.borrow() != tip {
                    pw.root.set_tooltip_text(Some(&tip));
                    *pw.last_tip.borrow_mut() = tip;
                }
                let _ = &pw.lamp;
            }
        }
    }
}

/// One probe: its lamp, name and state in words, the details on hover.
fn row_widget(p: &yard_core::model::ProbeView, unreachable: bool) -> ProbeW {
    let root = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    root.add_css_class("monitor");
    let lamp = widgets::label("●", &["lamp"]);
    set_status(&lamp, status_of(p.status, unreachable));
    let name = if p.label.is_empty() { &p.id } else { &p.label };
    let label = widgets::label(name, &["monitor-name"]);
    label.set_ellipsize(gtk::pango::EllipsizeMode::End);
    label.set_xalign(0.0);
    let words = widgets::label("", &["dim", "monitor-why"]);
    let bad = matches!(p.status, ProbeStatus::Down | ProbeStatus::Held);
    if bad && !unreachable {
        set_status(&words, status_of(p.status, false));
    }
    words.set_ellipsize(gtk::pango::EllipsizeMode::End);
    if bad {
        words.set_xalign(0.0);
        words.set_hexpand(true);
    } else {
        label.set_hexpand(true);
    }
    root.append(&lamp);
    root.append(&label);
    root.append(&words);
    ProbeW { root, lamp, words, last_line: RefCell::new(String::new()), last_tip: RefCell::new(String::new()) }
}
