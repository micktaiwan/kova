//! Frame counters: how long a window tick and a frame take, how many frames
//! are presented or skipped and why, how many panes are rebuilt and how many
//! vertex bytes reach the GPU. Process-wide atomics, summed over every window,
//! read by the IPC command `frame-stats` (see `docs/ipc.md`).
//!
//! The counters exist to turn the "read" tags of the display review
//! (`notes/render-perf-review-2026-11-28.md`) into numbers: they cost a few
//! relaxed atomic adds per tick, nothing when nobody reads them.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use super::frame_decision::FrameCause;

/// Running sum, count and maximum of a duration, in nanoseconds.
struct Timing {
    count: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
}

impl Timing {
    const fn new() -> Self {
        Timing { count: AtomicU64::new(0), total_ns: AtomicU64::new(0), max_ns: AtomicU64::new(0) }
    }

    fn record(&self, ns: u64) {
        self.count.fetch_add(1, Relaxed);
        self.total_ns.fetch_add(ns, Relaxed);
        self.max_ns.fetch_max(ns, Relaxed);
    }

    fn reset(&self) {
        self.count.store(0, Relaxed);
        self.total_ns.store(0, Relaxed);
        self.max_ns.store(0, Relaxed);
    }

    fn json(&self) -> serde_json::Value {
        let count = self.count.load(Relaxed);
        let total = self.total_ns.load(Relaxed);
        let us = |ns: u64| (ns as f64 / 1000.0 * 10.0).round() / 10.0;
        serde_json::json!({
            "count": count,
            "mean_us": if count == 0 { 0.0 } else { us(total / count) },
            "max_us": us(self.max_ns.load(Relaxed)),
            "total_ms": (total as f64 / 1e6 * 10.0).round() / 10.0,
        })
    }
}

struct Stats {
    tick: Timing,
    /// `render_panes` calls that presented a frame.
    render_drawn: Timing,
    /// `render_panes` calls that decided not to draw.
    render_skipped: Timing,
    frames_presented: AtomicU64,
    frames_skipped: AtomicU64,
    /// A frame was due but no drawable (or command buffer) came.
    frames_dropped: AtomicU64,
    causes: [AtomicU64; FrameCause::COUNT],
    panes_rebuilt: AtomicU64,
    panes_reused: AtomicU64,
    /// Vertex bytes written into GPU buffers for panes (rebuilds only once
    /// each pane owns its buffer).
    pane_bytes: AtomicU64,
    /// Vertex bytes written for the bars and overlays.
    overlay_bytes: AtomicU64,
}

#[allow(clippy::declare_interior_mutable_const)]
const ZERO: AtomicU64 = AtomicU64::new(0);

static STATS: Stats = Stats {
    tick: Timing::new(),
    render_drawn: Timing::new(),
    render_skipped: Timing::new(),
    frames_presented: AtomicU64::new(0),
    frames_skipped: AtomicU64::new(0),
    frames_dropped: AtomicU64::new(0),
    causes: [ZERO; FrameCause::COUNT],
    panes_rebuilt: AtomicU64::new(0),
    panes_reused: AtomicU64::new(0),
    pane_bytes: AtomicU64::new(0),
    overlay_bytes: AtomicU64::new(0),
};

/// When the counters were last reset (process start until the first reset).
static SINCE: Mutex<Option<Instant>> = Mutex::new(None);

fn since() -> Instant {
    *SINCE.lock().unwrap().get_or_insert_with(Instant::now)
}

/// Make sure the reset instant exists: called once at startup so the window
/// the counters cover starts with the app, not with the first read.
pub fn start() {
    since();
}

/// A measured call: the monotonic start (which stops while the Mac sleeps)
/// and the wall-clock start (which does not). Comparing the two tells a
/// main-thread stall from a sleep that fell inside the call.
#[derive(Clone, Copy)]
pub struct Span {
    started: Instant,
    wall: SystemTime,
}

impl Span {
    pub fn start() -> Self {
        Span { started: Instant::now(), wall: SystemTime::now() }
    }

