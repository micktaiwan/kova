//! Whole-frame tests of `Renderer::render_panes`: a real renderer on the real
//! Metal device, drawing into a `CAMetalLayer` with no window, ticked twice or
//! more. Each test pins one cause of "does this tick draw a frame" (see
//! `frame_decision`), the way the display review
//! (`notes/render-perf-review-2026-11-28.md`) lists them: the second, idle
//! tick must draw nothing, and the change under test must draw (or must not).

use super::frame_decision::FrameCause;
use super::*;
use objc2_metal::{MTLCreateSystemDefaultDevice, MTLPixelFormat};
use objc2_quartz_core::CAMetalLayer;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

pub(super) struct Harness {
    pub r: Renderer,
    pub layer: objc2::rc::Retained<CAMetalLayer>,
}

pub(super) const W: f32 = 1200.0;
pub(super) const H: f32 = 800.0;

pub(super) fn harness() -> Harness {
    let device = MTLCreateSystemDefaultDevice().expect("no Metal device");
    let layer = CAMetalLayer::new();
    layer.setDevice(Some(&device));
    layer.setPixelFormat(MTLPixelFormat::BGRA8Unorm);
    layer.setDrawableSize(objc2_core_foundation::CGSize { width: W as f64, height: H as f64 });
    let config = Config::default();
    let term = Arc::new(RwLock::new(TerminalState::new(4, 2, 10, [255; 3], [0; 3])));
    let mut r = Renderer::new(&device, &layer, term, 2.0, &config);
    // Nothing that depends on when the test runs: a fixed clock and fixed
    // figures, and no blink (the blink tests turn it back on).
    r.clock_source = || 1_800_000_000;
    r.stats_source = |_| GlobalStats { rss: "50.0M".into(), procs: 1, io: "↑0 ↓0".into() };
    r.cursor_blink_frames = 0;
    Harness { r, layer }
}

pub(super) fn terminal(lines: &[&str]) -> Arc<RwLock<TerminalState>> {
    let c = Config::default();
    let mut t = TerminalState::new(
        40,
        10,
        100,
        crate::terminal::color_to_u8(c.colors.foreground),
        crate::terminal::color_to_u8(c.colors.background),
    );
    for (i, l) in lines.iter().enumerate() {
        if i > 0 {
            t.newline();
            t.carriage_return();
        }
        for ch in l.chars() {
            t.put_char(ch);
        }
    }
    Arc::new(RwLock::new(t))
}

pub(super) fn pane(id: u32, term: &Arc<RwLock<TerminalState>>, focused: bool, x: f32) -> PaneRenderData {
    PaneRenderData {
        terminal: term.clone(),
        signals: term.read().signals(),
        viewport: PaneViewport { x, y: 60.0, width: 500.0, height: 600.0 },
        shell_ready: true,
        is_focused: focused,
        outlined: false,
        dim_unfocused: true,
        pane_id: id,
        custom_title: None,
        has_completion: false,
        has_bell: false,
        minimized: false,
        input_chars: Arc::new(AtomicU64::new(0)),
        fg_process: None,
        bookmarked: false,
        paused: None,
    }
}

/// Everything else `render_panes` takes, with the values of a quiet window.
#[derive(Default)]
pub(super) struct Frame<'a> {
    pub tab_titles: Vec<(String, bool, Option<usize>, bool, bool, bool, bool)>,
    pub working_agents: usize,
    pub show_help: bool,
    pub show_mem_report: bool,
    pub filter: Option<&'a FilterRenderData<'a>>,
    pub search_palette: Option<&'a SearchPaletteRenderData<'a>>,
    pub pane_switcher: Option<&'a PaneSwitcherRenderData<'a>>,
    pub window_requested: bool,
}

pub(super) fn tick(h: &mut Harness, panes: &[PaneRenderData], f: &Frame) -> Option<FrameCause> {
    h.r.render_panes(
        &h.layer,
        panes,
        &[],
        &f.tab_titles,
        f.filter,
        0.0,
        0,
        0,
        1,
        1,
        1,
        1,
        "tab",
        f.working_agents,
        0,
        0,
        (0, 0),
        f.show_help,
        f.show_mem_report,
        None,
        None,
        f.search_palette,
        f.pane_switcher,
        0,
        None,
        f.window_requested,
    )
}

