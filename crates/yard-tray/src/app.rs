//! The board as an egui app: state, daemon messages, input and layout.

use crate::draw::{self, *};
use eframe::egui::{
    self, pos2, vec2, Align2, Color32, CornerRadius, Event as UiEvent, Id, Key, Pos2, Rect, Role, Sense, Stroke, StrokeKind, WidgetInfo,
};
use std::collections::HashSet;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use yard_core::grid;
use yard_core::keys::{self, Act, Ctx, Focus, Guard, Held, MenuKind, Mods, Page};
use yard_core::logtail::{Change, LogTail};
use yard_core::manifest::Confirm;
use yard_core::model::*;
use yard_core::press::{needs_hold, Hold, Press, RunArgs};
use yard_core::protocol::{AckPhase, Event, OpenWhat, Reply, Request, SubKind};
use yard_core::search::{floor, rank, ranked, shelf_hay, split_tags};
use yard_core::status::confirm_for;

pub const WIDTH: f32 = 680.0;
const FILTER_W: f32 = 150.0;
const TILE_H: f32 = 98.0;

pub enum Msg {
    SnapshotReady,
    Event(Event),
    Connected,
    Disconnected,
    Reply(Box<Reply>),
    Shelf(ShelfData),
    History(yard_core::protocol::HistoryData),
    Inspection(yard_core::inspect::InspectionData),
    /// A piece of a log on another machine, for the task it was asked for.
    /// For the log opened as this many-th (`LogState::open`).
    Log(u64, Result<yard_core::logtail::LogChunk, String>),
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
#[derive(Clone, Copy, PartialEq, Debug)]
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
    color: Color32,
}

struct MenuState {
    id: String,
    title: String,
    items: Vec<MenuItem>,
    selected: usize,
    /// Text entry: (text, Some(param) for a custom value, None for type-to-confirm).
    entry: Option<(String, Option<String>)>,
    /// What a typed name runs.
    pending: RunArgs,
    /// Scroll the selected row into view.
    reveal: bool,
}

impl MenuItem {
    /// Runs only after being held.
    fn guarded(&self) -> bool {
        matches!(self.action, Action::Run { confirm: Confirm::Hold, .. })
    }
}

impl MenuState {
    fn kind(&self) -> MenuKind {
        match &self.entry {
            Some((_, Some(_))) => MenuKind::Value,
            Some((_, None)) => MenuKind::TypeName,
            None => MenuKind::Choices {
                digits: self.items.iter().any(|i| i.key.is_some_and(|k| k.is_ascii_digit())),
                stars: self.items.iter().any(|i| i.star.is_some()),
                hold: self.items.get(self.selected).is_some_and(MenuItem::guarded),
            },
        }
    }
}

struct LogState {
    /// Which opening of a log this is: a read asked for by an earlier one
    /// says nothing about it.
    open: u64,
    /// Whose log it is, as the last snapshot that had that task did.
    task: TaskView,
    tail: LogTail,
    follow: bool,
    scroll_to: Option<usize>,
    /// Pages to scroll by.
    scroll_by: f32,
    /// How far down it was last drawn, and how many lines went from above that
    /// since.
    at: f32,
    dropped: usize,
    polled: Instant,
    /// A read of a log on another machine is under way.
    fetching: bool,
}

impl LogState {
    /// Stays at the end of the log, or, with follow off, where it is.
    fn changed(&mut self, change: Change) {
        if let Change::Trimmed { dropped, .. } = change {
            self.dropped += dropped;
        }
        if change != Change::None && self.follow {
            self.scroll_to = Some(self.tail.lines().len().saturating_sub(1));
        }
    }
}

pub struct App {
    rx: Receiver<Msg>,
    tx: Sender<Msg>,
    pending_snap: Arc<Mutex<Option<Snapshot>>>,
    ipc_tx: Sender<(Request, bool)>,
    ctx: egui::Context,
    snap: Option<Snapshot>,
    snap_rev: u64,
    skew: f64,
    visible: bool,
    shown_at: Instant,
    hide_at: Option<Instant>,
    last_hidden: Option<Instant>,
    cache_cleared: bool,
    /// Where the window goes: horizontal center, the edge it hangs from, and
    /// which side of that edge.
    place: Option<(f32, f32, Edge)>,
    win_size: egui::Vec2,
    anchor: Option<Anchor>,
    mode: Mode,
    /// The chips picked on the Tasks tab, by name; none is "All". Unset
    /// until the first snapshot says which chip comes first.
    picked: Option<Vec<String>>,
    filter: String,
    focus_filter: bool,
    /// How many logs were opened.
    logs_opened: u64,
    /// The selected tile's task.
    selected: Option<String>,
    /// Scroll the selected tile or row into view.
    reveal: bool,
    /// Tiles in a row, as last drawn.
    cols: usize,
    menu: Option<MenuState>,
    hold: Option<Hold<Key>>,
    press: Option<Press>,
    log_guard: Guard,
    /// When the newest failure that opened by itself failed.
    failure_shown: f64,
    /// Key events, taken before egui sees them.
    key_events: Vec<UiEvent>,
    /// The keys that are down.
    held: Held<Key>,
    toast: Option<(String, bool, Instant)>,
    log: Option<LogState>,
    shelf: Option<ShelfData>,
    shelf_rev: u64,
    /// The selected row, by [`ShelfRow::key`].
    shelf_sel: Option<String>,
    shelf_rows: Vec<ShelfRow>,
    shelf_cache_key: Option<(u64, u64, String, Option<i64>)>,
    hist: crate::hist::HistState,
    history_rev: u64,
    insp: crate::insp::InspState,
    insp_rev: u64,
    order: Vec<String>,
    hints: Vec<(char, String)>,
    /// The main line shows its timeline rather than the train.
    line_detail: bool,
    /// Depots expanded past the collapsed row cap.
    expanded_depots: HashSet<String>,
    /// The open log came from the Overview, so leaving it goes back there.
    log_from_overview: bool,
    /// Has had the focus since it was shown.
    was_focused: bool,
    focused: bool,
    #[cfg(any(windows, target_os = "macos"))]
    outside: crate::outside::Outside,
    /// The daemon answers. Until then the board shows what it last said.
    connected: bool,
    /// Serialized `Request::BoardVisible` sender so rapid toggles never reorder.
    presence: Presence,
    /// Why what is shown can't be taken at its word, while connected.
    notice: Option<String>,
    /// The active tab as last drawn, to scroll to a new one.
    tab_shown: Option<usize>,
    started: bool,
    show_now: bool,
    last_theme: Option<bar_anchor::palette::ThemeId>,
    #[cfg(any(windows, target_os = "macos"))]
    tray: Option<crate::tray::Tray>,
    #[cfg(any(windows, target_os = "macos"))]
    tray_rx: Option<Receiver<crate::tray::TrayMsg>>,
}

#[derive(Clone)]
enum ShelfRow {
    Section(String),
    Task(String, String, String),
    Tool(String, String),
    Bind(String, String),
}

impl ShelfRow {
    /// Names the row while the list around it changes; none for a title.
    fn key(&self) -> Option<String> {
        match self {
            ShelfRow::Section(_) => None,
            ShelfRow::Task(id, ..) => Some(format!("task {id}")),
            ShelfRow::Tool(name, _) => Some(format!("tool {name}")),
            ShelfRow::Bind(name, _) => Some(format!("bind {name}")),
        }
    }
}

/// Sends `Request::BoardVisible` updates on one worker thread, coalescing
/// rapid toggles so an older update never lands after a newer one.
struct Presence {
    tx: Sender<bool>,
}

impl Presence {
    fn new() -> Presence {
        let (tx, rx) = channel::<bool>();
        let _ = std::thread::Builder::new().name("yard-tray-presence".into()).spawn(move || {
            drain_presence(rx, |visible| {
                let _ = yard_core::protocol::request(&Request::BoardVisible { visible });
            });
        });
        Presence { tx }
    }

    fn set(&self, visible: bool) {
        let _ = self.tx.send(visible);
    }
}

fn drain_presence(rx: Receiver<bool>, mut send: impl FnMut(bool)) {
    while let Ok(mut visible) = rx.recv() {
        while let Ok(newer) = rx.try_recv() {
            visible = newer;
        }
        send(visible);
    }
}

fn connection(tx: Sender<Msg>, pending_snap: Arc<Mutex<Option<Snapshot>>>, ctx: egui::Context) {
    loop {
        if let Ok(events) = yard_core::protocol::subscribe(SubKind::Board) {
            let _ = tx.send(Msg::Connected);
            ctx.request_repaint();
            for ev in events {
                match ev {
                    Ok(Event::Snapshot(s)) => {
                        let was_empty = match pending_snap.lock() {
                            Ok(mut g) => {
                                let empty = g.is_none();
                                *g = Some(*s);
                                empty
                            }
                            Err(_) => return,
                        };
                        if was_empty {
                            if tx.send(Msg::SnapshotReady).is_err() {
                                return;
                            }
                            ctx.request_repaint();
                        }
                    }
                    Ok(e) => {
                        if tx.send(Msg::Event(e)).is_err() {
                            return;
                        }
                        ctx.request_repaint();
                    }
                    Err(_) => break,
                }
            }
            let _ = tx.send(Msg::Disconnected);
            ctx.request_repaint();
        }
        std::thread::sleep(Duration::from_millis(800));
    }
}

fn translate(k: Key, shift: bool) -> keys::Key {
    match k {
        Key::ArrowUp => keys::Key::Up,
        Key::ArrowDown => keys::Key::Down,
        Key::ArrowLeft => keys::Key::Left,
        Key::ArrowRight => keys::Key::Right,
        Key::PageUp => keys::Key::PageUp,
        Key::PageDown => keys::Key::PageDown,
        Key::Enter => keys::Key::Enter,
        Key::Escape => keys::Key::Escape,
        Key::Tab => keys::Key::Tab,
        Key::Space => keys::Key::Space,
        Key::Backspace => keys::Key::Backspace,
        Key::Slash => keys::Key::Char('/'),
        Key::OpenBracket => keys::Key::Char('['),
        Key::CloseBracket => keys::Key::Char(']'),
        Key::Colon => keys::Key::Char(':'),
        Key::Semicolon if shift => keys::Key::Char(':'),
        k => {
            let mut name = k.name().chars();
            match (name.next(), name.next()) {
                (Some(c), None) if c.is_ascii_alphabetic() => keys::Key::Char(c.to_ascii_lowercase()),
                (Some(c), None) if c.is_ascii_digit() && !shift => keys::Key::Char(c),
                _ => keys::Key::Other,
            }
        }
    }
}

