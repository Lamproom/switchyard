//! The board: window, layout, state and input.

use crate::logview::LogView;
use crate::tile::Tile;
use bar_anchor::drawer::{Close, Drawer, Opening, Options, Presence, ToggleAction};
use bar_anchor::keys::Press as KeyPress;
use bar_anchor::motion::{self, animations_enabled, Motion};
use bar_anchor::widgets::{self, Footer, Notice, Tabs, Tone, TOAST};
use gtk::prelude::*;
use gtk::{gdk, glib};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;
use std::time::{Duration, Instant};
use yard_core::config::OpenOn;
use yard_core::grid;
use yard_core::keys::{self, Act, Ctx, Focus, Guard, Key, MenuKind, Mods, Page};
use yard_core::manifest::Confirm;
use yard_core::model::*;
use yard_core::press::{needs_hold, Hold, Press, RunArgs};
use yard_core::protocol::{AckPhase, Event, OpenWhat, Reply, Request};
use yard_core::search::{floor, rank, ranked, shelf_hay, split_tags};
use yard_core::status::confirm_for;

/// The board's own widgets; the rest is bar-anchor's shared look.
const APP_CSS: &str = include_str!("style.css");

pub enum Msg {
    /// Another app's drawer opened: close this one.
    OtherDrawerOpened,
    /// A coalesced snapshot is waiting in the shared slot.
    SnapshotReady,
    Event(Event),
    Connected,
    Disconnected,
    Reply(Box<Reply>),
    Shelf(ShelfData),
    History(yard_core::protocol::HistoryData),
    Inspection(yard_core::inspect::InspectionData),
    /// A piece of a log on another machine, for the task it was asked for.
    /// For the log opened as this many-th (`log_open`).
    Log(u64, Result<yard_core::logtail::LogChunk, String>),
}

thread_local! {
    static CLOCK_SKEW: Cell<f64> = const { Cell::new(0.0) };
}

/// The daemon's idea of "now", so elapsed times match its timestamps.
pub fn now_corrected() -> f64 {
    now() + CLOCK_SKEW.with(|c| c.get())
}

#[derive(Clone, PartialEq)]
enum Mode {
    Overview,
    Grid,
    Log(String),
    Shelf,
    History,
    Strip(String),
    Inspection,
}

/// What each position in the tab row opens.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TabKind {
    Overview,
    Tasks,
    History,
    Inspection,
    Shelf,
}

#[derive(Clone)]
enum Action {
    Run { run: RunArgs, confirm: Confirm },
    Custom(String),
    Log,
    Editor,
    Terminal,
    CopyCommand,
    Shelve(bool),
}

struct MenuItem {
    label: String,
    detail: String,
    key: Option<char>,
    action: Action,
    star: Option<(String, String, bool)>,
    class: Option<&'static str>,
}

struct Menu {
    id: String,
    items: Vec<MenuItem>,
    list: gtk::ListBox,
    scroller: gtk::ScrolledWindow,
    /// Hold progress, on the rows that have to be held.
    bars: Vec<Option<gtk::ProgressBar>>,
    entry: Option<(gtk::Entry, Option<String>)>,
}

impl Menu {
    fn selected(&self) -> usize {
        self.list.selected_row().map(|r| r.index().max(0) as usize).unwrap_or(0)
    }

    fn kind(&self) -> MenuKind {
        match &self.entry {
            Some((_, Some(_))) => MenuKind::Value,
            Some((_, None)) => MenuKind::TypeName,
            None => MenuKind::Choices {
                digits: self.items.iter().any(|i| i.key.is_some_and(|k| k.is_ascii_digit())),
                stars: self.items.iter().any(|i| i.star.is_some()),
                hold: self.items.get(self.selected()).is_some_and(MenuItem::guarded),
            },
        }
    }
}

impl MenuItem {
    /// Runs only after being held.
    fn guarded(&self) -> bool {
        matches!(self.action, Action::Run { confirm: Confirm::Hold, .. })
    }
}

#[derive(Clone, PartialEq)]
enum ShelfRow {
    /// A section title.
    Header,
    Task(String),
    Tool(String),
    Bind(String),
}

pub struct Board {
    /// The layer-shell window, its stage and spring, and the click-outside
    /// watch, wired the way every drawer is.
    drawer: Rc<Drawer>,
    window: gtk::ApplicationWindow,
    tabs: Tabs<TabKind>,
    /// The offline banner, and what stands until it is fixed (a version
    /// mismatch, a message the board cannot read).
    notice: Notice,
    panel: gtk::Box,
    search: gtk::Entry,
    problems: gtk::Label,
    line: Rc<crate::lineview::LineView>,
    top_line_slot: gtk::Box,
    top_line_scroller: gtk::ScrolledWindow,
    stack: gtk::Stack,
    flow: gtk::FlowBox,
    /// Every machine's probes, under the Monitors chip.
    monitors: crate::monitorview::MonitorView,
    grid_scroller: gtk::ScrolledWindow,
    empty: gtk::Label,
    log: LogView,
    /// A read of a log on another machine is under way, and when the last
    /// one began.
    log_fetch: Cell<(bool, Option<Instant>)>,
    /// Counts the logs opened: a read asked for by one closed since says
    /// nothing about the one that is open.
    log_open: Cell<u64>,
    /// The task whose log is open, as the last snapshot that had it did.
    log_task: RefCell<Option<TaskView>>,
    shelf_list: gtk::ListBox,
    shelf_scroller: gtk::ScrolledWindow,
    history: Rc<crate::historyview::HistoryView>,
    history_rev: Cell<u64>,
    inspect: Rc<crate::inspectview::InspectView>,
    inspect_rev: Cell<u64>,
    overview: Rc<crate::overviewview::OverviewView>,
    /// The open log came from the Overview, so leaving it goes back there.
    log_from_overview: Cell<bool>,
    recent: gtk::Box,
    recent_shown: RefCell<Vec<(String, String)>>,
    footer: Footer,
    menu_holder: gtk::Box,
    tx: async_channel::Sender<Msg>,
    pending_snap: std::sync::Arc<std::sync::Mutex<Option<Snapshot>>>,
    ipc_tx: std::sync::mpsc::Sender<(Request, bool)>,

    snap: RefCell<Option<Snapshot>>,
    tiles: RefCell<HashMap<String, Rc<Tile>>>,
    order: RefCell<Vec<String>>,
    /// The chips picked on the Tasks tab, by name; none is "All". Unset
    /// until the first snapshot says which chip comes first.
    picked: RefCell<Option<Vec<String>>>,
    chips: bar_anchor::kit::WrapBox,
    /// What the chip row shows, so it is rebuilt only when that changes.
    chips_shown: RefCell<Vec<String>>,
    last_problems_key: RefCell<Vec<(String, String)>>,
    last_standing_notice: RefCell<Option<String>>,
    suppress_search: Cell<bool>,
    hide_clear_timer: RefCell<Option<glib::SourceId>>,
    shelf_debounce: RefCell<Option<glib::SourceId>>,
    mode: RefCell<Mode>,
    /// The selected tile's task.
    selected: RefCell<Option<String>>,
    hints: RefCell<Vec<(char, String)>>,
    menu: RefCell<Option<Menu>>,
    shelf: RefCell<Option<ShelfData>>,
    shelf_rows: RefCell<Vec<ShelfRow>>,
    hold: RefCell<Option<Hold<u32>>>,
    press: RefCell<Option<Press>>,
    log_guard: Cell<Guard>,
    /// When the newest failure that opened by itself failed.
    failure_shown: Cell<f64>,
    dirty_render: Cell<bool>,
    anim_timer: RefCell<Option<glib::SourceId>>,
    in_anim: Cell<bool>,
    connected: Cell<bool>,
}

/// Requests that may block on git or remote peers go off the serial IPC lane.
fn is_slow_req(req: &Request) -> bool {
    match req {
        Request::InspectAct { .. } | Request::InspectRefresh => true,
        Request::Run { id, .. } | Request::Stop { id, .. } | Request::Ack { id: Some(id), .. } => id.contains('.'),
        _ => false,
    }
}

impl Board {
    pub fn new(
        app: &gtk::Application,
        tx: async_channel::Sender<Msg>,
        pending_snap: std::sync::Arc<std::sync::Mutex<Option<Snapshot>>>,
    ) -> Rc<Board> {
        let (ipc_tx, ipc_rx) = std::sync::mpsc::channel::<(Request, bool)>();
        let ipc_reply_tx = tx.clone();
        let _ = std::thread::Builder::new().name("yard-board-ipc".into()).spawn(move || {
            for (req, report) in ipc_rx {
                let r = yard_core::protocol::request(&req).unwrap_or_else(|e| Reply::err(format!("{e:#}")));
                if report && !(r.ok && r.message.is_none()) {
                    let _ = ipc_reply_tx.send_blocking(Msg::Reply(Box::new(r)));
                }
            }
        });
        // ---- header
        // More tabs than fit scroll, by wheel and to the active one.
        let tabs = Tabs::new(&[], true);
        let search = gtk::Entry::new();
        search.add_css_class("search");
        search.set_placeholder_text(Some("/  to filter"));
        search.set_width_chars(13);
        search.set_focusable(true);
        search.update_property(&[gtk::accessible::Property::Label("Filter")]);
        let header = gtk::Box::new(gtk::Orientation::Horizontal, 8);
        header.append(tabs.widget());
        header.append(&search);

        let notice = Notice::new();
        notice.widget().set_accessible_role(gtk::AccessibleRole::Alert);
        let problems = widgets::label("", &["strip"]);
        problems.add_css_class("caution");
        problems.set_visible(false);
        problems.set_wrap(true);

        // ---- main line
        let line = crate::lineview::LineView::new();
        let top_line_slot = gtk::Box::new(gtk::Orientation::Vertical, 0);
        let top_line_scroller = gtk::ScrolledWindow::new();
        top_line_scroller.set_child(Some(&top_line_slot));
        top_line_scroller.set_hscrollbar_policy(gtk::PolicyType::Never);
        top_line_scroller.set_propagate_natural_height(true);
        top_line_scroller.set_max_content_height(260);
        top_line_scroller.set_visible(false);

        // ---- grid
        let flow = gtk::FlowBox::new();
        flow.set_selection_mode(gtk::SelectionMode::None);
        flow.set_homogeneous(true);
        flow.set_min_children_per_line(2);
        flow.set_max_children_per_line(4);
        flow.set_column_spacing(8);
        flow.set_row_spacing(8);
        flow.set_valign(gtk::Align::Start);
        flow.set_focusable(false);
        let empty = widgets::label("", &["dim"]);
        empty.set_xalign(0.5);
        empty.set_margin_top(30);
        empty.set_margin_bottom(30);
        empty.set_wrap(true);
        empty.set_justify(gtk::Justification::Center);
        let monitors = crate::monitorview::MonitorView::new();
        let grid_box = gtk::Box::new(gtk::Orientation::Vertical, 0);
        grid_box.append(&flow);
        grid_box.append(&monitors.root);
        grid_box.append(&empty);
        let grid_scroller = gtk::ScrolledWindow::new();
        grid_scroller.set_child(Some(&grid_box));
        grid_scroller.set_hscrollbar_policy(gtk::PolicyType::Never);
        grid_scroller.set_propagate_natural_height(true);
        grid_scroller.set_max_content_height(560);
        grid_scroller.set_vexpand(true);
        // The Tasks tab's chips, above its tiles: they wrap, never scroll.
        let chips = bar_anchor::kit::WrapBox::new(6, 6);
        chips.add_css_class("chips");
        chips.set_focusable(false);
        chips.set_accessible_role(gtk::AccessibleRole::Group);
        chips.update_property(&[gtk::accessible::Property::Label("Tags")]);
        let grid_page = gtk::Box::new(gtk::Orientation::Vertical, 10);
        grid_page.append(&chips);
        grid_page.append(&grid_scroller);

        let log = LogView::new();

        let shelf_list = gtk::ListBox::new();
        shelf_list.set_selection_mode(gtk::SelectionMode::Single);
        let shelf_scroller = gtk::ScrolledWindow::new();
        shelf_scroller.set_child(Some(&shelf_list));
        shelf_scroller.set_hscrollbar_policy(gtk::PolicyType::Never);
        shelf_scroller.set_min_content_height(320);
        shelf_scroller.set_max_content_height(520);
        shelf_scroller.set_propagate_natural_height(true);
        shelf_scroller.add_css_class("shelf");

        let stack = gtk::Stack::new();
        stack.set_transition_type(gtk::StackTransitionType::SlideUpDown);
        stack.set_transition_duration(if animations_enabled() { 220 } else { 0 });
        stack.set_vhomogeneous(false);
        stack.set_hhomogeneous(false);
        stack.set_interpolate_size(true);
        stack.set_vexpand(true);
        stack.add_named(&grid_page, Some("grid"));
        stack.add_named(&log.root, Some("log"));
        stack.add_named(&shelf_scroller, Some("shelf"));
        let history = crate::historyview::HistoryView::new();
        stack.add_named(&history.feed_root, Some("history"));
        stack.add_named(&history.strip_root, Some("strip"));
        let inspect = crate::inspectview::InspectView::new();
        stack.add_named(&inspect.root, Some("inspection"));
        let overview = crate::overviewview::OverviewView::new();
        stack.add_named(&overview.root, Some("overview"));

        let recent = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        recent.add_css_class("recent");

        let footer = Footer::new();

        let body = gtk::Box::new(gtk::Orientation::Vertical, 10);
        body.append(&header);
        body.append(notice.widget());
        body.append(&problems);
        body.append(&top_line_scroller);
        body.append(&stack);
        body.append(&recent);
        body.append(footer.widget());

        let menu_holder = gtk::Box::new(gtk::Orientation::Vertical, 0);
        menu_holder.set_halign(gtk::Align::Center);
        menu_holder.set_valign(gtk::Align::Center);
        menu_holder.set_visible(false);

        let overlay = gtk::Overlay::new();
        overlay.set_child(Some(&body));
        overlay.add_overlay(&menu_holder);

        let panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
        panel.add_css_class("panel");
        panel.append(&overlay);
        panel.set_overflow(gtk::Overflow::Hidden);

        let options = Options {
            // Off layer-shell (a development run), room for the whole panel.
            plain_size: (680, 820),
            width: 640.0,
            max_height: 0.8,
            gap: 8.0,
            ..Options::new("switchyard", "Switchyard")
        };
        if !options.layer {
            eprintln!("yard-board: this compositor does not support wlr-layer-shell; the board opens as a plain window");
        }
        let drawer = Drawer::new(app, &panel, options);
        let window = drawer.window().clone();
        bar_anchor::look::install(&window, "switchyard", APP_CSS, Some(yard_core::paths::style_file()));
        let b = Rc::new(Board {
            drawer,
            window,
            tabs,
            notice,
            panel,
            search,
            problems,
            line,
            top_line_slot,
            top_line_scroller,
            stack,
            flow,
            monitors,
            grid_scroller,
            empty,
            log,
            log_fetch: Cell::new((false, None)),
            log_open: Cell::new(0),
            log_task: RefCell::new(None),
            shelf_list,
            shelf_scroller,
            history,
            history_rev: Cell::new(u64::MAX),
            inspect,
            inspect_rev: Cell::new(u64::MAX),
            overview,
            log_from_overview: Cell::new(false),
            recent,
            recent_shown: RefCell::new(vec![]),
            footer,
            menu_holder,
            tx,
            pending_snap,
            ipc_tx,
            snap: RefCell::new(None),
            tiles: RefCell::new(HashMap::new()),
            order: RefCell::new(vec![]),
            picked: RefCell::new(None),
            chips,
            chips_shown: RefCell::new(vec![]),
            last_problems_key: RefCell::new(vec![]),
            last_standing_notice: RefCell::new(None),
            suppress_search: Cell::new(false),
            hide_clear_timer: RefCell::new(None),
            shelf_debounce: RefCell::new(None),
            mode: RefCell::new(Mode::Grid),
            selected: RefCell::new(None),
            hints: RefCell::new(vec![]),
            menu: RefCell::new(None),
            shelf: RefCell::new(None),
            shelf_rows: RefCell::new(vec![]),
            hold: RefCell::new(None),
            press: RefCell::new(None),
            log_guard: Cell::new(Guard::default()),
            failure_shown: Cell::new(0.0),
            dirty_render: Cell::new(false),
            anim_timer: RefCell::new(None),
            in_anim: Cell::new(false),
            connected: Cell::new(false),
        });
        b.wire();
        b.set_mode(Mode::Overview);
        let w = Rc::downgrade(&b);
        b.overview.connect_action(move |a| {
            if let Some(b) = w.upgrade() {
                b.overview_action(a);
            }
        });
        let w = Rc::downgrade(&b);
        b.history.connect_action(move |a| {
            if let Some(b) = w.upgrade() {
                b.history_action(a);
            }
        });
        let w = Rc::downgrade(&b);
        b.inspect.connect_action(move |a| {
            if let Some(b) = w.upgrade() {
                b.inspect_action(a);
            }
        });
        let w = Rc::downgrade(&b);
        b.inspect.connect_hold(move || {
            if let Some(b) = w.upgrade() {
                b.ensure_anim_timer();
            }
        });
        b
    }

