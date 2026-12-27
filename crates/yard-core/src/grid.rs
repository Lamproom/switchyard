//! The grid both boards draw: which tiles, in what order, with which letters,
//! and how the selection moves over them.

use crate::model::{Phase, ProbeView, Snapshot, TaskView};
use crate::probe::Status as ProbeStatus;
use crate::search::{floor, score};
use std::cmp::Ordering;

/// Tile letters in grid order.
pub const HINTS: &str = "asdfghjklqwertyuiopzxcvbnm";
/// Tasks in the recent strip.
pub const RECENT: usize = 5;

/// A `yard exec` run: here while it is queued or building, gone after.
pub fn is_exec(t: &TaskView) -> bool {
    t.id.starts_with("exec.")
}

/// The Monitors chip's name: the probes, per machine, instead of tiles.
pub const MONITORS: &str = "Monitors";

/// What a chip picks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ChipKind {
    /// This machine's tasks with one of its tags.
    #[default]
    Tags,
    /// Every task of one peer.
    Machine,
    /// No tiles: every machine's probes.
    Monitors,
}

/// One chip on the Tasks tab: a `[[tab]]`, a peer, the Monitors, or a tag no
/// `[[tab]]` covers.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Chip {
    pub name: String,
    pub tags: Vec<String>,
    /// From a `[[tab]]` (or a peer, or the Monitors); the others are tags of
    /// their own.
    pub configured: bool,
    pub count: usize,
    pub failed: usize,
    pub kind: ChipKind,
    /// A peer's link is down: since when. Its chip is dimmed.
    pub unreachable: Option<f64>,
}

impl Chip {
    pub fn has(&self, t: &TaskView) -> bool {
        match self.kind {
            ChipKind::Tags => !t.shelf && t.machine.is_none() && t.tags.iter().any(|g| self.tags.contains(g)),
            ChipKind::Machine => t.machine.as_deref() == Some(self.name.as_str()),
            ChipKind::Monitors => false,
        }
    }

    /// What a screen reader says for it.
    pub fn spoken(&self) -> String {
        let s = TabLabel { name: self.name.clone(), count: self.count, failed: self.failed }.spoken();
        match self.unreachable {
            Some(_) => format!("{s}, unreachable"),
            None => s,
        }
    }

    /// Its tooltip.
    pub fn tip(&self, s: &Snapshot, now: f64) -> String {
        match self.kind {
            ChipKind::Tags if self.configured => "shift+click adds it to the others".into(),
            ChipKind::Tags => format!("the tag {}; shift+click adds it to the others", self.name),
            ChipKind::Machine => {
                let p = s.peers.iter().find(|p| p.name == self.name);
                let link = p.map(|p| link_words(p, now)).unwrap_or_default();
                format!("{}'s tasks: {link}; shift+click adds it to the others", self.name)
            }
            ChipKind::Monitors => "the probes of every machine".into(),
        }
    }
}

/// How a peer's link stands, in words: "linked since 09:12", "unreachable
/// since 14:02: Connection refused", "connecting".
pub fn link_words(p: &crate::model::PeerView, now: f64) -> String {
    let at = crate::schedule::next_label(p.since, now);
    match p.state.as_str() {
        "up" => format!("linked since {at}"),
        "down" if p.reason.is_empty() => format!("unreachable since {at}"),
        "down" => format!("unreachable since {at}: {}", p.reason),
        _ => "connecting".into(),
    }
}

/// The whole swarm as a board draws it: this machine's tasks, then each
/// peer's (`<peer>.<id>`), in the config's order. Everything else is this
/// machine's.
pub fn swarm(mut s: Snapshot) -> Snapshot {
    let theirs: Vec<TaskView> = s.peers.iter().flat_map(|p| p.tasks.iter().cloned()).collect();
    s.tasks.extend(theirs);
    s
}

