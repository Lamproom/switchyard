//! The log page: a task's log, opened on its first real error.

use crate::board::name_key_button;
use bar_anchor::palette::{self, hex, mix};
use bar_anchor::widgets::set_status;
use gtk::prelude::*;
use std::cell::{Cell, RefCell};
use std::path::Path;
use yard_core::logtail::{Change, LogTail};
use yard_core::model::{Phase, TaskView};

pub struct LogView {
    pub root: gtk::Box,
    lamp: gtk::Label,
    name: gtk::Label,
    message: gtk::Label,
    text: gtk::TextView,
    scroller: gtk::ScrolledWindow,
    pub copy_btn: gtk::Button,
    pub open_btn: gtk::Button,
    pub run_btn: gtk::Button,
    pub follow_btn: gtk::Button,
    pub ack_btn: gtk::Button,
    pub back_btn: gtk::Button,
    pub task: RefCell<Option<String>>,
    pub follow: Cell<bool>,
    tail: RefCell<LogTail>,
    scroll_mark: RefCell<Option<gtk::TextMark>>,
    last_head: RefCell<Option<(bar_anchor::widgets::Status, String, String, bool, bool, Option<u32>, bool, bool, bool, bool)>>,
}

fn button(label: &str) -> gtk::Button {
    let b = gtk::Button::with_label(label);
    b.set_focusable(false);
    name_key_button(&b, label);
    b
}

/// A button whose label starts with its key, which can change.
fn relabel(b: &gtk::Button, label: &str) {
    b.set_label(label);
    name_key_button(b, label);
}

impl LogView {
    pub fn new() -> LogView {
        let root = gtk::Box::new(gtk::Orientation::Vertical, 8);
        let head = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        head.add_css_class("loghead");
        let lamp = gtk::Label::builder().label("●").accessible_role(gtk::AccessibleRole::Presentation).build();
        lamp.add_css_class("lamp");
        let name = gtk::Label::new(None);
        name.add_css_class("name");
        let message = gtk::Label::new(None);
        message.set_ellipsize(gtk::pango::EllipsizeMode::End);
        message.set_hexpand(true);
        message.set_xalign(0.0);
        head.append(&lamp);
        head.append(&name);
        head.append(&message);

        let text = gtk::TextView::new();
        text.set_editable(false);
        text.set_cursor_visible(false);
        text.set_monospace(true);
        text.set_wrap_mode(gtk::WrapMode::WordChar);
        text.add_css_class("log");
        text.set_left_margin(10);
        text.set_right_margin(10);
        text.set_top_margin(8);
        text.set_bottom_margin(8);
        text.set_focusable(false);
        let buf = text.buffer();
        let table = buf.tag_table();
        // The error block is a red well with light red text, readable at 4.5:1.
        let pal = palette::active();
        let err_bg = hex(mix(pal.well, pal.stop, 0.25));
        let err_fg = hex(mix(pal.stop, pal.bright, 0.7));
        table.add(&gtk::TextTag::builder().name("err").paragraph_background(err_bg.as_str()).foreground(err_fg.as_str()).build());
        table.add(&gtk::TextTag::builder().name("mark").foreground(hex(pal.frost).as_str()).build());
        table.add(&gtk::TextTag::builder().name("good").foreground(hex(pal.go).as_str()).build());
        table.add(&gtk::TextTag::builder().name("bad").foreground(hex(pal.stop).as_str()).build());

        let scroller = gtk::ScrolledWindow::new();
        scroller.set_child(Some(&text));
        scroller.set_min_content_height(300);
        scroller.set_propagate_natural_height(false);
        scroller.set_vexpand(true);
        scroller.add_css_class("well");

        // Wraps on a narrow panel.
        let actions = gtk::FlowBox::new();
        actions.set_selection_mode(gtk::SelectionMode::None);
        actions.set_max_children_per_line(6);
        actions.set_column_spacing(6);
        actions.set_row_spacing(6);
        actions.set_halign(gtk::Align::Start);
        actions.add_css_class("actions");
        let copy_btn = button("y  copy error");
        let open_btn = button("e  open");
        let run_btn = button("r  run again");
        let follow_btn = button("f  follow");
        let ack_btn = button("a  acknowledge");
        let back_btn = button("esc  back");
        for b in [&copy_btn, &open_btn, &run_btn, &follow_btn, &ack_btn, &back_btn] {
            actions.insert(b, -1);
            if let Some(c) = b.parent() {
                c.set_focusable(false);
            }
        }

        root.append(&head);
        root.append(&scroller);
        root.append(&actions);
        LogView {
            root,
            lamp,
            name,
            message,
            text,
            scroller,
            copy_btn,
            open_btn,
            run_btn,
            follow_btn,
            ack_btn,
            back_btn,
            task: RefCell::new(None),
            follow: Cell::new(false),
            tail: RefCell::new(LogTail::default()),
            scroll_mark: RefCell::new(None),
            last_head: RefCell::new(None),
        }
    }

