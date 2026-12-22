#!/usr/bin/env python3
"""Writes docs/assets/hero.svg: the README's animated hero.

A 15 second loop on the suite's desk, the same Tuesday afternoon every
Lamproom hero shows, under the real waybar. Neovide is open on ledger-api
and the Switchyard signal is amber: storefront is building on the main
line with ledger-api and android queued behind it. A click springs the
board out of the signal, on its Overview: the main line's train and
timeline over the pinned tasks. storefront finishes and ledger-api takes
the line, then fails in tsc: the signal turns red, android takes the line,
and ledger-api waits under Needs you. A click on it opens its log on the
TypeScript error, which acknowledges the failure (the signal is amber
again, for android); the error is copied with its context and a click
outside closes the board.

The bar, the board's look and the desk come from dot-files' herokit
(docs/bar/herokit, beside this checkout; DOT_FILES=<dir> points elsewhere):
the bar is drawn from the real waybar config, the board's sizes and colors
from bar-anchor's look.css and palette.rs and from this repo's
crates/yard-board/src/style.css. The board below is built widget for
widget the way crates/yard-board builds it (board.rs, lineview.rs,
overviewview.rs, logview.rs), and its words are yard-core's (line.rs,
status.rs, keys.rs) for the main line the story gives it. dot-files'
desktop tour runs the part above the panel mark to show this board in
its own hero. Every task, number and time is made up.

Pure CSS animation inside the SVG, so GitHub plays it in an <img>. With
reduced motion it is a still of the board just after ledger-api fails.

    python3 docs/assets/hero.py
"""

import itertools
import math
import os
import sys
from dataclasses import dataclass, field, replace
from pathlib import Path

sys.dont_write_bytecode = True  # leave no __pycache__ in dot-files
if "herokit" not in sys.modules:  # dot-files' build.py has it loaded already
    sys.path[:0] = [p for p in [os.environ.get("HEROKIT") or os.path.expanduser("~/Sites/herokit"), os.path.join(os.environ.get("DOT_FILES", os.path.expanduser("~/Sites/dot-files")), "docs/bar")] if os.path.isdir(p)]
import herokit as kit  # noqa: E402
from herokit.ui import Widget, line_height, svg_text, text_width, wrap  # noqa: E402

# Clip ids for the timeline's hatched waits, numbered in drawing order so
# the picture comes out the same on every build.
_HATCHES = itertools.count()

APP = Path(__file__).resolve().parents[2]

# ---------------------------------------------------------------- the board
# crates/yard-board/src, widget for widget. The look is bar-anchor's with
# Switchyard's own stylesheet on top, as the board loads it.

LOOK = kit.Look(app_css=APP / "crates/yard-board/src/style.css")
BOARD_W = 640  # yard-core's BoardConfig: [board] width
SEARCH_W = 168  # the filter box, width_chars 13, as GTK measures it
TASKS = 13  # the demo's tasks (examples/demo), the Tasks tab's count
GB = 1024 ** 3

# Pinned tasks, by pin, and the letters the Overview gives them
# (yard-core's overview::pinned and HINTS).
PINNED = ["storefront", "ledger-api", "preview", "api-gateway", "docs-site", "migrations", "android", "load-test"]
HINTS = "asdfghjk"


class Text(kit.Label):
    """A label with GTK's width_chars: it never asks for less than that many
    characters, ellipsized or not."""

    def __init__(self, text, cls=(), *, chars=0, **kw):
        super().__init__(text, cls, **kw)
        self.chars = chars

    def _floor(self, ctx, path):
        return self.chars * text_width("0", self._font(ctx, path)[0])

    def content_nat(self, ctx, path):
        return max(super().content_nat(ctx, path), self._floor(ctx, path))

    def content_min(self, ctx, path):
        return max(super().content_min(ctx, path), self._floor(ctx, path))


class Blank(kit.Label):
    """An empty GTK label: no text, but still a line tall."""

    def __init__(self, cls=(), **kw):
        super().__init__("x", cls, **kw)

    def content_nat(self, ctx, path):
        return 0.0

    def draw_content(self, ctx, path, x, y, w, h):
        pass