    fn end(self) -> (u64, u64, SystemTime) {
        let now = SystemTime::now();
        let ns = self.started.elapsed().as_nanos() as u64;
        let wall_ns = now.duration_since(self.wall).map(|d| d.as_nanos() as u64).unwrap_or(0);
        (ns, wall_ns, now)
    }
}

/// A call at or above this duration (monotonic or wall clock) is kept, with
/// its time, in the `spikes` list.
const SPIKE_NS: u64 = 1_000_000_000;
/// How many spikes the list keeps, the oldest dropped first.
const SPIKES_KEPT: usize = 32;

struct Spike {
    kind: &'static str,
    cause: Option<FrameCause>,
    /// Wall-clock end of the call, seconds since the epoch.
    at: SystemTime,
    ns: u64,
    wall_ns: u64,
    /// For a tick, its steps that took a noticeable share, slowest first.
    phases: Vec<(&'static str, u64)>,
}

static SPIKES: Mutex<VecDeque<Spike>> = Mutex::new(VecDeque::new());

fn is_spike(ns: u64, wall_ns: u64) -> bool {
    ns >= SPIKE_NS || wall_ns >= SPIKE_NS
}

fn push_spike(list: &mut VecDeque<Spike>, spike: Spike) {
    if list.len() == SPIKES_KEPT {
        list.pop_front();
    }
    list.push_back(spike);
}

fn note_spike(
    kind: &'static str,
    cause: Option<FrameCause>,
    ns: u64,
    wall_ns: u64,
    at: SystemTime,
    phases: impl FnOnce() -> Vec<(&'static str, u64)>,
) {
    if is_spike(ns, wall_ns) {
        let phases = phases();
        let mut list = SPIKES.lock().unwrap();
        push_spike(&mut list, Spike { kind, cause, at, ns, wall_ns, phases });
    }
}

/// The steps of the tick running on this thread: each `phase` call closes
/// the step that ran since the previous mark and names it.
struct PhaseClock {
    last: Instant,
    steps: Vec<(&'static str, u64)>,
}

thread_local! {
    static PHASES: RefCell<PhaseClock> =
        RefCell::new(PhaseClock { last: Instant::now(), steps: Vec::with_capacity(32) });
}

/// Start timing the steps of a tick.
pub fn phase_begin() {
    PHASES.with(|p| {
        let mut p = p.borrow_mut();
        p.last = Instant::now();
        p.steps.clear();
    });
}

/// Close the step that ran since the last mark, under `name`. Costs one
/// `Instant::now` and a push into a reused vector.
pub fn phase(name: &'static str) {
    PHASES.with(|p| {
        let mut p = p.borrow_mut();
        let now = Instant::now();
        let ns = now.duration_since(p.last).as_nanos() as u64;
        p.last = now;
        p.steps.push((name, ns));
    });
}

/// A step at or above this share of a spike is named in it.
const PHASE_NS: u64 = 50_000_000;
const PHASES_KEPT: usize = 5;

/// The steps worth naming in a spike: each one of 50 ms or more, slowest
/// first, at most five. A step that ran several times is summed.
fn slow_phases(steps: &[(&'static str, u64)]) -> Vec<(&'static str, u64)> {
    let mut summed: Vec<(&'static str, u64)> = Vec::new();
    for &(name, ns) in steps {
        match summed.iter_mut().find(|(n, _)| *n == name) {
            Some(slot) => slot.1 += ns,
            None => summed.push((name, ns)),
        }
    }
    summed.retain(|&(_, ns)| ns >= PHASE_NS);
    summed.sort_by(|a, b| b.1.cmp(&a.1));
    summed.truncate(PHASES_KEPT);
    summed
}

/// Local time as `YYYY-MM-DD HH:MM:SS`.
fn local_time(t: SystemTime) -> String {
    let secs = t.duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0) as libc::time_t;
    // SAFETY: localtime_r writes into the zeroed `tm` we own.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return secs.to_string();
    }
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

fn spike_json(s: &Spike) -> serde_json::Value {
    let ms = |ns: u64| (ns as f64 / 1e6).round();
    serde_json::json!({
        "kind": s.kind,
        "cause": s.cause.map(|c| c.name()),
        "at": local_time(s.at),
        "ms": ms(s.ns),
        "wall_ms": ms(s.wall_ns),
        // The wall clock ran well past the monotonic one: the Mac slept
        // during the call, it was not the main thread working.
        "slept": s.wall_ns > s.ns.saturating_add(SPIKE_NS),
        "phases": s.phases.iter().map(|&(name, ns)| serde_json::json!({ "step": name, "ms": ms(ns) })).collect::<Vec<_>>(),
    })
}

pub fn record_tick(span: Span) {
    let (ns, wall_ns, at) = span.end();
    STATS.tick.record(ns);
    note_spike("tick", None, ns, wall_ns, at, || {
        // What ran after the last mark (an early return, the frame request
        // cleanup) is the tail.
        phase("tail");
        PHASES.with(|p| slow_phases(&p.borrow().steps))
    });
}

/// One `render_panes` call: `cause` is why it drew, `None` when it skipped.
pub fn record_render(cause: Option<FrameCause>, span: Span) {
    let (ns, wall_ns, at) = span.end();
    note_spike("render", cause, ns, wall_ns, at, Vec::new);
    match cause {
        Some(c) => {
            STATS.render_drawn.record(ns);
            STATS.causes[c as usize].fetch_add(1, Relaxed);
        }
        None => {
            STATS.render_skipped.record(ns);
            STATS.frames_skipped.fetch_add(1, Relaxed);
        }
    }
}

pub fn record_presented() {
    STATS.frames_presented.fetch_add(1, Relaxed);
}

pub fn record_dropped() {
    STATS.frames_dropped.fetch_add(1, Relaxed);
}

pub fn record_pane(rebuilt: bool) {
    if rebuilt {
        STATS.panes_rebuilt.fetch_add(1, Relaxed);
    } else {
        STATS.panes_reused.fetch_add(1, Relaxed);
    }
}

pub fn record_bytes(pane: u64, overlay: u64) {
    STATS.pane_bytes.fetch_add(pane, Relaxed);
    STATS.overlay_bytes.fetch_add(overlay, Relaxed);
}

/// Snapshot of every counter as JSON; `reset` zeroes them afterwards and
/// starts a new window.
pub fn snapshot(reset: bool) -> serde_json::Value {
    let elapsed = since().elapsed().as_secs_f64();
    let presented = STATS.frames_presented.load(Relaxed);
    let causes: serde_json::Map<String, serde_json::Value> = FrameCause::ALL
        .iter()
        .map(|c| (c.name().to_string(), STATS.causes[*c as usize].load(Relaxed).into()))
        .collect();
    let v = serde_json::json!({
        "seconds": (elapsed * 10.0).round() / 10.0,
        "tick": STATS.tick.json(),
        "render_drawn": STATS.render_drawn.json(),
        "render_skipped": STATS.render_skipped.json(),
        "frames_presented": presented,
        "frames_skipped": STATS.frames_skipped.load(Relaxed),
        "frames_dropped": STATS.frames_dropped.load(Relaxed),
        "presented_per_second": if elapsed > 0.0 { (presented as f64 / elapsed * 100.0).round() / 100.0 } else { 0.0 },
        "causes": causes,
        "panes_rebuilt": STATS.panes_rebuilt.load(Relaxed),
        "panes_reused": STATS.panes_reused.load(Relaxed),
        "pane_bytes": STATS.pane_bytes.load(Relaxed),
        "overlay_bytes": STATS.overlay_bytes.load(Relaxed),
        "spikes": SPIKES.lock().unwrap().iter().map(spike_json).collect::<Vec<_>>(),
    });
    if reset {
        STATS.tick.reset();
        STATS.render_drawn.reset();
        STATS.render_skipped.reset();
        for a in [
            &STATS.frames_presented,
            &STATS.frames_skipped,
            &STATS.frames_dropped,
            &STATS.panes_rebuilt,
            &STATS.panes_reused,
            &STATS.pane_bytes,
            &STATS.overlay_bytes,
        ] {
            a.store(0, Relaxed);
        }
        for c in &STATS.causes {
            c.store(0, Relaxed);
        }
        SPIKES.lock().unwrap().clear();
        *SINCE.lock().unwrap() = Some(Instant::now());
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timing_reports_mean_and_max_in_microseconds() {
        let t = Timing::new();
        t.record(1_000);
        t.record(3_000);
        let j = t.json();
        assert_eq!(j["count"], 2);
        assert_eq!(j["mean_us"], 2.0);
        assert_eq!(j["max_us"], 3.0);
    }

    #[test]
    fn a_call_of_a_second_or_more_on_either_clock_is_a_spike() {
        assert!(!is_spike(999_999_999, 999_999_999));
        assert!(is_spike(SPIKE_NS, 0));
        assert!(is_spike(5_000_000, 90 * SPIKE_NS));
    }

    #[test]
    fn the_spike_list_keeps_the_most_recent() {
        let mut list = VecDeque::new();
        for i in 0..(SPIKES_KEPT as u64 + 3) {
            push_spike(&mut list, Spike { kind: "tick", cause: None, at: UNIX_EPOCH, ns: i, wall_ns: i, phases: Vec::new() });
        }
        assert_eq!(list.len(), SPIKES_KEPT);
        assert_eq!(list.front().unwrap().ns, 3);
    }

    #[test]
    fn a_spike_whose_wall_clock_outran_the_monotonic_one_is_a_sleep() {
        let at = UNIX_EPOCH;
        let slept = Spike { kind: "tick", cause: None, at, ns: 2_000_000, wall_ns: 90 * SPIKE_NS, phases: Vec::new() };
        let stalled = Spike { kind: "render", cause: Some(FrameCause::Blink), at, ns: 3 * SPIKE_NS, wall_ns: 3 * SPIKE_NS, phases: vec![("git", 2 * SPIKE_NS)] };
        assert_eq!(spike_json(&slept)["slept"], true);
        assert_eq!(spike_json(&stalled)["slept"], false);
        assert_eq!(spike_json(&stalled)["cause"], "blink");
        assert_eq!(spike_json(&stalled)["ms"], 3000.0);
        assert_eq!(spike_json(&stalled)["phases"][0]["step"], "git");
        assert_eq!(spike_json(&stalled)["phases"][0]["ms"], 2000.0);
    }

    #[test]
    fn a_spike_names_its_slow_steps_slowest_first_and_sums_repeats() {
        let ms = |n: u64| n * 1_000_000;
        let steps = [("git", ms(30)), ("render", ms(400)), ("reap", ms(1)), ("git", ms(30)), ("docks", ms(900))];
        assert_eq!(slow_phases(&steps), vec![("docks", ms(900)), ("render", ms(400)), ("git", ms(60))]);
    }

    #[test]
    fn a_spike_keeps_at_most_five_steps() {
        let names = ["a", "b", "c", "d", "e", "f", "g"];
        let steps: Vec<_> = names.iter().enumerate().map(|(i, n)| (*n, (i as u64 + 1) * PHASE_NS)).collect();
        let kept = slow_phases(&steps);
        assert_eq!(kept.len(), PHASES_KEPT);
        assert_eq!(kept[0].0, "g");
    }

    #[test]
    fn phases_are_timed_in_order_on_this_thread() {
        phase_begin();
        phase("first");
        phase("second");
        PHASES.with(|p| {
            let names: Vec<_> = p.borrow().steps.iter().map(|(n, _)| *n).collect();
            assert_eq!(names, vec!["first", "second"]);
        });
    }

    #[test]
    fn the_snapshot_names_every_cause() {
        let j = snapshot(false);
        for c in FrameCause::ALL {
            assert!(j["causes"].get(c.name()).is_some(), "{} missing", c.name());
        }
    }
}
