//! The Inspection tab: one row per repo with a lamp and the one thing that
//! most needs you, tag chips to narrow the list, and a card per repo with
//! its details and the clean-up actions.

use crate::historyview::{state_lamp, Shape};
use bar_anchor::look::Ink;
use bar_anchor::widgets;
use gtk::prelude::*;
use gtk::{cairo, glib};
use std::cell::{Cell, RefCell};
use std::f64::consts::PI;
use std::rc::Rc;
use std::time::Instant;
use yard_core::inspect::{span, ActionKind, InspectionData, Lamp, Repo, Severity};
use yard_core::model::ago;
use yard_core::size::human;

pub enum Action {
    Act(String, ActionKind),
    Terminal(String),
    Editor(String),
}

/// An action being held: its timing (by keycode, none for the mouse) is
/// bar-anchor's, for as long as every drawer's.
struct Held {
    dir: String,
    kind: ActionKind,
    hold: widgets::Hold<u32>,
    bar: gtk::ProgressBar,
}

fn lamp_widget(lamp: Lamp) -> gtk::DrawingArea {
    let (c, shape, word): (fn(&Ink) -> (f64, f64, f64), Shape, &str) = match lamp {
        Lamp::Act => (|i| i.stop, Shape::Cross, "act on this"),
        Lamp::Tidy => (|i| i.caution, Shape::Triangle, "tidy this"),
        Lamp::Clear => (|i| i.go, Shape::Dot, "clear"),
        Lamp::Quiet => (|i| i.idle, Shape::Ring, "quiet"),
    };
    state_lamp(c, shape, lamp != Lamp::Quiet, word)
}

/// Commits per month: an area under a line, the last month marked.
fn sparkline(values: Vec<u32>, labels: Vec<String>) -> gtk::DrawingArea {
    let a = gtk::DrawingArea::new();
    a.set_content_width(250);
    a.set_content_height(46);
    a.set_halign(gtk::Align::Start);
    a.set_draw_func(move |area, cr, w, h| {
        let ink = Ink::of(area);
        let (w, h) = (w as f64, h as f64);
        let (pad, base) = (4.0, h - 13.0);
        let n = values.len().max(2);
        let max = values.iter().copied().max().unwrap_or(0).max(1) as f64;
        let step = (w - pad * 2.0) / (n - 1) as f64;
        let pts: Vec<(f64, f64)> =
            values.iter().enumerate().map(|(i, v)| (pad + i as f64 * step, base - (*v as f64 / max) * (base - 4.0))).collect();
        cr.set_source_rgba(ink.bright.0, ink.bright.1, ink.bright.2, 0.1);
        cr.set_line_width(1.0);
        cr.move_to(pad, base + 0.5);
        cr.line_to(w - pad, base + 0.5);
        let _ = cr.stroke();
        if let (Some(first), Some(last)) = (pts.first(), pts.last()) {
            cr.move_to(first.0, base);
            for p in &pts {
                cr.line_to(p.0, p.1);
            }
            cr.line_to(last.0, base);
            cr.close_path();
            cr.set_source_rgba(ink.frost.0, ink.frost.1, ink.frost.2, 0.16);
            let _ = cr.fill();
            cr.move_to(first.0, first.1);
            for p in &pts[1..] {
                cr.line_to(p.0, p.1);
            }
            cr.set_source_rgb(ink.frost.0, ink.frost.1, ink.frost.2);
            cr.set_line_width(1.6);
            cr.set_line_join(cairo::LineJoin::Round);
            let _ = cr.stroke();
            cr.arc(last.0, last.1, 2.6, 0.0, 2.0 * PI);
            let _ = cr.fill();
        }
        cr.set_source_rgb(ink.dim.0, ink.dim.1, ink.dim.2);
        cr.set_font_size(8.0);
        let names = ["J", "F", "M", "A", "M", "J", "J", "A", "S", "O", "N", "D"];
        for (i, l) in labels.iter().enumerate() {
            let m: usize = l.rsplit('-').next().and_then(|m| m.parse().ok()).unwrap_or(1);
            let t = names[(m.clamp(1, 12)) - 1];
            let x = pad + i as f64 * step;
            if let Ok(ext) = cr.text_extents(t) {
                cr.move_to(x - ext.width() / 2.0, h - 2.0);
                let _ = cr.show_text(t);
            }
        }
    });
    a
}

