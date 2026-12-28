//! What each key does, for both boards: a key, its modifiers and what is on
//! screen in, one [`Act`] out. The boards only translate their toolkit's key
//! events and carry the act out.

use crate::grid::Move;
use std::collections::HashSet;
use std::hash::Hash;
use std::time::{Duration, Instant};

/// How long a log that opened by itself ignores its letters: the finger was
/// aimed at the grid.
pub const LOG_GUARD: Duration = Duration::from_millis(600);
/// A failure this recent is one the finger may not have seen coming.
pub const FRESH_FAILURE: f64 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Page {
    /// What is happening: the whole main line, what needs you, pinned tasks.
    Overview,
    Grid,
    Log,
    Shelf,
    History,
    Strip,
    Inspection,
}

/// What the keyboard is talking to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Page,
    Filter,
    Menu,
    /// A menu's text entry (a value, or the name a guarded task asks for).
    Entry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Key {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Enter,
    Escape,
    Tab,
    Space,
    Backspace,
    /// What the key types, in lower case: Shift is in [`Mods`], and Caps Lock
    /// makes no difference.
    Char(char),
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Mods {
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    /// Super, Windows, Command.
    pub logo: bool,
}

impl Mods {
    /// A chord for somebody else (the compositor, the toolkit), so never a
    /// tile's letter.
    pub fn chord(self) -> bool {
        self.ctrl || self.alt || self.logo
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ctx {
    pub page: Page,
    pub focus: Focus,
    /// The main line strip is on screen.
    pub line: bool,
    /// The log page takes its letters (see [`Guard`]).
    pub log_ready: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Act {
    /// Nothing, and nobody else gets the key.
    Nothing,
    /// For the text box that has focus.
    Text,
    /// Enter in the filter; see [`enter`].
    Submit,
    ToggleLine,
    CopySelection,
    MenuClose,
    MenuMove(i32),
    /// The selected menu row (held, when it is guarded).
    MenuPick,
    MenuKey(char),
    MenuStar,
    FocusFilter,
    /// Starts the filter with this text.
    FilterWith(char),
    /// Escape in the filter: clears it, then leaves it.
    FilterBack,
    /// From the filter into what it left on the page.
    FilterDown,
    /// Escape: out of the page, then out of the board.
    Back,
    NextTab,
    PrevTab,
    /// 0-based.
    Tab(usize),
    /// `[` and `]` on the Tasks tab: the chip before or after.
    Chip(i32),
    Move(Move),
    RunSelected,
    MenuSelected,
    Hint(char),
    HintMenu(char),
    ListMove(i32),
    Toggle,
    OpenRuns,
    StepRun(i32),
    RunKey(char),
    ShelfRun,
    ShelfMan,
    InspectHold(char),
    InspectOpen(char),
    InspectRefresh,
    /// In pages of the log's height.
    LogScroll(f64),
    LogKey(char),
}

impl Act {
    /// Whether holding the key repeats it. Everything else happens once per
    /// press.
    fn repeats(self) -> bool {
        matches!(
            self,
            Act::Text | Act::MenuMove(_) | Act::Move(_) | Act::ListMove(_) | Act::StepRun(_) | Act::LogScroll(_) | Act::FilterDown
        )
    }
}

/// What a key does. `fresh` is false for the repeats of a held key.
pub fn act(ctx: Ctx, key: Key, mods: Mods, fresh: bool) -> Act {
    let a = resolve(ctx, key, mods);
    if fresh || a.repeats() {
        a
    } else {
        Act::Nothing
    }
}

/// Enter, with or without the filter focused.
pub fn enter(page: Page, shift: bool) -> Act {
    match page {
        Page::Grid => Act::RunSelected,
        Page::Overview => Act::Nothing,
        Page::Shelf if shift => Act::ShelfMan,
        Page::Shelf => Act::ShelfRun,
        Page::History | Page::Inspection => Act::Toggle,
        Page::Log | Page::Strip => Act::Nothing,
    }
}

fn resolve(ctx: Ctx, key: Key, mods: Mods) -> Act {
    let typing = matches!(ctx.focus, Focus::Filter | Focus::Entry);
    if mods.chord() {
        let ctrl_only = mods.ctrl && !mods.alt && !mods.logo;
        return match key {
            Key::Char('l') if ctrl_only && ctx.line => Act::ToggleLine,
            _ if typing => Act::Text,
            Key::Char('c') if ctrl_only && ctx.page == Page::Log && ctx.focus == Focus::Page => Act::CopySelection,
            _ => Act::Nothing,
        };
    }
    // Tab goes from tab to tab whatever has the keyboard, the filter and a
    // menu too: the drawers' shared convention.
    if key == Key::Tab {
        return if mods.shift { Act::PrevTab } else { Act::NextTab };
    }
    match ctx.focus {
        Focus::Entry => match key {
            Key::Escape => Act::MenuClose,
            Key::Enter => Act::Submit,
            _ => Act::Text,
        },
        Focus::Menu => match key {
            Key::Escape => Act::MenuClose,
            Key::Down | Key::Char('j') => Act::MenuMove(1),
            Key::Up | Key::Char('k') => Act::MenuMove(-1),
            Key::Enter => Act::MenuPick,
            Key::Char('s') => Act::MenuStar,
            Key::Char(c) => Act::MenuKey(c),
            _ => Act::Nothing,
        },
        Focus::Filter => match key {
            Key::Escape => Act::FilterBack,
            Key::Enter if mods.shift => enter(ctx.page, true),
            Key::Enter => Act::Submit,
            Key::Down if ctx.page == Page::Shelf => Act::ListMove(1),
            Key::Up if ctx.page == Page::Shelf => Act::ListMove(-1),
            Key::Down => Act::FilterDown,
            _ => Act::Text,
        },
        Focus::Page => page(ctx, key, mods),
    }
}

fn page(ctx: Ctx, key: Key, mods: Mods) -> Act {
    let tab_key = match key {
        Key::Char(c @ '1'..='9') => Some(Act::Tab(c as usize - '1' as usize)),
        _ => None,
    };
    match ctx.page {
        Page::Log => match key {
            Key::Escape => Act::Back,
            Key::PageDown | Key::Space => Act::LogScroll(0.9),
            Key::PageUp => Act::LogScroll(-0.9),
            Key::Down | Key::Char('j') => Act::LogScroll(0.15),
            Key::Up | Key::Char('k') => Act::LogScroll(-0.15),
            Key::Char(c) if ctx.log_ready && !mods.shift && "yerfat".contains(c) => Act::LogKey(c),
            _ => tab_key.unwrap_or(Act::Nothing),
        },
        Page::Strip => match key {
            Key::Escape | Key::Backspace => Act::Back,
            Key::Left => Act::StepRun(-1),
            Key::Right => Act::StepRun(1),
            Key::Char(c @ ('r' | 'l' | 'y' | 's')) if !mods.shift => Act::RunKey(c),
            _ => tab_key.unwrap_or(Act::Nothing),
        },
        Page::History => match key {
            Key::Escape => Act::Back,
            Key::Down | Key::Char('j') => Act::ListMove(1),
            Key::Up | Key::Char('k') => Act::ListMove(-1),
            Key::PageDown => Act::ListMove(8),
            Key::PageUp => Act::ListMove(-8),
            Key::Enter | Key::Space => Act::Toggle,
            Key::Right | Key::Char('o') => Act::OpenRuns,
            Key::Char('/') => Act::FocusFilter,
            _ => tab_key.unwrap_or(Act::Nothing),
        },
        Page::Inspection => match key {
            Key::Escape => Act::Back,
            Key::Down | Key::Char('j') => Act::ListMove(1),
            Key::Up | Key::Char('k') => Act::ListMove(-1),
            Key::PageDown => Act::ListMove(8),
            Key::PageUp => Act::ListMove(-8),
            Key::Enter | Key::Space => Act::Toggle,
            Key::Char('/') => Act::FocusFilter,
            Key::Char('#') => Act::FilterWith('#'),
            Key::Char(c @ ('t' | 'e')) if !mods.shift => Act::InspectOpen(c),
            Key::Char('r') if !mods.shift => Act::InspectRefresh,
            Key::Char(c) if c.is_alphabetic() && !mods.shift => Act::InspectHold(c),
            _ => tab_key.unwrap_or(Act::Nothing),
        },
        Page::Shelf => match key {
            Key::Escape => Act::Back,
            Key::Down => Act::ListMove(1),
            Key::Up => Act::ListMove(-1),
            Key::PageDown => Act::ListMove(8),
            Key::PageUp => Act::ListMove(-8),
            Key::Enter => enter(Page::Shelf, mods.shift),
            Key::Char('/') => Act::FocusFilter,
            // Letters filter the list, every one of them.
            Key::Char(c) if c.is_alphabetic() => Act::FilterWith(c),
            _ => tab_key.unwrap_or(Act::Nothing),
        },
        // Letters run the pinned tasks it lists; the rest is to look at.
        Page::Overview => match key {
            Key::Escape => Act::Back,
            Key::Char('/') => Act::FocusFilter,
            Key::Char(c) if c.is_alphabetic() && mods.shift => Act::HintMenu(c),
            Key::Char(c) if c.is_alphabetic() => Act::Hint(c),
            _ => tab_key.unwrap_or(Act::Nothing),
        },
        Page::Grid => match key {
            Key::Escape => Act::Back,
            Key::Left => Act::Move(Move::Left),
            Key::Right => Act::Move(Move::Right),
            Key::Up => Act::Move(Move::Up),
            Key::Down => Act::Move(Move::Down),
            Key::Enter => Act::RunSelected,
            Key::Space => Act::MenuSelected,
            Key::Char('/') => Act::FocusFilter,
            Key::Char('[') => Act::Chip(-1),
            Key::Char(']') => Act::Chip(1),
            Key::Char(c) if c.is_alphabetic() && mods.shift => Act::HintMenu(c),
            Key::Char(c) if c.is_alphabetic() => Act::Hint(c),
            _ => tab_key.unwrap_or(Act::Nothing),
        },
    }
}

/// The keys that are down, so a held key's repeats are told from presses.
#[derive(Debug)]
pub struct Held<K>(HashSet<K>);

impl<K> Default for Held<K> {
    fn default() -> Self {
        Held(HashSet::new())
    }
}

impl<K: Eq + Hash> Held<K> {
    /// True when the key was up until now.
    pub fn down(&mut self, k: K) -> bool {
        self.0.insert(k)
    }
    pub fn up(&mut self, k: &K) {
        self.0.remove(k);
    }
    /// Releases that happen elsewhere are never heard of.
    pub fn clear(&mut self) {
        self.0.clear();
    }
}

/// Keeps a log that opened on its own from taking the next key for a command.
#[derive(Debug, Clone, Copy, Default)]
pub struct Guard(Option<Instant>);

impl Guard {
    pub fn arm(&mut self, now: Instant) {
        self.0 = Some(now);
    }
    pub fn disarm(&mut self) {
        self.0 = None;
    }
    pub fn ready(&self, now: Instant) -> bool {
        self.0.is_none_or(|t| now.duration_since(t) >= LOG_GUARD)
    }
}

/// The footer's keys for a page, each a key and what it does. The log's
/// footer is its file, so it has none.
pub fn footer_hints(page: Page, line: bool) -> &'static [(&'static str, &'static str)] {
    match page {
        Page::Overview => &[("a-z", "run pinned"), ("shift", "variants"), ("/", "filter"), ("tab", "next"), ("esc", "close")],
        Page::Grid if line => &[
            ("a-z", "run"),
            ("shift", "variants"),
            ("[ ]", "chips"),
            ("/", "filter"),
            ("^l", "line view"),
            ("tab", "next"),
            ("esc", "close"),
        ],
        Page::Grid => &[("a-z", "run"), ("shift", "variants"), ("[ ]", "chips"), ("/", "filter"), ("tab", "next"), ("esc", "close")],
        Page::Log => &[],
        Page::Shelf => &[("↑↓", "move"), ("↵", "run"), ("shift ↵", "man page"), ("", "type to filter"), ("tab", "next"), ("esc", "close")],
        Page::History => &[("↑↓", "move"), ("↵", "expand"), ("o", "open runs"), ("/", "filter"), ("tab", "next"), ("esc", "close")],
        Page::Inspection => &[
            ("↑↓", "move"),
            ("↵", "open"),
            ("w b", "hold to clear"),
            ("t", "terminal"),
            ("e", "editor"),
            ("/", "filter"),
            ("#", "tag"),
            ("esc", "close"),
        ],
        Page::Strip => &[("←→", "runs"), ("r", "replay"), ("l", "log"), ("s", "shot"), ("y", "copy error"), ("esc", "back")],
    }
}

/// The footer's key list for a page, as one line.
pub fn footer(page: Page, line: bool) -> String {
    hint_line(footer_hints(page, line))
}

/// Keys and what they do as one line: `key what   key what`.
pub fn hint_line(hints: &[(&str, &str)]) -> String {
    let mut out = String::with_capacity(hints.len() * 14);
    for (i, (k, what)) in hints.iter().enumerate() {
        if i > 0 {
            out.push_str("   ");
        }
        if !k.is_empty() {
            out.push_str(k);
            out.push(' ');
        }
        out.push_str(what);
    }
    out
}

/// What a menu offers, for its footer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuKind {
    Choices {
        digits: bool,
        stars: bool,
        hold: bool,
    },
    /// Type the task's name to run it.
    TypeName,
    /// Type a parameter's value.
    Value,
}

/// A menu's footer keys, each a key and what it does.
pub fn menu_hints(m: MenuKind) -> Vec<(&'static str, &'static str)> {
    match m {
        MenuKind::TypeName => vec![("", "type the name"), ("↵", "run"), ("esc", "back")],
        MenuKind::Value => vec![("", "type a value"), ("↵", "run"), ("esc", "back")],
        MenuKind::Choices { digits, stars, hold } => {
            let mut v = vec![if hold { ("hold ↵", "to run") } else { ("↵", "choose") }];
            if digits {
                v.push(("1-9", "pick"));
            }
            if stars {
                v.push(("s", "star"));
            }
            v.push(("esc", "back"));
            v
        }
    }
}

pub fn menu_footer(m: MenuKind) -> String {
    hint_line(&menu_hints(m))
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAGES: [Page; 7] = [Page::Overview, Page::Grid, Page::Log, Page::Shelf, Page::History, Page::Strip, Page::Inspection];
    const PLAIN: Mods = Mods { shift: false, ctrl: false, alt: false, logo: false };
    const SHIFT: Mods = Mods { shift: true, ..PLAIN };

    fn on(page: Page, focus: Focus) -> Ctx {
        Ctx { page, focus, line: true, log_ready: true }
    }

    fn press(page: Page, key: Key, mods: Mods) -> Act {
        act(on(page, Focus::Page), key, mods, true)
    }

    #[test]
    fn enter_belongs_to_the_page_on_screen() {
        assert_eq!(enter(Page::Grid, false), Act::RunSelected);
        assert_eq!(enter(Page::Shelf, false), Act::ShelfRun);
        assert_eq!(enter(Page::Shelf, true), Act::ShelfMan);
        assert_eq!(enter(Page::History, false), Act::Toggle);
        assert_eq!(enter(Page::Inspection, false), Act::Toggle);
        for p in [Page::Log, Page::Strip, Page::Overview] {
            assert_eq!(enter(p, false), Act::Nothing);
        }
        for p in PAGES {
            assert_eq!(act(on(p, Focus::Filter), Key::Enter, PLAIN, true), Act::Submit);
        }
    }

    #[test]
    fn chords_never_run_anything() {
        let chords = [Mods { ctrl: true, ..PLAIN }, Mods { alt: true, ..PLAIN }, Mods { logo: true, ..PLAIN }];
        for p in PAGES {
            for m in chords {
                for c in 'a'..='z' {
                    let a = press(p, Key::Char(c), m);
                    match (c, m.ctrl, p) {
                        ('l', true, _) => assert_eq!(a, Act::ToggleLine),
                        ('c', true, Page::Log) => assert_eq!(a, Act::CopySelection),
                        _ => assert_eq!(a, Act::Nothing, "{p:?} {m:?} {c}"),
                    }
                    assert!(matches!(act(on(p, Focus::Filter), Key::Char(c), m, true), Act::Text | Act::ToggleLine));
                    assert!(matches!(act(on(p, Focus::Menu), Key::Char(c), m, true), Act::Nothing | Act::ToggleLine));
                }
            }
            let hidden = Ctx { line: false, ..on(p, Focus::Page) };
            assert_eq!(act(hidden, Key::Char('l'), Mods { ctrl: true, ..PLAIN }, true), Act::Nothing);
        }
        let all = Mods { ctrl: true, alt: true, ..PLAIN };
        assert_eq!(press(Page::Grid, Key::Char('l'), all), Act::Nothing);
    }

    #[test]
    fn shift_is_the_variants_key_not_the_letter_s_case() {
        assert_eq!(press(Page::Grid, Key::Char('a'), PLAIN), Act::Hint('a'));
        assert_eq!(press(Page::Grid, Key::Char('a'), SHIFT), Act::HintMenu('a'));
        assert_eq!(press(Page::Log, Key::Char('a'), SHIFT), Act::Nothing);
    }

    #[test]
    fn a_held_key_acts_once() {
        let mut held = Held::default();
        assert!(held.down(38));
        for _ in 0..20 {
            assert!(!held.down(38));
            for p in PAGES {
                let a = act(on(p, Focus::Page), Key::Char('a'), PLAIN, false);
                assert_eq!(a, Act::Nothing);
                assert_eq!(act(on(p, Focus::Page), Key::Enter, PLAIN, false), Act::Nothing);
                assert_eq!(act(on(p, Focus::Page), Key::Escape, PLAIN, false), Act::Nothing);
                assert_eq!(act(on(p, Focus::Filter), Key::Enter, PLAIN, false), Act::Nothing);
            }
        }
        held.up(&38);
        assert!(held.down(38));
        // Moving and typing do repeat.
        assert_eq!(act(on(Page::Grid, Focus::Page), Key::Down, PLAIN, false), Act::Move(Move::Down));
        assert_eq!(act(on(Page::Grid, Focus::Filter), Key::Char('a'), PLAIN, false), Act::Text);
    }

    #[test]
    fn a_log_that_opened_by_itself_waits_before_taking_letters() {
        let t = Instant::now();
        let mut g = Guard::default();
        assert!(g.ready(t));
        g.arm(t);
        assert!(!g.ready(t + Duration::from_millis(599)));
        assert!(g.ready(t + Duration::from_millis(600)));
        let guarded = Ctx { log_ready: false, ..on(Page::Log, Focus::Page) };
        for c in "yerfat".chars() {
            assert_eq!(act(guarded, Key::Char(c), PLAIN, true), Act::Nothing);
            assert_eq!(press(Page::Log, Key::Char(c), PLAIN), Act::LogKey(c));
        }
        assert_eq!(act(guarded, Key::Escape, PLAIN, true), Act::Back);
    }

    #[test]
    fn digits_switch_tabs_from_every_tab() {
        for p in [Page::Overview, Page::Grid, Page::Shelf, Page::History, Page::Strip, Page::Inspection] {
            assert_eq!(press(p, Key::Char('3'), PLAIN), Act::Tab(2));
            assert_eq!(press(p, Key::Tab, PLAIN), Act::NextTab);
            assert_eq!(press(p, Key::Tab, SHIFT), Act::PrevTab);
        }
        assert_eq!(press(Page::Log, Key::Char('3'), PLAIN), Act::Tab(2));
        assert_eq!(act(on(Page::Grid, Focus::Filter), Key::Char('3'), PLAIN, true), Act::Text);
        // Tab moves between tabs from the filter and a menu too.
        for f in [Focus::Page, Focus::Filter, Focus::Menu, Focus::Entry] {
            for p in PAGES {
                assert_eq!(act(on(p, f), Key::Tab, PLAIN, true), Act::NextTab);
                assert_eq!(act(on(p, f), Key::Tab, SHIFT, true), Act::PrevTab);
            }
        }
        assert_eq!(act(on(Page::Grid, Focus::Filter), Key::Down, PLAIN, true), Act::FilterDown);
    }

    #[test]
    fn brackets_step_through_the_chips() {
        assert_eq!(press(Page::Grid, Key::Char('['), PLAIN), Act::Chip(-1));
        assert_eq!(press(Page::Grid, Key::Char(']'), PLAIN), Act::Chip(1));
        assert_eq!(press(Page::Overview, Key::Char(']'), PLAIN), Act::Nothing);
        assert_eq!(act(on(Page::Grid, Focus::Filter), Key::Char(']'), PLAIN, true), Act::Text);
    }

    #[test]
    fn the_overview_runs_pinned_tasks_by_letter() {
        assert_eq!(press(Page::Overview, Key::Char('a'), PLAIN), Act::Hint('a'));
        assert_eq!(press(Page::Overview, Key::Char('a'), SHIFT), Act::HintMenu('a'));
        assert_eq!(press(Page::Overview, Key::Char('/'), PLAIN), Act::FocusFilter);
        assert_eq!(press(Page::Overview, Key::Enter, PLAIN), Act::Nothing);
        assert_eq!(press(Page::Overview, Key::Escape, PLAIN), Act::Back);
        assert_eq!(footer(Page::Overview, true), "a-z run pinned   shift variants   / filter   tab next   esc close");
    }

    #[test]
    fn every_letter_filters_the_shelf() {
        for c in 'a'..='z' {
            assert_eq!(press(Page::Shelf, Key::Char(c), PLAIN), Act::FilterWith(c));
        }
        assert_eq!(act(on(Page::Shelf, Focus::Filter), Key::Down, PLAIN, true), Act::ListMove(1));
        assert_eq!(act(on(Page::Shelf, Focus::Filter), Key::Enter, SHIFT, true), Act::ShelfMan);
    }

    #[test]
    fn footers_say_only_what_works() {
        assert_eq!(menu_footer(MenuKind::TypeName), "type the name   ↵ run   esc back");
        assert_eq!(menu_footer(MenuKind::Choices { digits: false, stars: false, hold: false }), "↵ choose   esc back");
        assert_eq!(
            menu_footer(MenuKind::Choices { digits: true, stars: true, hold: true }),
            "hold ↵ to run   1-9 pick   s star   esc back"
        );
        assert!(!footer(Page::Shelf, true).contains("m man"));
        assert_eq!(footer(Page::Grid, false), "a-z run   shift variants   [ ] chips   / filter   tab next   esc close");
        assert_eq!(footer(Page::Shelf, false), "↑↓ move   ↵ run   shift ↵ man page   type to filter   tab next   esc close");
        assert_eq!(press(Page::Strip, Key::Char('s'), PLAIN), Act::RunKey('s'));
        assert_eq!(press(Page::Strip, Key::Char('s'), SHIFT), Act::Nothing);
        assert!(footer(Page::Strip, false).contains("s shot"));
    }
}