/// The Tasks tab's chips: each `[[tab]]` with tags, in the order written,
/// each peer with tasks, the Monitors when any machine has probes, then each
/// tag of a task on the board that none of them covers, by name. Execs come
/// and go, so their tags make no chips; nor do a peer's tasks', which its own
/// chip covers. A `[[tab]]` without tags is everything, which the "All" chip
/// already is.
pub fn chips(s: &Snapshot) -> Vec<Chip> {
    let mut v: Vec<Chip> = s
        .tabs
        .iter()
        .filter(|t| !t.tags.is_empty())
        .map(|t| Chip { name: t.name.clone(), tags: t.tags.clone(), configured: true, ..Default::default() })
        .collect();
    let covered = |v: &[Chip], g: &String| v.iter().any(|c| c.tags.contains(g));
    let mut loose: Vec<&String> = s
        .tasks
        .iter()
        .filter(|t| !t.shelf && !is_exec(t) && t.machine.is_none())
        .flat_map(|t| &t.tags)
        .filter(|g| !covered(&v, g))
        .collect();
    loose.sort();
    loose.dedup();
    for p in s.peers.iter().filter(|p| s.tasks.iter().any(|t| t.machine.as_deref() == Some(p.name.as_str()))) {
        let unreachable = (p.state == "down").then_some(p.since);
        v.push(Chip { name: p.name.clone(), configured: true, kind: ChipKind::Machine, unreachable, ..Default::default() });
    }
    let groups = monitors(s);
    if groups.iter().any(|g| !g.probes.is_empty()) {
        let count = groups.iter().map(|g| g.probes.len()).sum();
        let failed =
            groups.iter().filter(|g| g.unreachable.is_none()).flat_map(|g| &g.probes).filter(|p| p.status == ProbeStatus::Down).count();
        v.push(Chip { name: MONITORS.into(), configured: true, kind: ChipKind::Monitors, count, failed, ..Default::default() });
    }
    v.extend(loose.into_iter().map(|g| Chip { name: g.clone(), tags: vec![g.clone()], ..Default::default() }));
    for c in v.iter_mut().filter(|c| c.kind != ChipKind::Monitors) {
        c.count = s.tasks.iter().filter(|t| c.has(t)).count();
        c.failed = failed(s.tasks.iter().filter(|t| c.has(t)));
    }
    v
}

/// The chip a board starts on: the first `[[tab]]`, as the first tab was;
/// none ("All") without one.
pub fn first_chip(chips: &[Chip]) -> Option<String> {
    chips.iter().find(|c| c.configured && c.kind == ChipKind::Tags).map(|c| c.name.clone())
}

/// What is picked after a click on a chip (`None`: All), with Shift (`add`)
/// or without. The Monitors show alone: a click on them picks only them, and
/// adding another chip leaves them.
pub fn pick(picked: &[String], name: Option<&str>, add: bool) -> Vec<String> {
    match name {
        None => vec![],
        Some(MONITORS) => vec![MONITORS.into()],
        Some(n) if add => {
            let mut p: Vec<String> = picked.iter().filter(|x| *x != MONITORS).cloned().collect();
            match p.iter().position(|x| x == n) {
                Some(i) => {
                    p.remove(i);
                }
                None => p.push(n.into()),
            }
            p
        }
        Some(n) => vec![n.into()],
    }
}

/// Whether the Monitors are what is picked.
pub fn monitors_picked(picked: &[String]) -> bool {
    picked.iter().any(|p| p == MONITORS)
}