struct RepoRow {
    root: gtk::Box,
    card_slot: gtk::Box,
    card_built: Cell<bool>,
    repo_idx: usize,
    dir: String,
    group_idx: Option<usize>,
}

pub struct InspectView {
    pub root: gtk::Box,
    stats: gtk::Box,
    storage_card: gtk::Box,
    chips: gtk::FlowBox,
    list: gtk::Box,
    scroller: gtk::ScrolledWindow,
    data: RefCell<Option<Rc<InspectionData>>>,
    filter: RefCell<String>,
    tag: RefCell<Option<String>>,
    pub selected: Cell<usize>,
    sel_idx: Cell<Option<usize>>,
    expanded: RefCell<Option<String>>,
    rows: RefCell<Vec<RepoRow>>,
    vis_indices: RefCell<Vec<usize>>,
    group_headers: RefCell<Vec<gtk::Label>>,
    hold: RefCell<Option<Held>>,
    on_action: RefCell<Option<Rc<dyn Fn(Action)>>>,
    on_hold: RefCell<Option<Rc<dyn Fn()>>>,
}

impl InspectView {
    pub fn new() -> Rc<InspectView> {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let stats = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        stats.set_homogeneous(true);
        let storage_card = gtk::Box::new(gtk::Orientation::Vertical, 6);
        storage_card.add_css_class("agent-storage-card");
        storage_card.set_visible(false);
        let chips = gtk::FlowBox::new();
        chips.set_selection_mode(gtk::SelectionMode::None);
        chips.set_homogeneous(false);
        chips.set_max_children_per_line(12);
        chips.set_column_spacing(5);
        chips.set_row_spacing(5);
        chips.add_css_class("insp-tags");
        chips.set_halign(gtk::Align::Start);
        let list = gtk::Box::new(gtk::Orientation::Vertical, 2);
        let scroller = gtk::ScrolledWindow::new();
        scroller.set_child(Some(&list));
        scroller.set_hscrollbar_policy(gtk::PolicyType::Never);
        scroller.set_propagate_natural_height(true);
        scroller.set_max_content_height(520);
        root.append(&stats);
        root.append(&storage_card);
        root.append(&chips);
        root.append(&scroller);
        Rc::new(InspectView {
            root,
            stats,
            storage_card,
            chips,
            list,
            scroller,
            data: RefCell::new(None),
            filter: RefCell::new(String::new()),
            tag: RefCell::new(None),
            selected: Cell::new(0),
            sel_idx: Cell::new(None),
            expanded: RefCell::new(None),
            rows: RefCell::new(vec![]),
            vis_indices: RefCell::new(vec![]),
            group_headers: RefCell::new(vec![]),
            hold: RefCell::new(None),
            on_action: RefCell::new(None),
            on_hold: RefCell::new(None),
        })
    }

    pub fn connect_action(&self, f: impl Fn(Action) + 'static) {
        *self.on_action.borrow_mut() = Some(Rc::new(f));
    }

    pub fn connect_hold(&self, f: impl Fn() + 'static) {
        *self.on_hold.borrow_mut() = Some(Rc::new(f));
    }

    pub fn has_hold(&self) -> bool {
        self.hold.borrow().is_some()
    }

    fn act(&self, a: Action) {
        let cb = self.on_action.borrow().clone();
        if let Some(cb) = cb {
            cb(a);
        }
    }

    pub fn set_data(self: &Rc<Self>, d: InspectionData) {
        // The selection follows its repo, wherever the list puts it now.
        let dir = self.selected_dir();
        *self.data.borrow_mut() = Some(Rc::new(d));
        self.render();
        if let Some(target) = dir {
            let rows = self.rows.borrow();
            if let Some(pos) = self.vis_indices.borrow().iter().position(|&ri| rows[ri].dir == target) {
                self.selected.set(pos);
                drop(rows);
                self.highlight();
            }
        }
    }