fn apply_visuals(ctx: &egui::Context) -> bar_anchor::palette::ThemeId {
    let pal = draw::active_palette();
    ctx.global_style_mut(|s| {
        s.override_font_id = Some(mono(13.0));
        s.visuals = if pal.id.is_light() { egui::Visuals::light() } else { egui::Visuals::dark() };
        s.visuals.weak_text_color = Some(dim());
        s.visuals.panel_fill = Color32::TRANSPARENT;
        s.visuals.window_fill = panel();
        s.visuals.extreme_bg_color = well();
        s.visuals.selection.bg_fill = accent().gamma_multiply(0.35);
        s.visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, border());
        s.interaction.selectable_labels = false;
    });
    pal.id
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>, show_now: bool) -> App {
        let ctx = cc.egui_ctx.clone();
        let last_theme = Some(apply_visuals(&ctx));
        let (tx, rx) = channel();
        let pending_snap: Arc<Mutex<Option<Snapshot>>> = Arc::new(Mutex::new(None));
        let (ipc_tx, ipc_rx) = channel::<(Request, bool)>();
        {
            let tx = tx.clone();
            let ps = pending_snap.clone();
            let ctx = ctx.clone();
            std::thread::spawn(move || connection(tx, ps, ctx));
        }
        {
            let tx = tx.clone();
            let ctx = ctx.clone();
            let _ = std::thread::Builder::new().name("yard-tray-ipc".into()).spawn(move || {
                for (req, report) in ipc_rx {
                    let r = yard_core::protocol::request(&req).unwrap_or_else(|e| Reply::err(format!("{e:#}")));
                    if report && !(r.ok && r.message.is_none()) {
                        let _ = tx.send(Msg::Reply(Box::new(r)));
                        ctx.request_repaint();
                    }
                }
            });
        }
        App {
            rx,
            tx,
            pending_snap,
            ipc_tx,
            ctx,
            snap: None,
            snap_rev: 0,
            skew: 0.0,
            visible: false,
            shown_at: Instant::now(),
            hide_at: None,
            last_hidden: None,
            cache_cleared: false,
            place: None,
            win_size: vec2(WIDTH, 200.0),
            anchor: None,
            mode: Mode::Overview,
            picked: None,
            filter: String::new(),
            focus_filter: false,
            logs_opened: 0,
            selected: None,
            reveal: false,
            cols: 4,
            menu: None,
            hold: None,
            press: None,
            log_guard: Guard::default(),
            failure_shown: 0.0,
            key_events: vec![],
            held: Held::default(),
            toast: None,
            log: None,
            shelf: None,
            shelf_rev: 0,
            shelf_sel: None,
            shelf_rows: vec![],
            shelf_cache_key: None,
            hist: Default::default(),
            history_rev: u64::MAX,
            insp: Default::default(),
            insp_rev: u64::MAX,
            order: vec![],
            hints: vec![],
            line_detail: false,
            expanded_depots: HashSet::new(),
            log_from_overview: false,
            was_focused: false,
            focused: false,
            #[cfg(any(windows, target_os = "macos"))]
            outside: Default::default(),
            connected: false,
            presence: Presence::new(),
            notice: None,
            tab_shown: None,
            started: false,
            show_now,
            last_theme,
            #[cfg(any(windows, target_os = "macos"))]
            tray: None,
            #[cfg(any(windows, target_os = "macos"))]
            tray_rx: None,
        }
    }

    fn now(&self) -> f64 {
        now() + self.skew
    }

    fn task(&self, id: &str) -> Option<TaskView> {
        self.snap.as_ref()?.tasks.iter().find(|t| t.id == id).cloned()
    }

    /// Whether a request can be made now. Says so when it can't: what the
    /// board shows may be long out of date.
    fn online(&mut self) -> bool {
        if !self.connected {
            self.toast("Not connected to the daemon. Nothing ran.", true);
        }
        self.connected
    }

    fn maybe_clear_hidden_cache(&mut self) {
        if !self.visible
            && self.hide_at.is_none()
            && !self.cache_cleared
            && self.last_hidden.is_some_and(|t| t.elapsed() >= Duration::from_secs(30))
        {
            self.cache_cleared = true;
            self.hist.clear_cache();
            self.insp.clear_cache();
            self.log = None;
            self.shelf = None;
            self.shelf_cache_key = None;
            self.history_rev = u64::MAX;
            self.insp_rev = u64::MAX;
        }
    }

    /// Returns false when there is nobody to send it to.
    fn send(&mut self, req: Request) -> bool {
        if !self.online() {
            return false;
        }
        let slow = match &req {
            Request::InspectAct { .. } | Request::InspectRefresh => true,
            Request::Run { id, .. } | Request::Stop { id, .. } | Request::Ack { id: Some(id), .. } => id.contains('.'),
            _ => false,
        };
        if slow {
            let tx = self.tx.clone();
            let ctx = self.ctx.clone();
            std::thread::spawn(move || {
                let r = yard_core::protocol::request(&req).unwrap_or_else(|e| Reply::err(format!("{e:#}")));
                if !(r.ok && r.message.is_none()) {
                    let _ = tx.send(Msg::Reply(Box::new(r)));
                    ctx.request_repaint();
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

    fn toast(&mut self, text: impl Into<String>, error: bool) {
        self.toast = Some((text.into(), error, Instant::now() + Duration::from_millis(3200)));
    }

    // ------------------------------------------------------------- show/hide

    fn toggle(&mut self, anchor: Option<Anchor>) {
        self.maybe_clear_hidden_cache();
        if self.visible {
            self.hide();
        } else if self.last_hidden.is_some_and(|t| t.elapsed() < Duration::from_millis(350)) {
            // The click that took focus away already closed it.
        } else {
            self.show(anchor);
        }
    }

    fn show(&mut self, anchor: Option<Anchor>) {
        self.cache_cleared = false;
        self.anchor = anchor.clone();
        let ppp = self.ctx.pixels_per_point().max(0.5);
        self.place = match &anchor {
            Some(a) if !a.center => {
                let scale = if a.physical { ppp } else { 1.0 };
                Some((a.x as f32 / scale, a.y as f32 / scale, a.edge))
            }
            _ => None,
        };
        // A fresh failure opens straight to its log, once. That is not reading it.
        let failed = self.snap.as_ref().and_then(|s| yard_core::status::fresh_failure(&s.tasks, self.failure_shown));
        self.menu = None;
        self.let_go();
        self.held.clear();
        self.filter.clear();
        self.selected = None;
        match failed {
            Some((id, at)) => {
                self.failure_shown = at;
                self.open_log(&id);
                self.log_guard.arm(Instant::now());
            }
            None => {
                // Each time it opens anew, unless `[board] open_on = "last"`.
                let overview = self.snap.as_ref().is_none_or(|s| s.board.open_on == yard_core::config::OpenOn::Overview);
                if !self.visible && overview {
                    self.set_mode(Mode::Overview);
                } else if let Mode::Log(_) = self.mode {
                    self.set_mode(self.after_log());
                }
            }
        }
        let was = self.visible;
        self.visible = true;
        self.hide_at = None;
        self.shown_at = Instant::now();
        self.was_focused = false;
        #[cfg(any(windows, target_os = "macos"))]
        self.outside.opened();
        self.reposition();
        if self.visible {
            self.sync_revs();
        }
        if self.mode == Mode::Shelf && self.shelf.is_none() {
            self.fetch_shelf();
        }
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
        self.ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
        if !was {
            self.presence.set(true);
        }
    }

    fn monitor(&self) -> egui::Vec2 {
        self.ctx.input(|i| i.viewport().monitor_size).unwrap_or(vec2(1920.0, 1080.0))
    }

    /// Puts the window next to its anchor for its current size.
    fn reposition(&self) {
        let mon = self.monitor();
        let (w, h) = (self.win_size.x, self.win_size.y);
        let pos = match self.place {
            Some((cx, ey, edge)) => {
                let left = (cx - w / 2.0).clamp(0.0, (mon.x - w).max(0.0));
                let top = match edge {
                    Edge::Top => ey + 6.0,
                    _ => ey - h - 6.0,
                };
                pos2(left, top.max(0.0))
            }
            None => pos2(((mon.x - w) / 2.0).max(0.0), ((mon.y - h) / 2.0 * 0.85).max(0.0)),
        };
        self.ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(pos));
    }

    fn hide(&mut self) {
        if !self.visible {
            return;
        }
        self.visible = false;
        self.menu = None;
        self.expanded_depots.clear();
        self.let_go();
        self.hide_at = Some(Instant::now() + Duration::from_millis(130));
        self.last_hidden = Some(Instant::now());
        self.presence.set(false);
    }

    // ------------------------------------------------------------- data

    fn apply_snapshot(&mut self, s: Snapshot) {
        self.skew = s.now - now();
        self.notice = yard_core::protocol::mismatch(s.version, "the board").map(|m| format!("T{}.", &m[1..]));
        if s.inspection.is_none() && self.mode == Mode::Inspection {
            self.set_mode(Mode::Grid);
        }
        // Other machines' tiles after this one's.
        self.snap = Some(grid::swarm(s));
        self.snap_rev = self.snap_rev.wrapping_add(1);
        // What a finger is holding may have failed, or gone, meanwhile.
        if self.hold.as_ref().is_some_and(|h| h.row.is_none() && !self.task(&h.id).is_some_and(|v| needs_hold(&v))) {
            self.let_go();
        }
        if self.visible {
            self.sync_revs();
        }
    }

    fn sync_revs(&mut self) {
        let Some(s) = self.snap.as_ref() else { return };
        let rev = s.history_rev;
        let irev = s.inspection.as_ref().map(|i| i.rev);
        if let Some(irev) = irev {
            if irev != self.insp_rev && self.mode == Mode::Inspection {
                self.insp_rev = irev;
                self.fetch_inspection();
            }
        }
        if rev != self.history_rev && matches!(self.mode, Mode::History | Mode::Strip(_)) {
            self.history_rev = rev;
            self.fetch_history();
        }
    }

    fn fetch_shelf(&self) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            if let Ok(r) = yard_core::protocol::request(&Request::Shelf) {
                if let Some(d) = r.shelf {
                    let _ = tx.send(Msg::Shelf(d));
                    ctx.request_repaint();
                }
            }
        });
    }

    fn drain_pending_snap(&mut self) {
        let s = self.pending_snap.lock().ok().and_then(|mut g| g.take());
        if let Some(s) = s {
            self.apply_snapshot(s);
        }
    }

    fn handle(&mut self, m: Msg) {
        match m {
            Msg::SnapshotReady => self.drain_pending_snap(),
            Msg::Connected => {
                self.connected = true;
                self.notice = None;
                self.maybe_clear_hidden_cache();
                if self.visible {
                    self.presence.set(true);
                }
            }
            Msg::Disconnected => {
                self.connected = false;
                self.let_go();
            }
            Msg::Reply(r) => {
                if let Some(e) = r.error {
                    self.toast(e, true);
                } else if let Some(m) = r.message {
                    self.toast(m, false);
                }
            }
            Msg::Shelf(d) => {
                self.shelf = Some(d);
                self.shelf_rev = self.shelf_rev.wrapping_add(1);
                self.shelf_cache_key = None;
            }
            Msg::History(d) => self.hist.set(d),
            Msg::Inspection(d) => self.insp.set(d),
            Msg::Log(open, got) => {
                let shown = matches!(self.mode, Mode::Log(_));
                let Some(l) = self.log.as_mut().filter(|l| l.open == open) else { return };
                l.fetching = false;
                if !shown {
                    return;
                }
                let change = match got {
                    Ok(c) => l.tail.feed(&c),
                    // Said once, where the log would be; the next read tries again.
                    Err(_) if l.tail.next_from().is_some() => Change::None,
                    Err(why) => {
                        l.tail = LogTail::remote(&l.tail.path().to_string_lossy(), &why);
                        Change::Restarted
                    }
                };
                if change == Change::Restarted {
                    l.scroll_to = Some(l.tail.error().unwrap_or(l.tail.lines().len().saturating_sub(1)));
                } else {
                    l.changed(change);
                }
            }
            Msg::Event(ev) => {
                self.drain_pending_snap();
                match ev {
                    Event::Snapshot(s) => self.apply_snapshot(*s),
                    Event::Show { anchor } => self.show(anchor),
                    Event::Hide => self.hide(),
                    Event::Toggle { anchor } => self.toggle(anchor),
                    Event::Bar(_) | Event::Peers { .. } | Event::RhSnapshot { .. } | Event::Undecoded { state: false } => {}
                    Event::Undecoded { state: true } => {
                        self.notice = Some("The daemon sent something this board cannot read: restart the board.".into());
                    }
                }
            }
        }
    }

    fn fetch_history(&self) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            if let Ok(r) = yard_core::protocol::request(&Request::History { id: None, limit: None }) {
                if let Some(h) = r.history {
                    let _ = tx.send(Msg::History(*h));
                    ctx.request_repaint();
                }
            }
        });
    }

    fn fetch_inspection(&self) {
        let tx = self.tx.clone();
        let ctx = self.ctx.clone();
        std::thread::spawn(move || {
            if let Ok(r) = yard_core::protocol::request(&Request::Inspection) {
                if let Some(d) = r.inspection {
                    let _ = tx.send(Msg::Inspection(*d));
                    ctx.request_repaint();
                }
            }
        });
    }

    fn insp_action(&mut self, a: crate::insp::Action) {
        use crate::insp::Action;
        match a {
            Action::Act(dir, action) => {
                if self.send(Request::InspectAct { dir, action }) {
                    self.toast("Working…", false);
                }
            }
            Action::Terminal(dir) => {
                if self.send(Request::Open { what: OpenWhat::Terminal, id: None, file: None, line: None, tool: None, dir: Some(dir) }) {
                    self.hide();
                }
            }
            Action::Editor(dir) => {
                if self.send(Request::Open { what: OpenWhat::Editor, id: None, file: None, line: None, tool: None, dir: Some(dir) }) {
                    self.hide();
                }
            }
        }
    }

    /// Tabs by position: Overview, the configured tabs, History, Inspection
    /// when it is configured, then Shelf.
    fn tab_kinds(&self) -> Vec<TabKind> {
        let Some(s) = self.snap.as_ref() else { return vec![] };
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
        match self.mode {
            Mode::Overview => TabKind::Overview,
            Mode::Shelf => TabKind::Shelf,
            Mode::History | Mode::Strip(_) => TabKind::History,
            Mode::Inspection => TabKind::Inspection,
            _ => TabKind::Tasks,
        }
    }

    fn history_action(&mut self, a: crate::hist::Action) {
        use crate::hist::Action;
        match a {
            Action::OpenStrip(t) => {
                self.hist.open_strip(&t);
                self.set_mode(Mode::Strip(t));
            }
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
                    self.hide();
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
                        self.hide();
                    }
                }
            }
            Action::CopyError(r) => {
                if let Some(e) = &r.error {
                    self.ctx.copy_text(e.text.clone());
                    self.toast("Copied the error", false);
                }
            }
        }
    }

    fn select_tab(&mut self, i: usize) {
        let Some(kind) = self.tab_kinds().get(i).copied() else { return };
        self.menu = None;
        self.let_go();
        self.selected = None;
        if kind == TabKind::Overview {
            self.set_mode(Mode::Overview);
        } else if kind == TabKind::History {
            self.set_mode(Mode::History);
            self.history_rev = self.snap.as_ref().map(|s| s.history_rev).unwrap_or(0);
            self.fetch_history();
        } else if kind == TabKind::Inspection {
            self.set_mode(Mode::Inspection);
            self.insp_rev = self.snap.as_ref().and_then(|s| s.inspection.as_ref()).map(|i| i.rev).unwrap_or(0);
            self.fetch_inspection();
        } else if kind == TabKind::Shelf {
            self.set_mode(Mode::Shelf);
            self.shelf_sel = None;
            // Refetch on every open so edited key binds show; the last copy
            // draws until the reply lands.
            self.fetch_shelf();
        } else if kind == TabKind::Tasks {
            self.set_mode(Mode::Grid);
            self.shown_at = Instant::now() - Duration::from_millis(60);
        }
    }

    // ------------------------------------------------------------- actions

    fn set_mode(&mut self, m: Mode) {
        if self.mode != m {
            self.let_go();
            // The filter belongs to the page it was typed on; a log or a
            // strip has its own keys.
            if matches!(m, Mode::Log(_) | Mode::Strip(_)) {
                self.leave_filter();
            }
        }
        self.mode = m;
    }

    fn page(&self) -> Page {
        match self.mode {
            Mode::Overview => Page::Overview,
            Mode::Grid => Page::Grid,
            Mode::Log(_) => Page::Log,
            Mode::Shelf => Page::Shelf,
            Mode::History => Page::History,
            Mode::Strip(_) => Page::Strip,
            Mode::Inspection => Page::Inspection,
        }
    }

    fn filter_focused(&self) -> bool {
        self.ctx.memory(|m| m.has_focus(Id::unique("filter")))
    }

    fn leave_filter(&self) {
        self.ctx.memory_mut(|m| m.surrender_focus(Id::unique("filter")));
    }

    /// What a click, a letter or Enter does to a task; `key` is the one that
    /// is down, which a guarded task's hold waits on.
    fn activate(&mut self, id: &str, key: Option<Key>) {
        let Some(v) = self.task(id) else { return };
        if v.phase == Phase::Failed {
            if self.now() - v.since < keys::FRESH_FAILURE {
                // It failed as the finger came down: the press was not for its
                // log, and the next key is not either.
                self.open_log(id);
                self.log_guard.arm(Instant::now());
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
    fn run(&mut self, id: &str, run: RunArgs, confirmed: bool) {
        self.send(run.request(id, confirmed));
    }

    /// Runs, after whatever confirmation it needs.
    fn run_with(&mut self, id: &str, run: RunArgs, confirm: Confirm) {
        match confirm {
            Confirm::None => self.run(id, run, false),
            Confirm::Type => self.open_type_confirm(id, run),
            Confirm::Hold => self.open_hold_confirm(id, run),
        }
    }

    /// Opens a log because it was asked for, which acknowledges the failure.
    fn read_log(&mut self, id: &str) {
        self.open_log(id);
        self.acknowledge(id);
    }

    fn acknowledge(&mut self, id: &str) {
        let Some(v) = self.task(id).filter(|v| v.phase == Phase::Failed) else { return };
        if !self.connected {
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
    fn elsewhere(&mut self, v: &TaskView, what: &str) -> bool {
        let Some(m) = &v.machine else { return false };
        self.toast(format!("{} is on {m}: {what} there", v.label), false);
        true
    }

    fn open_log(&mut self, id: &str) {
        if let Some(v) = self.task(id) {
            self.load_log(v);
        }
    }

    fn load_log(&mut self, v: TaskView) {
        self.menu = None;
        self.log_guard.disarm();
        let path = std::path::Path::new(&v.log);
        let mut tail = match &v.machine {
            // Read through the daemon, over the link.
            Some(m) => LogTail::remote(&v.id, &format!("Reading the log of {} on {m}…", v.label)),
            None => LogTail::open(path).unwrap_or_else(|| {
                LogTail::placeholder(path, &format!("No log yet for {}.\nIt will appear at {} on the first run.", v.label, v.log))
            }),
        };
        tail.set_error(v.error.as_ref().map(|e| e.text.as_str()));
        let scroll_to = Some(tail.error().unwrap_or(tail.lines().len().saturating_sub(1)));
        self.logs_opened += 1;
        self.log = Some(LogState {
            open: self.logs_opened,
            task: v.clone(),
            tail,
            follow: matches!(v.phase, Phase::Building | Phase::Running),
            scroll_to,
            scroll_by: 0.0,
            at: 0.0,
            dropped: 0,
            polled: Instant::now() - Duration::from_secs(1),
            fetching: false,
        });
        match self.mode {
            Mode::Overview => self.log_from_overview = true,
            Mode::Log(_) => {}
            _ => self.log_from_overview = false,
        }
        self.set_mode(Mode::Log(v.id));
    }

    /// The task `id`, whose log is open. An exec is in no snapshot once it has
    /// ended: then as it was, and how that ended.
    fn log_task(&mut self, id: &str) -> Option<TaskView> {
        let now = self.task(id);
        let last = self.log.as_mut().map(|l| &mut l.task).filter(|v| v.id == id);
        match (now, last) {
            (Some(now), Some(last)) => {
                last.clone_from(&now);
                Some(now)
            }
            (None, Some(last)) => {
                let recent = self.snap.as_ref().map(|s| s.mainline.recent.as_slice()).unwrap_or_default();
                Some(yard_core::status::ended(last, recent))
            }
            (now, None) => now,
        }
    }

    /// Where leaving a log goes: the Overview it was opened from, else the grid.
    fn after_log(&self) -> Mode {
        if self.log_from_overview {
            Mode::Overview
        } else {
            Mode::Grid
        }
    }

    fn poll_log(&mut self) {
        let Mode::Log(id) = self.mode.clone() else { return };
        let connected = self.connected;
        let v = self.log_task(&id);
        let Some(l) = self.log.as_mut() else { return };
        if let Some(v) = &v {
            // A run can fail while its log is open.
            l.tail.set_error(v.error.as_ref().map(|e| e.text.as_str()));
        }
        if l.tail.is_remote() {
            // A log on another machine, read through the daemon here, once a
            // second at most and one read at a time.
            if l.fetching || l.polled.elapsed() < Duration::from_millis(900) || !connected {
                return;
            }
            l.polled = Instant::now();
            l.fetching = true;
            let (tx, ctx, from, open) = (self.tx.clone(), self.ctx.clone(), l.tail.next_from(), l.open);
            std::thread::spawn(move || {
                let got = match yard_core::protocol::request(&Request::Log { id, run: None, from }) {
                    Ok(Reply { ok: true, log: Some(c), .. }) => Ok(c),
                    Ok(r) => Err(r.error.unwrap_or_else(|| "no log came back".into())),
                    Err(e) => Err(format!("{e:#}")),
                };
                let _ = tx.send(Msg::Log(open, got));
                ctx.request_repaint();
            });
            return;
        }
        if l.polled.elapsed() < Duration::from_millis(500) {
            return;
        }
        l.polled = Instant::now();
        if let Some(v) = v.filter(|v| l.tail.moved(&v.log)) {
            // Not by its id: that run can be over already.
            self.load_log(v);
            return;
        }
        let change = l.tail.poll();
        l.changed(change);
    }

    fn log_key(&mut self, k: char) {
        let Mode::Log(id) = self.mode.clone() else { return };
        let Some(v) = self.log_task(&id) else { return };
        match k {
            'y' => {
                let Some(l) = self.log.as_mut() else { return };
                l.tail.set_error(v.error.as_ref().map(|e| e.text.as_str()));
                let (text, has_error) = (l.tail.excerpt(), l.tail.error().is_some());
                self.ctx.copy_text(text);
                self.toast(if has_error { "Copied the error with context" } else { "Copied the end of the log" }, false);
            }
            'e' => {
                if self.elsewhere(&v, "open it") {
                    return;
                }
                let (file, line) = v.error.as_ref().map(|e| (e.file.clone(), e.line)).unwrap_or((None, None));
                // An exec that has ended is no task: its folder says where.
                if self.send(Request::Open { what: OpenWhat::Editor, id: Some(id), file, line, tool: None, dir: Some(v.dir) }) {
                    self.hide();
                }
            }
            'r' if !yard_core::status::can_run(&v) => self.toast(yard_core::status::NOT_OURS, false),
            'r' => {
                if !self.online() {
                    return;
                }
                self.send(Request::Ack { phase: AckPhase::All, id: Some(id.clone()) });
                self.set_mode(self.after_log());
                self.run_with(&id, RunArgs::default(), v.confirm);
            }
            'f' => {
                if let Some(l) = self.log.as_mut() {
                    l.follow = !l.follow;
                    if l.follow {
                        l.scroll_to = Some(l.tail.lines().len().saturating_sub(1));
                    }
                }
            }
            'a' => {
                if !self.send(Request::Ack { phase: AckPhase::All, id: Some(id) }) {
                    return;
                }
                self.set_mode(self.after_log());
            }
            't' => {
                if v.machine.is_some() {
                    self.toast(format!("In a terminal: yard log {id} -f"), false);
                    return;
                }
                let (what, file, dir) = (OpenWhat::Log, Some(v.log), Some(v.dir));
                let open = Request::Open { what, id: Some(id.clone()), file, line: None, tool: None, dir };
                if self.send(open) {
                    self.acknowledge(&id);
                    self.hide();
                }
            }
            '\u{1b}' => self.set_mode(self.after_log()),
            _ => {}
        }
    }

    fn open_menu(&mut self, id: &str) {
        let Some(v) = self.task(id) else { return };
        let now = self.now();
        let guard = |c: Confirm| match c {
            Confirm::Hold => " (hold)",
            Confirm::Type => " (type to confirm)",
            Confirm::None => "",
        };
        let color = |c: Confirm| if c == Confirm::None { fg() } else { stop() };
        let mut items = vec![];
        let run_label = match v.phase {
            Phase::Running => "Restart",
            Phase::Building | Phase::Queued | Phase::Waiting => "Run (already going)",
            _ => "Run",
        };
        items.push(MenuItem {
            label: format!("{run_label}{}", guard(v.confirm)),
            detail: String::new(),
            key: Some('\n'),
            action: Action::Run { run: RunArgs::default(), confirm: v.confirm },
            star: None,
            color: color(v.confirm),
        });
        let mut d = 1u32;
        let mut next = || {
            let c = if d <= 9 { char::from_digit(d, 10) } else { None };
            d += 1;
            c
        };
        for var in &v.variants {
            items.push(MenuItem {
                label: format!("{}{}", var.label, guard(var.confirm)),
                detail: String::new(),
                key: next(),
                action: Action::Run { run: RunArgs { variant: Some(var.name.clone()), ..Default::default() }, confirm: var.confirm },
                star: None,
                color: color(var.confirm),
            });
        }
        for p in &v.params {
            for h in p.history.iter().take(6) {
                items.push(MenuItem {
                    label: format!("Replay {} {}{}", p.name, h.value, if h.starred { " ★" } else { "" }),
                    detail: ago(now - h.at),
                    key: next(),
                    action: Action::Run {
                        run: RunArgs { params: [(p.name.clone(), h.value.clone())].into(), ..Default::default() },
                        confirm: v.confirm,
                    },
                    star: Some((p.name.clone(), h.value.clone(), h.starred)),
                    color: caution(),
                });
            }
            let mut name = p.name.clone();
            if let Some(f) = name.get_mut(0..1) {
                f.make_ascii_uppercase();
            }
            items.push(MenuItem {
                label: format!("{name}…"),
                detail: p.choices.join(", "),
                key: Some(':'),
                action: Action::Custom(p.name.clone()),
                star: None,
                color: fg(),
            });
        }
        let plain = |label: &str, key: char, action: Action, color: Color32| MenuItem {
            label: label.into(),
            detail: String::new(),
            key: Some(key),
            action,
            star: None,
            color,
        };
        if v.has_clean {
            items.push(plain(
                &format!("Clean build{}", guard(v.confirm)),
                'c',
                Action::Run { run: RunArgs { clean: true, ..Default::default() }, confirm: v.confirm },
                color(v.confirm),
            ));
        }
        if v.phase.active() {
            let run = RunArgs { stop: true, ..Default::default() };
            items.push(plain(&format!("Stop{}", guard(v.stop_confirm)), 'x', Action::Run { run, confirm: v.stop_confirm }, stop()));
        }
        items.push(plain("Open log", 'l', Action::Log, fg()));
        if v.machine.is_some() {
            // Its repo, command and Shelf are on its machine.
            self.show_menu(id, yard_core::status::name(&v), items);
            return;
        }
        items.push(plain("Open in editor", 'e', Action::Editor, fg()));
        items.push(plain("Terminal here", 't', Action::Terminal, fg()));
        items.push(plain("Copy command", 'y', Action::CopyCommand, fg()));
        items.push(plain(if v.shelf { "Back to the board" } else { "Move to the Shelf" }, 'm', Action::Shelve(!v.shelf), fg()));
        self.show_menu(id, v.label.clone(), items);
    }

    fn show_menu(&mut self, id: &str, title: String, items: Vec<MenuItem>) {
        self.let_go();
        self.menu =
            Some(MenuState { id: id.to_string(), title, items, selected: 0, entry: None, pending: RunArgs::default(), reveal: false });
    }

    fn open_type_confirm(&mut self, id: &str, run: RunArgs) {
        let Some(v) = self.task(id) else { return };
        self.show_menu(id, format!("Type \"{}\" to {} {}", v.id, if run.stop { "stop" } else { "run" }, v.label), vec![]);
        if let Some(m) = self.menu.as_mut() {
            m.entry = Some((String::new(), None));
            m.pending = run;
        }
    }

    /// A guarded run asked for from somewhere that can't be held down: one
    /// row that can.
    fn open_hold_confirm(&mut self, id: &str, run: RunArgs) {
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
        let item = MenuItem {
            label: format!("{what} (hold)"),
            detail: String::new(),
            key: Some('\n'),
            action: Action::Run { run, confirm: Confirm::Hold },
            star: None,
            color: stop(),
        };
        self.show_menu(id, v.label.clone(), vec![item]);
    }

    /// Picks a menu row; `key` is the one that is down.
    fn menu_activate(&mut self, idx: usize, key: Option<Key>) {
        let Some(m) = self.menu.as_ref() else { return };
        let Some(item) = m.items.get(idx) else { return };
        let (id, action) = (m.id.clone(), item.action.clone());
        match action {
            Action::Run { run, confirm: Confirm::Hold } => {
                if let Some(m) = self.menu.as_mut() {
                    m.selected = idx;
                }
                if key.is_some() {
                    self.start_hold(&id, run, key, Some(idx));
                }
            }
            Action::Run { run, confirm } => {
                self.menu = None;
                self.run_with(&id, run, confirm);
            }
            Action::Custom(name) => {
                if let Some(m) = self.menu.as_mut() {
                    m.title = format!("{} {name}", m.title);
                    m.items.clear();
                    m.entry = Some((String::new(), Some(name)));
                }
            }
            Action::Log => self.read_log(&id),
            Action::Editor => {
                self.menu = None;
                if self.send(Request::Open { what: OpenWhat::Editor, id: Some(id), file: None, line: None, tool: None, dir: None }) {
                    self.hide();
                }
            }
            Action::Terminal => {
                self.menu = None;
                if self.send(Request::Open { what: OpenWhat::Terminal, id: Some(id), file: None, line: None, tool: None, dir: None }) {
                    self.hide();
                }
            }
            Action::CopyCommand => {
                self.menu = None;
                if let Some(v) = self.task(&id) {
                    self.ctx.copy_text(v.command.clone());
                    self.toast("Copied the command", false);
                }
            }
            Action::Shelve(on) => {
                self.menu = None;
                if !self.online() {
                    return;
                }
                self.send_quiet(Request::Shelve { id, shelved: on });
                self.toast(if on { "Moved to the Shelf" } else { "Back on the board" }, false);
            }
        }
    }

    fn menu_entry_done(&mut self) {
        let Some(m) = self.menu.as_ref() else { return };
        let Some((text, param)) = m.entry.clone() else { return };
        let id = m.id.clone();
        match param {
            Some(name) => {
                if text.trim().is_empty() {
                    return;
                }
                self.menu = None;
                let run = RunArgs { params: [(name, text.trim().to_string())].into(), ..Default::default() };
                let confirm = self.task(&id).map(|v| confirm_for(&v, &run)).unwrap_or_default();
                self.run_with(&id, run, confirm);
            }
            None => {
                if text.trim() != id {
                    self.toast("That does not match. Nothing ran.", true);
                    return;
                }
                let run = m.pending.clone();
                self.menu = None;
                self.run(&id, run, true);
            }
        }
    }

    fn start_hold(&mut self, id: &str, run: RunArgs, key: Option<Key>, row: Option<usize>) {
        self.let_go();
        if !self.online() {
            return;
        }
        self.hold = Some(Hold::new(id, run, key, row, Instant::now()));
    }

    /// Ends whatever is being pressed or held, without running it.
    fn let_go(&mut self) {
        self.hold = None;
        self.press = None;
        self.insp.cancel_hold();
    }

    /// The key or button of a hold came up early.
    fn released_early(&mut self) {
        self.hold = None;
        self.toast("Released early. Nothing ran.", false);
    }

    fn check_hold(&mut self) {
        if self.hold.as_ref().is_some_and(|h| h.done(Instant::now())) {
            if let Some(h) = self.hold.take() {
                self.menu = None;
                self.run(&h.id, h.run, true);
            }
        }
    }

    // ------------------------------------------------------------- keys

    fn keys(&mut self, events: &[UiEvent], filter_focused: bool) {
        // The next text is that of the key that opened the filter.
        let mut opened = false;
        for e in events {
            if let UiEvent::Text(t) = e {
                // The filter gets the keyboard only once it is drawn: what is
                // typed before that, in the same frame, is the filter's already.
                let early = self.focus_filter && !filter_focused && self.menu.is_none();
                if std::mem::take(&mut opened) {
                    continue;
                }
                if early {
                    self.filter.push_str(t);
                    self.filter_changed();
                    continue;
                }
                // "#" is Shift and a digit on some layouts: only its text tells.
                if t == "#" && self.mode == Mode::Inspection && self.menu.is_none() && !filter_focused {
                    self.perform(Act::FilterWith('#'), None);
                }
                continue;
            }
            let UiEvent::Key { key, physical_key, pressed, modifiers, .. } = e else { continue };
            // A hold is matched by the key itself, whatever it types by now.
            let code = physical_key.unwrap_or(*key);
            if !pressed {
                self.held.up(&code);
                if self.insp.key_up(code) {
                    self.toast("Released early. Nothing changed.", false);
                }
                if self.hold.as_ref().is_some_and(|h| h.held_by(&code)) {
                    self.released_early();
                }
                continue;
            }
            let fresh = self.held.down(code);
            let mods = Mods { shift: modifiers.shift, ctrl: modifiers.ctrl, alt: modifiers.alt, logo: modifiers.mac_cmd };
            let early = self.focus_filter && !filter_focused;
            let focus = match &self.menu {
                Some(m) if m.entry.is_some() => Focus::Entry,
                Some(_) => Focus::Menu,
                None if filter_focused || early => Focus::Filter,
                None => Focus::Page,
            };
            let ctx = Ctx { page: self.page(), focus, line: self.line_switch(), log_ready: self.log_guard.ready(Instant::now()) };
            let act = keys::act(ctx, translate(*key, modifiers.shift), mods, fresh);
            static DEBUG: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
            if *DEBUG.get_or_init(|| std::env::var_os("SWITCHYARD_DEBUG").is_some()) {
                eprintln!("key {key:?} fresh {fresh} {:?} {:?} -> {act:?}", ctx.page, ctx.focus);
            }
            match (act, focus) {
                (Act::Submit, Focus::Entry) => self.menu_entry_done(),
                (Act::Submit, _) => self.perform(keys::enter(self.page(), false), Some(code)),
                (_, Focus::Filter) if early && *key == Key::Backspace && !mods.chord() => {
                    self.filter.pop();
                    self.filter_changed();
                }
                _ => self.perform(act, Some(code)),
            }
            opened = !early && self.focus_filter;
        }
    }

    /// Carries out what a key asked for; `key` is the one that is down.
    fn perform(&mut self, act: Act, key: Option<Key>) {
        match act {
            // egui copies the selected text itself.
            Act::Nothing | Act::Text | Act::Submit | Act::CopySelection => {}
            Act::ToggleLine => self.line_detail = !self.line_detail,
            Act::MenuClose => {
                self.menu = None;
                self.let_go();
            }
            Act::MenuMove(d) => {
                // A row stops being held when it stops being the selected one.
                if self.hold.is_some() {
                    self.released_early();
                }
                if let Some(m) = self.menu.as_mut() {
                    let last = m.items.len().saturating_sub(1) as i32;
                    m.selected = (m.selected as i32 + d).clamp(0, last) as usize;
                    m.reveal = true;
                }
            }
            Act::MenuPick => {
                if let Some(i) = self.menu.as_ref().map(|m| m.selected) {
                    self.menu_activate(i, key);
                }
            }
            Act::MenuKey(c) => {
                if let Some(i) = self.menu.as_ref().and_then(|m| m.items.iter().position(|i| i.key == Some(c))) {
                    self.menu_activate(i, key);
                }
            }
            Act::MenuStar => {
                let star = self.menu.as_ref().and_then(|m| m.items.get(m.selected).and_then(|i| i.star.clone()).map(|s| (m.id.clone(), s)));
                if let Some((id, (param, value, starred))) = star.filter(|_| self.online()) {
                    self.send_quiet(Request::Star { id, param, value, starred: !starred });
                    self.menu = None;
                    self.toast(if starred { "Unstarred" } else { "Starred: it stays in the list" }, false);
                }
            }
            Act::FocusFilter => self.focus_filter = true,
            Act::FilterWith(c) => {
                self.filter = c.to_string();
                self.focus_filter = true;
                self.filter_changed();
            }
            Act::FilterBack => {
                if self.filter.is_empty() {
                    self.leave_filter();
                } else {
                    self.filter.clear();
                    self.filter_changed();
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
                let kinds = self.tab_kinds();
                let n = kinds.len().max(1);
                let cur = kinds.iter().position(|k| *k == self.current_tab()).unwrap_or(0);
                self.select_tab(if act == Act::PrevTab { (cur + n - 1) % n } else { (cur + 1) % n });
            }
            Act::Tab(i) => self.select_tab(i),
            Act::Chip(by) => {
                if let Some(s) = self.snap.as_ref() {
                    let chips = grid::chips(s);
                    let picked = self.picked.clone().unwrap_or_else(|| grid::first_chip(&chips).into_iter().collect());
                    let next = grid::step_chip(&chips, &picked, by);
                    self.pick_chip(next, false);
                }
            }
            Act::Move(m) => {
                if let Some(i) = grid::step(self.selected_pos(), self.order.len(), self.cols, m) {
                    self.select(i);
                }
            }
            // Nothing selected, nothing to run.
            Act::RunSelected => {
                if let Some(id) = self.selected.clone() {
                    self.activate(&id, key);
                }
            }
            Act::MenuSelected => {
                if let Some(id) = self.selected.clone() {
                    self.open_menu(&id);
                }
            }
            Act::Hint(c) | Act::HintMenu(c) => {
                let id = self.hints.iter().find(|(h, _)| *h == c).map(|(_, id)| id.clone());
                match id {
                    Some(id) if matches!(act, Act::HintMenu(_)) => self.open_menu(&id),
                    Some(id) => self.activate(&id, key),
                    None => {}
                }
            }
            Act::ListMove(d) => match self.page() {
                Page::Shelf => self.shelf_move(d as i64),
                Page::History => self.hist.move_sel(d as i64),
                Page::Inspection => {
                    self.insp.cancel_hold();
                    self.insp.move_sel(d as i64);
                }
                _ => {}
            },
            Act::Toggle => {
                self.leave_filter();
                match self.page() {
                    Page::History => self.hist.toggle_selected(),
                    Page::Inspection => self.insp.toggle(),
                    _ => {}
                }
            }
            Act::OpenRuns => {
                if let Some(t) = self.hist.selected_task() {
                    self.history_action(crate::hist::Action::OpenStrip(t));
                }
            }
            Act::StepRun(d) => self.hist.step_run(d as i64),
            Act::RunKey(c) => {
                use crate::hist::Action;
                if let Some(r) = self.hist.selected_run() {
                    self.history_action(match c {
                        'r' => Action::Replay(r),
                        'l' => Action::OpenLog(r),
                        's' => Action::OpenShot(r),
                        _ => Action::CopyError(r),
                    });
                }
            }
            Act::ShelfRun | Act::ShelfMan => {
                if let Some(i) = self.shelf_pos() {
                    self.shelf_activate(i, act == Act::ShelfMan);
                }
            }
            Act::InspectHold(c) => {
                if let Some(code) = key.filter(|_| self.online()) {
                    self.insp.key_down(code, c);
                }
            }
            Act::InspectOpen(c) => {
                use crate::insp::Action;
                if let Some(dir) = self.insp.selected_dir() {
                    self.insp_action(if c == 't' { Action::Terminal(dir) } else { Action::Editor(dir) });
                }
            }
            Act::InspectRefresh => {
                self.send(Request::InspectRefresh);
            }
            Act::LogScroll(p) => {
                if let Some(l) = self.log.as_mut() {
                    l.scroll_by += p as f32;
                }
            }
            Act::LogKey(c) => self.log_key(c),
        }
    }

    /// Escape on the page: one step out.
    fn back(&mut self) {
        match self.page() {
            Page::Log => self.log_key('\u{1b}'),
            Page::Strip => self.set_mode(Mode::History),
            _ if !self.filter.is_empty() => {
                self.filter.clear();
                self.filter_changed();
            }
            Page::Inspection if self.insp.cancel_hold() || self.insp.clear_tag() => {}
            _ => self.hide(),
        }
    }

    fn filter_changed(&mut self) {
        self.selected = None;
        self.shelf_sel = None;
        if self.mode != Mode::Shelf && self.mode != Mode::Inspection {
            self.set_mode(Mode::Grid);
        }
    }

    fn selected_pos(&self) -> Option<usize> {
        let id = self.selected.as_ref()?;
        self.order.iter().position(|o| o == id)
    }

    /// Selects a tile and scrolls it into view.
    fn select(&mut self, i: usize) {
        if let Some(id) = self.order.get(i) {
            self.selected = Some(id.clone());
            self.reveal = true;
        }
    }

    fn shelf_pos(&self) -> Option<usize> {
        self.shelf_sel.as_ref().and_then(|k| self.shelf_rows.iter().position(|r| r.key().as_ref() == Some(k)))
    }

    fn shelf_move(&mut self, d: i64) {
        let real: Vec<String> = self.shelf_rows.iter().filter_map(ShelfRow::key).collect();
        let cur = self.shelf_sel.as_ref().and_then(|k| real.iter().position(|r| r == k));
        let at = cur.map(|c| c as i64 + d).unwrap_or(0).clamp(0, real.len().saturating_sub(1) as i64);
        self.shelf_sel = real.get(at as usize).cloned();
        self.reveal = true;
    }

    fn shelf_activate(&mut self, i: usize, man: bool) {
        match self.shelf_rows.get(i).cloned() {
            Some(ShelfRow::Task(id, _, _)) if !man => self.activate(&id, None),
            Some(ShelfRow::Tool(name, _)) => {
                let what = if man { OpenWhat::Man } else { OpenWhat::Tool };
                if self.send(Request::Open { what, id: None, file: None, line: None, tool: Some(name), dir: None }) {
                    self.hide();
                }
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------- drawing

    fn header(&mut self, ui: &mut egui::Ui) {
        let tools = self.shelf.as_ref().map(|d| d.tools.len()).unwrap_or(0);
        let entries = self.snap.as_ref().map(|s| grid::tab_labels(s, tools, self.now())).unwrap_or_default();
        let active = self.tab_kinds().iter().position(|k| *k == self.current_tab()).unwrap_or(0);
        let reveal = self.tab_shown.replace(active) != Some(active);
        let mut picked = None;
        ui.horizontal(|ui| {
            // The filter keeps its width; more tabs than fit the rest scroll.
            let h = 25.0;
            let tabs_w = (ui.available_width() - FILTER_W - 8.0).max(80.0);
            ui.allocate_ui(vec2(tabs_w, h), |ui| {
                let scroll = egui::ScrollArea::horizontal()
                    .id_salt("tabs")
                    .max_width(tabs_w)
                    .auto_shrink([false, true])
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden);
                scroll.show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 2.0;
                        for (i, t) in entries.iter().enumerate() {
                            let text = if t.count > 0 { format!("{} {}", t.name, t.count) } else { t.name.clone() };
                            let galley = ui.painter().layout_no_wrap(text, mono(12.5), fg());
                            let red = (t.failed > 0).then(|| ui.painter().layout_no_wrap(format!("×{}", t.failed), mono(12.5), stop()));
                            let red_w = red.as_ref().map(|g| g.size().x + 6.0).unwrap_or(0.0);
                            let (rect, resp) = ui.allocate_exact_size(galley.size() + vec2(20.0 + red_w, 10.0), Sense::click());
                            resp.widget_info(|| WidgetInfo::selected(Role::Tab, true, i == active, t.spoken()));
                            if i == active {
                                ui.painter().rect_filled(rect, CornerRadius::same(7), tile_hover());
                                if reveal {
                                    resp.scroll_to_me(None);
                                }
                            }
                            let col = if i == active || resp.hovered() { fg() } else { dim() };
                            let at = rect.min + vec2(10.0, 5.0);
                            let w = galley.size().x;
                            ui.painter().galley_with_override_text_color(at, galley, col);
                            if let Some(g) = red {
                                ui.painter().galley(at + vec2(w + 6.0, 0.0), g, stop());
                            }
                            if resp.clicked() {
                                picked = Some(i);
                            }
                        }
                    });
                });
            });
            let te = egui::TextEdit::singleline(&mut self.filter)
                .id(Id::unique("filter"))
                .hint_text("/  to filter")
                .align(Align2::LEFT_CENTER)
                .desired_width(FILTER_W - 8.0)
                .font(mono(12.5));
            let r = ui.add_sized([FILTER_W, h], te);
            r.widget_info(|| WidgetInfo::labeled(Role::TextInput, true, "Filter"));
            if self.focus_filter {
                // After what a key may have put there already.
                let mut st = egui::text_edit::TextEditState::load(ui.ctx(), r.id).unwrap_or_default();
                let end = egui::text::CCursor::new(self.filter.chars().count());
                st.cursor.set_char_range(Some(egui::text::CCursorRange::one(end)));
                st.store(ui.ctx(), r.id);
                r.request_focus();
                self.focus_filter = false;
            }
            if r.changed() {
                self.filter_changed();
            }
        });
        if let Some(i) = picked {
            self.select_tab(i);
        }
    }

    fn mainline(&mut self, ui: &mut egui::Ui) {
        let Some(s) = self.snap.as_ref() else { return };
        let pulse = 0.55 + 0.45 * ((self.now() * std::f64::consts::TAU / 1.4).sin() as f32 * 0.5 + 0.5);
        if let Some(id) = crate::lineview::show(ui, s, self.now(), &mut self.line_detail, &mut self.expanded_depots, pulse, false) {
            self.read_log(&id);
        }
    }

    fn line_visible(&self) -> bool {
        self.snap.as_ref().is_some_and(|s| yard_core::line::visible(&s.mainline, self.now()))
    }

    /// The main line's train/timeline switch is on screen (ctrl+l works).
    /// The Overview shows both, with no switch.
    fn line_switch(&self) -> bool {
        self.line_visible() && self.mode != Mode::Overview
    }

    fn overview(&mut self, ui: &mut egui::Ui, max_h: f32) {
        let now = self.now();
        let Some(s) = self.snap.as_ref() else { return };
        let pulse = 0.55 + 0.45 * ((now * std::f64::consts::TAU / 1.4).sin() as f32 * 0.5 + 0.5);
        let (hints, act) = crate::overview::view(ui, s, now, max_h, |ui| {
            crate::lineview::show(ui, s, now, &mut self.line_detail, &mut self.expanded_depots, pulse, true)
        });
        self.hints = hints;
        use crate::overview::Action;
        match act {
            Some(Action::Log(id)) => self.read_log(&id),
            Some(Action::Run(id)) => self.activate(&id, None),
            Some(Action::Menu(id)) => self.open_menu(&id),
            Some(Action::Approve(id)) => {
                self.ctx.copy_text(format!("yard approve {id}"));
                self.toast("Copied: run it in a terminal to approve the schedule", false);
            }
            None => {}
        }
    }

    /// Picks a chip (`None`: All); with `add`, adds it to those picked, or
    /// takes it away again.
    fn pick_chip(&mut self, name: Option<String>, add: bool) {
        let first = self.snap.as_ref().and_then(|s| grid::first_chip(&grid::chips(s)));
        let p = self.picked.get_or_insert_with(|| first.into_iter().collect());
        *p = grid::pick(p, name.as_deref(), add);
        self.selected = None;
        self.shown_at = Instant::now() - Duration::from_millis(60);
    }

    /// The Tasks tab's chips: "All", each `[[tab]]`, then loose tags,
    /// dashed. Shift+click adds one to those picked.
    fn chips(&mut self, ui: &mut egui::Ui, chips: &[grid::Chip]) {
        if !self.filter.is_empty() || chips.is_empty() {
            return;
        }
        let Some(s) = self.snap.as_ref() else { return };
        let board = || s.tasks.iter().filter(|t| !t.shelf);
        let all = grid::Chip {
            name: "All".into(),
            configured: true,
            count: board().count(),
            failed: grid::failed(board()),
            ..Default::default()
        };
        let picked = self.picked.clone().unwrap_or_else(|| grid::first_chip(chips).into_iter().collect());
        let now = self.now();
        let mut clicked = None;
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
            for (c, name) in std::iter::once((&all, None)).chain(chips.iter().map(|c| (c, Some(c.name.clone())))) {
                // A machine out of reach is dimmed, never red.
                let o = if c.unreachable.is_some() { 0.5 } else { 1.0 };
                let on = match &name {
                    None => picked.is_empty(),
                    Some(n) => picked.contains(n),
                };
                let font =
                    if c.kind == grid::ChipKind::Tags { mono(12.0) } else { egui::FontId::new(12.0, egui::FontFamily::Proportional) };
                let text = ui.painter().layout_no_wrap(c.name.clone(), font, if on { bright() } else { dim() }.gamma_multiply(o));
                let count = ui.painter().layout_no_wrap(if c.count > 0 { c.count.to_string() } else { String::new() }, mono(12.0), idle());
                let bang = ui.painter().layout_no_wrap(if c.failed > 0 { "!".into() } else { String::new() }, mono(12.0), stop());
                let gap = |g: &std::sync::Arc<egui::Galley>| if g.size().x > 0.0 { g.size().x + 5.0 } else { 0.0 };
                let size = vec2(20.0 + text.size().x + gap(&count) + gap(&bang), 22.0);
                let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
                resp.widget_info(|| WidgetInfo::selected(Role::CheckBox, true, on, c.spoken()));
                let resp = if resp.hovered() {
                    let tip = if name.is_none() { "every task, on every machine".to_string() } else { c.tip(s, now) };
                    resp.on_hover_text(tip)
                } else {
                    resp
                };
                let p = ui.painter();
                let stroke = if on || resp.hovered() { accent() } else { border() }.gamma_multiply(o);
                if on {
                    p.rect_filled(rect, CornerRadius::same(11), accent().gamma_multiply(0.16));
                }
                if c.configured {
                    p.rect_stroke(rect, CornerRadius::same(11), Stroke::new(1.0, stroke), StrokeKind::Inside);
                } else {
                    // A tag of its own, with no [[tab]]: a faint edge, dashed
                    // along its straight sides.
                    let r = rect.shrink(0.5);
                    let top = [r.left_top() + vec2(10.0, 0.0), r.right_top() - vec2(10.0, 0.0)];
                    let bottom = [r.left_bottom() + vec2(10.0, 0.0), r.right_bottom() - vec2(10.0, 0.0)];
                    for line in [top, bottom] {
                        p.extend(egui::Shape::dashed_line(&line, Stroke::new(1.0, stroke), 3.0, 2.0));
                    }
                    p.rect_stroke(rect, CornerRadius::same(11), Stroke::new(1.0, stroke.gamma_multiply(0.35)), StrokeKind::Inside);
                }
                let mut x = rect.left() + 10.0;
                let y = rect.center().y;
                let w = text.size().x;
                p.galley(pos2(x, y - text.size().y / 2.0), text, if on { bright() } else { dim() }.gamma_multiply(o));
                x += w + 5.0;
                let cw = count.size().x;
                p.galley(pos2(x, y - count.size().y / 2.0), count, idle());
                x += if cw > 0.0 { cw + 5.0 } else { 0.0 };
                p.galley(pos2(x, y - bang.size().y / 2.0), bang, stop());
                if resp.clicked() {
                    clicked = Some((name.clone(), ui.input(|i| i.modifiers.shift)));
                }
            }
        });
        if let Some((name, shift)) = clicked {
            self.pick_chip(name, shift);
        }
    }

    fn grid(&mut self, ui: &mut egui::Ui, max_h: f32) {
        let chips = self.snap.as_ref().map(grid::chips).unwrap_or_default();
        if self.picked.is_none() && self.snap.is_some() {
            self.picked = Some(grid::first_chip(&chips).into_iter().collect());
        }
        self.chips(ui, &chips);
        let monitors = self.filter.is_empty() && self.picked.as_deref().is_some_and(grid::monitors_picked);
        if monitors {
            self.order.clear();
            self.hints.clear();
            self.selected = None;
            if let Some(s) = self.snap.as_ref() {
                crate::monitors::view(ui, s, self.now(), max_h);
            }
            return;
        }
        let now = self.now();
        let pulse = ((now * std::f64::consts::TAU / 1.4).sin() as f32) * 0.5 + 0.5;
        let since_show = self.shown_at.elapsed().as_secs_f32() * 1000.0;
        let (pressed, pointer_down, pointer) =
            ui.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.pointer.latest_pos()));
        let reveal = std::mem::take(&mut self.reveal);
        // Whether the pointer is still on the tile it pressed.
        let mut on_tile = false;
        enum GridAction {
            OpenMenu(String),
            StartHold(String),
            Activate(String),
        }
        let mut pending_act: Option<GridAction> = None;
        let empty_msg: Option<String>;
        {
            let list: Vec<&TaskView> = match self.snap.as_ref() {
                None => vec![],
                Some(s) => {
                    if self.filter.is_empty() {
                        let picked = self.picked.clone().unwrap_or_else(|| grid::first_chip(&chips).into_iter().collect());
                        grid::chip_order(s, &chips, &picked)
                    } else {
                        grid::search_order(s, &self.filter)
                    }
                }
            };
            let ids: Vec<String> = list.iter().map(|t| t.id.clone()).collect();
            // The selection follows its task. A filter always has one, so Enter
            // runs what is outlined.
            if self.selected.as_ref().is_none_or(|s| !ids.contains(s)) {
                self.selected = if self.filter.is_empty() { None } else { ids.first().cloned() };
            }
            self.order = ids;
            self.hints = list.iter().zip(grid::HINTS.chars()).map(|(t, c)| (c, t.id.clone())).collect();
            if list.is_empty() {
                empty_msg = Some(if !self.filter.is_empty() {
                    format!("Nothing matches \"{}\".", self.filter)
                } else if self.snap.as_ref().is_none_or(|s| s.tasks.is_empty()) {
                    "No tasks yet.\nAdd `scan` paths to your config, or run `yard add` in a repo.".to_string()
                } else {
                    "No task has this tag.".to_string()
                });
            } else {
                empty_msg = None;
                let gap = 8.0;
                let cols = (((ui.available_width() + gap) / (140.0 + gap)) as usize).clamp(2, 4);
                self.cols = cols;
                let rows = list.len().div_ceil(cols) as f32;
                let want = (rows * (TILE_H + 8.0)).min(max_h);
                egui::ScrollArea::vertical().min_scrolled_height(want).max_height(want).auto_shrink([false, false]).show(ui, |ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    let w = (ui.available_width() - gap * (cols as f32 - 1.0)) / cols as f32;
                    for (row, chunk) in list.chunks(cols).enumerate() {
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = gap;
                            for (col, v) in chunk.iter().enumerate() {
                                let i = row * cols + col;
                                let (rect, resp) = ui.allocate_exact_size(vec2(w, TILE_H), Sense::click());
                                let selected = self.selected.as_ref() == Some(&v.id);
                                if reveal && selected {
                                    resp.scroll_to_me(None);
                                }
                                if !ui.clip_rect().intersects(rect) && !resp.secondary_clicked() && !resp.is_pointer_button_down_on() {
                                    continue;
                                }
                                // Staggered entrance only when not filtering.
                                let e = if self.filter.is_empty() {
                                    let t = ((since_show - 70.0 - i as f32 * 26.0) / 260.0).clamp(0.0, 1.0);
                                    draw::ease_out(t)
                                } else {
                                    1.0
                                };
                                let r = rect.translate(vec2(0.0, (1.0 - e) * 10.0));
                                let hold = self
                                    .hold
                                    .as_ref()
                                    .filter(|h| h.id == v.id && h.row.is_none())
                                    .map(|h| h.progress(Instant::now()) as f32)
                                    .unwrap_or(0.0);
                                // A machine out of reach: dimmed, never red.
                                let far = v.unreachable.is_some();
                                let look = draw::TileLook {
                                    hover: resp.hovered(),
                                    selected,
                                    hint: self.hints.get(i).map(|h| h.0),
                                    pulse,
                                    hold,
                                    opacity: if far { e * 0.45 } else { e },
                                    now,
                                };
                                let quiet;
                                let v_draw = if far {
                                    quiet = TaskView { phase: Phase::Idle, overdue: None, ..(*v).clone() };
                                    &quiet
                                } else {
                                    *v
                                };
                                resp.widget_info(|| {
                                    let spoken = yard_core::status::spoken(v_draw, now);
                                    WidgetInfo::selected(Role::Button, true, look.selected, spoken)
                                });
                                draw::draw_tile(ui.painter(), r, v_draw, &look);
                                let mine = self.press.as_ref().is_some_and(|p| p.id == v_draw.id)
                                    || self.hold.as_ref().is_some_and(|h| h.id == v_draw.id && h.key.is_none() && h.row.is_none());
                                on_tile |= mine && pointer.is_some_and(|p| rect.contains(p));
                                if resp.secondary_clicked() {
                                    pending_act = Some(GridAction::OpenMenu(v_draw.id.clone()));
                                } else if pressed && resp.is_pointer_button_down_on() {
                                    on_tile = true;
                                    if self.menu.is_some() {
                                        self.menu = None;
                                    } else if needs_hold(v_draw) {
                                        pending_act = Some(GridAction::StartHold(v_draw.id.clone()));
                                    } else {
                                        self.press = Some(Press::new(&v_draw.id, Instant::now()));
                                    }
                                }
                            }
                        });
                        ui.add_space(gap);
                    }
                });
            }
        }
        if let Some(msg) = empty_msg {
            ui.add_space(30.0);
            ui.vertical_centered(|ui| ui.label(egui::RichText::new(msg).color(dim())));
            ui.add_space(30.0);
            return;
        }
        // Releases and long presses are judged after layout, once per frame.
        if self.hold.as_ref().is_some_and(|h| h.key.is_none() && h.row.is_none()) && !(pointer_down && on_tile) {
            self.released_early();
        }
        if let Some(p) = self.press.as_mut() {
            p.moved(on_tile);
            if !pointer_down {
                if let Some(id) = self.press.take().and_then(Press::release) {
                    pending_act.get_or_insert(GridAction::Activate(id));
                }
            } else if p.long(Instant::now()) {
                pending_act.get_or_insert(GridAction::OpenMenu(p.id.clone()));
            }
        }
        match pending_act {
            Some(GridAction::OpenMenu(id)) => self.open_menu(&id),
            Some(GridAction::StartHold(id)) => self.start_hold(&id, RunArgs::default(), None, None),
            Some(GridAction::Activate(id)) => self.activate(&id, None),
            None => {}
        }
    }

    fn log_view(&mut self, ui: &mut egui::Ui, max_h: f32) {
        let Mode::Log(id) = self.mode.clone() else { return };
        let Some(v) = self.log_task(&id) else { return };
        let now = self.now();
        ui.horizontal(|ui| {
            let (r, _) = ui.allocate_exact_size(vec2(14.0, 18.0), Sense::hover());
            draw::lamp(ui.painter(), r.center(), v.phase, 1.0, 0.0, 1.0);
            ui.label(egui::RichText::new(&v.label).font(mono(14.0)).color(fg()).strong());
            let (msg, col) = match yard_core::status::failure(&v) {
                Some(m) => (m, stop()),
                None => (yard_core::status::status_line(&v, now), dim()),
            };
            ui.label(egui::RichText::new(msg).color(col));
        });
        ui.add_space(4.0);
        let Some(l) = self.log.as_mut() else { return };
        let scroll_to = l.scroll_to.take();
        let scroll_by = std::mem::take(&mut l.scroll_by);
        let dropped = std::mem::take(&mut l.dropped);
        egui::Frame::new().fill(well()).corner_radius(CornerRadius::same(8)).inner_margin(egui::Margin::same(8)).show(ui, |ui| {
            // Keep show_rows stride exact: single-line non-wrapping rows with zero vertical spacing.
            ui.spacing_mut().item_spacing.y = 0.0;
            let total_lines = l.tail.lines().len();
            let row_h = ui.fonts_mut(|f| f.row_height(&mono(11.5))).max(14.0);
            let want = (total_lines as f32 * row_h + 8.0).clamp(160.0, max_h - 70.0);
            let mut scroll = egui::ScrollArea::both().min_scrolled_height(want).max_height(want).auto_shrink([false, false]);
            if let Some(target) = scroll_to {
                let offset_y = if l.follow {
                    (total_lines as f32 * row_h - want).max(0.0)
                } else {
                    (target.saturating_sub(3) as f32 * row_h).max(0.0)
                };
                scroll = scroll.vertical_scroll_offset(offset_y);
            } else if dropped > 0 {
                scroll = scroll.vertical_scroll_offset((l.at - dropped as f32 * row_h).max(0.0));
            }
            let shown = scroll.show_rows(ui, row_h, total_lines, |ui, range| {
                if scroll_by != 0.0 {
                    ui.scroll_with_delta(vec2(0.0, -scroll_by * want));
                }
                let block = l.tail.error_block().unwrap_or(0..0);
                for i in range {
                    let line = &l.tail.lines()[i];
                    let err = block.contains(&i);
                    let color = if err {
                        err_text()
                    } else if line.starts_with("===== build ok") || line.starts_with("===== run ended · exit 0") {
                        go()
                    } else if line.starts_with("===== exit") || line.starts_with("===== run ended") {
                        stop()
                    } else if line.starts_with("=====") {
                        frost()
                    } else {
                        dim()
                    };
                    let text = egui::RichText::new(line).font(mono(11.5)).color(color);
                    if err {
                        egui::Frame::new().fill(err_well()).show(ui, |ui| ui.add(line_label(text)));
                    } else {
                        ui.add(line_label(text));
                    }
                }
            });
            l.at = shown.state.clamped_offset().y;
        });
        ui.add_space(6.0);
        let has_err = v.error.is_some();
        let follow = l.follow;
        let open_label = v.error.as_ref().and_then(|e| e.line).map(|n| format!("e  open :{n}")).unwrap_or_else(|| "e  open repo".into());
        let mut clicked = None;
        ui.horizontal(|ui| {
            let btn = |ui: &mut egui::Ui, label: &str, primary: bool, active: bool| {
                let b = egui::Button::new(egui::RichText::new(label).font(mono(11.5)).color(if primary {
                    ink()
                } else if active {
                    frost()
                } else {
                    fg()
                }))
                .fill(if primary { stop() } else { Color32::TRANSPARENT })
                .stroke(Stroke::new(
                    1.0,
                    if primary {
                        stop()
                    } else if active {
                        frost()
                    } else {
                        border()
                    },
                ))
                .corner_radius(CornerRadius::same(7));
                ui.add(b).clicked()
            };
            if btn(ui, if has_err { "y  copy error" } else { "y  copy tail" }, has_err, false) {
                clicked = Some('y');
            }
            if v.machine.is_none() && btn(ui, &open_label, false, false) {
                clicked = Some('e');
            }
            if yard_core::status::can_run(&v) && btn(ui, "r  run again", false, false) {
                clicked = Some('r');
            }
            if btn(ui, "f  follow", false, follow) {
                clicked = Some('f');
            }
            if v.phase == Phase::Failed && btn(ui, "a  acknowledge", false, false) {
                clicked = Some('a');
            }
            if btn(ui, "esc  back", false, false) {
                clicked = Some('\u{1b}');
            }
        });
        if let Some(c) = clicked {
            self.log_key(c);
        }
    }

    fn shelf_view(&mut self, ui: &mut egui::Ui, max_h: f32) {
        let now = self.now();
        let any_active_shelved = self.snap.iter().flat_map(|s| &s.tasks).any(|t| (t.shelf || t.stale) && t.phase.active());
        let any_shelved = self.snap.iter().flat_map(|s| &s.tasks).any(|t| t.shelf || t.stale);
        let active_sec = if any_active_shelved {
            Some(now.floor() as i64)
        } else if any_shelved {
            Some((now / 60.0).floor() as i64)
        } else {
            None
        };
        let cache_hit = self
            .shelf_cache_key
            .as_ref()
            .is_some_and(|(sr, shr, q, sec)| *sr == self.snap_rev && *shr == self.shelf_rev && q == &self.filter && *sec == active_sec);
        if !cache_hit {
            let mut rows = vec![];
            let q = self.filter.as_str();
            const SHELF_CAP: usize = 150;
            let shelved: Vec<&TaskView> = self.snap.iter().flat_map(|s| &s.tasks).filter(|t| t.shelf || t.stale).collect();
            let task_hay = |t: &&TaskView| format!("{} {}", t.label, t.description);
            // One floor for every section, so an exact hit in one hides the
            // scattered matches in all of them.
            let min =
                floor(shelved.iter().map(task_hay).chain(self.shelf.iter().flat_map(|d| d.tools.iter().chain(&d.binds)).map(shelf_hay)), q);
            let tasks = rank(&shelved, q, min, task_hay);
            let empty_q = q.trim().is_empty();
            let tasks_cap = if empty_q { SHELF_CAP / 3 } else { SHELF_CAP };
            let mut emitted = 0usize;
            let mut hidden = 0usize;
            if !tasks.is_empty() {
                let total_t = tasks.len();
                let take_t = total_t.min(tasks_cap).min(SHELF_CAP - emitted);
                if take_t > 0 {
                    rows.push(ShelfRow::Section("TASKS".into()));
                    for t in tasks.into_iter().take(take_t) {
                        rows.push(ShelfRow::Task(t.id.clone(), t.label.clone(), yard_core::status::status_line(t, now)));
                        emitted += 1;
                    }
                }
                hidden += total_t.saturating_sub(take_t);
            }
            match &self.shelf {
                None => rows.push(ShelfRow::Section("loading tools…".into())),
                Some(d) => {
                    let tools = ranked(&d.tools, q, min);
                    let binds = ranked(&d.binds, q, min);
                    let reserve_binds = if empty_q { binds.len().min(30) } else { 0 };
                    if !tools.is_empty() {
                        let total_tools = tools.len();
                        let room = SHELF_CAP.saturating_sub(emitted).saturating_sub(reserve_binds);
                        let take_tools = total_tools.min(room);
                        if take_tools > 0 {
                            rows.push(ShelfRow::Section("TOOLS".into()));
                            for t in tools.into_iter().take(take_tools) {
                                rows.push(ShelfRow::Tool(t.name.clone(), t.desc.clone()));
                                emitted += 1;
                            }
                        }
                        hidden += total_tools.saturating_sub(take_tools);
                    }
                    if !binds.is_empty() {
                        let total_binds = binds.len();
                        let take_binds = total_binds.min(SHELF_CAP.saturating_sub(emitted));
                        if take_binds > 0 {
                            rows.push(ShelfRow::Section("KEY BINDS".into()));
                            for t in binds.into_iter().take(take_binds) {
                                rows.push(ShelfRow::Bind(t.name.clone(), t.desc.clone()));
                            }
                        }
                        hidden += total_binds.saturating_sub(take_binds);
                    }
                    if rows.is_empty() {
                        rows.push(ShelfRow::Section("The Shelf is empty. Tools come from [[shelf.tool]] in the config.".into()));
                    }
                }
            }
            if hidden > 0 {
                rows.push(ShelfRow::Section(format!("… and {hidden} more; type to filter")));
            }
            self.shelf_rows = rows;
            self.shelf_cache_key = Some((self.snap_rev, self.shelf_rev, self.filter.clone(), active_sec));
        }
        // The same row as before, else the first real one.
        if self.shelf_sel.as_ref().is_none_or(|k| !self.shelf_rows.iter().any(|r| r.key().as_ref() == Some(k))) {
            self.shelf_sel = self.shelf_rows.iter().find_map(ShelfRow::key);
        }
        let reveal = std::mem::take(&mut self.reveal);
        let mut activate = None;
        let want = (self.shelf_rows.len() as f32 * 24.0 + 8.0).clamp(120.0, max_h);
        egui::ScrollArea::vertical().min_scrolled_height(want).max_height(want).auto_shrink([false, false]).show(ui, |ui| {
            for (i, r) in self.shelf_rows.iter().enumerate() {
                match r {
                    ShelfRow::Section(t) => {
                        ui.add_space(6.0);
                        ui.label(egui::RichText::new(t).font(mono(11.0)).color(dim()));
                    }
                    ShelfRow::Task(_, name, desc) | ShelfRow::Tool(name, desc) | ShelfRow::Bind(name, desc) => {
                        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::hover());
                        // Two binds can have one name; a task's text is its clock.
                        let which = (!matches!(r, ShelfRow::Task(..))).then_some(desc);
                        let resp = ui.interact(rect, Id::unique(("shelf", r.key(), which)), Sense::click());
                        let selected = r.key() == self.shelf_sel;
                        if selected && reveal {
                            resp.scroll_to_me(None);
                        }
                        if !ui.clip_rect().intersects(rect) && !resp.clicked() {
                            continue;
                        }
                        resp.widget_info(|| WidgetInfo::selected(Role::Button, true, selected, format!("{name}, {desc}")));
                        if selected || resp.hovered() {
                            ui.painter().rect_filled(rect, CornerRadius::same(6), tile_hover());
                        }
                        let y = rect.center().y;
                        ui.painter().text(pos2(rect.left() + 8.0, y), Align2::LEFT_CENTER, name, mono(12.5), fg());
                        // Key bind names run long ("Super + Shift + Space").
                        // A bind's search tags (after " · ") sit at the row's
                        // right end, fainter, when they fit beside the rest.
                        let (desc, tags) = if matches!(r, ShelfRow::Bind(..)) { split_tags(desc) } else { (desc.as_str(), "") };
                        let d = ui.painter().text(pos2(rect.left() + 200.0, y), Align2::LEFT_CENTER, desc, mono(12.0), dim());
                        if !tags.is_empty() {
                            let g = ui.painter().layout_no_wrap(tags.to_string(), mono(10.5), dim());
                            let left = rect.right() - 8.0 - g.size().x;
                            if left > d.right() + 16.0 {
                                ui.painter().galley(pos2(left, y - g.size().y / 2.0), g, dim());
                            }
                        }
                        if resp.clicked() {
                            activate = Some(i);
                        }
                    }
                }
            }
        });
        if let Some(i) = activate {
            self.shelf_sel = self.shelf_rows[i].key();
            self.shelf_activate(i, false);
        }
    }

    fn recent(&mut self, ui: &mut egui::Ui) {
        if self.mode != Mode::Grid || !self.filter.is_empty() {
            return;
        }
        let Some(s) = self.snap.as_ref() else { return };
        let recent = grid::recent(s, &self.order);
        if recent.is_empty() {
            return;
        }
        let items: Vec<(String, String)> = recent.into_iter().map(|t| (t.id.clone(), t.label.clone())).collect();
        let mut run = None;
        ui.horizontal(|ui| {
            ui.label(egui::RichText::new("Recent").color(dim()).font(mono(11.5)));
            for (id, label) in items {
                let b = egui::Button::new(egui::RichText::new(label).font(mono(11.5)).color(fg()))
                    .fill(Color32::TRANSPARENT)
                    .stroke(Stroke::new(1.0, border()))
                    .corner_radius(CornerRadius::same(10));
                let named = egui::UiBuilder::new().scope_id(Id::unique(("recent", &id)));
                if ui.scope_builder(named, |ui| ui.add(b)).inner.clicked() {
                    run = Some(id);
                }
            }
        });
        if let Some(id) = run {
            self.activate(&id, None);
        }
    }

    fn footer(&mut self, ui: &mut egui::Ui) {
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 26.0), Sense::hover());
        let p = ui.painter();
        p.line_segment([rect.left_top(), rect.right_top()], Stroke::new(1.0, border()));
        if let Some((t, err, until)) = &self.toast {
            if Instant::now() < *until {
                p.text(
                    pos2(rect.left() + 4.0, rect.center().y + 2.0),
                    Align2::LEFT_CENTER,
                    t,
                    mono(11.0),
                    if *err { stop() } else { fg() },
                );
                return;
            }
        }
        let text = match (&self.menu, &self.log, self.page()) {
            (Some(m), ..) => keys::menu_footer(m.kind()),
            (None, Some(l), Page::Log) if l.tail.is_remote() => {
                format!("the log on {}, read over its link", l.task.machine.as_deref().unwrap_or_default())
            }
            (None, Some(l), Page::Log) => format!("{}   t tail in a terminal", l.tail.path().display()),
            (None, _, page) => keys::footer(page, self.line_switch()),
        };
        p.text(pos2(rect.left() + 4.0, rect.center().y + 2.0), Align2::LEFT_CENTER, text, mono(11.0), dim());
    }

    fn menu_overlay(&mut self, ctx: &egui::Context, panel: Rect) {
        let now = Instant::now();
        let held = self.hold.as_ref().and_then(|h| h.row.map(|r| (r, h.progress(now) as f32, h.key.is_none())));
        let Some(m) = self.menu.as_mut() else { return };
        let mut activate = None;
        let mut hold = None;
        let mut on_row = false;
        let (pressed, pointer_down, pointer) =
            ctx.input(|i| (i.pointer.primary_pressed(), i.pointer.primary_down(), i.pointer.latest_pos()));
        let moved = ctx.input(|i| i.pointer.delta() != egui::Vec2::ZERO);
        let reveal = std::mem::take(&mut m.reveal);
        egui::Area::new(Id::unique("menu")).order(egui::Order::Foreground).pivot(Align2::CENTER_CENTER).fixed_pos(panel.center()).show(
            ctx,
            |ui| {
                egui::Frame::new()
                    .fill(menu())
                    .stroke(Stroke::new(1.0, border()))
                    .corner_radius(CornerRadius::same(11))
                    .inner_margin(egui::Margin::same(8))
                    .shadow(egui::Shadow { offset: [0, 12], blur: 30, spread: 0, color: Color32::from_black_alpha(150) })
                    .show(ui, |ui| {
                        ui.set_width(360.0);
                        ui.label(egui::RichText::new(&m.title).font(mono(13.0)).color(fg()).strong());
                        ui.add_space(4.0);
                        // A long menu scrolls inside the panel.
                        let room = (panel.height() - 70.0).max(60.0);
                        egui::ScrollArea::vertical().id_salt("menu-rows").max_height(room).show(ui, |ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            for (i, it) in m.items.iter().enumerate() {
                                let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::click());
                                resp.widget_info(|| WidgetInfo::selected(Role::Button, true, i == m.selected, &it.label));
                                if resp.hovered() && moved && held.is_none() {
                                    m.selected = i;
                                }
                                if i == m.selected {
                                    ui.painter().rect_filled(rect, CornerRadius::same(7), tile_hover());
                                    if reveal {
                                        resp.scroll_to_me(None);
                                    }
                                }
                                ui.painter().text(
                                    pos2(rect.left() + 8.0, rect.center().y),
                                    Align2::LEFT_CENTER,
                                    &it.label,
                                    mono(12.5),
                                    it.color,
                                );
                                let mut x = rect.right() - 8.0;
                                if let Some(k) = it.key {
                                    let s = if k == '\n' { "↵".to_string() } else { k.to_string() };
                                    let r = ui.painter().text(pos2(x, rect.center().y), Align2::RIGHT_CENTER, s, mono(10.5), dim());
                                    ui.painter().rect_stroke(
                                        r.expand2(vec2(4.0, 1.0)),
                                        CornerRadius::same(4),
                                        Stroke::new(1.0, border()),
                                        StrokeKind::Outside,
                                    );
                                    x = r.left() - 12.0;
                                }
                                if !it.detail.is_empty() {
                                    ui.painter().text(pos2(x, rect.center().y), Align2::RIGHT_CENTER, &it.detail, mono(11.5), dim());
                                }
                                if !it.guarded() {
                                    if resp.clicked() {
                                        activate = Some(i);
                                    }
                                    continue;
                                }
                                // A guarded row runs after being held down.
                                if let Some((_, p, _)) = held.filter(|(r, ..)| *r == i) {
                                    let bar = Rect::from_min_size(
                                        pos2(rect.left() + 8.0, rect.bottom() - 3.0),
                                        vec2((rect.width() - 16.0) * p, 2.0),
                                    );
                                    ui.painter().rect_filled(bar, CornerRadius::same(1), caution());
                                    on_row = pointer.is_some_and(|p| rect.contains(p));
                                }
                                if pressed && resp.is_pointer_button_down_on() {
                                    m.selected = i;
                                    hold = Some(i);
                                }
                            }
                        });
                        if let Some((text, param)) = m.entry.as_mut() {
                            let hint = match param {
                                Some(p) => format!("a value for {p}"),
                                None => m.id.clone(),
                            };
                            let r = ui.add(egui::TextEdit::singleline(text).hint_text(hint).font(mono(12.5)).desired_width(f32::INFINITY));
                            r.request_focus();
                        }
                    });
            },
        );
        if let Some((_, _, true)) = held {
            if !(pointer_down && on_row) {
                self.released_early();
            }
        }
        if let Some(i) = hold {
            let run = self.menu.as_ref().and_then(|m| match m.items.get(i).map(|it| &it.action) {
                Some(Action::Run { run, .. }) => Some((m.id.clone(), run.clone())),
                _ => None,
            });
            if let Some((id, run)) = run {
                self.start_hold(&id, run, None, Some(i));
            }
        } else if let Some(i) = activate {
            self.menu_activate(i, None);
        }
    }
}