/// The tiles under the chips picked by name (none picked: every task off
/// the Shelf): this machine's first, then each peer's in the config's
/// order; pinned ones in place, the rest by name, and passing execs after
/// them all so they take no other tile's letter. A name no chip has any
/// more counts as none.
pub fn chip_order<'a>(s: &'a Snapshot, chips: &[Chip], picked: &[String]) -> Vec<&'a TaskView> {
    let on: Vec<&Chip> = chips.iter().filter(|c| picked.contains(&c.name)).collect();
    let mut list: Vec<&TaskView> = s.tasks.iter().filter(|t| !t.shelf && (on.is_empty() || on.iter().any(|c| c.has(t)))).collect();
    let rank = |t: &TaskView| match &t.machine {
        None => 0,
        Some(m) => 1 + s.peers.iter().position(|p| &p.name == m).unwrap_or(s.peers.len()),
    };
    list.sort_by_cached_key(|t| (is_exec(t), rank(t), t.pin.is_none(), t.pin.unwrap_or(0), t.label.to_lowercase(), t.id.clone()));
    list
}

/// One machine's probes, as the Monitors show them.
#[derive(Debug, Clone, PartialEq)]
pub struct Monitors<'a> {
    /// Its name; empty for this machine when the daemon gave none.
    pub machine: String,
    /// It is another machine.
    pub peer: bool,
    /// Its link is down: since when.
    pub unreachable: Option<f64>,
    /// How its link stands, for a peer ("unreachable since 14:02").
    pub link: Option<&'a crate::model::PeerView>,
    pub probes: Vec<&'a ProbeView>,
}

/// The probes of every machine: this one's, then each peer's that has any,
/// in the config's order; down ones first, then held, unknown and up, each
/// by name.
pub fn monitors(s: &Snapshot) -> Vec<Monitors<'_>> {
    let order = |p: &ProbeView| match p.status {
        ProbeStatus::Down => 0,
        ProbeStatus::Held => 1,
        ProbeStatus::Unknown => 2,
        ProbeStatus::Up => 3,
    };
    fn sorted(v: &[ProbeView], order: impl Fn(&ProbeView) -> u8) -> Vec<&ProbeView> {
        let mut v: Vec<&ProbeView> = v.iter().collect();
        v.sort_by_cached_key(|p| (order(p), p.label.to_lowercase(), p.id.clone()));
        v
    }
    let mut out = vec![];
    if !s.probes.is_empty() {
        out.push(Monitors { machine: s.machine.clone(), peer: false, unreachable: None, link: None, probes: sorted(&s.probes, order) });
    }
    for p in s.peers.iter().filter(|p| !p.probes.is_empty()) {
        out.push(Monitors {
            machine: p.name.clone(),
            peer: true,
            unreachable: (p.state == "down").then_some(p.since),
            link: Some(p),
            probes: sorted(&p.probes, order),
        });
    }
    out
}

/// `[` and `]`: from the chips picked to the one before or after, through
/// "All" (`None`) at the start of the row.
pub fn step_chip(chips: &[Chip], picked: &[String], by: i32) -> Option<String> {
    let n = chips.len() as i32 + 1;
    let at = picked.first().and_then(|p| chips.iter().position(|c| &c.name == p)).map(|i| i as i32 + 1).unwrap_or(0);
    let next = (at + by).rem_euclid(n);
    (next > 0).then(|| chips[next as usize - 1].name.clone())
}

/// The tiles a filter leaves, across tabs, best match first. Equal matches
/// go by use; execs come last here too.
pub fn search_order<'a>(s: &'a Snapshot, q: &str) -> Vec<&'a TaskView> {
    let hays: Vec<(String, &TaskView)> =
        s.tasks.iter().map(|t| (format!("{} {} {} {}", t.label, t.id, t.tags.join(" "), t.description), t)).collect();
    let min = floor(hays.iter().map(|h| &h.0), q);
    let mut scored: Vec<(i64, &TaskView)> =
        hays.iter().filter_map(|(hay, t)| score(hay, q).filter(|sc| *sc >= min).map(|sc| (sc, *t))).collect();
    scored.sort_by(|a, b| {
        is_exec(a.1)
            .cmp(&is_exec(b.1))
            .then(b.0.cmp(&a.0))
            .then(b.1.frecency.partial_cmp(&a.1.frecency).unwrap_or(Ordering::Equal))
            .then(a.1.label.cmp(&b.1.label))
    });
    scored.into_iter().map(|(_, t)| t).collect()
}