/// Ticks until a frame is skipped (the first ones draw the panes, settle the
/// clock and the memory figures), then hands the harness back idle.
pub(super) fn settle(h: &mut Harness, panes: &[PaneRenderData], f: &Frame) {
    for _ in 0..10 {
        if tick(h, panes, f).is_none() {
            return;
        }
    }
    panic!("the window never went idle");
}

fn dirty(t: &Arc<RwLock<TerminalState>>) {
    t.read().dirty.store(true, Relaxed);
}

#[test]
fn a_window_with_nothing_new_draws_no_frame() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    assert!(tick(&mut h, &panes, &Frame::default()).is_some(), "the first frame draws");
    settle(&mut h, &panes, &Frame::default());
    assert_eq!(tick(&mut h, &panes, &Frame::default()), None);
}

#[test]
fn output_in_a_visible_pane_draws_a_frame() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    settle(&mut h, &panes, &Frame::default());
    dirty(&t);
    assert_eq!(tick(&mut h, &panes, &Frame::default()), Some(FrameCause::PaneOutput));
    assert_eq!(tick(&mut h, &panes, &Frame::default()), None, "the flag was consumed");
}

#[test]
fn a_frame_request_from_the_window_draws_once() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    settle(&mut h, &panes, &Frame::default());
    let asked = Frame { window_requested: true, ..Default::default() };
    assert_eq!(tick(&mut h, &panes, &asked), Some(FrameCause::Window));
}

#[test]
fn a_frame_request_leaves_the_focused_pane_cached() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    settle(&mut h, &panes, &Frame::default());
    let before = h.r.pane_renderers[&1].vertices().as_ptr();
    let asked = Frame { window_requested: true, ..Default::default() };
    tick(&mut h, &panes, &asked);
    assert_eq!(h.r.pane_renderers[&1].vertices().as_ptr(), before, "not rebuilt");
}

#[test]
fn a_tab_title_change_draws_a_frame_without_touching_a_pane() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    let mut f = Frame { tab_titles: vec![("a".into(), true, None, false, false, false, false)], ..Default::default() };
    settle(&mut h, &panes, &f);
    f.tab_titles[0].0 = "b".into();
    assert_eq!(tick(&mut h, &panes, &f), Some(FrameCause::Chrome));
    assert_eq!(tick(&mut h, &panes, &f), None);
}

#[test]
fn a_counter_of_the_global_bar_draws_a_frame() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    let mut f = Frame::default();
    settle(&mut h, &panes, &f);
    f.working_agents = 2;
    assert_eq!(tick(&mut h, &panes, &f), Some(FrameCause::Chrome));
}

#[test]
fn a_pane_back_on_screen_without_a_cache_draws_a_frame() {
    let mut h = harness();
    let t1 = terminal(&["left"]);
    let t2 = terminal(&["right"]);
    // The second pane starts scrolled off the right edge.
    let mut panes = [pane(1, &t1, true, 0.0), pane(2, &t2, false, W + 10.0)];
    settle(&mut h, &panes, &Frame::default());
    assert!(!h.r.pane_renderers.contains_key(&2));
    panes[1].viewport.x = 600.0;
    assert_eq!(tick(&mut h, &panes, &Frame::default()), Some(FrameCause::PaneKey));
    assert!(h.r.pane_renderers.contains_key(&2));
}

#[test]
fn under_the_opaque_switcher_output_draws_no_frame_and_keeps_its_flag() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    let columns: Vec<PaneSwitcherColumnRender> = Vec::new();
    let ps = PaneSwitcherRenderData {
        columns: &columns,
        selected_col: 0,
        selected_row: 0,
        filtered: false,
        show_bookmarks: false,
        show_working: false,
        show_recent: false,
        memory_total: None,
        pane_number: None,
    };
    let f = Frame { pane_switcher: Some(&ps), window_requested: true, ..Default::default() };
    tick(&mut h, &panes, &f);
    let f = Frame { pane_switcher: Some(&ps), ..Default::default() };
    settle(&mut h, &panes, &f);
    dirty(&t);
    assert_eq!(tick(&mut h, &panes, &f), None, "nothing of the pane shows");
    assert!(t.read().dirty.load(Relaxed), "the flag waits for the switcher to close");
    // Closed: the pane is drawn again from its flag.
    assert_eq!(tick(&mut h, &panes, &Frame::default()), Some(FrameCause::PaneOutput));
}