class Entry(Widget):
    """`entry.search`: the filter box with its placeholder."""
    node = "entry"

    def __init__(self, placeholder, cls=(), *, width, **kw):
        super().__init__(cls, size=(width, -1), **kw)
        self.placeholder = placeholder

    def content_h(self, ctx, path, w):
        return math.ceil(line_height(ctx.look.style(*path).font_size))

    def draw_content(self, ctx, path, x, y, w, h):
        st = ctx.look.style(*path, "text", "placeholder")
        size = st.font_size
        base = y + h / 2 + size * 0.36
        ctx.out.append(svg_text(x, base, self.placeholder, size, st.color, st.bold))


class Flow(Widget):
    """A gtk::FlowBox of one-row-high children: as many to a line as fit at
    their natural width (up to `most`), the lines' columns sharing the width,
    each child in its `flowboxchild`."""
    node = "flowbox"

    def __init__(self, children, cls=(), *, most=6, column=6, row=6, **kw):
        super().__init__(cls, **kw)
        self.kids = [kit.HBox([c], 0, node="flowboxchild") for c in children]
        self.most, self.column, self.row = most, column, row

    def _lines(self, ctx, path, w):
        """How many to a line, and each column's width: the widest natural
        width in it, the rest of the line shared evenly."""
        nat = [k.nat_w(ctx, path) for k in self.kids]
        n = max(1, min(self.most, int((w + self.column) // (max(nat) + self.column))))
        cols = [max(nat[i::n]) for i in range(n)]
        extra = max(0.0, w - sum(cols) - self.column * (n - 1)) / n
        return [c + extra for c in cols], [self.kids[i:i + n] for i in range(0, len(self.kids), n)]

    def content_nat(self, ctx, path):
        kids = self.kids[:self.most]
        return sum(k.nat_w(ctx, path) for k in kids) + self.column * (len(kids) - 1)

    def content_min(self, ctx, path):
        return max(k.min_w(ctx, path) for k in self.kids)

    def content_h(self, ctx, path, w):
        cols, lines = self._lines(ctx, path, w)
        return sum(max(k.height(ctx, path, cw) for k, cw in zip(ln, cols)) for ln in lines) + self.row * (len(lines) - 1)

    def draw_content(self, ctx, path, x, y, w, h):
        cols, lines = self._lines(ctx, path, w)
        for ln in lines:
            lh = max(k.height(ctx, path, cw) for k, cw in zip(ln, cols))
            cx = x
            for k, cw in zip(ln, cols):
                k.draw(ctx, path, cx, y, cw, lh)
                cx += cw + self.column
            y += lh + self.row


# ---- the main line (yard-core's line.rs, for the story's moments)

@dataclass
class Job:
    """A heavy job, in seconds from the moment shown (the past is negative)."""
    id: str
    asked: float
    start: float | None = None  # None: still queued
    end: float | None = None  # None: still on the line
    outcome: str = "ok"
    usual: float | None = None  # its typical run
    step: str = ""  # "2/2 next build" while on the line


def clock(s: float) -> str:
    s = int(max(0.0, s))
    h, m, s = s // 3600, (s // 60) % 60, s % 60
    return f"{h}:{m:02}:{s:02}" if h else f"{m}:{s:02}"


def approx(s: float) -> str:
    s = math.floor(max(0.0, s) + 0.5)  # Rust's round: halves away from zero
    if s < 60:
        return f"{s}s"
    if s < 3600:
        return f"{math.floor(s / 60 + 0.5)}m"
    return f"{s // 3600}h{(s // 60) % 60:02}"


def ago(s: float) -> str:
    return "just now" if s < 45 else f"{max(1, math.floor(s / 60 + 0.5))}m ago"


def human(b: float) -> str:
    v = b / GB
    return (f"{v:.0f} GB" if v >= 10 else f"{v:.1f} GB") if v >= 1 else f"{b / 1024 ** 2:.0f} MB"


@dataclass
class Car:
    id: str
    place: int | None  # None: on the line now
    waited: float
    running: float | None
    usual: float | None
    step: str = ""

    def subtitle(self) -> str:
        return f"#{self.place}" if self.place else self.step

    def meta(self) -> tuple[str, str]:
        usual = f"~{approx(self.usual)}" if self.usual else "~?"
        return (clock(self.running), usual) if self.running is not None else (f"waited {clock(self.waited)}", usual)

    def progress(self) -> float | None:
        if self.running is None or not self.usual:
            return None
        return max(0.0, min(1.0, self.running / max(1.0, self.usual)))


@dataclass
class Row:
    label: str
    asked: float
    start: float
    end: float
    kind: str  # ok, failed, running, next

    def waited(self) -> float:
        return max(0.0, min(self.start, 0.0) - self.asked)


@dataclass
class Line:
    """line::plan for the jobs: the train's cars, the timeline's rows, the
    headline and the stats, word for word."""
    jobs: list
    mem: float = 0.0  # the job on the line's memory
    cap: float = 12 * GB  # [mainline] mem
    cars: list = field(default_factory=list)
    rows: list = field(default_factory=list)

    def __post_init__(self):
        free, current, queue, past = None, [], [], []
        for j in self.jobs:
            if j.start is None:
                queue.append(j)
            elif j.end is None:
                current.append(j)
            else:
                past.append(j)
        live = []
        for j in current:
            left = max((j.usual or 300.0) + j.start, 10.0)
            free = left if free is None else min(free, left)
            self.cars.append(Car(j.id, None, j.start - j.asked, -j.start, j.usual, j.step))
            live.append(Row(j.id, j.asked, j.start, left, "running"))
        ends = max((r.end for r in live), default=0.0)
        free = free or 0.0
        for i, j in enumerate(queue):
            self.cars.append(Car(j.id, i + 1, -j.asked, None, j.usual))
            ln = j.usual or 300.0
            live.append(Row(j.id, j.asked, free, free + ln, "next"))
            free += ln
        free = ends if not queue else max(free, ends)
        self.clears_in = free if live else 0.0
        self.runs = len(past)
        self.last_ended = min((-j.end for j in past), default=None)
        waits = [j.start - j.asked for j in past] + [r.waited() for r in live]
        self.waited = sum(waits)
        self.worst = max(waits, default=0.0)
        self.rows = [Row(j.id, j.asked, j.start, j.end, j.outcome) for j in past] + live

    def idle(self) -> bool:
        return not self.cars

    def waiting(self) -> int:
        return sum(1 for c in self.cars if c.place)

    def _waits(self) -> str:
        return "no waits" if self.waited < 1 else f"waited {approx(self.waited)}"

    def summary(self) -> str:
        parts = [f"{self.waiting()} waiting"] if self.waiting() else []
        if self.clears_in > 0:
            parts.append(f"clears in ~{approx(self.clears_in)}")
        return " \u00b7 ".join(parts)

    def idle_summary(self) -> str:
        parts = [f"last run {ago(self.last_ended)}"] if self.last_ended is not None else []
        parts.append(f"{self.runs} {'run' if self.runs == 1 else 'runs'} this hour")
        return " \u00b7 ".join(parts + [self._waits()])

    def stats(self) -> str:
        parts = [f"{self._waits()} this hour"]
        if self.worst >= 1:
            parts.append(f"worst {clock(self.worst)}")
        if self.clears_in > 0:
            parts.append(f"clears in ~{approx(self.clears_in)}")
        return " \u00b7 ".join(parts)

    def head(self) -> tuple[str, float | None, str]:
        """lineview.rs: the title, the gauge (None: hidden) and the text."""
        if self.idle():
            return "Main line idle", None, self.idle_summary()
        join = (lambda a: f"{a} \u00b7 {self.summary()}" if self.summary() else a)
        return "Main line", self.mem / self.cap, join(f"{human(self.mem)} of {human(self.cap)}")

    def span(self) -> tuple[float, float]:
        a = max(min([0.0] + [min(r.asked, r.start) for r in self.rows]), -3600.0)
        b = max([0.0] + [r.end for r in self.rows])
        pad = max((b - a) * 0.02, 5.0)
        return a - pad, max(b, 60.0) + pad

    def ticks(self) -> list[tuple[float, str]]:
        a, b = self.span()
        step = next((s for s in (60, 120, 300, 600, 900, 1200, 1800, 3600, 7200) if (b - a) / s <= 7), 14400)
        out, t = [], math.ceil(a / step) * step
        while t <= b:
            out.append((t, "now" if abs(t) < 0.5 else f"-{approx(-t)}" if t < 0 else f"+{approx(t)}"))
            t += step
        return out


ROW_H, AXIS_H, LABEL_W, RIGHT_PAD = 16.0, 16.0, 230.0, 44.0
LEGEND = "hatched: waiting   solid: ran   dashed: projected   ?: no clean run yet, 5m guessed"


class Chart(Widget):
    """lineview.rs's draw_chart: the last hour of heavy runs, a row each,
    the queue projected past now (a DrawingArea drawn with cairo)."""
    node = "drawingarea"

    def __init__(self, line: Line, **kw):
        super().__init__(size=(-1, AXIS_H + len(line.rows) * ROW_H + 4), hexpand=True, **kw)
        self.line = line

    def draw_content(self, ctx, path, x0, y0, w, h):
        L, out, tok = self.line, ctx.out, LOOK.token
        a, b = L.span()
        plot = max(w - LABEL_W - RIGHT_PAD, 40.0)
        X = (lambda t: x0 + LABEL_W + (min(max(t, a), b) - a) / (b - a) * plot)
        bottom = y0 + AXIS_H + len(L.rows) * ROW_H
        for t, label in L.ticks():
            tx = round(X(t)) + 0.5
            if t != 0:
                out.append(f'<path d="M{tx:.1f},{y0 + AXIS_H - 2:.1f} V{bottom:.1f}" '
                           f'{tok("bright").with_alpha(0.06).paint("stroke")} stroke-width="1"/>')
            c = tok("caution") if t == 0 else tok("dim")
            out.append(svg_text(tx - text_width(label, 10.5) / 2, y0 + AXIS_H - 5, label, 10.5, c))
        for i, r in enumerate(L.rows):
            mid = y0 + AXIS_H + i * ROW_H + ROW_H / 2
            label = r.label if len(r.label) <= 32 else r.label[:31] + "\u2026"
            c = tok("dim") if r.kind == "next" else tok("fg")
            out.append(svg_text(x0 + LABEL_W - 10 - text_width(label, 10.5), mid + 3.5, label, 10.5, c))
            w0, w1 = X(r.asked), X(min(r.start, 0.0))
            if r.waited() >= 1 and w1 - w0 >= 1:
                top = mid - 3.5
                out.append(f'<rect x="{w0:.1f}" y="{top:.1f}" width="{w1 - w0:.1f}" height="7" '
                           f'{tok("caution").with_alpha(0.12).paint()}/>')
                hatch = " ".join(f"M{sx:.1f},{top + 7:.1f} l7,-7" for sx in _range(w0 - 7, w1, 4))
                cid = f"sy-hatch-{next(_HATCHES)}"
                out.append(f'<clipPath id="{cid}"><rect x="{w0:.1f}" y="{top:.1f}" width="{w1 - w0:.1f}" height="7"/>'
                           f'</clipPath><path d="{hatch}" clip-path="url(#{cid})" '
                           f'{tok("caution").with_alpha(0.45).paint("stroke")} stroke-width="1"/>')
            top = mid - 5
            r0, r1 = X(r.start), max(X(r.end), X(r.start) + 2)

            def solid(color, s0, s1):
                out.append(f'<rect x="{s0:.1f}" y="{top:.1f}" width="{max(s1 - s0, 2):.1f}" height="10" rx="2" '
                           f'{tok(color).paint()}/>')

            def dashed(color, s0, s1):
                out.append(f'<rect x="{s0 + 0.5:.1f}" y="{top + 0.5:.1f}" width="{max(s1 - s0 - 1, 2):.1f}" height="9" '
                           f'rx="2" fill="none" {tok(color).with_alpha(0.9).paint("stroke")} stroke-width="1" '
                           f'stroke-dasharray="3 2"/>')

            if r.kind == "ok":
                solid("go", r0, r1)
            elif r.kind == "failed":
                solid("stop", r0, r1)
            elif r.kind == "running":
                solid("caution", r0, X(0))
                dashed("caution", X(0), r1)
            else:
                dashed("frost", r0, r1)
        nx = round(X(0)) + 0.5
        out.append(f'<path d="M{nx:.1f},{y0 + AXIS_H - 2:.1f} V{bottom:.1f}" '
                   f'{tok("caution").with_alpha(0.9).paint("stroke")} stroke-width="1"/>')


def _range(a, b, step):
    while a < b:
        yield a
        a += step


def car(c: Car) -> kit.Box:
    """LineView::car_widget. The car stretches with its row, as GTK passes
    its meta label's hexpand up."""
    left, right = c.meta()
    sub = kit.Label(c.subtitle(), "dim car-sub", ellipsize=True, max_chars=22) if c.subtitle() else Blank("dim car-sub")
    kids = [kit.Label(c.id, "car-what", ellipsize=True, max_chars=20), sub,
            kit.HBox([kit.Label(left, "waited", hexpand=True), kit.Label(right, "dim")], 8, "car-meta")]
    if c.progress() is not None:
        bar = kit.Meter(c.progress(), status="caution")
        bar.cls.append("car-bar")
        kids.append(bar)
    return kit.VBox(kids, 1, ["car"] + ([] if c.place else ["engine"]), hexpand=True, spot=f"car:{c.id}")


def mainline(L: Line, full: bool) -> kit.Box:
    """LineView: the head, the train, and on the Overview (full) the
    timeline under it; elsewhere a Train/Timeline switch, on Train."""
    title, gauge, text = L.head()
    head = [kit.lamp("idle" if L.idle() else "caution"), Text(title, chars=14, ellipsize=True, hexpand=True)]
    if gauge is not None:
        head.append(kit.Meter(gauge, status="caution", width=90))
    head.append(kit.Label(text, "dim", ellipsize=True))
    if not full:
        head.append(kit.HBox([kit.Button("Train", "active"), kit.Button("Timeline")], 0, "seg", valign="center"))
    kids = [kit.HBox(head, 9)]
    if not L.idle():
        train = []
        for i, c in enumerate(L.cars):
            if i:
                train.append(kit.HBox([], 0, "coupler", valign="center"))
            train.append(car(c))
        kids.append(kit.HBox(train, 0))
    if full and L.rows:
        kids.append(kit.VBox([kit.Label(L.stats(), "dim line-stats"), Chart(L),
                              kit.Label(LEGEND, "dim line-legend")], 4))
    return kit.VBox(kids, 8, ["strip", "mainline", "idle" if L.idle() else "caution"])


# ---- the board's moments

@dataclass(frozen=True)
class Moment:
    """What the board shows: the main line, each pinned task's lamp, a red
    task waiting on you, and the log page (with the toast a copy leaves)."""
    line: Line
    lamps: dict
    failed: str = ""  # a red task under Needs you
    log: bool = False
    toast: str = ""


def lamps(**over) -> dict:
    out = {t: "idle" for t in PINNED}
    out.update({"api-gateway": "frost"}, **{k.replace("_", "-"): v for k, v in over.items()})
    return out


# The story's heavy jobs. load-test ran 40 minutes ago; storefront is on
# the line with ledger-api and android queued behind it.
LOAD = Job("load-test", -2580, -2580, -2210)
EARLY = Job("storefront", -1490, -1460, -1330)
STORE, LEDGER, DROID = 130.0, 90.0, 185.0  # their usual times


def line_at(phase: str) -> Line:
    past = [LOAD, EARLY]
    if phase == "build":  # storefront building, ledger-api and android queued
        return Line(past + [Job("storefront", -112, -112, usual=STORE, step="2/2 next build"),
                            Job("ledger-api", -80, usual=LEDGER), Job("android", -41, usual=DROID)], mem=5.8 * GB)
    if phase == "tsc":  # storefront done, ledger-api on the line
        return Line(past + [Job("storefront", -132, -132, -4), Job("ledger-api", -100, -4, usual=LEDGER, step="1/2 tsc"),
                            Job("android", -61, usual=DROID)], mem=0.9 * GB)
    if phase == "held":  # the tour's: android waits for storefront's memory
        return Line(past + [Job("storefront", -112, -112, usual=STORE, step="2/2 next build"),
                            Job("android", -41, usual=DROID)], mem=10.4 * GB)
    if phase == "done":  # the tour's: storefront done, android on the line
        return Line(past + [Job("storefront", -132, -132, -4), Job("android", -61, -4, usual=DROID)], mem=1.6 * GB)
    # ledger-api failed in tsc and android took the line
    return Line(past + [Job("storefront", -153, -153, -25), Job("ledger-api", -121, -25, -3, "failed"),
                        Job("android", -82, -2, usual=DROID)], mem=2.1 * GB)


BUILD = Moment(line_at("build"), lamps(storefront="caution", ledger_api="caution", android="caution"))
TSC = Moment(line_at("tsc"), lamps(storefront="frost", ledger_api="caution", android="caution"))
FAILED = Moment(line_at("failed"), lamps(storefront="frost", ledger_api="stop", android="caution"), failed="ledger-api")
LOG = Moment(line_at("failed"), lamps(storefront="frost", android="caution"), log=True)
COPIED = replace(LOG, toast="Copied the error with context")

LOG_PATH = "/home/nate/.local/state/switchyard/logs/ledger-api.log"
ERROR = "src/billing/invoice.ts(212,17): error TS2339: Property 'minimumCharge' does not exist on type 'Plan'."
# The log as the demo's fake tsc writes it; (line, tag) as logview.rs tags it.
LOG_LINES = [
    ("===== switchyard \u00b7 ledger-api \u00b7 2026-11-10 14:31:07 =====", "mark"),
    ("===== step 1/2: tsc =====", "mark"),
    ("  Resolving dependencies...", ""),
    ("  Dependencies are up to date.", ""),
    ("  Compiling unit 4 of 8", ""),
    ("  Compiling unit 8 of 8", ""),
    (ERROR, "err"),
    ("", ""),
    ("Found 1 error in src/billing/invoice.ts:212", ""),
    ("===== exit 1 \u00b7 step 1 of 2 \u00b7 stopped =====", "bad"),
]


class LogText(Widget):
    """`textview.log` in its well: monospace, wrapped at words, the error
    paragraph on a red ground (logview.rs's tags)."""
    node = "textview"
    MARGIN = (8, 10, 8, 10)  # set_top/right/bottom/left_margin

    def __init__(self, lines, **kw):
        super().__init__("log", **kw)
        self.lines = lines

    def draw_content(self, ctx, path, x, y, w, h):
        st = ctx.look.style(*path)
        size, lh = st.font_size, line_height(st.font_size)
        t, r, _, l = self.MARGIN
        tx, room, cy = x + l, w - l - r, y + t
        well, stop, bright = LOOK.token("well"), LOOK.token("stop"), LOOK.token("bright")
        for text, tag in self.lines:
            # An SVG <text> drops leading spaces: indent the line by them.
            body = text.lstrip(" ")
            indent = text_width(text[:len(text) - len(body)], size)
            rows = wrap(body, size, room - indent) if body else [""]
            if tag == "err":
                ctx.out.append(f'<rect x="{tx:.1f}" y="{cy:.1f}" width="{room:.1f}" height="{lh * len(rows):.1f}" '
                               f'{well.mix(stop, 0.25).paint()}/>')
            color = {"err": stop.mix(bright, 0.7), "mark": LOOK.token("frost"), "bad": stop}.get(tag, st.color)
            for row in rows:
                if row:
                    ctx.out.append(svg_text(tx + indent, cy + size * 0.95, row, size, color))
                cy += lh


def overview(m: Moment) -> kit.Box:
    """OverviewView: what needs you, then the pinned tasks (nothing is
    scheduled in this story, so Coming up is hidden and Pinned has the
    width)."""
    body = []
    if m.failed:
        need = kit.HBox([
            kit.Label("\u2715", "need-mark stop", valign="center"),
            kit.VBox([kit.Label(m.failed, "need-what", ellipsize=True),
                      kit.Label("failed just now \u00b7 TS2339", "dim need-why", ellipsize=True)], 1, hexpand=True),
            kit.Label("log", "dim need-act", valign="center"),
        ], 10, "need stop", spot="need:0")
        body.append(kit.VBox([kit.section("NEEDS YOU"), kit.VBox([need], 4)], 6))
    pins = [kit.HBox([kit.hint(HINTS[i]), kit.Label(t, ellipsize=True, max_chars=18), kit.lamp(m.lamps[t])], 6, "pin", hexpand=True,
                     spot=f"pin:{t}") for i, t in enumerate(PINNED)]
    body.append(kit.HBox([kit.VBox([kit.section("PINNED"), Flow(pins, most=6)], 6, hexpand=True)], 16))
    return kit.VBox(body, 14, "overview")


def log_page(m: Moment) -> kit.Box:
    """LogView: the head, the log in its well, the actions (Acknowledge only
    while the task is still red; opening the log acknowledged it)."""
    head = kit.HBox([kit.lamp("idle"), kit.Label("ledger-api", "name"),
                     kit.Label("exit 1 in step 1 of 2", "stop", ellipsize=True, hexpand=True)], 8, "loghead")
    well = kit.VBox([LogText(LOG_LINES, hexpand=True)], 0, "well", size=(-1, 302))
    acts = [("y  copy error", "danger", "copy"), ("e  open :212", "", "open"), ("r  run again", "", "run"),
            ("f  follow", "", "follow"), ("esc  back", "", "back")]
    buttons = [kit.HBox([kit.Button(t, c, spot=f"log:{s}")], 0, node="flowboxchild") for t, c, s in acts]
    return kit.VBox([head, well, kit.HBox(buttons, 6, "actions", halign="start")], 8)


def panel(m: Moment) -> kit.Drawn:
    """Board::new's body: the tabs and the filter, the main line, the page,
    the footer."""
    red = bool(m.failed)
    tabs = kit.tabs([("Overview", 1 if red else None, red), ("Tasks", TASKS, red), "History", "Shelf"],
                    "Tasks" if m.log else "Overview", scroll=True)
    tabs.hexpand = True
    header = kit.HBox([tabs, Entry("/  to filter", "search", width=SEARCH_W)], 8)
    if m.log:
        foot = kit.footer(toast=m.toast) if m.toast else kit.footer([("", LOG_PATH), ("t", "tail in a terminal")])
        body = [header, mainline(m.line, False), log_page(m), foot]
    else:
        body = [header, mainline(m.line, True), overview(m),
                kit.footer([("a-z", "run pinned"), ("shift", "variants"), ("/", "filter"), ("tab", "next"),
                            ("esc", "close")])]
    return kit.Panel(LOOK, "switchyard", BOARD_W, [kit.VBox(body, 10)]).draw()


# dot-files' desktop tour (docs/bar/apps.py): "build", "held" (android
# queued behind storefront, which holds most of the line's memory) and
# "done" (storefront finished, android on the line).
TOUR = {
    "build": BUILD,
    "held": Moment(line_at("held"), lamps(storefront="caution", android="caution")),
    "done": Moment(line_at("done"), lamps(storefront="frost", android="caution")),
}


def tour(story: str) -> kit.Drawn:
    return panel(TOUR[story])


# Each look by name, for `preview.py --panel switchyard build` in dot-files.
PANELS = {
    "build": lambda: panel(BUILD),
    "tsc": lambda: panel(TSC),
    "failed": lambda: panel(FAILED),
    "log": lambda: panel(LOG),
    "copied": lambda: panel(COPIED),
    "held": lambda: tour("held"),
    "done": lambda: tour("done"),
}


# ---- end of the panel ----
# dot-files' bar hero (docs/bar/apps.py) runs everything above this line
# to draw the board in its own tour, so keep the board's code above it and
# the story below it.

from svgkit import DIM, FG, STOP, Svg, at, visible_points  # noqa: E402

T = 15.0  # loop seconds
CLICK_SIG, OPEN = 1.0, 1.08
TSC_AT = 3.6  # storefront finishes, ledger-api takes the line
FAIL = 5.4  # ledger-api fails in tsc, android takes the line
CLICK_NEED = 7.4  # its log opens, which acknowledges it
CLICK_COPY = 9.6
CLICK_OUT = 12.0
RESET = 14.4
STILL = 6.4  # reduced motion: the board just after ledger-api failed

# The README's alt text says the same.
ALT = (
    "A dark desktop under a floating Gantry bar of frosted pills, with Neovide open on ledger-api's invoice.ts. "
    "Switchyard's 3-aspect signal is amber with step bars: storefront is building on the main line. A click springs the board out "
    "of it on its Overview tab: the main line with storefront on it and ledger-api and android queued behind, "
    "their train of cars over an hour's timeline, then the pinned tasks with their letters. storefront "
    "finishes and ledger-api takes the line, then fails in tsc: the signal turns red, the editor underlines "
    "minimumCharge on line 212, android takes the line, and ledger-api waits under Needs you. A click on it "
    "opens its log on the TypeScript error, which acknowledges the failure: the signal is amber again, for "
    "android. The error is copied with its context and a click outside closes the board."
)

hero = kit.Hero(T, STILL, ALT, changes={
    # The bar names the focused window: Neovide on ledger-api.
    "hyprland/window": [(0.0, "ledger-api")],
    "custom/switchyard": [(0.0, "building"), (FAIL, "failed"), (CLICK_NEED + 0.1, "building")],
})
# The camera: the editor, the board above the lamps, a faithful crop of the
# 1920x1080 desk.
VIEW = kit.View(290, 1080 - 1172 * kit.CANVAS_H / kit.CANVAS_W, 1172)
hero.view(VIEW)

# Neovide on the file the failure points into.
EX, EY, EW, EH = 322, 486, 540, 470
hero.window(EX, EY, EW, EH, "neovide \u00b7 ~/Sites/ledger-api")
svg: Svg = hero.svg
CODE = [
    ("203", "export interface Invoice {"),
    ("204", "  lines: Line[];"),
    ("205", "  trial: boolean;"),
    ("206", "}"),
    ("207", ""),
    ("208", "export function chargeFor(invoice: Invoice, plan: Plan) {"),
    ("209", "  const subtotal = sumLines(invoice.lines);"),
    ("210", "  if (invoice.trial) return 0;"),
    ("211", "  if (subtotal < 500) {"),
    ("212", "    return plan.minimumCharge;"),
    ("213", "  }"),
    ("214", "  return subtotal;"),
    ("215", "}"),
]
LINE_H = 24
svg.text(EX + 22, EY + 64, "src/billing/invoice.ts", 13, DIM)
for i, (n, code) in enumerate(CODE):
    y = EY + 98 + i * LINE_H
    svg.text(EX + 22, y, n, 13, "#4c566a")
    svg.text(EX + 64 + text_width(code[:len(code) - len(code.lstrip())], 13), y, code.lstrip(), 13,
             FG if n == "212" else "#9aa5b4")
# The squiggle under minimumCharge (212,17), once tsc has said so.
sx = EX + 64 + text_width("    return plan.", 13)
sy = EY + 98 + 9 * LINE_H + 5
squiggle = " ".join("q1.6,-3 3.25,0 t3.25,0" for _ in range(math.ceil(text_width("minimumCharge", 13) / 6.5)))
name = svg.keyframes("opacity", visible_points([(FAIL + 0.2, RESET)], fade=0.1, loop=T))
svg.add(f'<g class="a" style="animation-name:{name}" opacity="{1 if at([(FAIL + 0.2, RESET)], STILL) else 0}">'
        f'<path d="M{sx:.1f},{sy} {squiggle}" fill="none" stroke="{STOP}" stroke-width="1.4"/></g>')
# The status line.
svg.text(EX + 22, EY + EH - 22, "NORMAL   main   invoice.ts", 12, DIM)
svg.text(EX + EW - 22, EY + EH - 22, "212:17", 12, DIM, anchor="end")

# The board: open on the Overview, the log after the click.
build, tsc, failed, log, copied = (panel(m) for m in (BUILD, TSC, FAILED, LOG, COPIED))
board = hero.panel("custom/switchyard", [(0.0, build), (TSC_AT, tsc), (FAIL, failed), (CLICK_NEED + 0.1, log),
                                         (CLICK_COPY + 0.1, copied)], OPEN, CLICK_OUT + 0.05)
hero.click(CLICK_SIG, "custom/switchyard")
hero.click(CLICK_NEED, board.point("need:0", CLICK_NEED))
hero.click(CLICK_COPY, board.point("log:copy", CLICK_COPY))
hero.press(board, "log:copy", CLICK_COPY)
hero.click(CLICK_OUT, (EX + 120, EY - 40))
hero.rest = hero.to_canvas((EX + 300, EY + EH - 60), 0)

out = hero.render()
Path(__file__).with_name("hero.svg").write_text(out, encoding="utf-8")
print(f"wrote hero.svg ({len(out) // 1024} KB); board {BOARD_W}x{build.h:.0f}/{failed.h:.0f}/{log.h:.0f} "
      f"at x {board.x:.0f}")