/// The most recently run tasks that are not already pinned on screen.
pub fn recent<'a>(s: &'a Snapshot, shown: &[String]) -> Vec<&'a TaskView> {
    let mut v: Vec<&TaskView> =
        s.tasks.iter().filter(|t| t.last_used.is_some() && !is_exec(t) && !(t.pin.is_some() && shown.contains(&t.id))).collect();
    v.sort_by(|a, b| b.last_used.partial_cmp(&a.last_used).unwrap_or(Ordering::Equal));
    v.truncate(RECENT);
    v
}

/// How many of these tasks are red. A task on a machine that is out of
/// reach is dimmed, not red.
pub fn failed<'a>(tasks: impl IntoIterator<Item = &'a TaskView>) -> usize {
    tasks.into_iter().filter(|t| t.phase == Phase::Failed && t.unreachable.is_none()).count()
}

/// One tab as the tab row shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TabLabel {
    pub name: String,
    pub count: usize,
    pub failed: usize,
}

impl TabLabel {
    /// What a screen reader says for it.
    pub fn spoken(&self) -> String {
        let mut s = self.name.clone();
        if self.count > 0 {
            s.push_str(&format!(", {}", self.count));
        }
        if self.failed > 0 {
            s.push_str(&format!(", {} failed", self.failed));
        }
        s
    }
}

/// The tab row: Overview, Tasks, History, Inspection when configured, then
/// Shelf (`tools`: how many tools it lists besides its tasks). Overview
/// counts what needs you, its failures in red; Tasks every task off the
/// Shelf.
pub fn tab_labels(s: &Snapshot, tools: usize, now: f64) -> Vec<TabLabel> {
    let needs = crate::overview::needs(s, now);
    let red = needs.iter().filter(|n| n.kind == crate::overview::NeedKind::Failed).count();
    let mut v = vec![TabLabel { name: "Overview".into(), count: needs.len(), failed: red }];
    let board = || s.tasks.iter().filter(|t| !t.shelf);
    v.push(TabLabel { name: "Tasks".into(), count: board().count(), failed: failed(board()) });
    v.push(TabLabel { name: "History".into(), count: 0, failed: 0 });
    if let Some(i) = &s.inspection {
        v.push(TabLabel { name: "Inspection".into(), count: i.act, failed: 0 });
    }
    // A stale task is on its own tab too, which counts its failure.
    let shelf = s.tasks.iter().filter(|t| t.shelf || t.stale).count() + tools;
    v.push(TabLabel { name: "Shelf".into(), count: shelf, failed: failed(s.tasks.iter().filter(|t| t.shelf)) });
    v
}

/// How many tiles the first row holds, from where each tile's top edge is.
pub fn columns(tops: impl IntoIterator<Item = f64>) -> usize {
    let mut tops = tops.into_iter();
    let Some(first) = tops.next() else { return 1 };
    1 + tops.take_while(|t| (t - first).abs() < 1.0).count()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    Left,
    Right,
    Up,
    Down,
}

/// Where the selection goes: the first tile when there was none, and no
/// further than the grid's edges. Down from above a short last row lands on
/// its last tile.
pub fn step(cur: Option<usize>, n: usize, cols: usize, m: Move) -> Option<usize> {
    if n == 0 {
        return None;
    }
    let cols = cols.max(1);
    let Some(c) = cur.filter(|c| *c < n) else { return Some(0) };
    Some(match m {
        Move::Left => c.saturating_sub(1),
        Move::Right => (c + 1).min(n - 1),
        Move::Up if c >= cols => c - cols,
        Move::Down if c / cols < (n - 1) / cols => (c + cols).min(n - 1),
        Move::Up | Move::Down => c,
    })
}