    pub fn update_head(&self, v: &TaskView) {
        let tone = crate::tile::status_of(v);
        let now = crate::board::now_corrected();
        let failure = yard_core::status::failure(v);
        let is_fail = failure.is_some();
        let msg = failure.unwrap_or_else(|| yard_core::status::status_line(v, now));
        // A run can fail while its log is open.
        if self.task.borrow().as_deref() == Some(v.id.as_str())
            && self.tail.borrow_mut().set_error(v.error.as_ref().map(|e| e.text.as_str()))
        {
            self.highlight(0);
        }
        let has_err = v.error.is_some();
        let err_line = v.error.as_ref().and_then(|e| e.line);
        let show_ack = v.phase == Phase::Failed;
        let show_open = v.machine.is_none();
        let follow = self.follow.get();
        let show_run = yard_core::status::can_run(v);
        let key = (tone, v.label.clone(), msg, is_fail, has_err, err_line, show_ack, show_open, follow, show_run);
        let prev = self.last_head.borrow();
        if prev.as_ref() == Some(&key) {
            return;
        }
        let prev_ref = prev.as_ref();
        if prev_ref.is_none_or(|p| p.0 != key.0) {
            set_status(&self.lamp, key.0);
        }
        if prev_ref.is_none_or(|p| p.1 != key.1) {
            self.name.set_text(&key.1);
        }
        if prev_ref.is_none_or(|p| p.2 != key.2) {
            self.message.set_text(&key.2);
        }
        if prev_ref.is_none_or(|p| p.3 != key.3) {
            if key.3 {
                self.message.add_css_class("stop");
            } else {
                self.message.remove_css_class("stop");
            }
        }
        if prev_ref.is_none_or(|p| p.4 != key.4) {
            relabel(&self.copy_btn, if key.4 { "y  copy error" } else { "y  copy tail" });
            if key.4 {
                self.copy_btn.add_css_class("danger");
            } else {
                self.copy_btn.remove_css_class("danger");
            }
        }
        if prev_ref.is_none_or(|p| p.5 != key.5) {
            match key.5 {
                Some(l) => relabel(&self.open_btn, &format!("e  open :{l}")),
                None => relabel(&self.open_btn, "e  open repo"),
            }
        }
        if prev_ref.is_none_or(|p| p.6 != key.6) {
            if let Some(c) = self.ack_btn.parent() {
                c.set_visible(key.6);
            }
        }
        // Another machine's repo is not here to open.
        if prev_ref.is_none_or(|p| p.7 != key.7) {
            if let Some(c) = self.open_btn.parent() {
                c.set_visible(key.7);
            }
        }
        if prev_ref.is_none_or(|p| p.8 != key.8) {
            if key.8 {
                self.follow_btn.add_css_class("active");
            } else {
                self.follow_btn.remove_css_class("active");
            }
        }
        if prev_ref.is_none_or(|p| p.9 != key.9) {
            if let Some(c) = self.run_btn.parent() {
                c.set_visible(key.9);
            }
        }
        drop(prev);
        *self.last_head.borrow_mut() = Some(key);
    }

    /// Clears the loaded log buffer when the drawer stays hidden.
    pub fn clear_cache(&self) {
        if let Some(old) = self.scroll_mark.borrow_mut().take() {
            if !old.is_deleted() {
                self.text.buffer().delete_mark(&old);
            }
        }
        *self.tail.borrow_mut() = LogTail::default();
        self.text.buffer().set_text("");
        *self.last_head.borrow_mut() = None;
    }

    /// Loads a task's log and scrolls to its first error.
    pub fn load(&self, v: &TaskView) {
        *self.task.borrow_mut() = Some(v.id.clone());
        self.follow.set(matches!(v.phase, Phase::Building | Phase::Running));
        let path = Path::new(&v.log);
        let mut tail = match &v.machine {
            // Read through the daemon, over the link: the board feeds it.
            Some(m) => LogTail::remote(&v.id, &format!("Reading the log of {} on {m}…", v.label)),
            None => LogTail::open(path).unwrap_or_else(|| {
                LogTail::placeholder(path, &format!("No log yet for {}.\nIt will appear at {} on the first run.", v.label, v.log))
            }),
        };
        tail.set_error(v.error.as_ref().map(|e| e.text.as_str()));
        *self.tail.borrow_mut() = tail;
        self.show_all();
        match self.tail.borrow().error() {
            Some(i) => self.scroll_to_line(i),
            None => self.scroll_to_end(),
        }
        self.update_head(v);
    }

    fn show_all(&self) {
        self.text.buffer().set_text(&self.tail.borrow().lines().join("\n"));
        self.highlight(0);
    }