// --- Group 1 of the review: frames drawn for nothing -----------------------

/// Half a blink period with the defaults (60 frames at 60 fps): the phase
/// has flipped.
fn half_blink(h: &mut Harness) {
    h.r.blink.rewind(std::time::Duration::from_millis(500));
}

/// The default blink (60 frames at 60 fps), which the harness turns off.
fn with_blink(h: &mut Harness) {
    h.r.cursor_blink_frames = 60;
}

#[test]
fn item1_the_blink_of_a_hidden_cursor_draws_no_frame() {
    let mut h = harness();
    with_blink(&mut h);
    let t = terminal(&["hello"]);
    t.write().cursor_visible = false;
    let panes = [pane(1, &t, true, 0.0)];
    settle(&mut h, &panes, &Frame::default());
    half_blink(&mut h);
    // Before the fix: Some(PaneKey), the pane rebuilt twice a second.
    assert_eq!(tick(&mut h, &panes, &Frame::default()), None);
}

#[test]
fn item1_the_blink_of_a_visible_cursor_still_draws() {
    let mut h = harness();
    with_blink(&mut h);
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    settle(&mut h, &panes, &Frame::default());
    half_blink(&mut h);
    // Before the fix the same frame was counted as PaneKey.
    assert_eq!(tick(&mut h, &panes, &Frame::default()), Some(FrameCause::Blink));
}

/// The reason a hidden cursor's blink may change nothing: in both phases the
/// pane's vertices are the same, whether the cursor is hidden by the program
/// or scrolled out of the viewport.
#[test]
fn item1_a_cursor_not_drawn_builds_the_same_vertices_in_both_phases() {
    let mut h = harness();
    let hidden = terminal(&["hello"]);
    hidden.write().cursor_visible = false;
    let scrolled = terminal(&["a"; 30]);
    scrolled.write().scroll(5);
    for t in [&hidden, &scrolled] {
        let g = t.read();
        assert!(!pane_renderer::cursor_drawn(&g));
        let build = |r: &mut Renderer, blink| {
            r.build_vertices(&g, &pane(1, t, true, 0.0).viewport, blink, true, false, None, PaneAttention::None, 0, 1, None, false)
        };
        let on = build(&mut h.r, true);
        let off = build(&mut h.r, false);
        assert_eq!(super::frame_tests::dump(&on), super::frame_tests::dump(&off));
        // And the key no longer carries the phase.
        let p = pane(1, t, true, 0.0);
        drop(g);
        assert!(h.r.pane_draw_key(&p, true) == h.r.pane_draw_key(&p, false));
    }
}

pub(super) fn dump(vs: &[Vertex]) -> Vec<[f32; 12]> {
    vs.iter()
        .map(|v| {
            let mut a = [0.0; 12];
            a[..2].copy_from_slice(&v.position);
            a[2..4].copy_from_slice(&v.tex_coords);
            a[4..8].copy_from_slice(&v.color);
            a[8..].copy_from_slice(&v.bg_color);
            a
        })
        .collect()
}

#[test]
fn item2_output_in_a_minimized_pane_draws_no_frame() {
    let mut h = harness();
    let t1 = terminal(&["shown"]);
    let t2 = terminal(&["hidden"]);
    let mut hidden = pane(2, &t2, false, 600.0);
    hidden.minimized = true;
    let mut panes = [pane(1, &t1, true, 0.0), hidden];
    settle(&mut h, &panes, &Frame::default());
    dirty(&t2);
    // Before the fix: Some(PaneOutput), a full frame on every such tick.
    assert_eq!(tick(&mut h, &panes, &Frame::default()), None);
    // Restored, its pending output is drawn at once.
    panes[1].minimized = false;
    assert_eq!(tick(&mut h, &panes, &Frame::default()), Some(FrameCause::PaneOutput));
}

#[test]
fn item2_output_in_a_pane_scrolled_off_screen_draws_no_frame() {
    let mut h = harness();
    let t1 = terminal(&["shown"]);
    let t2 = terminal(&["hidden"]);
    let panes = [pane(1, &t1, true, 0.0), pane(2, &t2, false, W + 10.0)];
    settle(&mut h, &panes, &Frame::default());
    dirty(&t2);
    // Before the fix: Some(PaneOutput).
    assert_eq!(tick(&mut h, &panes, &Frame::default()), None);
}