    /// Drops cached inspection data and widgets while the drawer stays hidden.
    pub fn clear_cache(&self) {
        self.cancel_hold();
        *self.data.borrow_mut() = None;
        self.filter.borrow_mut().clear();
        self.rows.borrow_mut().clear();
        self.vis_indices.borrow_mut().clear();
        self.group_headers.borrow_mut().clear();
        self.sel_idx.set(None);
        widgets::clear(&self.stats);
        widgets::clear(&self.storage_card);
        self.storage_card.set_visible(false);
        while let Some(c) = self.chips.first_child() {
            self.chips.remove(&c);
        }
        widgets::clear(&self.list);
    }

    pub fn set_filter(self: &Rc<Self>, f: &str) {
        if *self.filter.borrow() != f {
            *self.filter.borrow_mut() = f.to_string();
            self.selected.set(0);
            self.apply_filter();
        }
    }

    /// Clears the tag chip. Returns true if one was set.
    pub fn clear_tag(self: &Rc<Self>) -> bool {
        let had = self.tag.borrow_mut().take().is_some();
        if had {
            self.selected.set(0);
            self.render_chips();
            self.apply_filter();
        }
        had
    }

    fn render_stats(&self, d: &InspectionData) {
        widgets::clear(&self.stats);
        let stat = |v: &str, k: &str, class: &str| {
            let b = gtk::Box::new(gtk::Orientation::Vertical, 0);
            b.add_css_class("hist-stat");
            let l = widgets::label(v, &["v"]);
            if !class.is_empty() {
                l.add_css_class(class);
            }
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let k = widgets::label(k, &["k"]);
            k.set_ellipsize(gtk::pango::EllipsizeMode::End);
            b.append(&l);
            b.append(&k);
            b
        };
        let act = d.repos.iter().filter(|r| r.lamp == Lamp::Act).count();
        let tidy = d.repos.iter().filter(|r| r.lamp == Lamp::Tidy).count();
        let worktrees: usize = d.repos.iter().map(|r| r.status.worktrees.iter().filter(|w| w.merged && w.dirty == 0).count()).sum();
        let output: u64 = d.repos.iter().filter_map(|r| r.signals.as_ref()).flat_map(|s| s.output.iter().map(|o| o.bytes)).sum();
        self.stats.append(&stat(&act.to_string(), "to act on", if act > 0 { "stop" } else { "" }));
        self.stats.append(&stat(&tidy.to_string(), "to tidy", if tidy > 0 { "caution" } else { "" }));
        self.stats.append(&stat(&worktrees.to_string(), "merged worktrees", ""));
        self.stats.append(&stat(&human(output), "build output", ""));
    }

    fn render_storage_card(&self, d: &InspectionData) {
        widgets::clear(&self.storage_card);
        let Some(st) = &d.agent_storage else {
            self.storage_card.set_visible(false);
            return;
        };
        let top = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        top.append(&widgets::label("AGENT STORAGE", &["agent-storage-head"]));
        let spacer = gtk::Box::new(gtk::Orientation::Horizontal, 0);
        spacer.set_hexpand(true);
        top.append(&spacer);
        top.append(&widgets::label(
            &format!("{} total · {} reclaimable", human(st.total_bytes), human(st.reclaimable_bytes)),
            &["agent-storage-val", "num"],
        ));
        self.storage_card.append(&top);

        let metrics = gtk::Box::new(gtk::Orientation::Horizontal, 14);
        metrics.append(&widgets::label(
            &format!("{} safe merged worktrees ({})", st.safe_worktree_count, human(st.safe_worktree_bytes)),
            &["agent-storage-meta", "num"],
        ));
        metrics.append(&widgets::label(
            &format!("{} cold jsonl (~{} savings)", st.cold_jsonl_count, human(st.cold_estimated_savings_bytes)),
            &["agent-storage-meta", "num"],
        ));
        metrics.append(&widgets::label(&format!("backup delta: {}", human(st.backup_delta_savings_bytes)), &["agent-storage-meta", "num"]));
        self.storage_card.append(&metrics);

        if !st.db_bloat_warnings.is_empty() {
            let warn = widgets::label(&st.db_bloat_warnings.join(" · "), &["agent-storage-warn", "num"]);
            warn.set_wrap(true);
            warn.set_xalign(0.0);
            self.storage_card.append(&warn);
        }

        if !st.top_projects.is_empty() {
            let projs = gtk::Box::new(gtk::Orientation::Horizontal, 6);
            for p in st.top_projects.iter().take(3) {
                let l = widgets::label(&format!("{}  {}", p.project, human(p.total_bytes())), &["agent-storage-proj", "num"]);
                projs.append(&l);
            }
            self.storage_card.append(&projs);
        }
        self.storage_card.set_visible(true);
    }

