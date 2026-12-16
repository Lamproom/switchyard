//! The grid both boards draw: which tiles, in what order, with which letters,
//! and how the selection moves over them.

use crate::model::{Phase, Snapshot, TabView, TaskView};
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

pub fn in_tab(t: &TaskView, tab: &TabView) -> bool {
    !t.shelf && (tab.tags.is_empty() || t.tags.iter().any(|g| tab.tags.contains(g)))
}

/// A tab's tiles: pinned ones in place, the rest by name, and passing execs
/// after them all so they take no other tile's letter.
pub fn tab_order(s: &Snapshot, tab: usize) -> Vec<&TaskView> {
    let tab = s.tabs.get(tab).or_else(|| s.tabs.first());
    let mut list: Vec<&TaskView> = s.tasks.iter().filter(|t| tab.is_none_or(|tab| in_tab(t, tab))).collect();
    list.sort_by_cached_key(|t| (is_exec(t), t.pin.is_none(), t.pin.unwrap_or(0), t.label.to_lowercase(), t.id.clone()));
    list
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

/// How many of these tasks are red.
pub fn failed<'a>(tasks: impl IntoIterator<Item = &'a TaskView>) -> usize {
    tasks.into_iter().filter(|t| t.phase == Phase::Failed).count()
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

/// The tab row: Overview, the configured tabs, History, Inspection when
/// configured, then Shelf (`tools`: how many tools it lists besides its
/// tasks). Overview counts what needs you, its failures in red.
pub fn tab_labels(s: &Snapshot, tools: usize, now: f64) -> Vec<TabLabel> {
    let needs = crate::overview::needs(s, now);
    let red = needs.iter().filter(|n| n.kind == crate::overview::NeedKind::Failed).count();
    let mut v = vec![TabLabel { name: "Overview".into(), count: needs.len(), failed: red }];
    v.extend(s.tabs.iter().map(|tab| {
        let of = || s.tasks.iter().filter(|t| in_tab(t, tab));
        TabLabel { name: tab.name.clone(), count: of().count(), failed: failed(of()) }
    }));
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
        let before: Vec<String> = ids(tab_order(&s, 0)).into_iter().map(String::from).collect();
        s.tasks.push(task("exec.app.make-test", None));
        let after = ids(tab_order(&s, 0));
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
        assert_eq!(l[1], TabLabel { name: "All".into(), count: 3, failed: 2 });
        assert_eq!(l[1].spoken(), "All, 3, 2 failed");
        assert_eq!((l[3].name.as_str(), l[3].count, l[3].failed), ("Shelf", 3, 1));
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
