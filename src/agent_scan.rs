//! The process-table scans of the agent lookups (Codex, omp, Tazu, Pi), taken
//! once a second on a background thread and read as a snapshot.
//!
//! Each scanner used to keep its own one-second cache and, when it ran out,
//! list every process of the machine on the main thread, inside a frame: four
//! listings and four walks over hundreds of processes in one tick (item 14 of
//! `notes/render-perf-review-2026-11-28.md`). Now one listing feeds the four
//! scans, off the main thread; `agent_session::for_shell` reads the latest
//! result. The first ask scans on the caller's thread, so panes restored at
//! launch are recognized on their first pass, as before.

use std::collections::HashMap;
use std::sync::{Arc, Once};
use std::time::Duration;

use parking_lot::RwLock;

/// How old a snapshot may get: the scanners' former cache lifetime.
const SCAN_INTERVAL: Duration = Duration::from_secs(1);

/// "Ancestor pid → session" for each process-scanning agent.
#[derive(Default)]
pub struct Snapshot {
    pub codex: HashMap<u32, crate::codex_session::Session>,
    pub omp: HashMap<u32, crate::omp_session::Session>,
    pub tazu: HashMap<u32, crate::tazu_session::Session>,
    pub pi: HashMap<u32, crate::pi_session::Session>,
}

fn scan() -> Snapshot {
    let pids = crate::pi_session::live_pids();
    Snapshot {
        codex: crate::codex_session::scan_pids(&pids),
        omp: crate::omp_session::scan_pids(&pids),
        tazu: crate::tazu_session::scan_pids(&pids),
        pi: crate::pi_session::scan_pids(&pids),
    }
}

/// A value refreshed on a background thread, read without waiting.
pub(crate) struct Refreshed<T> {
    latest: RwLock<Option<Arc<T>>>,
    started: Once,
}

impl<T: Send + Sync + 'static> Refreshed<T> {
    pub(crate) const fn new() -> Self {
        Refreshed { latest: RwLock::new(None), started: Once::new() }
    }

    /// The latest value. The very first call computes it on the caller's
    /// thread and starts the thread that refreshes it every `every`.
    pub(crate) fn get(&'static self, compute: fn() -> T, every: Duration) -> Arc<T> {
        if let Some(v) = self.latest.read().clone() {
            return v;
        }
        let mut slot = self.latest.write();
        // Another caller may have computed it while this one waited.
        let v = match slot.as_ref() {
            Some(v) => v.clone(),
            None => {
                let v = Arc::new(compute());
                *slot = Some(v.clone());
                v
            }
        };
        drop(slot);
        self.started.call_once(|| {
            let spawned = std::thread::Builder::new().name("kova-agent-scan".into()).spawn(move || {
                loop {
                    std::thread::sleep(every);
                    let fresh = Arc::new(compute());
                    *self.latest.write() = Some(fresh);
                }
            });
            if let Err(e) = spawned {
                log::warn!("agent scan: no background thread ({e}); the launch snapshot stays");
            }
        });
        v
    }
}

static SNAPSHOT: Refreshed<Snapshot> = Refreshed::new();

/// The latest scan, at most about a second old.
pub fn latest() -> Arc<Snapshot> {
    SNAPSHOT.get(scan, SCAN_INTERVAL)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering::SeqCst};

    static CALLS: AtomicU32 = AtomicU32::new(0);
    static VALUE: Refreshed<u32> = Refreshed::new();

    fn count() -> u32 {
        CALLS.fetch_add(1, SeqCst) + 1
    }

    #[test]
    fn the_first_read_computes_and_later_reads_come_from_the_thread() {
        let every = Duration::from_millis(20);
        assert_eq!(*VALUE.get(count, every), 1, "computed on the caller's thread");
        // Reads in between do not compute.
        let calls = CALLS.load(SeqCst);
        let _ = VALUE.get(count, every);
        assert!(CALLS.load(SeqCst) <= calls + 1);
        // The background thread refreshes it.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while *VALUE.get(count, every) < 3 {
            assert!(std::time::Instant::now() < deadline, "never refreshed");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