    fn render_chips(self: &Rc<Self>) {
        while let Some(c) = self.chips.first_child() {
            self.chips.remove(&c);
        }
        let Some(d) = self.data.borrow().clone() else { return };
        let active = self.tag.borrow().clone();
        let mut chip_tags: Vec<String> = vec!["all".into()];
        chip_tags.extend(d.tags.iter().map(|(t, _)| t.clone()));
        for t in chip_tags {
            let b = gtk::Button::with_label(&t);
            b.set_focusable(false);
            b.add_css_class("insp-tag");
            let on = if t == "all" { active.is_none() } else { active.as_deref() == Some(t.as_str()) };
            if on {
                b.add_css_class("active");
            }
            let w = Rc::downgrade(self);
            b.connect_clicked(move |_| {
                if let Some(v) = w.upgrade() {
                    *v.tag.borrow_mut() = (t != "all").then(|| t.clone());
                    v.selected.set(0);
                    v.render_chips();
                    v.apply_filter();
                }
            });
            self.chips.insert(&b, -1);
        }
    }

    pub fn render(self: &Rc<Self>) {
        widgets::clear(&self.list);
        self.sel_idx.set(None);
        let data = self.data.borrow().clone();
        let Some(d) = data else {
            widgets::clear(&self.stats);
            widgets::clear(&self.storage_card);
            self.storage_card.set_visible(false);
            while let Some(c) = self.chips.first_child() {
                self.chips.remove(&c);
            }
            self.list.append(&widgets::label("Reading your repos…", &["dim"]));
            self.rows.borrow_mut().clear();
            self.vis_indices.borrow_mut().clear();
            self.group_headers.borrow_mut().clear();
            return;
        };
        self.render_stats(&d);
        self.render_storage_card(&d);
        self.render_chips();

        if d.repos.is_empty() {
            let text = if d.scanning {
                "Reading your repos…"
            } else {
                "No git repos under inspection.roots. Point it at a folder of repos, like \"~/code/*\"."
            };
            let l = widgets::label(text, &["dim"]);
            l.set_wrap(true);
            l.set_margin_top(14);
            self.list.append(&l);
            self.rows.borrow_mut().clear();
            self.vis_indices.borrow_mut().clear();
            self.group_headers.borrow_mut().clear();
            return;
        }
        let mut rows = vec![];
        let mut headers = vec![];
        let mut group: Option<String> = None;
        let mut cur_group_idx: Option<usize> = None;
        let now = crate::board::now_corrected();
        for (repo_idx, r) in d.repos.iter().enumerate() {
            if group.as_ref() != Some(&r.group) {
                group = Some(r.group.clone());
                if !r.group.is_empty() {
                    let h = widgets::label(&r.group.to_uppercase(), &["hist-day"]);
                    self.list.append(&h);
                    cur_group_idx = Some(headers.len());
                    headers.push(h);
                } else {
                    cur_group_idx = None;
                }
            }
            let row = self.repo_row(r, repo_idx, cur_group_idx, now);
            self.list.append(&row.root);
            rows.push(row);
        }
        let empty = widgets::label("No repo matches the filter.", &["dim"]);
        empty.set_wrap(true);
        empty.set_margin_top(14);
        empty.set_visible(false);
        empty.set_widget_name("insp-empty");
        self.list.append(&empty);
        *self.rows.borrow_mut() = rows;
        *self.group_headers.borrow_mut() = headers;
        self.apply_filter();
    }