    pub fn open_flag(&self) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
        self.drawer.open_flag()
    }

    fn wire(self: &Rc<Self>) {
        // Whatever closed it (a click outside, Esc, another drawer, a
        // toggle), nothing pressed or held survives the close.
        let w = Rc::downgrade(self);
        self.drawer.on_close(move |_| {
            if let Some(b) = w.upgrade() {
                b.stop_anim_timer();
                b.let_go();
                b.close_menu();
                b.line.collapse_all();
            }
        });
        let w = Rc::downgrade(self);
        self.drawer.on_hidden(move || {
            if let Some(b) = w.upgrade() {
                b.schedule_cache_clear();
            }
        });
        // Clocks and the log's follow, only while open; the 16ms animation
        // timer runs only while something actually moves or is held.
        let w = Rc::downgrade(self);
        self.drawer.every(Duration::from_millis(500), move || {
            if let Some(b) = w.upgrade() {
                b.slow_tick();
            }
        });
        // The daemon hears whether the board is open, again after it restarts.
        self.drawer.set_presence(Presence::new(|visible| {
            let _ = yard_core::protocol::request(&Request::BoardVisible { visible });
        }));
        let w = Rc::downgrade(self);
        self.line.connect_open(move |id| {
            if let Some(b) = w.upgrade() {
                b.read_log(&id);
            }
        });

        // Keyboard: the drawers' convention (chords pass to GTK, a letter
        // acts once per press), then the board's own map.
        let w = Rc::downgrade(self);
        let keyboard = bar_anchor::keys::attach(&self.window, move |p| match w.upgrade() {
            Some(b) => b.key_pressed(p),
            None => glib::Propagation::Proceed,
        });
        let w = Rc::downgrade(self);
        keyboard.connect_chords(move |p| match w.upgrade() {
            Some(b) => b.chord_pressed(p),
            None => glib::Propagation::Proceed,
        });
        let w = Rc::downgrade(self);
        keyboard.connect_released(move |code| {
            if let Some(b) = w.upgrade() {
                b.key_released(code);
            }
        });
        // Without the keyboard a release is never heard of.
        let w = Rc::downgrade(self);
        keyboard.connect_inactive(move || {
            if let Some(b) = w.upgrade() {
                b.let_go();
            }
        });
        let w = Rc::downgrade(self);
        self.tabs.connect_selected(move |kind| {
            if let Some(b) = w.upgrade() {
                b.select_tab(kind);
            }
        });

        let w = Rc::downgrade(self);
        self.search.connect_changed(move |e| {
            if let Some(b) = w.upgrade() {
                if b.suppress_search.get() {
                    return;
                }
                // The "/" that focused the box can arrive as text too.
                let t = e.text();
                if t.starts_with('/') {
                    e.set_text(t.trim_start_matches('/'));
                    e.set_position(-1);
                    return;
                }
                if *b.mode.borrow() == Mode::Inspection {
                    b.inspect.set_filter(&b.search.text());
                    return;
                }
                *b.selected.borrow_mut() = None;
                if *b.mode.borrow() == Mode::Shelf {
                    b.shelf_list.unselect_all();
                    b.schedule_shelf_render();
                } else {
                    b.set_mode(Mode::Grid);
                    b.render_grid(false);
                }
                b.render_recent();
            }
        });
        let w = Rc::downgrade(self);
        self.search.connect_activate(move |_| {
            if let Some(b) = w.upgrade() {
                b.perform(keys::enter(b.page(), false), None);
            }
        });

        let w = Rc::downgrade(self);
        self.shelf_list.connect_row_activated(move |_, row| {
            if let Some(b) = w.upgrade() {
                b.activate_shelf_row(row.index(), false);
            }
        });

        // Log buttons.
        let w = Rc::downgrade(self);
        let act = move |k: char| {
            let w = w.clone();
            move |_: &gtk::Button| {
                if let Some(b) = w.upgrade() {
                    b.log_key(k);
                }
            }
        };
        self.log.copy_btn.connect_clicked(act('y'));
        self.log.open_btn.connect_clicked(act('e'));
        self.log.run_btn.connect_clicked(act('r'));
        self.log.follow_btn.connect_clicked(act('f'));
        self.log.ack_btn.connect_clicked(act('a'));
        self.log.back_btn.connect_clicked(act('\u{1b}'));
    }

    // ------------------------------------------------------------- messages

    fn schedule_cache_clear(self: &Rc<Self>) {
        if let Some(old) = self.hide_clear_timer.borrow_mut().take() {
            old.remove();
        }
        let w = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(Duration::from_secs(30), move || {
            let Some(b) = w.upgrade() else { return };
            *b.hide_clear_timer.borrow_mut() = None;
            if b.drawer.is_open() {
                return;
            }
            b.history.clear_cache();
            b.inspect.clear_cache();
            b.log.clear_cache();
            *b.shelf.borrow_mut() = None;
            b.history_rev.set(u64::MAX);
            b.inspect_rev.set(u64::MAX);
        });
        *self.hide_clear_timer.borrow_mut() = Some(id);
    }

    fn cancel_cache_clear(&self) {
        if let Some(old) = self.hide_clear_timer.borrow_mut().take() {
            old.remove();
        }
    }

    fn flush_shelf_render(self: &Rc<Self>) {
        if let Some(old) = self.shelf_debounce.borrow_mut().take() {
            old.remove();
            if *self.mode.borrow() == Mode::Shelf {
                self.render_shelf();
            }
        }
    }

    fn schedule_shelf_render(self: &Rc<Self>) {
        if let Some(old) = self.shelf_debounce.borrow_mut().take() {
            old.remove();
        }
        let w = Rc::downgrade(self);
        let id = glib::timeout_add_local_once(Duration::from_millis(50), move || {
            let Some(b) = w.upgrade() else { return };
            *b.shelf_debounce.borrow_mut() = None;
            if *b.mode.borrow() == Mode::Shelf {
                b.render_shelf();
            }
        });
        *self.shelf_debounce.borrow_mut() = Some(id);
    }

    fn drain_pending_snap(self: &Rc<Self>) {
        let s = self.pending_snap.lock().ok().and_then(|mut g| g.take());
        if let Some(s) = s {
            self.apply_snapshot(s);
        }
    }

    pub fn handle(self: &Rc<Self>, msg: Msg) {
        match msg {
            Msg::OtherDrawerOpened => self.hide(Close::OtherDrawer),
            Msg::SnapshotReady => self.drain_pending_snap(),
            Msg::Connected => {
                self.set_connected(true);
                self.drawer.reconnected();
            }
            Msg::Disconnected => self.set_connected(false),
            Msg::Reply(r) => {
                if let Some(e) = r.error {
                    self.toast(&e, true);
                } else if let Some(m) = r.message {
                    self.toast(&m, false);
                }
            }
            Msg::History(d) => {
                self.history.set_data(d);
            }
            Msg::Inspection(d) => self.inspect.set_data(d),
            Msg::Log(open, got) => {
                if open == self.log_open.get() {
                    self.log_fetch.set((false, self.log_fetch.get().1));
                    if matches!(*self.mode.borrow(), Mode::Log(_)) {
                        self.log.feed(got);
                    }
                }
            }
            Msg::Shelf(d) => {
                *self.shelf.borrow_mut() = Some(d);
                if *self.mode.borrow() == Mode::Shelf {
                    self.render_shelf();
                }
            }
            Msg::Event(ev) => {
                self.drain_pending_snap();
                match ev {
                    Event::Snapshot(s) => self.apply_snapshot(*s),
                    Event::Show { anchor } => self.show(anchor),
                    Event::Hide => self.hide(Close::Asked),
                    Event::Toggle { anchor } => match self.drawer.toggle(true) {
                        ToggleAction::Hide => self.hide(Close::Asked),
                        ToggleAction::Open | ToggleAction::Switch => self.show(anchor),
                        ToggleAction::Ignore => {}
                    },
                    Event::Bar(_) | Event::Peers { .. } | Event::RhSnapshot { .. } | Event::Undecoded { state: false } => {}
                    // Until a snapshot it can read says otherwise.
                    Event::Undecoded { state: true } => {
                        self.stand(Some("The daemon sent something this board cannot read: restart the board.".into()))
                    }
                }
            }
        }
    }

    fn set_connected(&self, on: bool) {
        self.connected.set(on);
        if on {
            self.notice.set_offline(None);
            self.panel.remove_css_class("stale-data");
        } else {
            self.notice.set_offline(Some("Not connected to the Switchyard daemon. This is the last it said; reconnecting."));
            self.panel.add_css_class("stale-data");
            self.let_go();
        }
    }

    /// Whether a request can be made now. Says so when it can't: what the
    /// board shows may be long out of date.
    fn online(&self) -> bool {
        let on = self.connected.get();
        if !on {
            self.toast("Not connected to the daemon. Nothing ran.", true);
        }
        on
    }

    /// Returns false when there is nobody to send it to.
    fn send(&self, req: Request) -> bool {
        if !self.online() {
            return false;
        }
        if is_slow_req(&req) {
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let r = yard_core::protocol::request(&req).unwrap_or_else(|e| Reply::err(format!("{e:#}")));
                if !(r.ok && r.message.is_none()) {
                    let _ = tx.send_blocking(Msg::Reply(Box::new(r)));
                }
            });
        } else {
            let _ = self.ipc_tx.send((req, true));
        }
        true
    }

    fn send_quiet(&self, req: Request) {
        let _ = self.ipc_tx.send((req, false));
    }

    fn apply_snapshot(self: &Rc<Self>, s: Snapshot) {
        CLOCK_SKEW.with(|c| c.set(s.now - now()));
        // Other machines' tiles after this one's.
        let s = grid::swarm(s);
        let geometry_changed = self.snap.borrow().as_ref().is_none_or(|o| o.board != s.board);
        if geometry_changed {
            self.drawer.set_geometry(s.board.width as f64, s.board.max_height, s.board.gap as f64);
            bar_anchor::look::set_font(s.board.font.as_deref());
        }
        *self.snap.borrow_mut() = Some(s);
        if !self.drawer.is_open() {
            self.dirty_render.set(true);
            return;
        }
        self.sync_snapshot_state();
        self.sync_revs();
        // What a finger is holding may have failed, or gone, meanwhile.
        let gone = self.hold.borrow().as_ref().is_some_and(|h| h.row.is_none() && !self.task(&h.id).is_some_and(|v| needs_hold(&v)));
        if gone {
            self.let_go();
        }
        self.render(false);
        self.ensure_anim_timer();
    }

    /// Shows what stands until it is fixed, or takes it away.
    fn stand(&self, notice: Option<String>) {
        if *self.last_standing_notice.borrow() != notice {
            self.notice.set_standing(notice.as_deref().map(|n| (n, Tone::Error)));
            *self.last_standing_notice.borrow_mut() = notice;
        }
    }

    fn sync_snapshot_state(&self) {
        let (notice, inspection_gone) = {
            let snap = self.snap.borrow();
            let Some(s) = snap.as_ref() else { return };
            let notice = yard_core::protocol::mismatch(s.version, "the board").map(|m| capitalize(&m) + ".");
            let ids: std::collections::HashSet<&str> = s.tasks.iter().map(|t| t.id.as_str()).collect();
            self.tiles.borrow_mut().retain(|k, _| ids.contains(k.as_str()));
            // A tile dropped while another page is open is still in the grid
            // under it. Its task can be back, with a new tile, by the time
            // the grid is shown again.
            if self.order.borrow().iter().any(|id| !ids.contains(id.as_str())) {
                self.empty_grid();
            }
            (notice, s.inspection.is_none())
        };
        self.stand(notice);
        if inspection_gone && *self.mode.borrow() == Mode::Inspection {
            self.set_mode(Mode::Grid);
        }
    }

    fn sync_revs(&self) {
        let (rev, irev) = {
            let snap = self.snap.borrow();
            let Some(s) = snap.as_ref() else { return };
            (s.history_rev, s.inspection.as_ref().map(|i| i.rev))
        };
        if let Some(irev) = irev {
            if irev != self.inspect_rev.get() && *self.mode.borrow() == Mode::Inspection {
                self.inspect_rev.set(irev);
                self.fetch_inspection();
            }
        }
        if rev != self.history_rev.get() && matches!(*self.mode.borrow(), Mode::History | Mode::Strip(_)) {
            self.history_rev.set(rev);
            self.fetch_history();
        }
    }

    fn fetch_history(&self) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if let Ok(r) = yard_core::protocol::request(&Request::History { id: None, limit: None }) {
                if let Some(h) = r.history {
                    let _ = tx.send_blocking(Msg::History(*h));
                }
            }
        });
    }

    fn open_history(self: &Rc<Self>) {
        self.set_mode(Mode::History);
        self.history.reset_scroll();
        if let Some(s) = self.snap.borrow().as_ref() {
            self.history_rev.set(s.history_rev);
        }
        self.fetch_history();
    }

    fn fetch_inspection(&self) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if let Ok(r) = yard_core::protocol::request(&Request::Inspection) {
                if let Some(d) = r.inspection {
                    let _ = tx.send_blocking(Msg::Inspection(*d));
                }
            }
        });
    }

    fn open_inspection(self: &Rc<Self>) {
        self.set_mode(Mode::Inspection);
        self.inspect.reset_scroll();
        self.inspect.set_filter(&self.search.text());
        if let Some(i) = self.snap.borrow().as_ref().and_then(|s| s.inspection.as_ref()) {
            self.inspect_rev.set(i.rev);
        }
        self.fetch_inspection();
    }

    fn inspect_action(self: &Rc<Self>, a: crate::inspectview::Action) {
        use crate::inspectview::Action;
        match a {
            Action::Act(dir, action) => {
                if self.send(Request::InspectAct { dir, action }) {
                    self.toast("Working…", false);
                }
            }
            Action::Terminal(dir) => {
                if self.send(Request::Open { what: OpenWhat::Terminal, id: None, file: None, line: None, tool: None, dir: Some(dir) }) {
                    self.hide(Close::Asked);
                }
            }
            Action::Editor(dir) => {
                if self.send(Request::Open { what: OpenWhat::Editor, id: None, file: None, line: None, tool: None, dir: Some(dir) }) {
                    self.hide(Close::Asked);
                }
            }
        }
    }

    fn overview_action(self: &Rc<Self>, a: crate::overviewview::Action) {
        use crate::overviewview::Action;
        match a {
            Action::Log(id) => self.read_log(&id),
            Action::Run(id) => self.activate(&id, None),
            Action::Menu(id) => self.open_menu(&id),
            Action::Approve(id) => {
                self.window.clipboard().set_text(&format!("yard approve {id}"));
                self.toast("Copied: run it in a terminal to approve the schedule", false);
            }
        }
    }

    fn open_strip(self: &Rc<Self>, task: &str) {
        self.history.open_strip(task);
        self.set_mode(Mode::Strip(task.to_string()));
    }

    fn history_action(self: &Rc<Self>, a: crate::historyview::Action) {
        use crate::historyview::Action;
        match a {
            Action::OpenStrip(task) => self.open_strip(&task),
            Action::Replay(r) => {
                let run = RunArgs { variant: r.variant.clone(), params: r.params.clone(), ..Default::default() };
                let confirm = self.task(&r.task).map(|v| confirm_for(&v, &run)).unwrap_or_default();
                self.run_with(&r.task, run, confirm);
            }
            Action::OpenLog(r) => {
                if self.send(Request::Open {
                    what: OpenWhat::Log,
                    id: Some(r.task.clone()),
                    file: r.log.clone(),
                    line: None,
                    tool: None,
                    dir: None,
                }) {
                    self.hide(Close::Asked);
                }
            }
            Action::OpenShot(r) => {
                if let Some(shot) = r.shot {
                    if self.send(Request::Open {
                        what: OpenWhat::Shot,
                        id: Some(r.task.clone()),
                        file: Some(shot.path),
                        line: None,
                        tool: None,
                        dir: None,
                    }) {
                        self.hide(Close::Asked);
                    }
                }
            }
            Action::CopyError(r) => {
                if let Some(e) = &r.error {
                    self.window.clipboard().set_text(&e.text);
                    self.toast("Copied the error", false);
                }
            }
        }
    }

    fn task(&self, id: &str) -> Option<TaskView> {
        self.snap.borrow().as_ref()?.tasks.iter().find(|t| t.id == id).cloned()
    }

    /// The task `id`, whose log is open. An exec is in no snapshot once it has
    /// ended: then as it was, and how that ended.
    fn log_task(&self, id: &str) -> Option<TaskView> {
        let now = self.task(id);
        let mut last = self.log_task.borrow_mut();
        if now.is_some() {
            last.clone_from(&now);
            return now;
        }
        let snap = self.snap.borrow();
        let recent = snap.as_ref().map(|s| s.mainline.recent.as_slice()).unwrap_or_default();
        last.as_mut().filter(|v| v.id == id).map(|v| yard_core::status::ended(v, recent))
    }

    // ------------------------------------------------------------- show/hide

    fn show(self: &Rc<Self>, anchor: Option<Anchor>) {
        self.cancel_cache_clear();
        let opening = self.drawer.open(anchor, |opening| {
            self.close_menu();
            self.suppress_search.set(true);
            self.search.set_text("");
            self.suppress_search.set(false);
            self.inspect.set_filter("");
            *self.selected.borrow_mut() = None;
            self.let_go();
            if self.dirty_render.replace(false) {
                self.sync_snapshot_state();
            }
            // A fresh failure opens straight to its log, once. That is not reading it.
            let failed = self.snap.borrow().as_ref().and_then(|s| yard_core::status::fresh_failure(&s.tasks, self.failure_shown.get()));
            match failed {
                Some((id, at)) => {
                    self.failure_shown.set(at);
                    self.open_log(&id);
                    self.guard_log();
                }
                None => {
                    let m = self.mode.borrow().clone();
                    let overview = self.snap.borrow().as_ref().is_none_or(|s| s.board.open_on == OpenOn::Overview);
                    if opening == Opening::Fresh && overview {
                        self.set_mode(Mode::Overview);
                    } else if let Mode::Log(_) = m {
                        self.set_mode(self.after_log());
                    }
                }
            }
            self.sync_revs();
            if *self.mode.borrow() == Mode::Shelf && self.shelf.borrow().is_none() {
                self.fetch_shelf();
            }
            self.render(opening == Opening::Fresh);
        });
        self.ensure_anim_timer();
        if opening == Opening::Fresh {
            // GTK may focus the filter box when the window maps; keys belong
            // to the hints until "/" is pressed.
            let w = Rc::downgrade(self);
            glib::idle_add_local_once(move || {
                if let Some(b) = w.upgrade() {
                    if b.search.text().is_empty() && b.search_focused() {
                        GtkWindowExt::set_focus(&b.window, None::<&gtk::Widget>);
                    }
                }
            });
        }
        self.grid_scroller.vadjustment().set_value(0.0);
        self.overview.root.vadjustment().set_value(0.0);
    }

    /// Gives the mouse binds back to the compositor and quits.
    pub fn quit(&self, app: &gtk::Application) {
        self.drawer.quit(app);
    }

    fn hide(self: &Rc<Self>, why: Close) {
        self.drawer.close(why);
    }

    fn grid_shown(&self) -> bool {
        *self.mode.borrow() == Mode::Grid && self.flow.is_visible()
    }

    fn needs_anim(&self) -> bool {
        self.hold.borrow().is_some()
            || self.press.borrow().is_some()
            || self.inspect.has_hold()
            || (animations_enabled()
                && self.grid_shown()
                && self.order.borrow().iter().any(|id| self.tiles.borrow().get(id).is_some_and(|t| t.animating())))
    }

    fn ensure_anim_timer(self: &Rc<Self>) {
        if !self.drawer.is_open() || self.anim_timer.borrow().is_some() || !self.needs_anim() {
            return;
        }
        let w = Rc::downgrade(self);
        let id = glib::timeout_add_local(Duration::from_millis(16), move || match w.upgrade() {
            Some(b) => b.anim_tick(),
            None => glib::ControlFlow::Break,
        });
        *self.anim_timer.borrow_mut() = Some(id);
    }

    fn stop_anim_timer(&self) {
        if !self.in_anim.get() {
            if let Some(id) = self.anim_timer.borrow_mut().take() {
                id.remove();
            }
        }
    }

    /// Runs every 16ms while the board is open and something moves or is held.
    fn anim_tick(self: &Rc<Self>) -> glib::ControlFlow {
        self.in_anim.set(true);
        let anim = animations_enabled();
        if anim && self.grid_shown() {
            for id in self.order.borrow().iter() {
                if let Some(t) = self.tiles.borrow().get(id) {
                    t.animate();
                }
            }
        }
        self.inspect.tick();
        let now = Instant::now();
        let done = self.hold.borrow().as_ref().map(|h| (h.progress(now), h.done(now)));
        if let Some((p, done)) = done {
            self.draw_hold(p);
            if done {
                self.draw_hold(0.0);
                let h = self.hold.borrow_mut().take();
                if let Some(h) = h {
                    self.close_menu();
                    self.run(&h.id, h.run, true);
                }
            }
        }
        // Long press opens variants.
        let long = self.press.borrow_mut().as_mut().and_then(|p| p.long(now).then(|| p.id.clone()));
        if let Some(id) = long {
            self.open_menu(&id);
        }
        self.in_anim.set(false);
        if !self.drawer.is_open() || !self.needs_anim() {
            *self.anim_timer.borrow_mut() = None;
            glib::ControlFlow::Break
        } else {
            glib::ControlFlow::Continue
        }
    }

    /// Twice a second: clocks and the log's follow.
    fn slow_tick(self: &Rc<Self>) {
        let now = now_corrected();
        let is_overview = *self.mode.borrow() == Mode::Overview;
        let log_id = match &*self.mode.borrow() {
            Mode::Log(id) => Some(id.clone()),
            _ => None,
        };
        {
            let snap = self.snap.borrow();
            if let Some(s) = snap.as_ref() {
                if self.grid_shown() {
                    let tiles = self.tiles.borrow();
                    let order = self.order.borrow();
                    if order.len() > 8 {
                        let by_id: HashMap<&str, &TaskView> = s.tasks.iter().map(|x| (x.id.as_str(), x)).collect();
                        for id in order.iter() {
                            if let (Some(t), Some(v)) = (tiles.get(id), by_id.get(id.as_str()).copied()) {
                                if v.phase.active() || v.phase == Phase::Failed {
                                    t.update(v, now);
                                }
                            }
                        }
                    } else {
                        for id in order.iter() {
                            if let (Some(t), Some(v)) = (tiles.get(id), s.tasks.iter().find(|x| &x.id == id)) {
                                if v.phase.active() || v.phase == Phase::Failed {
                                    t.update(v, now);
                                }
                            }
                        }
                    }
                }
                self.line.update_tick(s, now);
                self.sync_line_slot();
                if is_overview {
                    let hints = self.overview.update(s, now);
                    *self.hints.borrow_mut() = hints;
                }
                if self.monitors.root.is_visible() {
                    self.monitors.update(s, now);
                }
            }
        }
        if let Some(id) = log_id {
            self.log.poll();
            self.fetch_log(&id);
            if let Some(v) = self.log_task(&id) {
                if self.log.moved(&v) {
                    self.log.load(&v);
                    self.render_footer();
                }
                self.log.update_head(&v);
            }
        }
        self.ensure_anim_timer();
    }

    /// Reads more of a log that is on another machine, through the daemon
    /// here, once a second at most and one read at a time.
    fn fetch_log(&self, id: &str) {
        let Some(from) = self.log.remote_from() else { return };
        let (busy, last) = self.log_fetch.get();
        if busy || last.is_some_and(|t| t.elapsed() < Duration::from_millis(900)) || !self.connected.get() {
            return;
        }
        self.log_fetch.set((true, Some(Instant::now())));
        let (tx, id, open) = (self.tx.clone(), id.to_string(), self.log_open.get());
        std::thread::spawn(move || {
            let got = match yard_core::protocol::request(&Request::Log { id, run: None, from }) {
                Ok(Reply { ok: true, log: Some(c), .. }) => Ok(c),
                Ok(r) => Err(r.error.unwrap_or_else(|| "no log came back".into())),
                Err(e) => Err(format!("{e:#}")),
            };
            let _ = tx.send_blocking(Msg::Log(open, got));
        });
    }

    // ------------------------------------------------------------- rendering

    fn render(self: &Rc<Self>, animate: bool) {
        self.render_tabs();
        self.render_problems();
        self.render_mainline();
        match self.mode.borrow().clone() {
            Mode::Overview => self.render_overview(),
            Mode::Grid => self.render_grid(animate),
            Mode::Shelf => self.render_shelf(),
            Mode::History | Mode::Strip(_) | Mode::Inspection => {}
            Mode::Log(id) => {
                if let Some(v) = self.log_task(&id) {
                    self.log.update_head(&v);
                }
            }
        }
        self.render_recent();
        self.render_footer();
    }

    fn render_tabs(self: &Rc<Self>) {
        let labels = {
            let snap = self.snap.borrow();
            let Some(s) = snap.as_ref() else { return };
            grid::tab_labels(s, self.shelf.borrow().as_ref().map(|d| d.tools.len()).unwrap_or(0), now_corrected())
        };
        let kinds = self.tab_kinds();
        let items: Vec<(TabKind, &str)> = kinds.iter().copied().zip(labels.iter().map(|t| t.name.as_str())).collect();
        self.tabs.set_items(&items);
        for (kind, t) in kinds.iter().zip(&labels) {
            self.tabs.set_badge(*kind, (t.count > 0).then_some(t.count as u32), t.failed > 0);
        }
        let current = self.current_tab();
        if self.tabs.current() != Some(current) {
            self.tabs.select(current);
        }
    }

    /// Tabs by position: Overview, the configured tabs, History, Inspection
    /// when it is configured, then Shelf.
    fn tab_kinds(&self) -> Vec<TabKind> {
        let snap = self.snap.borrow();
        let Some(s) = snap.as_ref() else { return vec![] };
        let mut v = vec![TabKind::Overview];
        v.push(TabKind::Tasks);
        v.push(TabKind::History);
        if s.inspection.is_some() {
            v.push(TabKind::Inspection);
        }
        v.push(TabKind::Shelf);
        v
    }

    fn current_tab(&self) -> TabKind {
        match &*self.mode.borrow() {
            Mode::Overview => TabKind::Overview,
            Mode::Shelf => TabKind::Shelf,
            Mode::History | Mode::Strip(_) => TabKind::History,
            Mode::Inspection => TabKind::Inspection,
            _ => TabKind::Tasks,
        }
    }

    fn fetch_shelf(&self) {
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            if let Ok(r) = yard_core::protocol::request(&Request::Shelf) {
                if let Some(d) = r.shelf {
                    let _ = tx.send_blocking(Msg::Shelf(d));
                }
            }
        });
    }

    fn select_tab(self: &Rc<Self>, kind: TabKind) {
        self.close_menu();
        self.let_go();
        if kind == TabKind::Overview {
            *self.selected.borrow_mut() = None;
            self.set_mode(Mode::Overview);
            self.render_overview();
        } else if kind == TabKind::History {
            self.open_history();
        } else if kind == TabKind::Inspection {
            self.open_inspection();
        } else if kind == TabKind::Shelf {
            self.set_mode(Mode::Shelf);
            // Refetch on every open so edited key binds show; the last copy
            // renders until the reply lands.
            self.fetch_shelf();
            self.render_shelf();
        } else if kind == TabKind::Tasks {
            *self.selected.borrow_mut() = None;
            self.set_mode(Mode::Grid);
            self.render_grid(true);
        }
        self.render_tabs();
        self.render_recent();
        self.render_footer();
    }

    fn render_problems(&self) {
        let snap = self.snap.borrow();
        let Some(s) = snap.as_ref() else { return };
        let key: Vec<(String, String)> = s.problems.iter().map(|p| (p.file.clone(), p.message.clone())).collect();
        if *self.last_problems_key.borrow() == key {
            return;
        }
        *self.last_problems_key.borrow_mut() = key;
        if s.problems.is_empty() {
            self.problems.set_visible(false);
            return;
        }
        let first = &s.problems[0];
        let more = if s.problems.len() > 1 { format!(" (+{} more)", s.problems.len() - 1) } else { String::new() };
        self.problems.set_text(&format!("⚠ {}: {}{more}", first.file, first.message));
        let all: Vec<String> = s.problems.iter().map(|p| format!("{}: {}", p.file, p.message)).collect();
        self.problems.set_tooltip_text(Some(&all.join("\n")));
        self.problems.set_visible(true);
    }

    /// The Overview's rows; its letters run the pinned tasks.
    fn render_overview(&self) {
        let hints = match self.snap.borrow().as_ref() {
            Some(s) => self.overview.update(s, now_corrected()),
            None => return,
        };
        *self.hints.borrow_mut() = hints;
    }

    fn render_mainline(&self) {
        if let Some(s) = self.snap.borrow().as_ref() {
            self.line.update(s, now_corrected());
            self.sync_line_slot();
        }
    }

    fn sync_line_slot(&self) {
        let is_overview = *self.mode.borrow() == Mode::Overview;
        let target = if is_overview { &self.overview.line_slot } else { &self.top_line_slot };
        let other = if is_overview { &self.top_line_slot } else { &self.overview.line_slot };
        let widget: &gtk::Widget = self.line.root.upcast_ref();
        if widget.parent().as_ref() != Some(target.upcast_ref::<gtk::Widget>()) {
            if widget.parent().as_ref() == Some(other.upcast_ref::<gtk::Widget>()) {
                other.remove(widget);
            }
            target.append(widget);
        }
        let line_vis = self.line.is_shown();
        self.overview.line_slot.set_visible(is_overview && line_vis);
        self.top_line_scroller.set_visible(!is_overview && line_vis);
    }

    fn tile_for(self: &Rc<Self>, v: &TaskView) -> Rc<Tile> {
        if let Some(t) = self.tiles.borrow().get(&v.id) {
            return t.clone();
        }
        let t = Tile::new(v);
        self.wire_tile(&t);
        self.tiles.borrow_mut().insert(v.id.clone(), t.clone());
        t
    }

    fn wire_tile(self: &Rc<Self>, t: &Rc<Tile>) {
        let click = gtk::GestureClick::new();
        click.set_button(0);
        let id = t.id.clone();
        let w = Rc::downgrade(self);
        click.connect_pressed(move |g, _, _, _| {
            let Some(b) = w.upgrade() else { return };
            g.set_state(gtk::EventSequenceState::Claimed);
            match g.current_button() {
                3 => return b.open_menu(&id),
                1 => {}
                _ => return,
            }
            if b.menu.borrow().is_some() {
                b.close_menu();
                return;
            }
            let Some(v) = b.task(&id) else { return };
            if needs_hold(&v) {
                b.start_hold(&id, RunArgs::default(), None, None);
            } else {
                *b.press.borrow_mut() = Some(Press::new(&id, Instant::now()));
                b.ensure_anim_timer();
            }
        });
        let w = Rc::downgrade(self);
        click.connect_update(move |g, seq| {
            let Some(b) = w.upgrade() else { return };
            if inside(g, seq) {
                return;
            }
            if let Some(p) = b.press.borrow_mut().as_mut() {
                p.moved(false);
            }
            b.drop_mouse_hold();
        });
        let id = t.id.clone();
        let w = Rc::downgrade(self);
        click.connect_released(move |g, _, _, _| {
            let Some(b) = w.upgrade() else { return };
            if g.current_button() != 1 || b.drop_mouse_hold() {
                return;
            }
            let press = b.press.borrow_mut().take();
            if let Some(run) = press.and_then(Press::release).filter(|run| *run == id) {
                b.activate(&run, None);
            }
        });
        let w = Rc::downgrade(self);
        click.connect_cancel(move |_, _| {
            if let Some(b) = w.upgrade() {
                b.drop_mouse_hold();
                *b.press.borrow_mut() = None;
            }
        });
        t.root.add_controller(click);
    }

    /// The Tasks tab's chips: "All", each `[[tab]]`, then loose tags. Hidden
    /// while a filter searches every task, or when there is nothing to pick.
    fn render_chips_with(self: &Rc<Self>, chips: &[grid::Chip]) {
        let picked = self.picked.borrow().clone().unwrap_or_default();
        let (total, red) = self
            .snap
            .borrow()
            .as_ref()
            .map(|s| (s.tasks.iter().filter(|t| !t.shelf).count(), grid::failed(s.tasks.iter().filter(|t| !t.shelf))))
            .unwrap_or((0, 0));
        self.chips.set_visible(!chips.is_empty() && self.search.text().is_empty());
        let now = now_corrected();
        let tips: Vec<String> = match self.snap.borrow().as_ref() {
            Some(s) => chips.iter().map(|c| c.tip(s, now)).collect(),
            None => return,
        };
        let mut key = vec![format!("All {total} {red} {}", picked.is_empty())];
        key.extend(
            chips
                .iter()
                .zip(&tips)
                .map(|(c, tip)| format!("{} {} {} {} {} {tip}", c.name, c.count, c.failed, c.configured, picked.contains(&c.name))),
        );
        if *self.chips_shown.borrow() == key {
            return;
        }
        *self.chips_shown.borrow_mut() = key;
        self.chips.clear();
        let all = grid::Chip { name: "All".into(), configured: true, count: total, failed: red, ..Default::default() };
        let all_tip = "every task, on every machine".to_string();
        for ((c, on, name), tip) in std::iter::once((&all, picked.is_empty(), None))
            .chain(chips.iter().map(|c| (c, picked.contains(&c.name), Some(c.name.clone()))))
            .zip(std::iter::once(&all_tip).chain(&tips))
        {
            let b = gtk::Button::new();
            b.add_css_class("chip");
            if on {
                b.add_css_class("on");
            }
            if !c.configured {
                b.add_css_class("loose");
            }
            if c.unreachable.is_some() {
                b.add_css_class("unreachable");
            }
            if c.kind != grid::ChipKind::Tags {
                b.add_css_class(if c.kind == grid::ChipKind::Monitors { "monitors" } else { "machine" });
            }
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 5);
            row.append(&widgets::label(&c.name, &["chip-name"]));
            if c.count > 0 {
                row.append(&widgets::label(&c.count.to_string(), &["chip-count"]));
            }
            if c.failed > 0 {
                row.append(&widgets::label("!", &["chip-failed"]));
            }
            b.set_child(Some(&row));
            b.set_focusable(false);
            b.set_tooltip_text(Some(tip));
            let pressed = if on { gtk::AccessibleTristate::True } else { gtk::AccessibleTristate::False };
            b.update_state(&[gtk::accessible::State::Pressed(pressed)]);
            b.update_property(&[gtk::accessible::Property::Label(&c.spoken())]);
            let w = Rc::downgrade(self);
            b.connect_clicked(move |b| {
                let Some(board) = w.upgrade() else { return };
                let shift = b
                    .display()
                    .default_seat()
                    .and_then(|seat| seat.keyboard())
                    .is_some_and(|k| k.modifier_state().contains(gdk::ModifierType::SHIFT_MASK));
                board.pick_chip(name.clone(), shift);
            });
            self.chips.append(&b);
        }
    }

    /// Picks a chip (`None`: All); with `add`, adds it to those picked, or
    /// takes it away again.
    fn pick_chip(self: &Rc<Self>, name: Option<String>, add: bool) {
        {
            let mut p = self.picked.borrow_mut();
            let now = grid::pick(p.as_deref().unwrap_or_default(), name.as_deref(), add);
            *p = Some(now);
        }
        *self.selected.borrow_mut() = None;
        self.empty_grid();
        self.render_grid(true);
        self.render_recent();
    }

    /// Takes every tile off the grid; the next [`Board::render_grid`] fills it.
    fn empty_grid(&self) {
        self.flow.remove_all();
        self.order.borrow_mut().clear();
    }

    fn render_grid(self: &Rc<Self>, animate: bool) {
        let chips = match self.snap.borrow().as_ref() {
            Some(s) => grid::chips(s),
            None => return,
        };
        self.render_chips_with(&chips);
        let q = self.search.text().to_string();
        let monitors = q.is_empty() && self.picked.borrow().as_deref().is_some_and(grid::monitors_picked);
        self.monitors.root.set_visible(monitors);
        self.flow.set_visible(!monitors);
        if monitors {
            self.empty.set_visible(false);
            if !self.order.borrow().is_empty() {
                self.empty_grid();
            }
            *self.selected.borrow_mut() = None;
            self.hints.borrow_mut().clear();
            if let Some(s) = self.snap.borrow().as_ref() {
                self.monitors.update(s, now_corrected());
            }
            return;
        }
        let list: Vec<TaskView> = {
            let snap = self.snap.borrow();
            let Some(s) = snap.as_ref() else { return };
            let raw = if q.is_empty() {
                let picked = self.picked.borrow_mut().get_or_insert_with(|| grid::first_chip(&chips).into_iter().collect()).clone();
                grid::chip_order(s, &chips, &picked)
            } else {
                grid::search_order(s, &q)
            };
            raw.into_iter().cloned().collect()
        };
        let ids: Vec<String> = list.iter().map(|t| t.id.clone()).collect();
        let now = now_corrected();
        let changed = *self.order.borrow() != ids;
        if changed {
            self.flow.remove_all();
            for v in &list {
                let t = self.tile_for(v);
                let w = t.widget().clone();
                if let Some(p) = w.parent() {
                    if let Some(fc) = p.downcast_ref::<gtk::FlowBoxChild>() {
                        fc.set_child(None::<&gtk::Widget>);
                    }
                }
                self.flow.append(&w);
                if let Some(fc) = w.parent() {
                    fc.set_focusable(false);
                }
            }
            *self.order.borrow_mut() = ids.clone();
        }
        // The selection follows its task. A filter always has one, so Enter
        // runs what is outlined.
        {
            let mut sel = self.selected.borrow_mut();
            if sel.as_ref().is_none_or(|s| !ids.contains(s)) {
                *sel = if q.is_empty() { None } else { ids.first().cloned() };
            }
        }
        let selected = self.selected.borrow().clone();
        // Hints in display order.
        let mut hints = vec![];
        let do_stagger = q.is_empty() && (changed || animate) && self.drawer.is_open();
        for (i, v) in list.iter().enumerate() {
            let t = self.tile_for(v);
            t.update(v, now);
            let h = grid::HINTS.chars().nth(i);
            t.set_hint(h);
            if let Some(c) = h {
                hints.push((c, v.id.clone()));
            }
            t.set_selected(selected.as_ref() == Some(&v.id));
            if do_stagger {
                t.spring.play_in(if animate { motion::stagger(i) } else { i as u32 * 18 });
            }
        }
        *self.hints.borrow_mut() = hints;
        let q = self.search.text();
        if list.is_empty() {
            let msg = if !q.is_empty() {
                format!("Nothing matches \"{q}\".")
            } else if self.snap.borrow().as_ref().is_none_or(|s| s.tasks.is_empty()) {
                "No tasks yet.\nAdd `scan` paths to ~/.config/switchyard/config.toml,\nor run `yard add` in a repo.".to_string()
            } else {
                "No task has this tag.".to_string()
            };
            self.empty.set_text(&msg);
            self.empty.set_visible(true);
        } else {
            self.empty.set_visible(false);
        }
        self.ensure_anim_timer();
    }

    fn render_recent(self: &Rc<Self>) {
        let in_grid = *self.mode.borrow() == Mode::Grid && self.search.text().is_empty();
        if !in_grid {
            self.recent.set_visible(false);
            return;
        }
        let snap = self.snap.borrow();
        let Some(s) = snap.as_ref() else { return };
        let recent = grid::recent(s, &self.order.borrow());
        if recent.is_empty() {
            self.recent.set_visible(false);
            return;
        }
        self.recent.set_visible(true);
        // As with the tabs: not from under a click.
        let shown: Vec<(String, String)> = recent.iter().map(|t| (t.id.clone(), t.label.clone())).collect();
        if *self.recent_shown.borrow() == shown {
            return;
        }
        *self.recent_shown.borrow_mut() = shown;
        widgets::clear(&self.recent);
        let l = widgets::label("Recent", &["dim"]);
        self.recent.append(&l);
        for t in recent {
            let l = gtk::Label::new(Some(&t.label));
            l.set_ellipsize(gtk::pango::EllipsizeMode::End);
            l.set_max_width_chars(20);
            let b = gtk::Button::new();
            b.set_child(Some(&l));
            b.set_focusable(false);
            b.set_tooltip_text(Some(&t.label));
            b.update_property(&[gtk::accessible::Property::Label(&format!("Run {}", t.label))]);
            let id = t.id.clone();
            let w = Rc::downgrade(self);
            b.connect_clicked(move |_| {
                if let Some(b) = w.upgrade() {
                    b.activate(&id, None);
                }
            });
            self.recent.append(&b);
        }
    }

    fn render_footer(&self) {
        let menu = self.menu.borrow().as_ref().map(|m| keys::menu_hints(m.kind()));
        if let Some(hints) = menu {
            self.footer.set_hints(&hints);
            return;
        }
        // The log's footer is its file.
        if let Mode::Log(id) = &*self.mode.borrow() {
            if let Some(v) = self.log_task(id) {
                match &v.machine {
                    Some(m) => self.footer.set_hints(&[("", &format!("the log on {m}, read over its link"))]),
                    None => self.footer.set_hints(&[("", &v.log), ("t", "tail in a terminal")]),
                }
                return;
            }
        }
        self.footer.set_hints(keys::footer_hints(self.page(), self.line_switch()));
    }

    fn toast(&self, text: &str, error: bool) {
        self.footer.toast(text, if error { Tone::Error } else { Tone::Info }, TOAST);
    }

    fn set_mode(&self, m: Mode) {
        let page = match &m {
            Mode::Overview => "overview",
            Mode::Grid => "grid",
            Mode::Log(_) => "log",
            Mode::Shelf => "shelf",
            Mode::History => "history",
            Mode::Strip(_) => "strip",
            Mode::Inspection => "inspection",
        };
        if *self.mode.borrow() != m {
            self.let_go();
            // The filter belongs to the page it was typed on; a log or a
            // strip has its own keys.
            if matches!(m, Mode::Log(_) | Mode::Strip(_)) {
                self.leave_filter();
            }
        }
        self.line.set_full(m == Mode::Overview);
        *self.mode.borrow_mut() = m;
        self.render_mainline();
        self.sync_line_slot();
        self.stack.set_visible_child_name(page);
        self.drawer.stage().queue_allocate();
        self.render_footer();
    }

    fn page(&self) -> Page {
        match &*self.mode.borrow() {
            Mode::Overview => Page::Overview,
            Mode::Grid => Page::Grid,
            Mode::Log(_) => Page::Log,
            Mode::Shelf => Page::Shelf,
            Mode::History => Page::History,
            Mode::Strip(_) => Page::Strip,
            Mode::Inspection => Page::Inspection,
        }
    }

    fn leave_filter(&self) {
        if self.search_focused() {
            GtkWindowExt::set_focus(&self.window, None::<&gtk::Widget>);
        }
    }

    fn render_shelf(self: &Rc<Self>) {
        let selected = self.shelf_selected();
        while let Some(c) = self.shelf_list.first_child() {
            self.shelf_list.remove(&c);
        }
        let mut rows = vec![];
        let q = self.search.text().to_string();
        let snap = self.snap.borrow();
        let shelf = self.shelf.borrow();
        let now = now_corrected();
        const SHELF_CAP: usize = 150;
        let section = |list: &gtk::ListBox, text: &str| {
            let l = widgets::label(text, &["section"]);
            let row = gtk::ListBoxRow::new();
            row.set_child(Some(&l));
            row.set_selectable(false);
            row.set_activatable(false);
            list.append(&row);
        };
        // Key bind names run long ("Super + Shift + Space"), hence 22 chars.
        // A bind's search tags (after " · ") sit at the row's right end,
        // fainter than what the bind does.
        let item = |list: &gtk::ListBox, name: &str, desc: &str, tags: &str| {
            let b = gtk::Box::new(gtk::Orientation::Horizontal, 12);
            let n = widgets::label(name, &["name"]);
            n.set_width_chars(22);
            n.set_ellipsize(gtk::pango::EllipsizeMode::End);
            let d = widgets::label(desc, &["dim"]);
            d.set_ellipsize(gtk::pango::EllipsizeMode::End);
            d.set_hexpand(true);
            b.append(&n);
            b.append(&d);
            if !tags.is_empty() {
                let t = widgets::label(tags, &["tags"]);
                t.set_xalign(1.0);
                t.set_ellipsize(gtk::pango::EllipsizeMode::End);
                t.set_max_width_chars(26);
                b.append(&t);
            }
            let row = gtk::ListBoxRow::new();
            row.set_child(Some(&b));
            list.append(&row);
        };
        let mut headers = 0;
        let shelved: Vec<&TaskView> = snap.iter().flat_map(|s| &s.tasks).filter(|t| t.shelf || t.stale).collect();
        let task_hay = |t: &&TaskView| format!("{} {}", t.label, t.description);
        // One floor for every section, so an exact hit in one hides the
        // scattered matches in all of them.
        let min = floor(shelved.iter().map(task_hay).chain(shelf.iter().flat_map(|d| d.tools.iter().chain(&d.binds)).map(shelf_hay)), &q);
        let tasks = rank(&shelved, &q, min, task_hay);
        let mut emitted = 0usize;
        let mut hidden = 0usize;
        let empty_q = q.trim().is_empty();
        let tasks_cap = if empty_q { SHELF_CAP / 3 } else { SHELF_CAP };
        if !tasks.is_empty() {
            let total_t = tasks.len();
            let take_t = total_t.min(tasks_cap).min(SHELF_CAP - emitted);
            if take_t > 0 {
                section(&self.shelf_list, "TASKS");
                rows.push(ShelfRow::Header);
                headers += 1;
                for t in tasks.into_iter().take(take_t) {
                    item(&self.shelf_list, &t.label, &yard_core::status::status_line(t, now), "");
                    rows.push(ShelfRow::Task(t.id.clone()));
                    emitted += 1;
                }
            }
            hidden += total_t.saturating_sub(take_t);
        }
        match shelf.as_ref() {
            None => {
                section(&self.shelf_list, "loading tools…");
                rows.push(ShelfRow::Header);
            }
            Some(d) => {
                let tools = ranked(&d.tools, &q, min);
                let binds = ranked(&d.binds, &q, min);
                let reserve_binds = if empty_q { binds.len().min(30) } else { 0 };
                if !tools.is_empty() {
                    let total_tools = tools.len();
                    let room = SHELF_CAP.saturating_sub(emitted).saturating_sub(reserve_binds);
                    let take_tools = total_tools.min(room);
                    if take_tools > 0 {
                        section(&self.shelf_list, "TOOLS");
                        rows.push(ShelfRow::Header);
                        headers += 1;
                        for t in tools.into_iter().take(take_tools) {
                            item(&self.shelf_list, &t.name, &t.desc, "");
                            rows.push(ShelfRow::Tool(t.name.clone()));
                            emitted += 1;
                        }
                    }
                    hidden += total_tools.saturating_sub(take_tools);
                }
                if !binds.is_empty() {
                    let total_binds = binds.len();
                    let take_binds = total_binds.min(SHELF_CAP.saturating_sub(emitted));
                    if take_binds > 0 {
                        section(&self.shelf_list, "KEY BINDS");
                        rows.push(ShelfRow::Header);
                        headers += 1;
                        for t in binds.into_iter().take(take_binds) {
                            let (what, tags) = split_tags(&t.desc);
                            item(&self.shelf_list, &t.name, what, tags);
                            rows.push(ShelfRow::Bind(t.name.clone()));
                        }
                    }
                    hidden += total_binds.saturating_sub(take_binds);
                }
            }
        }
        if hidden > 0 {
            let more = widgets::label(&format!("… and {hidden} more; type to filter"), &["dim", "section"]);
            let row = gtk::ListBoxRow::new();
            row.set_child(Some(&more));
            row.set_selectable(false);
            row.set_activatable(false);
            self.shelf_list.append(&row);
            rows.push(ShelfRow::Header);
        }
        let shelf_loaded = shelf.is_some();
        drop(shelf);
        drop(snap);
        if headers == 0 && shelf_loaded {
            section(&self.shelf_list, "The Shelf is empty. Tools come from [[shelf.tool]] or shelf.tools = \"pacman\".");
            rows.push(ShelfRow::Header);
        }
        *self.shelf_rows.borrow_mut() = rows;
        // The same row as before, else the first real one.
        let pos = {
            let rows = self.shelf_rows.borrow();
            selected.and_then(|sel| rows.iter().position(|r| *r == sel)).or_else(|| rows.iter().position(|r| *r != ShelfRow::Header))
        };
        if let Some(row) = pos.and_then(|i| self.shelf_list.row_at_index(i as i32)) {
            self.shelf_list.select_row(Some(&row));
        }
    }

    fn shelf_selected(&self) -> Option<ShelfRow> {
        let i = self.shelf_list.selected_row()?.index();
        self.shelf_rows.borrow().get(usize::try_from(i).ok()?).cloned()
    }

    fn shelf_move(&self, d: i32) {
        let rows = self.shelf_rows.borrow();
        let real: Vec<usize> = (0..rows.len()).filter(|i| rows[*i] != ShelfRow::Header).collect();
        let cur = self.shelf_list.selected_row().map(|r| r.index().max(0) as usize);
        let at = cur.and_then(|c| real.iter().position(|i| *i == c)).map(|p| p as i32 + d).unwrap_or(0);
        let Some(i) = real.get(at.clamp(0, real.len().saturating_sub(1) as i32) as usize) else { return };
        if let Some(row) = self.shelf_list.row_at_index(*i as i32) {
            self.shelf_list.select_row(Some(&row));
            reveal(&self.shelf_scroller, &row, &self.shelf_list);
        }
    }

    fn activate_shelf_row(self: &Rc<Self>, i: i32, man: bool) {
        let row = self.shelf_rows.borrow().get(i.max(0) as usize).cloned();
        match row {
            Some(ShelfRow::Task(id)) if !man => self.activate(&id, None),
            Some(ShelfRow::Tool(name)) => {
                let what = if man { OpenWhat::Man } else { OpenWhat::Tool };
                if self.send(Request::Open { what, id: None, file: None, line: None, tool: Some(name), dir: None }) {
                    self.hide(Close::Asked);
                }
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------- actions

    /// What a click, a letter or Enter does to a task; `key` is the one that
    /// is down, which a guarded task's hold waits on.
    fn activate(self: &Rc<Self>, id: &str, key: Option<u32>) {
        let Some(v) = self.task(id) else { return };
        if v.phase == Phase::Failed {
            if now_corrected() - v.since < keys::FRESH_FAILURE {
                // It failed as the finger came down: the press was not for its
                // log, and the next key is not either.
                self.open_log(id);
                self.guard_log();
            } else {
                self.read_log(id);
            }
            return;
        }
        match key {
            Some(_) if needs_hold(&v) => self.start_hold(id, RunArgs::default(), key, None),
            _ => self.run_with(id, RunArgs::default(), v.confirm),
        }
    }

    /// `confirmed` once the guard was passed, never before: the daemon takes
    /// the board's word for it.
    fn run(&self, id: &str, run: RunArgs, confirmed: bool) {
        if !self.send(run.request(id, confirmed)) {
            return;
        }
        if let Some(t) = self.tiles.borrow().get(id) {
            t.spring.set_motion(Motion::NUDGE);
            t.spring.play_in(0);
        }
    }

    /// Runs, after whatever confirmation it needs.
    fn run_with(self: &Rc<Self>, id: &str, run: RunArgs, confirm: Confirm) {
        match confirm {
            Confirm::None => self.run(id, run, false),
            Confirm::Type => self.open_type_confirm(id, run),
            Confirm::Hold => self.open_hold_confirm(id, run),
        }
    }

    fn start_hold(self: &Rc<Self>, id: &str, run: RunArgs, key: Option<u32>, row: Option<usize>) {
        self.let_go();
        if !self.online() {
            return;
        }
        *self.hold.borrow_mut() = Some(Hold::new(id, run, key, row, Instant::now()));
        self.ensure_anim_timer();
    }

    /// Shows how far the hold has come, on its tile or its menu row.
    fn draw_hold(&self, p: f64) {
        let hold = self.hold.borrow();
        let Some(h) = hold.as_ref() else { return };
        match h.row {
            Some(i) => {
                if let Some(Some(bar)) = self.menu.borrow().as_ref().and_then(|m| m.bars.get(i)) {
                    bar.set_fraction(p);
                }
            }
            None => {
                if let Some(t) = self.tiles.borrow().get(&h.id) {
                    t.set_hold(p);
                }
            }
        }
    }

    /// Ends whatever is being pressed or held, without running it.
    fn let_go(&self) {
        self.draw_hold(0.0);
        *self.hold.borrow_mut() = None;
        *self.press.borrow_mut() = None;
        self.inspect.cancel_hold();
    }

    /// The key or button of a hold came up early.
    fn released_early(&self) {
        self.draw_hold(0.0);
        *self.hold.borrow_mut() = None;
        self.toast("Released early. Nothing ran.", false);
    }

    /// Ends a hold made with the mouse. Returns true if there was one.
    fn drop_mouse_hold(&self) -> bool {
        let had = self.hold.borrow().as_ref().is_some_and(|h| h.key.is_none());
        if had {
            self.released_early();
        }
        had
    }

    fn guard_log(&self) {
        let mut g = Guard::default();
        g.arm(Instant::now());
        self.log_guard.set(g);
    }

    /// Opens a log because it was asked for, which acknowledges the failure.
    fn read_log(self: &Rc<Self>, id: &str) {
        self.open_log(id);
        self.acknowledge(id);
    }

    fn acknowledge(&self, id: &str) {
        let Some(v) = self.task(id).filter(|v| v.phase == Phase::Failed) else { return };
        if !self.connected.get() {
            return;
        }
        let ack = Request::Ack { phase: AckPhase::All, id: Some(id.to_string()) };
        // Another machine's takes its attended link, which may need a grant:
        // say so.
        if v.machine.is_some() {
            self.send(ack);
        } else {
            self.send_quiet(ack);
        }
    }

    /// Says what cannot be done here for another machine's task; true when
    /// it is one.
    fn elsewhere(&self, v: &TaskView, what: &str) -> bool {
        let Some(m) = &v.machine else { return false };
        self.toast(&format!("{} is on {m}: {what} there", v.label), false);
        true
    }

    fn open_log(self: &Rc<Self>, id: &str) {
        let Some(v) = self.task(id) else { return };
        self.close_menu();
        self.log_guard.set(Guard::default());
        self.log.load(&v);
        self.log_fetch.set((false, None));
        self.log_open.set(self.log_open.get() + 1);
        match &*self.mode.borrow() {
            Mode::Overview => self.log_from_overview.set(true),
            Mode::Log(_) => {}
            _ => self.log_from_overview.set(false),
        }
        self.set_mode(Mode::Log(id.to_string()));
        self.render_recent();
        self.render_footer();
    }

    /// Where leaving a log goes: the Overview it was opened from, else the grid.
    fn after_log(&self) -> Mode {
        if self.log_from_overview.get() {
            Mode::Overview
        } else {
            Mode::Grid
        }
    }

    /// The main line's train/timeline switch is on screen (ctrl+l works).
    /// The Overview shows both, with no switch.
    fn line_switch(&self) -> bool {
        self.line.is_shown() && self.page() != Page::Overview
    }

    fn log_key(self: &Rc<Self>, k: char) {
        let Mode::Log(id) = self.mode.borrow().clone() else { return };
        let Some(v) = self.log_task(&id) else { return };
        match k {
            'y' => {
                self.log.update_head(&v);
                let text = self.log.error_excerpt();
                self.window.clipboard().set_text(&text);
                self.toast(if self.log.has_error() { "Copied the error with context" } else { "Copied the end of the log" }, false);
            }
            'e' => {
                if self.elsewhere(&v, "open it") {
                    return;
                }
                let (file, line) = v.error.as_ref().map(|e| (e.file.clone(), e.line)).unwrap_or((None, None));
                // An exec that has ended is no task: its folder says where.
                if self.send(Request::Open { what: OpenWhat::Editor, id: Some(id.clone()), file, line, tool: None, dir: Some(v.dir) }) {
                    self.hide(Close::Asked);
                }
            }
            'r' if !yard_core::status::can_run(&v) => self.toast(yard_core::status::NOT_OURS, false),
            'r' => {
                if !self.online() {
                    return;
                }
                self.send(Request::Ack { phase: AckPhase::All, id: Some(id.clone()) });
                self.set_mode(self.after_log());
                self.render(false);
                self.run_with(&id, RunArgs::default(), v.confirm);
            }
            'f' => self.log.toggle_follow(),
            'a' => {
                if !self.send(Request::Ack { phase: AckPhase::All, id: Some(id.clone()) }) {
                    return;
                }
                self.set_mode(self.after_log());
                self.render(false);
            }
            't' => {
                if v.machine.is_some() {
                    self.toast(&format!("In a terminal: yard log {id} -f"), false);
                    return;
                }
                let (what, file, dir) = (OpenWhat::Log, Some(v.log), Some(v.dir));
                if self.send(Request::Open { what, id: Some(id.clone()), file, line: None, tool: None, dir }) {
                    self.acknowledge(&id);
                    self.hide(Close::Asked);
                }
            }
            '\u{1b}' => {
                self.set_mode(self.after_log());
                self.render(false);
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------- menus

    fn close_menu(&self) {
        if self.menu.borrow().is_none() {
            return;
        }
        if self.hold.borrow().as_ref().is_some_and(|h| h.row.is_some()) {
            self.let_go();
        }
        *self.menu.borrow_mut() = None;
        widgets::clear(&self.menu_holder);
        self.menu_holder.set_visible(false);
        self.render_footer();
    }

    fn show_menu(self: &Rc<Self>, id: &str, title: &str, items: Vec<MenuItem>, entry: Option<(String, Option<String>)>) {
        self.close_menu();
        self.let_go();
        let box_ = gtk::Box::new(gtk::Orientation::Vertical, 2);
        box_.add_css_class("menu");
        box_.set_size_request(340, -1);
        let t = widgets::label(title, &["title"]);
        box_.append(&t);
        let list = gtk::ListBox::new();
        list.set_selection_mode(gtk::SelectionMode::Single);
        let mut bars = vec![];
        for (i, it) in items.iter().enumerate() {
            let row = gtk::Box::new(gtk::Orientation::Horizontal, 10);
            let l = widgets::label(&it.label, it.class.as_slice());
            l.set_hexpand(true);
            row.append(&l);
            if !it.detail.is_empty() {
                row.append(&widgets::label(&it.detail, &["dim"]));
            }
            if let Some(k) = it.key {
                let key = match k {
                    '\n' => "↵".to_string(),
                    c => c.to_string(),
                };
                let kl = gtk::Label::new(Some(&key));
                kl.add_css_class("key");
                row.append(&kl);
            }
            if !it.guarded() {
                list.append(&row);
                bars.push(None);
                continue;
            }
            let outer = gtk::Box::new(gtk::Orientation::Vertical, 2);
            let bar = gtk::ProgressBar::new();
            bar.add_css_class("hold");
            outer.append(&row);
            outer.append(&bar);
            list.append(&outer);
            bars.push(Some(bar));
            if let Some(r) = list.row_at_index(i as i32) {
                self.wire_hold_row(&r, i);
            }
        }
        if let Some(r) = list.row_at_index(0) {
            list.select_row(Some(&r));
        }
        let w = Rc::downgrade(self);
        list.connect_row_activated(move |_, row| {
            if let Some(b) = w.upgrade() {
                b.menu_activate(row.index().max(0) as usize, None);
            }
        });
        // A long menu scrolls inside the panel.
        let scroller = gtk::ScrolledWindow::new();
        scroller.set_child(Some(&list));
        scroller.set_hscrollbar_policy(gtk::PolicyType::Never);
        scroller.set_propagate_natural_height(true);
        scroller.set_overlay_scrolling(false);
        box_.append(&scroller);
        let entry_w = entry.map(|(placeholder, param)| {
            let e = gtk::Entry::new();
            e.set_placeholder_text(Some(&placeholder));
            box_.append(&e);
            let w = Rc::downgrade(self);
            e.connect_activate(move |e| {
                if let Some(b) = w.upgrade() {
                    b.menu_entry_done(e.text().to_string());
                }
            });
            (e, param)
        });
        self.menu_holder.append(&box_);
        self.menu_holder.set_visible(true);
        let focus = entry_w.as_ref().map(|(e, _)| e.clone());
        *self.menu.borrow_mut() = Some(Menu { id: id.to_string(), items, list, scroller, bars, entry: entry_w });
        if let Some(e) = focus {
            e.grab_focus();
        }
        self.render_footer();
    }

    /// A guarded row runs after being held down, by mouse as by key.
    fn wire_hold_row(self: &Rc<Self>, row: &gtk::ListBoxRow, i: usize) {
        let g = gtk::GestureClick::new();
        g.set_button(1);
        g.set_propagation_phase(gtk::PropagationPhase::Capture);
        let w = Rc::downgrade(self);
        g.connect_pressed(move |g, _, _, _| {
            let Some(b) = w.upgrade() else { return };
            g.set_state(gtk::EventSequenceState::Claimed);
            let row = b.menu.borrow().as_ref().and_then(|m| m.list.row_at_index(i as i32).map(|r| (m.list.clone(), r)));
            if let Some((list, r)) = row {
                list.select_row(Some(&r));
            }
            b.hold_row(i, None);
        });
        let w = Rc::downgrade(self);
        g.connect_update(move |g, seq| {
            if let Some(b) = w.upgrade().filter(|_| !inside(g, seq)) {
                b.drop_mouse_hold();
            }
        });
        let w = Rc::downgrade(self);
        g.connect_released(move |_, _, _, _| {
            if let Some(b) = w.upgrade() {
                b.drop_mouse_hold();
            }
        });
        let w = Rc::downgrade(self);
        g.connect_cancel(move |_, _| {
            if let Some(b) = w.upgrade() {
                b.drop_mouse_hold();
            }
        });
        row.add_controller(g);
    }

    fn hold_row(self: &Rc<Self>, i: usize, key: Option<u32>) {
        let held = {
            let m = self.menu.borrow();
            let Some(m) = m.as_ref() else { return };
            match m.items.get(i).map(|it| &it.action) {
                Some(Action::Run { run, confirm: Confirm::Hold }) => Some((m.id.clone(), run.clone())),
                _ => None,
            }
        };
        if let Some((id, run)) = held {
            self.start_hold(&id, run, key, Some(i));
        }
    }

    fn open_menu(self: &Rc<Self>, id: &str) {
        let Some(v) = self.task(id) else { return };
        let now = now_corrected();
        let mut items = vec![];
        let guarded = |c: Confirm| match c {
            Confirm::Hold => " (hold)",
            Confirm::Type => " (type to confirm)",
            Confirm::None => "",
        };
        let run_label = match v.phase {
            Phase::Running => "Restart",
            Phase::Building | Phase::Queued | Phase::Waiting => "Run (already going)",
            _ => "Run",
        };
        items.push(MenuItem {
            label: format!("{run_label}{}", guarded(v.confirm)),
            detail: String::new(),
            key: Some('\n'),
            action: Action::Run { run: RunArgs::default(), confirm: v.confirm },
            star: None,
            class: if v.confirm != Confirm::None { Some("stop") } else { None },
        });
        let mut digit = 1u32;
        let mut next_digit = || {
            let d = if digit <= 9 { char::from_digit(digit, 10) } else { None };
            digit += 1;
            d
        };
        for var in &v.variants {
            items.push(MenuItem {
                label: format!("{}{}", var.label, guarded(var.confirm)),
                detail: String::new(),
                key: next_digit(),
                action: Action::Run { run: RunArgs { variant: Some(var.name.clone()), ..Default::default() }, confirm: var.confirm },
                star: None,
                class: if var.confirm != Confirm::None { Some("stop") } else { None },
            });
        }
        for p in &v.params {
            for h in p.history.iter().take(6) {
                items.push(MenuItem {
                    label: format!("Replay {} {}{}", p.name, h.value, if h.starred { " ★" } else { "" }),
                    detail: ago(now - h.at),
                    key: next_digit(),
                    action: Action::Run {
                        run: RunArgs { params: [(p.name.clone(), h.value.clone())].into(), ..Default::default() },
                        confirm: v.confirm,
                    },
                    star: Some((p.name.clone(), h.value.clone(), h.starred)),
                    class: Some("caution"),
                });
            }
            items.push(MenuItem {
                label: format!("{}…", capitalize(&p.name)),
                detail: if p.choices.is_empty() { String::new() } else { p.choices.join(", ") },
                key: Some(':'),
                action: Action::Custom(p.name.clone()),
                star: None,
                class: None,
            });
        }
        if v.has_clean {
            items.push(MenuItem {
                label: format!("Clean build{}", guarded(v.confirm)),
                detail: String::new(),
                key: Some('c'),
                action: Action::Run { run: RunArgs { clean: true, ..Default::default() }, confirm: v.confirm },
                star: None,
                class: if v.confirm != Confirm::None { Some("stop") } else { None },
            });
        }
        if v.phase.active() {
            items.push(MenuItem {
                label: format!("Stop{}", guarded(v.stop_confirm)),
                detail: String::new(),
                key: Some('x'),
                action: Action::Run { run: RunArgs { stop: true, ..Default::default() }, confirm: v.stop_confirm },
                star: None,
                class: Some("stop"),
            });
        }
        items.push(MenuItem {
            label: "Open log".into(),
            detail: String::new(),
            key: Some('l'),
            action: Action::Log,
            star: None,
            class: None,
        });
        if v.machine.is_some() {
            let title = yard_core::status::name(&v);
            self.show_menu(id, &title, items, None);
            return;
        }
        items.push(MenuItem {
            label: "Open in editor".into(),
            detail: String::new(),
            key: Some('e'),
            action: Action::Editor,
            star: None,
            class: None,
        });
        items.push(MenuItem {
            label: "Terminal here".into(),
            detail: String::new(),
            key: Some('t'),
            action: Action::Terminal,
            star: None,
            class: None,
        });
        items.push(MenuItem {
            label: "Copy command".into(),
            detail: String::new(),
            key: Some('y'),
            action: Action::CopyCommand,
            star: None,
            class: None,
        });
        items.push(MenuItem {
            label: if v.shelf { "Back to the board".into() } else { "Move to the Shelf".into() },
            detail: String::new(),
            key: Some('m'),
            action: Action::Shelve(!v.shelf),
            star: None,
            class: None,
        });
        self.show_menu(id, &v.label, items, None);
    }

    fn open_type_confirm(self: &Rc<Self>, id: &str, run: RunArgs) {
        let Some(v) = self.task(id) else { return };
        let title = format!("Type \"{}\" to {} {}", v.id, if run.stop { "stop" } else { "run" }, v.label);
        let items = vec![MenuItem {
            label: v.description.clone(),
            detail: String::new(),
            key: None,
            action: Action::Run { run, confirm: Confirm::Type },
            star: None,
            class: Some("stop"),
        }];
        self.show_menu(id, &title, items, Some((v.id.clone(), None)));
    }

    /// A guarded run asked for from somewhere that can't be held down: one
    /// row that can.
    fn open_hold_confirm(self: &Rc<Self>, id: &str, run: RunArgs) {
        let Some(v) = self.task(id) else { return };
        let variant = run.variant.as_ref().and_then(|n| v.variants.iter().find(|x| x.name == *n)).map(|x| x.label.clone());
        let mut what = variant.unwrap_or_else(|| {
            if run.stop {
                "Stop".into()
            } else if run.clean {
                "Clean build".into()
            } else {
                "Run".into()
            }
        });
        for (k, val) in &run.params {
            what.push_str(&format!(" {k} {val}"));
        }
        let items = vec![MenuItem {
            label: format!("{what} (hold)"),
            detail: String::new(),
            key: Some('\n'),
            action: Action::Run { run, confirm: Confirm::Hold },
            star: None,
            class: Some("stop"),
        }];
        self.show_menu(id, &v.label, items, None);
    }

    fn menu_entry_done(self: &Rc<Self>, text: String) {
        let (id, param, action) = {
            let m = self.menu.borrow();
            let Some(m) = m.as_ref() else { return };
            let param = m.entry.as_ref().and_then(|(_, p)| p.clone());
            (m.id.clone(), param, m.items.first().map(|i| i.action.clone()))
        };
        match param {
            Some(name) => {
                // Custom parameter value.
                if text.trim().is_empty() {
                    return;
                }
                let params: BTreeMap<String, String> = [(name, text.trim().to_string())].into();
                let run = RunArgs { params, ..Default::default() };
                let confirm = self.task(&id).map(|v| confirm_for(&v, &run)).unwrap_or_default();
                self.close_menu();
                self.run_with(&id, run, confirm);
            }
            None => {
                // Type-to-confirm.
                if text.trim() != id {
                    self.toast("That does not match. Nothing ran.", true);
                    return;
                }
                self.close_menu();
                if let Some(Action::Run { run, .. }) = action {
                    self.run(&id, run, true);
                }
            }
        }
    }

    /// Picks a menu row; `key` is the one that is down.
    fn menu_activate(self: &Rc<Self>, idx: usize, key: Option<u32>) {
        let (id, action) = {
            let m = self.menu.borrow();
            let Some(m) = m.as_ref() else { return };
            let Some(item) = m.items.get(idx) else { return };
            (m.id.clone(), item.action.clone())
        };
        if self.menu.borrow().as_ref().is_some_and(|m| m.entry.is_some()) {
            return;
        }
        match action {
            Action::Run { confirm: Confirm::Hold, .. } => {
                let row = self.menu.borrow().as_ref().and_then(|m| m.list.row_at_index(idx as i32).map(|r| (m.list.clone(), r)));
                if let Some((list, r)) = row {
                    list.select_row(Some(&r));
                }
                if key.is_some() {
                    self.hold_row(idx, key);
                }
            }
            Action::Run { run, confirm } => {
                self.close_menu();
                self.run_with(&id, run, confirm);
            }
            Action::Custom(name) => {
                let title = self.task(&id).map(|v| format!("{} {name}", v.label)).unwrap_or_default();
                let items = vec![MenuItem {
                    label: format!("Enter a value for {name}"),
                    detail: String::new(),
                    key: None,
                    action: Action::Custom(name.clone()),
                    star: None,
                    class: Some("dim"),
                }];
                self.show_menu(&id, &title, items, Some((name.clone(), Some(name))));
            }
            Action::Log => self.read_log(&id),
            Action::Editor => {
                self.close_menu();
                if self.send(Request::Open { what: OpenWhat::Editor, id: Some(id), file: None, line: None, tool: None, dir: None }) {
                    self.hide(Close::Asked);
                }
            }
            Action::Terminal => {
                self.close_menu();
                if self.send(Request::Open { what: OpenWhat::Terminal, id: Some(id), file: None, line: None, tool: None, dir: None }) {
                    self.hide(Close::Asked);
                }
            }
            Action::CopyCommand => {
                self.close_menu();
                if let Some(v) = self.task(&id) {
                    self.window.clipboard().set_text(&v.command);
                    self.toast("Copied the command", false);
                }
            }
            Action::Shelve(on) => {
                self.close_menu();
                if !self.online() {
                    return;
                }
                self.send_quiet(Request::Shelve { id: id.clone(), shelved: on });
                self.toast(if on { "Moved to the Shelf" } else { "Back on the board" }, false);
            }
        }
    }

    fn menu_star(self: &Rc<Self>) {
        let (id, star) = {
            let m = self.menu.borrow();
            let Some(m) = m.as_ref() else { return };
            (m.id.clone(), m.items.get(m.selected()).and_then(|i| i.star.clone()))
        };
        if let Some((param, value, starred)) = star.filter(|_| self.online()) {
            self.send_quiet(Request::Star { id: id.clone(), param, value, starred: !starred });
            self.toast(if starred { "Unstarred" } else { "Starred: it stays in the list" }, false);
            self.close_menu();
        }
    }

    // ------------------------------------------------------------- keyboard

    /// What a key means here, from the board's key map.
    fn act_for(&self, p: &KeyPress) -> Act {
        let state = p.mods;
        let mods = Mods {
            shift: state.contains(gdk::ModifierType::SHIFT_MASK) || p.key == gdk::Key::ISO_Left_Tab,
            ctrl: state.contains(gdk::ModifierType::CONTROL_MASK),
            alt: state.contains(gdk::ModifierType::ALT_MASK),
            logo: state.intersects(gdk::ModifierType::SUPER_MASK | gdk::ModifierType::META_MASK | gdk::ModifierType::HYPER_MASK),
        };
        let ctx =
            Ctx { page: self.page(), focus: self.focus(), line: self.line_switch(), log_ready: self.log_guard.get().ready(Instant::now()) };
        let act = keys::act(ctx, translate(p.key), mods, p.fresh);
        static DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if *DEBUG.get_or_init(|| std::env::var_os("SWITCHYARD_DEBUG").is_some()) {
            eprintln!("key {:?} state {state:?} fresh {} {:?} {:?} -> {act:?}", p.key.name(), p.fresh, ctx.page, ctx.focus);
        }
        act
    }

    fn key_pressed(self: &Rc<Self>, p: KeyPress) -> glib::Propagation {
        use glib::Propagation::{Proceed, Stop};
        if !self.drawer.is_open() {
            return Proceed;
        }
        if !p.shift() && p.fresh && p.yields_enter(&self.window) {
            return Proceed;
        }
        match self.act_for(&p) {
            // The entries' own "activate" follows, after any input method.
            Act::Text | Act::Submit => Proceed,
            a => {
                self.perform(a, Some(p.code));
                Stop
            }
        }
    }

    /// Ctrl+L and Ctrl+C are the board's; every other chord is GTK's.
    fn chord_pressed(self: &Rc<Self>, p: KeyPress) -> glib::Propagation {
        use glib::Propagation::{Proceed, Stop};
        if !self.drawer.is_open() {
            return Proceed;
        }
        if !p.shift() && p.fresh && p.yields_enter(&self.window) {
            return Proceed;
        }
        match self.act_for(&p) {
            a @ (Act::ToggleLine | Act::CopySelection) => {
                self.perform(a, Some(p.code));
                Stop
            }
            _ => Proceed,
        }
    }

    fn key_released(self: &Rc<Self>, code: u32) {
        if self.inspect.key_up(code) {
            self.toast("Released early. Nothing changed.", false);
        }
        let mine = self.hold.borrow().as_ref().is_some_and(|h| h.held_by(&code));
        if mine {
            self.released_early();
        }
    }

    fn focus(&self) -> Focus {
        match self.menu.borrow().as_ref() {
            Some(m) if m.entry.is_some() => Focus::Entry,
            Some(_) => Focus::Menu,
            None if self.search_focused() => Focus::Filter,
            None => Focus::Page,
        }
    }

    /// Carries out what a key asked for; `key` is the one that is down.
    fn perform(self: &Rc<Self>, act: Act, key: Option<u32>) {
        match act {
            Act::Nothing | Act::Text | Act::Submit => {}
            Act::ToggleLine => self.line.toggle(),
            Act::CopySelection => match self.log.selection() {
                Some(text) => {
                    self.window.clipboard().set_text(&text);
                    self.toast("Copied the selection", false);
                }
                None => self.toast("Nothing is selected. y copies the error or the end of the log.", false),
            },
            Act::MenuClose => self.close_menu(),
            Act::MenuMove(d) => self.menu_move(d),
            Act::MenuPick => {
                let i = self.menu.borrow().as_ref().map(|m| m.selected());
                if let Some(i) = i {
                    self.menu_activate(i, key);
                }
            }
            Act::MenuKey(c) => {
                let i = self.menu.borrow().as_ref().and_then(|m| m.items.iter().position(|i| i.key == Some(c)));
                if let Some(i) = i {
                    self.menu_activate(i, key);
                }
            }
            Act::MenuStar => self.menu_star(),
            Act::FocusFilter => {
                self.search.grab_focus();
            }
            Act::FilterWith(c) => {
                self.search.grab_focus();
                self.search.set_text(&c.to_string());
                self.search.set_position(-1);
            }
            Act::FilterBack => {
                if self.search.text().is_empty() {
                    self.leave_filter();
                } else {
                    self.search.set_text("");
                }
            }
            Act::FilterDown => {
                self.leave_filter();
                if self.page() == Page::Grid && self.selected_pos().is_none() {
                    self.select(0);
                }
            }
            Act::Back => self.back(),
            Act::NextTab | Act::PrevTab => {
                let by = if act == Act::PrevTab { -1 } else { 1 };
                if let Some(kind) = widgets::step(&self.tab_kinds(), Some(self.current_tab()), by) {
                    self.select_tab(kind);
                }
            }
            Act::Chip(by) => {
                let next = {
                    let snap = self.snap.borrow();
                    let Some(s) = snap.as_ref() else { return };
                    grid::step_chip(&grid::chips(s), &self.picked.borrow().clone().unwrap_or_default(), by)
                };
                self.pick_chip(next, false);
            }
            Act::Tab(i) => {
                if let Some(kind) = self.tab_kinds().get(i).copied() {
                    self.select_tab(kind);
                }
            }
            Act::Move(m) => {
                let next = grid::step(self.selected_pos(), self.order.borrow().len(), self.columns(), m);
                if let Some(i) = next {
                    self.select(i);
                }
            }
            Act::RunSelected => {
                // Nothing selected, nothing to run.
                let id = self.selected.borrow().clone();
                if let Some(id) = id {
                    self.activate(&id, key);
                }
            }
            Act::MenuSelected => {
                let id = self.selected.borrow().clone();
                if let Some(id) = id {
                    self.open_menu(&id);
                }
            }
            Act::Hint(c) | Act::HintMenu(c) => {
                let id = self.hints.borrow().iter().find(|(h, _)| *h == c).map(|(_, id)| id.clone());
                match id {
                    Some(id) if matches!(act, Act::HintMenu(_)) => self.open_menu(&id),
                    Some(id) => self.activate(&id, key),
                    None => {}
                }
            }
            Act::ListMove(d) => match self.page() {
                Page::Shelf => {
                    self.flush_shelf_render();
                    self.shelf_move(d);
                }
                Page::History => self.history.move_sel(d),
                Page::Inspection => {
                    self.inspect.cancel_hold();
                    self.inspect.move_sel(d);
                }
                _ => {}
            },
            Act::Toggle => {
                self.leave_filter();
                match self.page() {
                    Page::History => self.history.toggle_selected(),
                    Page::Inspection => self.inspect.toggle(),
                    _ => {}
                }
            }
            Act::OpenRuns => {
                if let Some(t) = self.history.selected_task() {
                    self.open_strip(&t);
                }
            }
            Act::StepRun(d) => self.history.step_run(d),
            Act::RunKey(c) => {
                use crate::historyview::Action;
                if let Some(r) = self.history.selected_run() {
                    self.history_action(match c {
                        'r' => Action::Replay(r),
                        'l' => Action::OpenLog(r),
                        's' => Action::OpenShot(r),
                        _ => Action::CopyError(r),
                    });
                }
            }
            Act::ShelfRun | Act::ShelfMan => {
                self.flush_shelf_render();
                let i = self.shelf_list.selected_row().map(|r| r.index());
                if let Some(i) = i {
                    self.activate_shelf_row(i, act == Act::ShelfMan);
                }
            }
            Act::InspectHold(c) => {
                if let Some(code) = key.filter(|_| self.online()) {
                    self.inspect.key_down(c, code);
                }
            }
            Act::InspectOpen(c) => {
                use crate::inspectview::Action;
                if let Some(dir) = self.inspect.selected_dir() {
                    self.inspect_action(if c == 't' { Action::Terminal(dir) } else { Action::Editor(dir) });
                }
            }
            Act::InspectRefresh => {
                self.send(Request::InspectRefresh);
            }
            Act::LogScroll(p) => self.log.scroll_by(p),
            Act::LogKey(c) => self.log_key(c),
        }
    }

    /// Escape on the page: one step out.
    fn back(self: &Rc<Self>) {
        match self.page() {
            Page::Log => self.log_key('\u{1b}'),
            Page::Strip => self.set_mode(Mode::History),
            _ if !self.search.text().is_empty() => self.search.set_text(""),
            Page::Inspection if self.inspect.cancel_hold() || self.inspect.clear_tag() => {}
            _ => self.hide(Close::Escape),
        }
    }

    fn menu_move(&self, d: i32) {
        // A row stops being held when it stops being the selected one.
        if self.hold.borrow().is_some() {
            self.released_early();
        }
        {
            let m = self.menu.borrow();
            let Some(m) = m.as_ref() else { return };
            let Some(r) = m.list.row_at_index((m.selected() as i32 + d).max(0)) else { return };
            m.list.select_row(Some(&r));
            reveal(&m.scroller, &r, &m.list);
        }
        self.render_footer();
    }

    /// The entry's focus sits on its inner text widget, not the entry itself.
    fn search_focused(&self) -> bool {
        match GtkWindowExt::focus(&self.window) {
            Some(w) => w == *self.search.upcast_ref::<gtk::Widget>() || w.is_ancestor(&self.search),
            None => false,
        }
    }

    /// How many tiles a row really holds.
    fn columns(&self) -> usize {
        let mut tops = vec![];
        let mut c = self.flow.first_child();
        let mut first_y: Option<f64> = None;
        while let Some(w) = c {
            if let Some(b) = w.compute_bounds(&self.flow) {
                let y = b.y() as f64;
                if let Some(fy) = first_y {
                    if (y - fy).abs() >= 1.0 {
                        tops.push(y);
                        break;
                    }
                } else {
                    first_y = Some(y);
                }
                tops.push(y);
            }
            c = w.next_sibling();
        }
        grid::columns(tops)
    }

    fn selected_pos(&self) -> Option<usize> {
        let sel = self.selected.borrow();
        let id = sel.as_ref()?;
        self.order.borrow().iter().position(|o| o == id)
    }

    /// Selects a tile and scrolls it into view.
    fn select(&self, i: usize) {
        let Some(id) = self.order.borrow().get(i).cloned() else { return };
        let tiles = self.tiles.borrow();
        for o in self.order.borrow().iter() {
            if let Some(t) = tiles.get(o) {
                t.set_selected(*o == id);
            }
        }
        if let Some(t) = tiles.get(&id) {
            reveal(&self.grid_scroller, t.widget(), &self.flow);
        }
        *self.selected.borrow_mut() = Some(id);
    }
}

/// Scrolls `scroller` so `w`, somewhere in `content`, is in view.
pub fn reveal(scroller: &gtk::ScrolledWindow, w: &impl IsA<gtk::Widget>, content: &impl IsA<gtk::Widget>) {
    let Some(b) = w.compute_bounds(content) else { return };
    let adj = scroller.vadjustment();
    let (top, bottom) = (b.y() as f64, (b.y() + b.height()) as f64);
    adj.set_value(grid::reveal(adj.value(), adj.page_size(), top, bottom));
}

/// Names a button whose label starts with its key ("y  copy error").
pub fn name_key_button(b: &gtk::Button, text: &str) {
    match text.split_once("  ") {
        Some((key, name)) => {
            b.update_property(&[gtk::accessible::Property::Label(name.trim()), gtk::accessible::Property::KeyShortcuts(key)]);
        }
        None => b.update_property(&[gtk::accessible::Property::Label(text)]),
    }
}

/// Whether a gesture's pointer is over the widget it started on.
pub fn inside(g: &gtk::GestureClick, seq: Option<&gdk::EventSequence>) -> bool {
    let (Some((x, y)), Some(w)) = (g.point(seq), g.widget()) else { return false };
    w.contains(x, y)
}

fn translate(key: gdk::Key) -> Key {
    use gdk::Key as K;
    match key {
        K::Up | K::KP_Up => Key::Up,
        K::Down | K::KP_Down => Key::Down,
        K::Left | K::KP_Left => Key::Left,
        K::Right | K::KP_Right => Key::Right,
        K::Page_Up | K::KP_Page_Up => Key::PageUp,
        K::Page_Down | K::KP_Page_Down => Key::PageDown,
        K::Return | K::KP_Enter | K::ISO_Enter => Key::Enter,
        K::Escape => Key::Escape,
        K::Tab | K::ISO_Left_Tab => Key::Tab,
        K::space | K::Menu => Key::Space,
        K::BackSpace => Key::Backspace,
        k => match k.to_unicode().filter(|c| !c.is_control()) {
            Some(c) => Key::Char(c.to_lowercase().next().unwrap_or(c)),
            None => Key::Other,
        },
    }
}

fn capitalize(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    /// The board's stylesheet colors only with bar-anchor's tokens, so the
    /// drawers stay one family and a user's override reaches the board too.
    #[test]
    fn the_stylesheet_uses_only_the_shared_tokens() {
        // Without its comments.
        let css: String = super::APP_CSS
            .split("/*")
            .enumerate()
            .map(|(i, p)| if i == 0 { p } else { p.split_once("*/").map_or("", |(_, r)| r) })
            .collect();
        assert!(!css.contains("@define-color"), "the board defines no colors of its own");
        let tokens: Vec<&str> = bar_anchor::palette::TOKENS.iter().map(|(n, _)| *n).collect();
        for word in css.split(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '@')) {
            if let Some(name) = word.strip_prefix('@') {
                let name = name.strip_prefix("ba_").unwrap_or_else(|| panic!("@{name} is not a bar-anchor token"));
                assert!(tokens.contains(&name), "@ba_{name} is not a palette token");
            }
        }
        for line in css.lines() {
            assert!(!line.contains('#') && !line.contains("rgb"), "a color of its own: {line}");
        }
        assert_eq!(bar_anchor::kit::has_hex_color(super::APP_CSS), None, "style.css must use only @ba_* tokens");
    }

    #[test]
    #[ignore = "requires an isolated display (xvfb-run / broadway)"]
    fn drawer_audit_fits_width_and_font_floor() {
        use super::{Board, Mode};
        use gtk::prelude::*;
        use std::sync::{Arc, Mutex};
        use yard_core::inspect::{Finding, InspectionCounts, InspectionData, Lamp, Repo, Severity, Status as RepoStatus};
        use yard_core::model::{Aggregate, BoardView, LastRun, MainlineView, Outcome, Phase, ProbeView, Snapshot, TabView, TaskView};
        use yard_core::probe::Status as ProbeStatus;

        if gtk::init().is_err() {
            return;
        }
        let app = gtk::Application::new(None::<&str>, gtk::gio::ApplicationFlags::NON_UNIQUE);
        let _ = app.register(None::<&gtk::gio::Cancellable>);
        let (tx, _rx) = async_channel::unbounded();
        let b = Board::new(&app, tx, Arc::new(Mutex::new(None)));

        let now = 1_700_000_000.0;
        let tasks = vec![
            TaskView {
                id: "demo".into(),
                label: "Demo build".into(),
                description: "Builds demo".into(),
                tags: vec!["rust".into(), "tools".into()],
                pin: Some(1),
                heavy: true,
                phase: Phase::Failed,
                last: Some(LastRun { outcome: Outcome::Failed, at: now - 30.0, duration: 12.0, message: Some("exit 1 in step 1".into()) }),
                ..Default::default()
            },
            TaskView {
                id: "lint".into(),
                label: "Lint check".into(),
                tags: vec!["tools".into()],
                phase: Phase::Idle,
                ..Default::default()
            },
        ];
        let snap = Snapshot {
            version: yard_core::protocol::VERSION,
            tasks,
            mainline: MainlineView::default(),
            aggregate: Aggregate { phase: Phase::Failed, failed: vec!["demo".into()], ..Default::default() },
            tabs: vec![TabView { name: "Tools".into(), tags: vec!["tools".into()] }],
            problems: vec![],
            board: BoardView::default(),
            has_editor: false,
            has_terminal: false,
            history_rev: 1,
            inspection: Some(InspectionCounts { repos: 1, act: 1, tidy: 0, rev: 1 }),
            now,
            places: vec![],
            probes: vec![ProbeView {
                id: "internet".into(),
                label: "Internet".into(),
                kind: "ping".into(),
                target: "1.1.1.1".into(),
                status: ProbeStatus::Up,
                since: now - 600.0,
                ..Default::default()
            }],
            peers: vec![],
            machine: "desk".into(),
            serve: None,
            health: None,
            battery: None,
        };
        *b.snap.borrow_mut() = Some(snap);
        b.inspect.set_data(InspectionData {
            repos: vec![Repo {
                dir: "/tmp/demo".into(),
                name: "demo".into(),
                tags: vec!["rust".into()],
                group: "personal".into(),
                mine: true,
                lamp: Lamp::Act,
                headline: "1 uncommitted".into(),
                sub: "main".into(),
                status: RepoStatus { branch: "main".into(), dirty: 1, has_remotes: true, ..Default::default() },
                signals: None,
                findings: vec![Finding { rule: "dirty".into(), severity: Severity::Act, text: "dirty".into() }],
                actions: vec![],
            }],
            tags: vec![("rust".into(), 1)],
            scanning: false,
            scanned_at: now,
            agent_storage: None,
        });
        b.render_tabs();
        b.render_overview();
        b.render_grid(true);
        b.render_shelf();

        let Some(display) = gtk::gdk::Display::default() else { return };
        let base_w = 640.0_f64;
        for (scale_name, scale, is_large) in
            [("default", bar_anchor::config::Scale::Default, false), ("large", bar_anchor::config::Scale::Large, true)]
        {
            let bcfg = bar_anchor::config::Config { scale, ..bar_anchor::config::Config::default() };
            let prov = gtk::CssProvider::new();
            if is_large {
                prov.load_from_string(&bar_anchor::look::base_css_for(&bcfg));
                gtk::style_context_add_provider_for_display(&display, &prov, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION + 5);
                b.window.add_css_class("scale-large");
            }
            let cap = bcfg.effective_width(base_w).round() as i32;
            let floor = bar_anchor::kit::DEFAULT_FONT_FLOOR_PX * scale.factor();
            for mode in [Mode::Overview, Mode::Grid, Mode::Log("demo".into()), Mode::History, Mode::Inspection, Mode::Shelf] {
                let ctx = format!(
                    "{scale_name}/{}",
                    match &mode {
                        Mode::Overview => "overview",
                        Mode::Grid => "grid",
                        Mode::Log(_) => "log",
                        Mode::History => "history",
                        Mode::Strip(_) => "strip",
                        Mode::Inspection => "inspection",
                        Mode::Shelf => "shelf",
                    }
                );
                b.set_mode(mode);
                while gtk::glib::MainContext::default().iteration(false) {}
                bar_anchor::kit::assert_width_fit(&b.panel, cap, &ctx);
                bar_anchor::kit::assert_font_floor(&b.panel, floor, &ctx);
            }
            if is_large {
                b.window.remove_css_class("scale-large");
                gtk::style_context_remove_provider_for_display(&display, &prov);
            }
        }
        b.window.destroy();
    }
}