#[test]
fn item3_an_open_overlay_that_did_not_change_draws_no_frame() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    let mem = Frame { show_mem_report: true, ..Default::default() };
    settle(&mut h, &panes, &Frame::default());
    assert_eq!(tick(&mut h, &panes, &mem), Some(FrameCause::Overlay), "opening draws");
    // Before the fix: Some(Overlay) on every tick it stayed open.
    assert_eq!(tick(&mut h, &panes, &mem), None);
    assert_eq!(tick(&mut h, &panes, &Frame::default()), Some(FrameCause::Overlay), "closing draws");
}

#[test]
fn item3_a_change_inside_an_overlay_draws_a_frame() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    settle(&mut h, &panes, &Frame::default());
    let rows = [SearchRowRender { text: "hit", is_header: false }];
    let palette = |rows| SearchPaletteRenderData {
        query: "he",
        cursor: 2,
        submitted_query: "",
        searching: false,
        rows,
        selected: 0,
        scroll: 0,
    };
    let empty = palette(&[]);
    let full = palette(&rows);
    let waiting = Frame { search_palette: Some(&empty), ..Default::default() };
    let answered = Frame { search_palette: Some(&full), ..Default::default() };
    assert_eq!(tick(&mut h, &panes, &waiting), Some(FrameCause::Overlay));
    assert_eq!(tick(&mut h, &panes, &waiting), None);
    // A result arrives from the search worker, with no key pressed.
    assert_eq!(tick(&mut h, &panes, &answered), Some(FrameCause::Overlay));
    assert_eq!(tick(&mut h, &panes, &answered), None);
}

#[test]
fn item3_the_filter_repaints_on_a_new_selection_or_new_matches() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    settle(&mut h, &panes, &Frame::default());
    let mut matches: Vec<crate::terminal::FilterMatch> =
        (0..5).map(|i| crate::terminal::FilterMatch { abs_line: i, text: format!("line {i}") }).collect();
    let tick_filter = |h: &mut Harness, matches: &[crate::terminal::FilterMatch], selected| {
        let fd = FilterRenderData { query: "line".into(), matches, selected, hint: None };
        tick(h, &panes, &Frame { filter: Some(&fd), ..Default::default() })
    };
    assert_eq!(tick_filter(&mut h, &matches, 0), Some(FrameCause::Overlay));
    assert_eq!(tick_filter(&mut h, &matches, 0), None);
    assert_eq!(tick_filter(&mut h, &matches, 1), Some(FrameCause::Overlay));
    matches.push(crate::terminal::FilterMatch { abs_line: 9, text: "line 9".into() });
    assert_eq!(tick_filter(&mut h, &matches, 1), Some(FrameCause::Overlay));
    assert_eq!(tick_filter(&mut h, &matches, 1), None);
}

#[test]
fn item4_an_unchanged_memory_figure_draws_no_frame() {
    let mut h = harness();
    h.r.stats_source = |_| GlobalStats { rss: "50.0M".into(), procs: 1, io: "↑0 ↓0".into() };
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    settle(&mut h, &panes, &Frame::default());
    // A new 2-second epoch, same figures.
    h.r.last_rss_epoch = h.r.last_rss_epoch.wrapping_sub(1);
    // Before the fix: Some(Stats) every 2 s, in every window.
    assert_eq!(tick(&mut h, &panes, &Frame::default()), None);
}

/// Enter a DEC 2026 burst as the parser does: mode set, clock started.
fn begin_sync(t: &Arc<RwLock<TerminalState>>) {
    t.read().sync.begin();
}

#[test]
fn item5_a_sync_burst_over_a_coherent_frame_draws_no_frame() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    settle(&mut h, &panes, &Frame::default());
    begin_sync(&t);
    dirty(&t);
    // Before the fix: Some(Sync) on every tick of the burst.
    assert_eq!(tick(&mut h, &panes, &Frame::default()), None);
    assert!(t.read().dirty.load(Relaxed), "kept for the end of the burst");
    // The burst ends: the pane is rebuilt from its flag.
    t.read().sync.end();
    assert_eq!(tick(&mut h, &panes, &Frame::default()), Some(FrameCause::PaneOutput));
}