    fn apply_filter(&self) {
        let data = self.data.borrow();
        let Some(d) = data.as_ref() else { return };
        let filter = self.filter.borrow();
        let tag = self.tag.borrow();
        let rows = self.rows.borrow();
        let headers = self.group_headers.borrow();
        let mut group_vis = vec![false; headers.len()];
        let mut vis = vec![];
        for (i, row) in rows.iter().enumerate() {
            let r = &d.repos[row.repo_idx];
            let show = yard_core::inspect::matches(r, &filter) && tag.as_ref().is_none_or(|t| r.tags.contains(t));
            row.root.set_visible(show);
            if show {
                vis.push(i);
                if let Some(gi) = row.group_idx {
                    group_vis[gi] = true;
                }
            }
        }
        for (h, &show) in headers.iter().zip(&group_vis) {
            h.set_visible(show);
        }
        if let Some(last) = self.list.last_child() {
            if last.widget_name() == "insp-empty" {
                last.set_visible(vis.is_empty());
            }
        }
        drop(rows);
        drop(headers);
        drop(data);
        if !vis.is_empty() && self.selected.get() >= vis.len() {
            self.selected.set(vis.len() - 1);
        }
        *self.vis_indices.borrow_mut() = vis;
        self.highlight();
    }

    fn repo_row(self: &Rc<Self>, r: &Repo, repo_idx: usize, group_idx: Option<usize>, now: f64) -> RepoRow {
        let outer = gtk::Box::new(gtk::Orientation::Vertical, 6);
        outer.add_css_class("row");
        let line = gtk::Box::new(gtk::Orientation::Horizontal, 10);
        line.append(&lamp_widget(r.lamp));
        let name = widgets::label(&r.name, &["who"]);
        name.set_width_chars(18);
        name.set_max_width_chars(18);
        name.set_ellipsize(gtk::pango::EllipsizeMode::End);
        line.append(&name);
        let text = gtk::Box::new(gtk::Orientation::Vertical, 0);
        text.set_hexpand(true);
        let head = widgets::label(&r.headline, &["what"]);
        head.set_ellipsize(gtk::pango::EllipsizeMode::End);
        if r.lamp == Lamp::Quiet {
            head.add_css_class("dim");
        }
        text.append(&head);
        let sub = widgets::label(&r.sub, &["dim"]);
        sub.set_ellipsize(gtk::pango::EllipsizeMode::End);
        text.append(&sub);
        line.append(&text);
        let when = widgets::label(&r.status.last_commit.map(|t| span(now - t)).unwrap_or_default(), &["dim"]);
        when.set_valign(gtk::Align::Start);
        line.append(&when);
        outer.append(&line);
        let card_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let is_open = self.expanded.borrow().as_deref() == Some(r.dir.as_str());
        let card_built = Cell::new(is_open);
        if is_open {
            card_slot.append(&self.card(r, now));
        }
        card_slot.set_visible(is_open);
        outer.append(&card_slot);
        let click = gtk::GestureClick::new();
        let w = Rc::downgrade(self);
        let dir = r.dir.clone();
        click.connect_released(move |_, _, _, _| {
            if let Some(v) = w.upgrade() {
                let pos = {
                    let rows = v.rows.borrow();
                    v.vis_indices.borrow().iter().position(|&ri| rows[ri].dir == dir)
                };
                if let Some(pos) = pos {
                    v.selected.set(pos);
                    v.toggle();
                }
            }
        });
        line.add_controller(click);
        RepoRow { root: outer, card_slot, card_built, repo_idx, dir: r.dir.clone(), group_idx }
    }

    fn section(title: &str) -> gtk::Box {
        let b = gtk::Box::new(gtk::Orientation::Vertical, 3);
        b.append(&widgets::label(title, &["section"]));
        b
    }

    fn card(self: &Rc<Self>, r: &Repo, now: f64) -> gtk::Box {
        let card = gtk::Box::new(gtk::Orientation::Vertical, 10);
        card.set_margin_start(24);
        card.set_margin_bottom(4);
        let s = &r.status;

        // Now.
        let sec = Self::section("NOW");
        let facts = gtk::FlowBox::new();
        facts.set_selection_mode(gtk::SelectionMode::None);
        facts.set_max_children_per_line(8);
        facts.set_column_spacing(5);
        facts.set_row_spacing(4);
        facts.set_halign(gtk::Align::Start);
        let chip = |text: &str, class: &str| {
            let c = widgets::label(text, &["badge"]);
            if !class.is_empty() {
                c.add_css_class(class);
            }
            c
        };
        facts.insert(&chip(&s.branch, ""), -1);
        for f in &r.findings {
            let class = match f.severity {
                Severity::Act => "stop",
                Severity::Tidy => "caution",
                _ => "",
            };
            facts.insert(&chip(&f.text, class), -1);
        }
        if s.dirty == 0 {
            facts.insert(&chip("clean", "go"), -1);
        }
        if s.has_remotes && s.unpushed == 0 && s.ahead == 0 {
            facts.insert(&chip("pushed", "go"), -1);
        }
        sec.append(&facts);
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
            let l = widgets::label(&t, &["dim"]);
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            sec.append(&l);
        }
        card.append(&sec);