    fn highlight(&self, from_line: usize) {
        let buf = self.text.buffer();
        let tail = self.tail.borrow();
        for (i, l) in tail.lines().iter().enumerate().skip(from_line) {
            let tag = if l.starts_with("===== build ok") || l.starts_with("===== run ended · exit 0") {
                "good"
            } else if l.starts_with("===== exit") || l.starts_with("===== run ended") {
                "bad"
            } else if l.starts_with("=====") {
                "mark"
            } else {
                continue;
            };
            if let (Some(s), Some(mut e)) = (buf.iter_at_line(i as i32), buf.iter_at_line(i as i32)) {
                e.forward_to_line_end();
                buf.apply_tag_by_name(tag, &s, &e);
            }
        }
        if let Some(r) = tail.error_block() {
            if let (Some(s), Some(mut e)) = (buf.iter_at_line(r.start as i32), buf.iter_at_line(r.end as i32 - 1)) {
                e.forward_to_line_end();
                buf.apply_tag_by_name("err", &s, &e);
            }
        }
    }

    fn scroll_to_line(&self, line: usize) {
        let buf = self.text.buffer();
        if let Some(old) = self.scroll_mark.borrow_mut().take() {
            if !old.is_deleted() {
                buf.delete_mark(&old);
            }
        }
        let Some(iter) = buf.iter_at_line(line.saturating_sub(3) as i32) else { return };
        let mark = buf.create_mark(None, &iter, true);
        *self.scroll_mark.borrow_mut() = Some(mark.clone());
        let tv = self.text.clone();
        let buf_cb = buf.clone();
        gtk::glib::idle_add_local_once(move || {
            if !mark.is_deleted() {
                tv.scroll_to_mark(&mark, 0.0, true, 0.0, 0.0);
                buf_cb.delete_mark(&mark);
            }
        });
    }

    fn scroll_to_end(&self) {
        let adj = self.scroller.vadjustment();
        gtk::glib::idle_add_local_once(move || {
            adj.set_value(adj.upper() - adj.page_size());
        });
    }

    /// Where the next read of a log on another machine starts (`None`: its
    /// end); none when the log is here.
    pub fn remote_from(&self) -> Option<Option<u64>> {
        let t = self.tail.borrow();
        t.is_remote().then(|| t.next_from())
    }

    /// Takes a read of a log on another machine, or why there was none.
    pub fn feed(&self, got: Result<yard_core::logtail::LogChunk, String>) {
        let change = match got {
            Ok(c) => self.tail.borrow_mut().feed(&c),
            Err(why) => {
                // Said once, where the log would be; the next read tries again.
                if self.tail.borrow().next_from().is_some() {
                    return;
                }
                let id = self.task.borrow().clone().unwrap_or_default();
                *self.tail.borrow_mut() = LogTail::remote(&id, &why);
                Change::Restarted
            }
        };
        self.show_change(change);
    }

    /// Whether the task's log is another file by now.
    pub fn moved(&self, v: &TaskView) -> bool {
        self.tail.borrow().moved(&v.log)
    }

    /// Appends whatever the log gained since the last read.
    pub fn poll(&self) {
        let change = self.tail.borrow_mut().poll();
        self.show_change(change);
    }

    fn show_change(&self, change: Change) {
        if let Change::Trimmed { dropped, .. } = change {
            let buf = self.text.buffer();
            if let Some(mut to) = buf.iter_at_line(dropped as i32) {
                buf.delete(&mut buf.start_iter(), &mut to);
            }
        }
        match change {
            Change::None => return,
            Change::Restarted => self.show_all(),
            Change::Added(from) | Change::Trimmed { from, .. } => {
                let buf = self.text.buffer();
                let text = self.tail.borrow().lines()[from..].join("\n");
                if (from as i32) < buf.line_count() {
                    if let Some(mut s) = buf.iter_at_line(from as i32) {
                        buf.delete(&mut s, &mut buf.end_iter());
                        buf.insert(&mut s, &text);
                    }
                } else {
                    buf.insert(&mut buf.end_iter(), &format!("\n{text}"));
                }
                self.highlight(from);
            }
        }
        if self.follow.get() {
            self.scroll_to_end();
        }
    }

    pub fn toggle_follow(&self) {
        let on = !self.follow.get();
        self.follow.set(on);
        if let Some(head) = self.last_head.borrow_mut().as_mut() {
            head.8 = on;
        }
        if on {
            self.follow_btn.add_css_class("active");
            self.scroll_to_end();
        } else {
            self.follow_btn.remove_css_class("active");
        }
    }

    /// The error line plus a few lines of context, or the last lines.
    pub fn error_excerpt(&self) -> String {
        self.tail.borrow().excerpt()
    }

    /// Whether the excerpt is the error, rather than the end of the log.
    pub fn has_error(&self) -> bool {
        self.tail.borrow().error().is_some()
    }

    /// The text selected with the mouse.
    pub fn selection(&self) -> Option<String> {
        let buf = self.text.buffer();
        let (a, b) = buf.selection_bounds()?;
        Some(buf.text(&a, &b, false).to_string())
    }

    pub fn scroll_by(&self, pages: f64) {
        let adj = self.scroller.vadjustment();
        adj.set_value((adj.value() + adj.page_size() * pages).clamp(0.0, adj.upper() - adj.page_size()));
    }
}