#[test]
fn item5_a_sync_burst_with_no_coherent_frame_still_draws() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    // The pane's first build happens inside the burst: possibly torn, so it
    // is refreshed every tick until a clean one replaces it.
    begin_sync(&t);
    let panes = [pane(1, &t, true, 0.0)];
    tick(&mut h, &panes, &Frame::default());
    assert_eq!(tick(&mut h, &panes, &Frame::default()), Some(FrameCause::Sync));
}

#[test]
fn item4_a_changed_memory_figure_draws_a_frame() {
    let mut h = harness();
    h.r.stats_source = |_| GlobalStats { rss: "50.0M".into(), procs: 1, io: "↑0 ↓0".into() };
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    settle(&mut h, &panes, &Frame::default());
    h.r.stats_source = |_| GlobalStats { rss: "50.1M".into(), procs: 1, io: "↑0 ↓0".into() };
    h.r.last_rss_epoch = h.r.last_rss_epoch.wrapping_sub(1);
    assert_eq!(tick(&mut h, &panes, &Frame::default()), Some(FrameCause::Stats));
    assert_eq!(h.r.cached_rss_str, "50.1M");
}

// --- Group 2 ----------------------------------------------------------------

#[test]
fn item6_a_frame_drawn_for_the_bars_uploads_no_pane_vertex() {
    let mut h = harness();
    let t1 = terminal(&["left"]);
    let t2 = terminal(&["right"]);
    let panes = [pane(1, &t1, true, 0.0), pane(2, &t2, false, 600.0)];
    let mut f = Frame::default();
    settle(&mut h, &panes, &f);
    f.working_agents = 3;
    assert_eq!(tick(&mut h, &panes, &f), Some(FrameCause::Chrome));
    // Before the fix every visible pane was copied again on such a frame.
    assert_eq!(h.r.last_frame_pane_bytes, 0);
}

#[test]
fn item6_only_the_rebuilt_pane_is_uploaded() {
    let mut h = harness();
    let t1 = terminal(&["left"]);
    let t2 = terminal(&["right"]);
    let panes = [pane(1, &t1, true, 0.0), pane(2, &t2, false, 600.0)];
    settle(&mut h, &panes, &Frame::default());
    dirty(&t2);
    assert_eq!(tick(&mut h, &panes, &Frame::default()), Some(FrameCause::PaneOutput));
    let expected = std::mem::size_of_val(h.r.pane_renderers[&2].vertices()) as u64;
    assert_eq!(h.r.last_frame_pane_bytes, expected);
}

#[test]
fn item6_a_closed_pane_frees_its_gpu_buffers() {
    let mut h = harness();
    let t1 = terminal(&["left"]);
    let t2 = terminal(&["right"]);
    let both = [pane(1, &t1, true, 0.0), pane(2, &t2, false, 600.0)];
    settle(&mut h, &both, &Frame::default());
    assert!(h.r.pane_gpu.contains_key(&2));
    let one = [pane(1, &t1, true, 0.0)];
    let asked = Frame { window_requested: true, ..Default::default() };
    tick(&mut h, &one, &asked);
    assert!(!h.r.pane_gpu.contains_key(&2));
}

#[test]
fn item12_a_frame_that_got_no_drawable_is_drawn_on_the_next_tick() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    settle(&mut h, &panes, &Frame::default());
    h.r.refuse_next_drawable = true;
    dirty(&t);
    let asked = Frame { window_requested: true, ..Default::default() };
    assert_eq!(tick(&mut h, &panes, &asked), Some(FrameCause::PaneOutput));
    assert!(h.r.retry_frame);
    // The pane was rebuilt and its flag consumed before the drawable was
    // asked for: only the retry still says the screen is behind.
    assert!(!t.read().dirty.load(Relaxed));
    assert_eq!(tick(&mut h, &panes, &Frame::default()), Some(FrameCause::Retry));
    assert!(!h.r.retry_frame);
}

// --- Item 10: the selection ---------------------------------------------------

/// Pixel columns whose centre a set of horizontal spans covers, the way the
/// rasterizer decides coverage for an axis-aligned quad.
fn covered(spans: &[(f32, f32)], width: usize) -> Vec<bool> {
    (0..width).map(|px| spans.iter().any(|&(a, b)| px as f32 + 0.5 >= a && (px as f32 + 0.5) < b)).collect()
}