        if let Some(sig) = &r.signals {
            if !sig.hotspots.is_empty() {
                let sec = Self::section("HOTSPOTS · CHANGES · FIXES");
                let grid = gtk::Grid::new();
                grid.set_column_spacing(14);
                grid.set_row_spacing(1);
                for (i, h) in sig.hotspots.iter().take(6).enumerate() {
                    let f = widgets::label(&h.file, &[]);
                    f.set_hexpand(true);
                    f.set_ellipsize(gtk::pango::EllipsizeMode::Start);
                    let c = widgets::label(&h.changes.to_string(), &["dim"]);
                    c.set_xalign(1.0);
                    let x = widgets::label(&h.fixes.to_string(), &["caution"]);
                    x.set_xalign(1.0);
                    grid.attach(&f, 0, i as i32, 1, 1);
                    grid.attach(&c, 1, i as i32, 1, 1);
                    grid.attach(&x, 2, i as i32, 1, 1);
                }
                sec.append(&grid);
                card.append(&sec);
            }
            if sig.months.iter().any(|m| m.commits > 0) {
                let sec = Self::section("RHYTHM · COMMITS PER MONTH");
                let row = gtk::Box::new(gtk::Orientation::Horizontal, 12);
                row.append(&sparkline(
                    sig.months.iter().map(|m| m.commits).collect(),
                    sig.months.iter().map(|m| m.label.clone()).collect(),
                ));
                let note = widgets::label(&format!("{} commits in the window", sig.commits), &["dim"]);
                note.set_valign(gtk::Align::Center);
                row.append(&note);
                sec.append(&row);
                card.append(&sec);
            }
            let humans = sig.authors.iter().filter(|a| !a.bot).count();
            let others: Vec<_> = sig.authors.iter().filter(|a| !a.me).collect();
            if humans > 1 || (r.mine && !others.is_empty()) {
                let title = if humans > 1 { "PEOPLE" } else { "CONTRIBUTORS" };
                let sec = Self::section(title);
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
                    let l = widgets::label(&t, if !a.me && r.mine && a.month > 0 { &["caution"] } else { &[] });
                    l.set_ellipsize(gtk::pango::EllipsizeMode::End);
                    sec.append(&l);
                }
                if let Some(top) = sig.authors.first().filter(|a| humans > 1 && a.recent == 0 && !a.bot) {
                    sec.append(&widgets::label(&format!("{} wrote the most and has no commits in six months.", top.name), &["caution"]));
                }
                card.append(&sec);
            }
            if !sig.firefights.is_empty() {
                let sec = Self::section(&format!("FIREFIGHTING · {} THIS YEAR", sig.firefights.len()));
                for f in sig.firefights.iter().take(3) {
                    let l = widgets::label(f, &["dim"]);
                    l.set_ellipsize(gtk::pango::EllipsizeMode::End);
                    sec.append(&l);
                }
                card.append(&sec);
            }
            if !sig.output.is_empty() {
                let parts: Vec<String> = sig.output.iter().map(|o| format!("{} {}", o.dir, human(o.bytes))).collect();
                let sec = Self::section("BUILD OUTPUT");
                let l = widgets::label(&parts.join(" · "), &["dim"]);
                l.set_wrap(true);
                sec.append(&l);
                card.append(&sec);
            }
        }

        // Actions.
        // Hold actions one per line, so long labels never widen the panel.
        for a in &r.actions {
            let b = self.action_button(r, a.kind, a.key, &a.label);
            b.set_halign(gtk::Align::Start);
            card.append(&b);
        }
        let acts = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        let open = |text: &str, which: u8| {
            let b = gtk::Button::with_label(text);
            b.set_focusable(false);
            crate::board::name_key_button(&b, text);
            b.add_css_class("flat-chip");
            let w = Rc::downgrade(self);
            let dir = r.dir.clone();
            b.connect_clicked(move |_| {
                if let Some(v) = w.upgrade() {
                    v.act(if which == 0 { Action::Terminal(dir.clone()) } else { Action::Editor(dir.clone()) });
                }
            });
            b
        };
        acts.append(&open("t  terminal", 0));
        acts.append(&open("e  editor", 1));
        card.append(&acts);
        card
    }

    /// A hold-to-confirm button: press and hold (mouse or its key) until the
    /// bar fills.
    fn action_button(self: &Rc<Self>, r: &Repo, kind: ActionKind, key: char, text: &str) -> gtk::Box {
        let b = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(2).accessible_role(gtk::AccessibleRole::Button).build();
        b.add_css_class("insp-act");
        let l = widgets::label(&format!("{key}  {text} · hold"), &[]);
        b.append(&l);
        b.update_property(&[gtk::accessible::Property::Label(&format!("{text}, hold"))]);
        let bar = widgets::hold_bar();
        bar.set_visible(true);
        b.append(&bar);
        let press = gtk::GestureClick::new();
        let w = Rc::downgrade(self);
        let dir = r.dir.clone();
        let bar2 = bar.clone();
        press.set_button(1);
        press.connect_pressed(move |_, _, _, _| {
            if let Some(v) = w.upgrade() {
                v.start_hold(&dir, kind, None, bar2.clone());
            }
        });
        let w = Rc::downgrade(self);
        press.connect_update(move |g, seq| {
            if let Some(v) = w.upgrade().filter(|_| !crate::board::inside(g, seq)) {
                v.cancel_hold();
            }
        });
        let w = Rc::downgrade(self);
        press.connect_released(move |_, _, _, _| {
            if let Some(v) = w.upgrade() {
                v.cancel_hold();
            }
        });
        let w = Rc::downgrade(self);
        press.connect_cancel(move |_, _| {
            if let Some(v) = w.upgrade() {
                v.cancel_hold();
            }
        });
        b.add_controller(press);
        b
    }

    fn start_hold(&self, dir: &str, kind: ActionKind, key: Option<u32>, bar: gtk::ProgressBar) {
        *self.hold.borrow_mut() =
            Some(Held { dir: dir.to_string(), kind, hold: widgets::Hold::new(key, Instant::now(), widgets::HOLD), bar });
        if let Some(cb) = self.on_hold.borrow().clone() {
            cb();
        }
    }

    pub fn cancel_hold(&self) -> bool {
        match self.hold.borrow_mut().take() {
            Some(h) => {
                h.bar.set_fraction(0.0);
                true
            }
            None => false,
        }
    }

    /// Every frame: fills the held button's bar, and fires when it is full.
    pub fn tick(&self) {
        let fired = {
            let hold = self.hold.borrow();
            let Some(h) = hold.as_ref() else { return };
            // The rows were redrawn under the hold: it has no button any more.
            if h.bar.root().is_none() {
                drop(hold);
                self.cancel_hold();
                return;
            }
            let now = Instant::now();
            h.bar.set_fraction(h.hold.progress(now));
            h.hold.done(now)
        };
        if fired {
            if let Some(h) = self.hold.borrow_mut().take() {
                h.bar.set_fraction(0.0);
                self.act(Action::Act(h.dir, h.kind));
            }
        }
    }

    /// An action key went down: starts the hold for the open card's action.
    pub fn key_down(&self, c: char, code: u32) {
        let Some(&ri) = self.vis_indices.borrow().get(self.selected.get()) else { return };
        let rows = self.rows.borrow();
        let Some(row) = rows.get(ri) else { return };
        if self.expanded.borrow().as_deref() != Some(row.dir.as_str()) {
            return;
        }
        let data = self.data.borrow();
        let Some(repo) = data.as_ref().and_then(|d| d.repos.get(row.repo_idx)) else { return };
        let Some(idx) = repo.actions.iter().position(|a| a.key == c) else { return };
        // The action's bar is the progress bar inside its button, in order.
        let mut bars = vec![];
        collect_bars(row.root.upcast_ref(), &mut bars);
        if let Some(bar) = bars.get(idx).cloned() {
            self.start_hold(&repo.dir, repo.actions[idx].kind, Some(code), bar);
        }
    }

    /// A key came up. Returns true when that ended a hold early.
    pub fn key_up(&self, code: u32) -> bool {
        let mine = self.hold.borrow().as_ref().is_some_and(|h| h.hold.held_by(&code));
        mine && self.cancel_hold()
    }

    pub fn toggle(self: &Rc<Self>) {
        let Some(&ri) = self.vis_indices.borrow().get(self.selected.get()) else { return };
        let (dir, prev_dir) = {
            let rows = self.rows.borrow();
            let dir = rows.get(ri).map(|r| r.dir.clone());
            let prev = self.expanded.borrow().clone();
            (dir, prev)
        };
        let next = if prev_dir == dir { None } else { dir };
        *self.expanded.borrow_mut() = next.clone();
        if let Some(prev) = prev_dir.as_deref() {
            if next.as_deref() != Some(prev) {
                for r in self.rows.borrow().iter() {
                    if r.dir == prev {
                        r.card_slot.set_visible(false);
                        break;
                    }
                }
            }
        }
        if let Some(open_dir) = next.as_deref() {
            let info = {
                let rows = self.rows.borrow();
                rows.get(ri).filter(|r| r.dir == open_dir).map(|r| (r.card_slot.clone(), r.card_built.get(), r.repo_idx))
            };
            if let Some((slot, built, repo_idx)) = info {
                if !built {
                    let data = self.data.borrow().clone();
                    if let Some(repo) = data.as_ref().and_then(|d| d.repos.get(repo_idx)) {
                        slot.append(&self.card(repo, crate::board::now_corrected()));
                        if let Some(r) = self.rows.borrow().get(ri) {
                            r.card_built.set(true);
                        }
                    }
                }
                slot.set_visible(true);
            }
        }
        self.highlight();
        let w = Rc::downgrade(self);
        glib::idle_add_local_once(move || {
            if let Some(v) = w.upgrade() {
                v.scroll_to_selected();
            }
        });
    }

    pub fn move_sel(&self, d: i32) {
        let n = self.vis_indices.borrow().len() as i32;
        if n == 0 {
            return;
        }
        self.selected.set((self.selected.get() as i32 + d).clamp(0, n - 1) as usize);
        self.highlight();
        self.scroll_to_selected();
    }

    fn scroll_to_selected(&self) {
        let Some(&ri) = self.vis_indices.borrow().get(self.selected.get()) else { return };
        let rows = self.rows.borrow();
        let Some(row) = rows.get(ri) else { return };
        let Some(b) = row.root.compute_bounds(&self.list) else { return };
        let adj = self.scroller.vadjustment();
        let (y, h) = (b.y() as f64, b.height() as f64);
        if y < adj.value() {
            adj.set_value(y);
        } else if y + h > adj.value() + adj.page_size() {
            adj.set_value(y + h - adj.page_size());
        }
    }

    fn highlight(&self) {
        let vis = self.vis_indices.borrow();
        let rows = self.rows.borrow();
        let cur_ri = vis.get(self.selected.get()).copied();
        let prev_ri = self.sel_idx.replace(cur_ri);
        if prev_ri == cur_ri {
            return;
        }
        if let Some(r) = prev_ri.and_then(|i| rows.get(i)) {
            r.root.remove_css_class("selected");
        }
        if let Some(r) = cur_ri.and_then(|i| rows.get(i)) {
            r.root.add_css_class("selected");
        }
    }

    pub fn selected_dir(&self) -> Option<String> {
        let &ri = self.vis_indices.borrow().get(self.selected.get())?;
        self.rows.borrow().get(ri).map(|r| r.dir.clone())
    }

    pub fn reset_scroll(&self) {
        self.scroller.vadjustment().set_value(0.0);
    }
}

fn collect_bars(w: &gtk::Widget, out: &mut Vec<gtk::ProgressBar>) {
    if let Some(b) = w.downcast_ref::<gtk::ProgressBar>() {
        out.push(b.clone());
    }
    let mut c = w.first_child();
    while let Some(ch) = c {
        collect_bars(&ch, out);
        c = ch.next_sibling();
    }
}
