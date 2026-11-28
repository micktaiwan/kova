//! "Does this tick draw a frame, and why": the skip test of
//! `Renderer::render_panes`, as a pure function of what the tick observed.
//! Kept apart so every cause can be pinned by a test without a GPU, and so
//! the frame counters (`frame_stats`) can say which cause drew each frame.

/// Why a frame was drawn. The first cause that holds, in this order, is the
/// one recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameCause {
    /// A pane's shell is not ready yet: its loading placeholder is drawn.
    NotReady,
    /// The previous due frame got no drawable after its panes were built.
    Retry,
    /// A visible pane's grid changed (its terminal's dirty flag).
    PaneOutput,
    /// Something a visible pane's build reads besides its grid moved (status
    /// bar counters, focus, hover, a visible cursor's blink…).
    PaneKey,
    /// A pane inside a synchronized-output burst has no coherent cached frame.
    Sync,
    /// The window asked for a frame (`KovaView::request_frame`).
    Window,
    /// The bars' inputs changed (tab titles, counters, subject strip…).
    Chrome,
    /// An overlay's content changed, or an overlay is open (see `overlay`).
    Overlay,
    /// The minute shown in the global bar.
    Clock,
    /// The memory / process / I/O figures of the global bar.
    Stats,
    /// A timed effect is running (flash, transient text, tooltip fade,
    /// loading bar, help hint).
    Animation,
    /// The focused pane's visible cursor blinked, and nothing else of the
    /// pane moved (its key changed by the blink phase alone).
    Blink,
}

impl FrameCause {
    pub const COUNT: usize = 12;
    pub const ALL: [FrameCause; Self::COUNT] = [
        FrameCause::NotReady,
        FrameCause::Retry,
        FrameCause::PaneOutput,
        FrameCause::PaneKey,
        FrameCause::Sync,
        FrameCause::Window,
        FrameCause::Chrome,
        FrameCause::Overlay,
        FrameCause::Clock,
        FrameCause::Stats,
        FrameCause::Animation,
        FrameCause::Blink,
    ];

    pub fn name(self) -> &'static str {
        match self {
            FrameCause::NotReady => "not_ready",
            FrameCause::Retry => "retry",
            FrameCause::PaneOutput => "pane_output",
            FrameCause::PaneKey => "pane_key",
            FrameCause::Sync => "sync",
            FrameCause::Window => "window",
            FrameCause::Chrome => "chrome",
            FrameCause::Overlay => "overlay",
            FrameCause::Clock => "clock",
            FrameCause::Stats => "stats",
            FrameCause::Animation => "animation",
            FrameCause::Blink => "blink",
        }
    }
}

/// What one tick observed, reduced to the booleans the decision reads.
#[derive(Clone, Copy, Debug, Default)]
pub struct FrameInputs {
    pub all_ready: bool,
    pub retry: bool,
    pub any_dirty: bool,
    pub any_key_changed: bool,
    pub sync_needs_frame: bool,
    pub window_requested: bool,
    pub chrome_changed: bool,
    pub overlay: bool,
    pub minute_changed: bool,
    pub stats_changed: bool,
    pub animating: bool,
    pub blink_changed: bool,
}

/// The cause of this tick's frame, `None` when nothing visible can have
/// changed and the frame is skipped.
pub fn frame_cause(i: &FrameInputs) -> Option<FrameCause> {
    let causes = [
        (!i.all_ready, FrameCause::NotReady),
        (i.retry, FrameCause::Retry),
        (i.any_dirty, FrameCause::PaneOutput),
        (i.any_key_changed, FrameCause::PaneKey),
        (i.sync_needs_frame, FrameCause::Sync),
        (i.window_requested, FrameCause::Window),
        (i.chrome_changed, FrameCause::Chrome),
        (i.overlay, FrameCause::Overlay),
        (i.minute_changed, FrameCause::Clock),
        (i.stats_changed, FrameCause::Stats),
        (i.animating, FrameCause::Animation),
        (i.blink_changed, FrameCause::Blink),
    ];
    causes.iter().find(|(holds, _)| *holds).map(|(_, c)| *c)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn idle() -> FrameInputs {
        FrameInputs { all_ready: true, ..Default::default() }
    }

    #[test]
    fn an_idle_tick_draws_nothing() {
        assert_eq!(frame_cause(&idle()), None);
    }

    #[test]
    fn a_pane_still_loading_always_draws() {
        assert_eq!(frame_cause(&FrameInputs::default()), Some(FrameCause::NotReady));
    }

    #[test]
    fn each_input_alone_names_its_cause() {
        let cases: [(fn(&mut FrameInputs), FrameCause); 11] = [
            (|i| i.retry = true, FrameCause::Retry),
            (|i| i.any_dirty = true, FrameCause::PaneOutput),
            (|i| i.any_key_changed = true, FrameCause::PaneKey),
            (|i| i.sync_needs_frame = true, FrameCause::Sync),
            (|i| i.window_requested = true, FrameCause::Window),
            (|i| i.chrome_changed = true, FrameCause::Chrome),
            (|i| i.overlay = true, FrameCause::Overlay),
            (|i| i.minute_changed = true, FrameCause::Clock),
            (|i| i.stats_changed = true, FrameCause::Stats),
            (|i| i.animating = true, FrameCause::Animation),
            (|i| i.blink_changed = true, FrameCause::Blink),
        ];
        for (set, cause) in cases {
            let mut i = idle();
            set(&mut i);
            assert_eq!(frame_cause(&i), Some(cause));
        }
    }

    #[test]
    fn output_wins_over_the_quieter_causes() {
        let mut i = idle();
        i.any_dirty = true;
        i.blink_changed = true;
        i.stats_changed = true;
        assert_eq!(frame_cause(&i), Some(FrameCause::PaneOutput));
    }

    #[test]
    fn the_names_are_unique() {
        let mut names: Vec<&str> = FrameCause::ALL.iter().map(|c| c.name()).collect();
        names.sort();
        names.dedup();
        assert_eq!(names.len(), FrameCause::COUNT);
        for (i, c) in FrameCause::ALL.iter().enumerate() {
            assert_eq!(*c as usize, i, "ALL must follow the declaration order");
        }
    }
}
