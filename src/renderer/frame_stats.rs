//! Frame counters: how long a window tick and a frame take, how many frames
//! are presented or skipped and why, how many panes are rebuilt and how many
//! vertex bytes reach the GPU. Process-wide atomics, summed over every window,
//! read by the IPC command `frame-stats` (see `docs/ipc.md`).
//!
//! The counters exist to turn the "read" tags of the display review
//! (`notes/render-perf-review-2026-11-28.md`) into numbers: they cost a few
//! relaxed atomic adds per tick, nothing when nobody reads them.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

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

pub fn record_tick(ns: u64) {
    STATS.tick.record(ns);
}

/// One `render_panes` call: `cause` is why it drew, `None` when it skipped.
pub fn record_render(cause: Option<FrameCause>, ns: u64) {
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
    fn the_snapshot_names_every_cause() {
        let j = snapshot(false);
        for c in FrameCause::ALL {
            assert!(j["causes"].get(c.name()).is_some(), "{} missing", c.name());
        }
    }
}