/// A log line, which the mouse can select text in.
fn line_label(text: egui::RichText) -> egui::Label {
    egui::Label::new(text).selectable(true).extend()
}

impl eframe::App for App {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    /// egui moves its own focus on Tab and the arrows and clicks what has it
    /// on Enter and Space. The board has its own keys, so egui gets only what
    /// a text box needs.
    fn raw_input_hook(&mut self, _ctx: &egui::Context, raw: &mut egui::RawInput) {
        if !self.visible {
            return;
        }
        let typing = self.filter_focused() || self.menu.as_ref().is_some_and(|m| m.entry.is_some());
        self.key_events.extend(raw.events.iter().filter(|e| matches!(e, UiEvent::Key { .. } | UiEvent::Text(_))).cloned());
        raw.events.retain(|e| match e {
            UiEvent::Key { key, .. } => typing && !matches!(key, Key::Tab | Key::Enter | Key::Escape),
            _ => true,
        });
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let cur_theme = draw::begin_frame().id;
        if self.last_theme != Some(cur_theme) {
            self.last_theme = Some(apply_visuals(ctx));
            ctx.request_repaint();
        }
        if !self.started {
            self.started = true;
            #[cfg(any(windows, target_os = "macos"))]
            {
                let (tx, rx) = channel();
                let c = ctx.clone();
                self.tray = crate::tray::Tray::new(tx, move || c.request_repaint());
                self.tray_rx = Some(rx);
            }
            if self.show_now {
                self.show(None);
            } else {
                // eframe shows the window once its first frame is painted,
                // whatever the builder said; at login that left an empty
                // panel in the middle of the screen until the first toggle.
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            }
        }
        while let Ok(m) = self.rx.try_recv() {
            self.handle(m);
        }
        #[cfg(any(windows, target_os = "macos"))]
        {
            let msgs: Vec<crate::tray::TrayMsg> = self.tray_rx.as_ref().map(|r| r.try_iter().collect()).unwrap_or_default();
            for m in msgs {
                match m {
                    crate::tray::TrayMsg::Toggle(a) => self.toggle(Some(a)),
                    crate::tray::TrayMsg::Open => self.show(None),
                    crate::tray::TrayMsg::Ack => {
                        self.send(Request::Ack { phase: AckPhase::All, id: None });
                    }
                    crate::tray::TrayMsg::Quit => {
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
            if let (Some(t), Some(s)) = (self.tray.as_mut(), self.snap.as_ref()) {
                t.update(&s.aggregate);
            }
        }
        if let Some(t) = self.hide_at {
            if Instant::now() >= t {
                self.hide_at = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            } else {
                ctx.request_repaint_after(Duration::from_millis(16));
            }
        }
        self.maybe_clear_hidden_cache();
        if self.visible {
            let focused = ctx.input(|i| i.viewport().focused).unwrap_or(true);
            if !focused && self.focused {
                // Without the keyboard a release is never heard of.
                self.let_go();
                self.held.clear();
            }
            self.focused = focused;
            if focused {
                self.was_focused = true;
            } else if self.show_now_is_tray() && (self.was_focused || self.pressed_outside(ctx)) {
                self.hide();
            }
            self.check_hold();
            if let Some(a) = self.insp.check_hold() {
                self.insp_action(a);
            }
            if let Mode::Log(_) = self.mode {
                self.poll_log();
            }
            let busy = self.shown_at.elapsed() < Duration::from_millis(900)
                || self.hold.is_some()
                || self.insp.holding()
                || self.press.is_some()
                || (self.mode == Mode::Grid
                    && !self.order.is_empty()
                    && self.snap.as_ref().is_some_and(|s| {
                        self.order
                            .iter()
                            .any(|id| s.tasks.iter().any(|t| t.id == *id && matches!(t.phase, Phase::Building | Phase::Waiting)))
                    }));
            let watching = self.show_now_is_tray() && !self.was_focused;
            ctx.request_repaint_after(Duration::from_millis(match (busy, watching) {
                (true, _) => 16,
                (false, true) => 40,
                (false, false) => 250,
            }));
        }
        if let Some((_, _, until)) = &self.toast {
            if Instant::now() >= *until {
                self.toast = None;
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        if !self.visible && self.hide_at.is_none() {
            self.key_events.clear();
            return;
        }
        draw::begin_frame();
        let ctx = ui.ctx().clone();
        let events = std::mem::take(&mut self.key_events);
        if self.visible {
            let filter_focused = self.filter_focused();
            self.keys(&events, filter_focused);
        }
        let mon = self.monitor();
        let fade = if self.visible {
            draw::ease_out((self.shown_at.elapsed().as_secs_f32() * 1000.0 / 200.0).min(1.0))
        } else {
            self.hide_at.map(|t| (t.saturating_duration_since(Instant::now()).as_secs_f32() * 1000.0 / 130.0).min(1.0)).unwrap_or(0.0)
        };
        let max_h = (mon.y * 0.8 - 190.0).max(240.0);
        // Rounded, see-through corners where the platform composites them.
        let radius = if cfg!(target_os = "macos") { 14 } else { 0 };
        let resp = egui::Area::new(Id::unique("panel")).fixed_pos(pos2(0.0, 0.0)).constrain(false).show(&ctx, |ui| {
            ui.set_opacity(fade.max(0.05));
            egui::Frame::new()
                .fill(panel())
                .stroke(Stroke::new(1.0, border()))
                .corner_radius(CornerRadius::same(radius))
                .inner_margin(egui::Margin { left: 12, right: 12, top: 12, bottom: 4 })
                .show(ui, |ui| {
                    ui.set_width(WIDTH - 26.0);
                    ui.spacing_mut().item_spacing.y = 10.0;
                    self.header(ui);
                    let notice = if self.connected {
                        self.notice.clone()
                    } else {
                        Some("Not connected to the Switchyard daemon. This is the last it said; reconnecting.".into())
                    };
                    if let Some(notice) = notice {
                        egui::Frame::new()
                            .fill(caution())
                            .corner_radius(CornerRadius::same(8))
                            .inner_margin(egui::Margin::symmetric(10, 5))
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                ui.label(egui::RichText::new(notice).font(mono(12.0)).color(ink()));
                            });
                    }
                    if let Some(p) = self.snap.as_ref().and_then(|s| s.problems.first().cloned()) {
                        ui.label(egui::RichText::new(format!("⚠ {}: {}", p.file, p.message)).color(caution()).font(mono(11.5)));
                    }
                    // What the board last heard, while it hears nothing.
                    let dim = if self.connected { 1.0 } else { 0.45 };
                    let is_overview = self.mode == Mode::Overview;
                    if !is_overview && self.line_visible() {
                        ui.scope(|ui| {
                            ui.multiply_opacity(dim);
                            egui::ScrollArea::vertical()
                                .id_salt("top-mainline")
                                .max_height((max_h * 0.45).min(260.0))
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    self.mainline(ui);
                                });
                        });
                    }
                    match self.mode.clone() {
                        Mode::Overview => {
                            ui.scope(|ui| {
                                ui.multiply_opacity(dim);
                                self.overview(ui, max_h);
                            });
                        }
                        Mode::Grid => {
                            ui.scope(|ui| {
                                ui.multiply_opacity(dim);
                                self.grid(ui, max_h);
                            });
                        }
                        Mode::Log(_) => self.log_view(ui, max_h),
                        Mode::Shelf => self.shelf_view(ui, max_h),
                        Mode::History => {
                            if let Some(a) = self.hist.feed(ui, max_h) {
                                self.history_action(a);
                            }
                        }
                        Mode::Strip(_) => {
                            let now = self.now();
                            if let Some(a) = self.hist.strip(ui, now) {
                                self.history_action(a);
                            }
                        }
                        Mode::Inspection => {
                            let now = self.now();
                            let filter = self.filter.clone();
                            if let Some(a) = self.insp.view(ui, max_h, &filter, now) {
                                self.insp_action(a);
                            }
                        }
                    }
                    self.recent(ui);
                    self.footer(ui);
                });
        });
        // The window is exactly the panel; it grows away from its anchor.
        let size = resp.response.rect.size();
        if (size - self.win_size).length() > 1.0 {
            self.win_size = size;
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(size));
            self.reposition();
        }
        let panel = resp.response.rect;
        // A press outside the panel closes the board.
        if self.visible && self.menu.is_none() {
            let outside = ctx.input(|i| i.pointer.any_pressed() && i.pointer.interact_pos().is_some_and(|p| !panel.contains(p)));
            if outside && self.show_now_is_tray() {
                self.hide();
            }
        }
        self.menu_overlay(&ctx, panel);
    }
}