/// How far a scroller has to be so `top..bottom` of its content shows, given
/// where it is and how much it shows. The top wins when both cannot.
pub fn reveal(value: f64, page: f64, top: f64, bottom: f64) -> f64 {
    let v = if bottom > value + page { bottom - page } else { value };
    v.min(top).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::TabView;

    fn task(id: &str, pin: Option<i64>) -> TaskView {
        TaskView { id: id.into(), label: id.into(), pin, ..Default::default() }
    }

    fn snap(tasks: Vec<TaskView>) -> Snapshot {
        Snapshot { tasks, tabs: vec![TabView { name: "All".into(), tags: vec![] }], ..Default::default() }
    }

    fn ids(v: Vec<&TaskView>) -> Vec<&str> {
        v.into_iter().map(|t| t.id.as_str()).collect()
    }

    #[test]
    fn execs_take_no_tile_s_letter() {
        let mut s = snap(vec![task("web", None), task("api", Some(1))]);
        let before: Vec<String> = ids(chip_order(&s, &[], &[])).into_iter().map(String::from).collect();
        s.tasks.push(task("exec.app.make-test", None));
        let after = ids(chip_order(&s, &[], &[]));
        assert_eq!(after[..2], before[..]);
        assert_eq!(after[2], "exec.app.make-test");
        assert_eq!(ids(search_order(&s, "e")).last(), Some(&"exec.app.make-test"));
    }

    #[test]
    fn the_recent_strip_shows_five() {
        let mut tasks: Vec<TaskView> = (0..8).map(|i| TaskView { last_used: Some(i as f64), ..task(&format!("t{i}"), None) }).collect();
        tasks.push(TaskView { last_used: Some(99.0), ..task("pinned", Some(1)) });
        tasks.push(TaskView { last_used: Some(98.0), ..task("exec.x.y", None) });
        let s = snap(tasks);
        assert_eq!(ids(recent(&s, &["pinned".into()])), ["t7", "t6", "t5", "t4", "t3"]);
    }

    #[test]
    fn tabs_count_their_failures() {
        let s = snap(vec![
            TaskView { phase: Phase::Failed, ..task("a", None) },
            TaskView { phase: Phase::Failed, ..task("b", None) },
            TaskView { phase: Phase::Failed, shelf: true, ..task("c", None) },
            task("d", None),
        ]);
        let l = tab_labels(&s, 2, 0.0);
        assert_eq!(l[0], TabLabel { name: "Overview".into(), count: 3, failed: 3 });
        assert_eq!(l[1], TabLabel { name: "Tasks".into(), count: 3, failed: 2 });
        assert_eq!(l[1].spoken(), "Tasks, 3, 2 failed");
        assert_eq!((l[3].name.as_str(), l[3].count, l[3].failed), ("Shelf", 3, 1));
    }

    fn tagged(id: &str, tags: &[&str]) -> TaskView {
        TaskView { tags: tags.iter().map(|t| t.to_string()).collect(), ..task(id, None) }
    }

    fn tabbed(tasks: Vec<TaskView>) -> Snapshot {
        let tab = |n: &str, tags: &[&str]| TabView { name: n.into(), tags: tags.iter().map(|t| t.to_string()).collect() };
        Snapshot {
            tasks,
            tabs: vec![tab("Games", &["games"]), tab("Ships", &["deploy", "release"]), tab("All", &[])],
            ..Default::default()
        }
    }

    #[test]
    fn chips_are_the_tabs_then_the_tags_they_miss() {
        let s = tabbed(vec![
            tagged("kepler", &["games"]),
            TaskView { phase: Phase::Failed, ..tagged("pachinko", &["games", "deploy"]) },
            tagged("site", &["release", "work"]),
            tagged("wallpaper", &["desk"]),
            TaskView { shelf: true, ..tagged("old", &["attic"]) },
            tagged("exec.x.y", &["exec"]),
        ]);
        let c = chips(&s);
        let got: Vec<(&str, bool, usize, usize)> = c.iter().map(|c| (c.name.as_str(), c.configured, c.count, c.failed)).collect();
        assert_eq!(got, [("Games", true, 2, 1), ("Ships", true, 2, 1), ("desk", false, 1, 0), ("work", false, 1, 0)]);
        assert_eq!(c[0].spoken(), "Games, 2, 1 failed");
        assert_eq!(first_chip(&c).as_deref(), Some("Games"));
        // Without tabs, every tag is a chip and the board starts on All.
        let bare = snap(vec![tagged("a", &["games"]), tagged("b", &["deploy"])]);
        let c = chips(&bare);
        assert_eq!(c.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["deploy", "games"]);
        assert_eq!(first_chip(&c), None);
    }

    #[test]
    fn picked_chips_add_up() {
        let s = tabbed(vec![
            tagged("kepler", &["games"]),
            tagged("site", &["release"]),
            tagged("wallpaper", &["desk"]),
            TaskView { shelf: true, ..tagged("old", &["games"]) },
        ]);
        let c = chips(&s);
        let pick = |names: &[&str]| -> Vec<String> { names.iter().map(|n| n.to_string()).collect() };
        assert_eq!(ids(chip_order(&s, &c, &pick(&["Games"]))), ["kepler"]);
        assert_eq!(ids(chip_order(&s, &c, &pick(&["Games", "desk"]))), ["kepler", "wallpaper"]);
        assert_eq!(ids(chip_order(&s, &c, &[])), ["kepler", "site", "wallpaper"]);
        // A chip that went away picks nothing, which is everything.
        assert_eq!(ids(chip_order(&s, &c, &pick(&["gone"]))).len(), 3);
        // [ and ] walk the row through All.
        assert_eq!(step_chip(&c, &pick(&["Games"]), 1).as_deref(), Some("Ships"));
        assert_eq!(step_chip(&c, &pick(&["Games"]), -1), None);
        assert_eq!(step_chip(&c, &[], -1).as_deref(), Some("desk"));
        assert_eq!(step_chip(&c, &pick(&["desk"]), 1), None);
    }

    #[test]
    fn the_swarm_puts_this_machine_first_and_each_peer_under_its_chip() {
        use crate::model::PeerView;
        use crate::probe::Status;
        let probe = |id: &str, status: Status| ProbeView { id: id.into(), label: id.into(), status, ..Default::default() };
        let theirs = |peer: &str, id: &str, tags: &[&str]| TaskView { machine: Some(peer.into()), ..tagged(id, tags) }.for_peer(peer);
        let mut s = tabbed(vec![tagged("zebra", &["games"]), tagged("app", &["work"])]);
        s.machine = "frost".into();
        s.probes = vec![probe("dns", Status::Up), probe("web", Status::Down)];
        s.peers = vec![
            PeerView {
                name: "rime".into(),
                state: "up".into(),
                tasks: vec![TaskView { phase: Phase::Failed, ..theirs("rime", "backup", &["games"]) }, theirs("rime", "aaa", &["nas"])],
                probes: vec![probe("smart", Status::Held)],
                ..Default::default()
            },
            PeerView {
                name: "hoarfrost".into(),
                state: "down".into(),
                since: 7.0,
                probes: vec![probe("plex", Status::Down), probe("npm", Status::Up)],
                ..Default::default()
            },
        ];
        let s = swarm(s);
        assert_eq!(ids(chip_order(&s, &[], &[])), ["app", "zebra", "rime.aaa", "rime.backup"]);
        let c = chips(&s);
        let got: Vec<(&str, ChipKind, usize, usize)> = c.iter().map(|c| (c.name.as_str(), c.kind, c.count, c.failed)).collect();
        // A peer's tags make no chips, and a `[[tab]]` is this machine's.
        assert_eq!(
            got,
            [
                ("Games", ChipKind::Tags, 1, 0),
                ("Ships", ChipKind::Tags, 0, 0),
                ("rime", ChipKind::Machine, 2, 1),
                (MONITORS, ChipKind::Monitors, 5, 1),
                ("work", ChipKind::Tags, 1, 0)
            ]
        );
        assert_eq!(first_chip(&c).as_deref(), Some("Games"));
        assert_eq!(ids(chip_order(&s, &c, &["rime".into()])), ["rime.aaa", "rime.backup"]);
        assert!(chip_order(&s, &c, &[MONITORS.into()]).is_empty());
        // Down first; a peer without probes has no group, one out of reach is dimmed.
        let m = monitors(&s);
        let got: Vec<(&str, Option<f64>, Vec<&str>)> =
            m.iter().map(|g| (g.machine.as_str(), g.unreachable, g.probes.iter().map(|p| p.id.as_str()).collect())).collect();
        assert_eq!(
            got,
            [("frost", None, vec!["web", "dns"]), ("rime", None, vec!["smart"]), ("hoarfrost", Some(7.0), vec!["plex", "npm"])]
        );
        // Without tabs, the board still starts on All, not on a machine.
        let bare = Snapshot { tasks: s.tasks.clone(), peers: s.peers.clone(), ..Default::default() };
        assert_eq!(first_chip(&chips(&bare)), None);
    }

    #[test]
    fn the_monitors_are_picked_alone() {
        let p = |v: &[&str]| -> Vec<String> { v.iter().map(|s| s.to_string()).collect() };
        assert_eq!(pick(&p(&["Games"]), Some(MONITORS), true), p(&[MONITORS]));
        assert_eq!(pick(&p(&[MONITORS]), Some("Games"), true), p(&["Games"]));
        assert_eq!(pick(&p(&["Games"]), Some("desk"), true), p(&["Games", "desk"]));
        assert_eq!(pick(&p(&["Games", "desk"]), Some("desk"), true), p(&["Games"]));
        assert_eq!(pick(&p(&["Games"]), Some("desk"), false), p(&["desk"]));
        assert_eq!(pick(&p(&["Games"]), None, true), p(&[]));
        assert!(monitors_picked(&p(&[MONITORS])) && !monitors_picked(&p(&["Games"])));
    }

    #[test]
    fn columns_come_from_the_layout() {
        assert_eq!(columns([]), 1);
        assert_eq!(columns([0.0, 0.0, 0.4, 92.0, 92.0]), 3);
        assert_eq!(columns([5.0, 5.0]), 2);
    }

    #[test]
    fn the_selection_stays_on_the_grid() {
        use Move::*;
        // 3 columns: 0 1 2 / 3 4
        assert_eq!(step(None, 5, 3, Down), Some(0));
        assert_eq!(step(Some(1), 5, 3, Down), Some(4));
        assert_eq!(step(Some(2), 5, 3, Down), Some(4));
        assert_eq!(step(Some(4), 5, 3, Down), Some(4));
        assert_eq!(step(Some(4), 5, 3, Up), Some(1));
        assert_eq!(step(Some(1), 5, 3, Up), Some(1));
        assert_eq!(step(Some(0), 5, 3, Left), Some(0));
        assert_eq!(step(Some(4), 5, 3, Right), Some(4));
        assert_eq!(step(Some(9), 5, 3, Right), Some(0));
        assert_eq!(step(None, 0, 3, Right), None);
    }

    #[test]
    fn a_selection_out_of_sight_is_scrolled_to() {
        assert_eq!(reveal(0.0, 100.0, 40.0, 80.0), 0.0);
        assert_eq!(reveal(0.0, 100.0, 120.0, 160.0), 60.0);
        assert_eq!(reveal(200.0, 100.0, 120.0, 160.0), 120.0);
        assert_eq!(reveal(0.0, 100.0, 50.0, 400.0), 50.0);
    }
}