#[test]
fn item10_merged_selection_quads_cover_exactly_the_per_cell_pixels() {
    for cell_w in [10.0f32, 15.3, 15.65, 7.5, 8.25, 16.0, 9.49, 9.51] {
        for ox in [0.0f32, 10.0, 20.4, 33.7, 101.5] {
            for (lo, hi) in [(0usize, 0usize), (0, 79), (3, 41), (17, 18)] {
                let per_cell: Vec<(f32, f32)> = (lo..=hi)
                    .map(|c| {
                        let x = (ox + c as f32 * cell_w).round();
                        (x, x + cell_w)
                    })
                    .collect();
                let merged = pane_renderer::touching_cell_runs(ox, cell_w, lo, hi);
                assert!(merged.len() <= per_cell.len());
                let width = (ox + (hi + 2) as f32 * cell_w) as usize + 2;
                assert_eq!(covered(&merged, width), covered(&per_cell, width), "cell_w {cell_w} ox {ox} {lo}..={hi}");
            }
        }
    }
    // A whole cell width merges a full row into one quad.
    assert_eq!(pane_renderer::touching_cell_runs(10.0, 16.0, 0, 199).len(), 1);
}

#[test]
fn item10_selected_cols_answers_what_is_selected_answers() {
    use crate::terminal::{GridPos, Selection, SelectionMode};
    let t = terminal(&["a"; 12]);
    let mut g = t.write();
    for (a, e) in [((2, 5), (2, 9)), ((1, 30), (4, 3)), ((4, 3), (1, 30)), ((0, 0), (11, 39)), ((3, 39), (4, 0))] {
        g.selection = Some(Selection {
            anchor: GridPos { line: a.0, col: a.1 },
            end: GridPos { line: e.0, col: e.1 },
            mode: SelectionMode::Normal,
        });
        for line in 0..14 {
            let range = g.selected_cols(line);
            for col in 0..g.cols {
                let inside = range.is_some_and(|(lo, hi)| col >= lo && col <= hi);
                assert_eq!(inside, g.is_selected(line, col), "line {line} col {col}");
            }
        }
    }
}

#[test]
fn item10_a_drag_within_one_cell_does_not_redraw_the_pane() {
    use crate::terminal::{GridPos, Selection, SelectionMode};
    let t = terminal(&["hello world"]);
    let mut g = t.write();
    g.selection = Some(Selection {
        anchor: GridPos { line: 0, col: 0 },
        end: GridPos { line: 0, col: 3 },
        mode: SelectionMode::Normal,
    });
    g.dirty.store(false, Relaxed);
    g.extend_selection(GridPos { line: 0, col: 3 });
    assert!(!g.dirty.load(Relaxed), "same cell: nothing moved");
    g.extend_selection(GridPos { line: 0, col: 4 });
    assert!(g.dirty.load(Relaxed));
}

// --- Item 11: the bars' cache -------------------------------------------------

#[test]
fn item11_bars_drawn_from_their_cache_are_the_bars_built_afresh() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    let f = Frame {
        tab_titles: vec![
            ("one".into(), true, Some(2), false, false, false, true),
            ("two".into(), false, None, false, true, false, false),
        ],
        working_agents: 1,
        ..Default::default()
    };
    settle(&mut h, &panes, &f);
    let asked = Frame { window_requested: true, ..f };
    tick(&mut h, &panes, &asked);
    assert!(h.r.bars_cache.is_some());
    let cached = dump(&h.r.overlay_scratch);
    let cached_zones = h.r.tooltip_zones.len();
    let cached_counter = h.r.minimized_counter_zone;
    h.r.bars_cache = None;
    tick(&mut h, &panes, &asked);
    assert_eq!(dump(&h.r.overlay_scratch), cached, "rebuilt bars equal the cached ones");
    assert_eq!(h.r.tooltip_zones.len(), cached_zones);
    assert_eq!(h.r.minimized_counter_zone, cached_counter);
}

#[test]
fn item11_a_changed_title_rebuilds_the_bars() {
    let mut h = harness();
    let t = terminal(&["hello"]);
    let panes = [pane(1, &t, true, 0.0)];
    let mut f = Frame { tab_titles: vec![("a".into(), true, None, false, false, false, false)], ..Default::default() };
    settle(&mut h, &panes, &f);
    let before = dump(&h.r.overlay_scratch);
    f.tab_titles[0].0 = "a much longer title".into();
    assert_eq!(tick(&mut h, &panes, &f), Some(FrameCause::Chrome));
    assert_ne!(dump(&h.r.overlay_scratch), before);
}