impl App {
    /// A press elsewhere while the window has never had the keyboard, and so
    /// has none to lose.
    #[cfg(any(windows, target_os = "macos"))]
    fn pressed_outside(&mut self, ctx: &egui::Context) -> bool {
        let Some((down, (x, y))) = crate::outside::pointer() else { return false };
        let Some(r) = ctx.input(|i| i.viewport().outer_rect) else { return false };
        let k = if cfg!(windows) { ctx.pixels_per_point() as f64 } else { 1.0 };
        let rect = (r.left() as f64 * k, r.top() as f64 * k, r.width() as f64 * k, r.height() as f64 * k);
        self.outside.poll(down, (x, y), rect)
    }

    #[cfg(not(any(windows, target_os = "macos")))]
    fn pressed_outside(&mut self, _ctx: &egui::Context) -> bool {
        false
    }

    /// The dev window on Linux stays open; the tray board hides on blur.
    fn show_now_is_tray(&self) -> bool {
        cfg!(any(windows, target_os = "macos"))
    }
}

#[allow(dead_code)]
fn unused(_: Pos2) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn presence_coalesces_to_latest_visibility() {
        let (tx, rx) = channel();
        tx.send(true).unwrap();
        tx.send(false).unwrap();
        tx.send(true).unwrap();
        tx.send(false).unwrap();
        drop(tx);
        let mut sent = vec![];
        drain_presence(rx, |v| sent.push(v));
        assert_eq!(sent, vec![false]);
    }
}
