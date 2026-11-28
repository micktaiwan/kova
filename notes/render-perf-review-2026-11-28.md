# Display performance review (2026-11-28)

A read-only review of everything between "a program wrote bytes" or "the user moved the
mouse" and "pixels changed": the frame loop, the renderer, the per-pane vertex build, the
glyph atlas, the PTY-to-grid path, the bars and overlays, resize and scroll.

It follows three earlier notes and does not repeat them: `todo_optims.md` (display
section, 2026-10-08), `perf-audit-2026-11-19.md` (memory and CPU) and `pane-open-perf.md`.
The last section says where their open items that touch the display stand today.

Line numbers are those of the working tree on 2026-11-28 (HEAD `7e76239`, plus one
uncommitted change in `src/window/mod.rs`). They go stale with the next edit: most are
given next to a function or field name, which is what to search for by then. The fixes
below moved most of them; the review text is left as written, the status section says
what changed.

## After the relaunch: what to read in the counters

The counters exist now (`{"cmd":"frame-stats"}` on the socket, `docs/ipc.md`;
`{"cmd":"frame-stats","reset":true}` reads then zeroes them). Nothing below has been
measured in the app yet: every number in the status section comes from tests and benches.
Read, each time after a `reset` and a minute of the situation named:

1. **Idle window, nothing happening** (cursor visible in the focused pane): `presented_per_second`
   and `causes`. Expected: about 2 frames a second, all `blink`, plus one `clock` a minute.
   With the program in the pane hiding its cursor: close to 0. Anything else in `causes` at idle
   is a cause not yet understood.
2. **The `blink` count, focused window and background windows.** Two decisions wait on it: drawing
   the focused cursor in the overlay pass so a blink rebuilds nothing (item 1, next step), and
   whether a window that is not key keeps blinking (item 1, a behavior choice, not taken).
3. **A build log or an agent streaming in a minimized pane, or one scrolled off screen**: frames
   should stay near the idle count (item 2). `pane_output` rising means a hidden pane still counts.
4. **Streaming in a visible pane** (`yes`, a build, an agent answering): `render_drawn.mean_us` /
   `max_us`, `tick.mean_us` / `max_us`, `pane_bytes` per presented frame (`pane_bytes` /
   `frames_presented`), `panes_rebuilt` against `panes_reused`. These decide per-row damage (end of
   item 7) and instancing: worth it only if a drawn frame during streaming costs a real share of
   16.7 ms, or `pane_bytes` per frame stays in the megabytes.
5. **`frames_dropped`**, over a day of use: a frame due with no drawable. Non-zero and frequent
   would argue for item 21 (display link), left undone.
6. **`tick.max_us` spikes** with many panes and agents: what remains of items 14 and 15 on the main
   thread (the Pi / omp probes of shells that run no agent, the spread git refresh). During a live
   window resize, `tick.max_us` together with the `RESIZE:` log lines says whether item 13 (a) or
   (c) is still needed after (b).
7. **`window`, `chrome` and `overlay` counts**, and any report of a stale bar or overlay: the 90
   frame requests were sorted by reading (item 9); a screen that does not update names its path
   through the cause that did not fire.
8. **Memory**: the memory report's vertex figure now sums the per-pane GPU buffers (item 6), where
   it was two fixed 8 MB buffers. Compare with the old 16 MB on a window with many panes.

## Status of the fixes (2026-11-28, second pass)

Done in one pass, nothing committed, `cargo test` green (1000 passed, 13 ignored) and
`./build.sh` run once at the end; the app was not launched. Every item was frozen by tests
first where the behavior already had a test surface; the frame decisions are now tested end to
end: `src/renderer/frame_tests.rs` drives a real `Renderer` on the real Metal device into a
`CAMetalLayer` with no window (it hands out drawables), and checks the cause each tick returns.
Group 1 tests were written asserting today's behavior ("frame") first, then flipped to "no
frame" by the fix; each keeps the old answer in a comment.

`src/window/mod.rs` held an uncommitted change from another session (pointer cursor) when this
pass started; it was edited around (new field, `request_frame`, sorted call sites), not reverted.

### Benches (release, `--test-threads=1`, same machine, before → after)

| Bench | Before | After |
|---|---|---|
| `bench_pane_build`, 200×50 full (new) | mean 481 µs, best 428 µs, 10 005 quads | mean 127 µs, best 117 µs, 10 005 quads |
| same, everything selected | mean 747 µs, best 671 µs, 20 005 quads | mean 134 µs, best 132 µs, 10 055 quads |
| `bench_resize_reflow` (a) one width change, full scrollback | 28.95 ms | 5.90 ms |
| (b) 30 steps 200→170 | mean 13.60 ms/step, max 22.25 | mean 4.87 ms/step, max 5.43 |
| (d) alternate screen | 18.80 ms | 5.61 ms |
| (c) rows only | 6 / 12 µs | 7 / 7 µs |
| `bench_parse_throughput` (new) ASCII, 4 KB chunks | 2.6 MB in 83–90 ms (29–31 MB/s) | 43.5 ms (59 MB/s) |
| mixed colours and non-ASCII | 1.8 MB in 53–59 ms | 44.0 ms |
| ASCII, 32 KB chunks | 97.6 ms | 42.4 ms |
| `bench_agent_lookup_pass` (new), 20 shells, caches expired | mean 1.87 ms, max 2.79–3.05 ms | mean 0.20–0.43 ms, max 0.9–2.2 ms |
| `search_lines_full_scrollback_timing` (not targeted) | 2.6 ms | 2.4 ms |

Runs vary by about ±10 % from one to the next (the parse "before" gave 83 and 90 ms on two
runs). The agent lookup bench is the main thread's cost only: since item 14 the scans run on
their own thread, so "after" is the snapshot read plus the Pi / omp probes. The pane build
"after" recycles the previous vector, as `PaneRenderer::prepare` now does. The 32 KB-chunk
parse line shows batching costs nothing by itself in a bench with no lock contention; its gain
is fewer write-lock acquisitions against the main thread, which no bench here can see.

### Item by item

- **20, counters — done.** `src/renderer/frame_stats.rs` (process-wide atomics), `src/renderer/frame_decision.rs`
  (`FrameCause`, the skip test as a pure function), IPC command `frame-stats` (`src/ipc.rs`,
  `src/app.rs`), documented in `docs/ipc.md` and `skill/SKILL.md`. `tick()` is timed in
  `src/window/tick.rs` (body moved to `tick_inner`), `render_panes` in `src/renderer/mod.rs`
  (body moved to `render_panes_inner`). Tests: `frame_decision::tests` (5), `frame_stats::tests` (2),
  parse tests for `frame-stats` in `ipc.rs`.
- **9, a window-level "needs a frame" — done.** `KovaView::request_frame` sets `needs_frame`
  (`src/window/mod.rs`); the tick passes it to `render_panes` and clears it once drawn. Of the 90
  `mark_dirty()` calls, 67 became `request_frame()` (overlays, hover, tooltips, flashes, banners,
  renames, tab colours, IPC signals that only change a key) and 17 stay (tab switch, resize, pane
  close/reopen/detach/merge, subject moves, dock changes, copy-and-close of the filter, focus jumps
  from Cmd+P); the 6 in `src/embed.rs` are the library's own pane, untouched. Two safety nets so a
  missed request cannot leave the bars stale: a `ChromeKey` of everything the tab bar, global bar,
  subject strip, separators, banner and boundary flash are drawn from (the bars had no change
  signal at all and showed up thanks to the blink and memory frames that items 1 and 4 remove),
  and "a visible pane with no cached build" as a cause. Under Cmd+P's opaque backdrop the panes
  are neither scanned, built nor drawn, and keep their dirty flags. Tests: `frame_tests`
  `a_frame_request_*`, `a_tab_title_change_*`, `a_counter_of_the_global_bar_*`,
  `a_pane_back_on_screen_without_a_cache_*`, `under_the_opaque_switcher_*`. Visible change: the
  boundary flash (red edge line) now fades on every tick as its countdown intends, and the
  attention banner leaves exactly when its countdown ends; before, both showed whatever frame
  happened to be drawn.
- **1, blink of a hidden cursor — done (key change only).** `show_blink` carries the phase only
  when the focused pane draws its cursor (`cursor_drawn`, `src/renderer/pane_renderer.rs`);
  `blink_changed` no longer forces a frame. A lone blink flip is counted as `blink`.
  Tests: `item1_the_blink_of_a_hidden_cursor_draws_no_frame` (was `PaneKey`, now none),
  `item1_the_blink_of_a_visible_cursor_still_draws`, `item1_a_cursor_not_drawn_builds_the_same_vertices_in_both_phases`.
  Not done, as asked: the overlay-pass cursor, and the non-key window's blink (your decision).
- **2, output in a hidden pane — done.** `scan_panes` counts only the panes `rebuild_pane_draws`
  draws (`pane_is_drawn`: not minimized, not off screen, not under the filter). Tests:
  `item2_output_in_a_minimized_pane_draws_no_frame`, `item2_output_in_a_pane_scrolled_off_screen_draws_no_frame`
  (both were `PaneOutput`). The bar counters those panes feed redraw through `ChromeKey`.
- **4, memory figure — done.** `global_stats` computes the figures once per 2-second epoch for
  the whole app; a window draws only when its strings differ. Tests:
  `item4_an_unchanged_memory_figure_draws_no_frame` (was `Stats`), `item4_a_changed_memory_figure_draws_a_frame`.
- **5, synchronized-output bursts — done.** A pane inside a burst forces a frame only without a
  coherent cached build (`PaneRenderer::coherent_in_sync`); the sync state is read once per frame
  (the scan's list is reused). Tests: `item5_a_sync_burst_over_a_coherent_frame_draws_no_frame`
  (was `Sync`), `item5_a_sync_burst_with_no_coherent_frame_still_draws`.
- **3, open overlays — done.** The five overlays no longer force frames: `overlay_fingerprint`
  hashes what every overlay draws (the filter's visible rows only), and a frame is drawn when it
  changes, whatever path changed it (key, worker result, throttled filter refresh).
  `FilterRenderData` borrows the matches instead of cloning them every tick. Tests:
  `item3_an_open_overlay_that_did_not_change_draws_no_frame` (was `Overlay` every tick),
  `item3_a_change_inside_an_overlay_draws_a_frame`, `item3_the_filter_repaints_on_a_new_selection_or_new_matches`.
  Left: the focused pane's cache is still dropped while the filter covers it (one rebuild when
  it closes, no frame cost any more).
- **6, one GPU buffer per pane — done.** `src/renderer/gpu_ring.rs`: a small ring of buffers per
  pane, written only when the pane was rebuilt (`PaneRenderer::build_id`, unique per build), never
  rewritten while a frame in flight may read it (each command buffer's completion handler
  publishes the last finished frame; `block2` feature added to `objc2-metal` in `Cargo.toml`). The
  bars and overlays use a ring of their own; the two shared 8 MB buffers are gone, which also
  settles "two vertex buffers with no GPU guard". Tests: `gpu_ring::tests` (5),
  `item6_a_frame_drawn_for_the_bars_uploads_no_pane_vertex`, `item6_only_the_rebuilt_pane_is_uploaded`,
  `item6_a_closed_pane_frees_its_gpu_buffers`. The "before" side of the first one is by reading
  (the old code copied every visible pane on every drawn frame); no counter existed to show it.
- **12, drawable last — done.** `nextDrawable` is called after the build; a frame that gets none
  sets `retry_frame`, drawn as `FrameCause::Retry` on the next tick. Test:
  `item12_a_frame_that_got_no_drawable_is_drawn_on_the_next_tick` (a test-only flag stands in
  for the failure: a windowless layer always hands out a drawable).
- **14, process scans — done.** `src/agent_scan.rs`: one process listing a second, on a
  background thread, feeds the Codex, omp, Tazu and Pi scans (`scan_pids` in each module, their
  four caches removed); `agent_session::for_shell` reads the snapshot. The first ask scans on the
  caller's thread, so panes restored at launch are recognized on their first pass. The Pi and
  omp probes of a shell's children read the tree once for both (`pi_session::shell_descendants`,
  same order and same first-match rule). Recognition delay of a new Codex or Tazu session: at most
  about a second, as with the old cache. Tests: `agent_scan::tests`, bench `bench_agent_lookup_pass`.
- **15, git branch polling — done.** Spread over the ticks: each pane once per 2 s cycle,
  `ceil(panes / 120)` per tick instead of all of them in one (`git_polled_on`, `src/window/tick.rs`).
  Test: `every_pane_has_its_git_branch_polled_once_per_cycle`.
- **7, pane build, cheap fixes — done.** The previous build's vector is recycled
  (`PaneBuild::scratch`), so a cache no longer keeps a worst-case rows × cols × 6 allocation;
  one background-run vector per build (`bg_runs_into`); an ASCII array in front of the glyph
  map (`GlyphAtlas::ascii`); the row position hoisted out of the cell loop; the paste scan
  rejects a row from its shape before building a `String` (`may_be_marker`); the missing-glyph
  pre-pass removed, glyphs rasterized where the glyph pass misses them (made safe by item 22's
  pixel UVs). Tests: every vertex snapshot unchanged, `the_quick_reject_never_drops_a_marker`.
  Not done, as asked: per-row damage.
- **8, moving a pane rebuilds it — skipped.** Riskier than announced: the cache would still have
  to key on the fractional part of the origin (the build rounds relative to the drawable), so a
  trackpad scroll, which moves by fractions, would rebuild anyway; the gain needs scroll offsets
  snapped to whole pixels, a visible change. And the shader-side add of the origin cannot be shown
  pixel-identical to today's CPU sums for the unrounded positions (status text, italic shear).
- **10, selection — done.** `TerminalState::selected_cols` gives a row's range in one call;
  `touching_cell_runs` merges the per-cell quads only where they touch, because with a cell width
  whose fraction is under one half the per-cell quads leave a one-pixel column uncovered, which a
  single quad would fill (a visible change the note's "same pixels" did not foresee). A drag inside
  one cell no longer marks the pane dirty. Snapshot `selection` regenerated (182 → 119 lines); the
  old and new snapshots cover the same 2 200 selection pixels with the same top colour on every
  pixel. Tests: `item10_merged_selection_quads_cover_exactly_the_per_cell_pixels`,
  `item10_selected_cols_answers_what_is_selected_answers`, `item10_a_drag_within_one_cell_does_not_redraw_the_pane`.
- **11, bars rebuilt every frame — done.** The overlay vector is kept in the renderer; the tab
  bar, subject strip and global bar are cached behind `BarsKey` (chrome inputs, help hint,
  clock and figures, transient text, loading bar, atlas generation), with the tooltip zones and
  the minimized counter they register; `apply_config` drops the cache. Tests:
  `item11_bars_drawn_from_their_cache_are_the_bars_built_afresh`, `item11_a_changed_title_rebuilds_the_bars`.
- **13, width resize — variant (b) done.** Reflowed rows come out unpadded and allocated to their
  exact length; only the rows that land in the grid are padded (`pad_grid_rows`), the scrollback
  rows are no longer padded then trimmed and shrunk. Test:
  `unpadded_wrap_rows_equal_the_padded_ones_once_padded_or_trimmed` (against a copy of the old
  wrap); all reflow tests unchanged. (a) and (c) not done, as asked.
- **16, Cmd+P — done.** RAF counts cached per file and modification time (`raf::counts`); subject
  colours read when the list opens (and when `c` cycles one), not on every tick; a bell or a
  finished command patches the dots of the full lists in place (`patch_attention`), only the
  attention-only list is rebuilt. Behavior note: other fields of the rows (working, process) used
  to refresh as a side effect of any bell; they now refresh on reopen, like everything else.
  Tests: `counts_follow_the_file_and_its_changes`, `a_bell_patches_the_dots_of_the_open_list_in_place`.
- **17, docked views — done.** `Pane::set_ui_view` stamps each view with a version from a
  process-wide counter; the docked view's rebuild key uses it instead of the cards serialized to
  JSON on every tick. Test: `every_view_set_on_a_pane_gets_a_new_version`. The per-tick clone of
  the view stays.
- **19, locks for flags, output path — done.** `dirty` and `cursor_move_epoch` are shared atomics
  (`TermSignals`, carried by `PaneRenderData::signals`): the renderer's skip test, dirty swap, blink
  epoch and sync check take no terminal lock. The sync state is `SyncState` (a flag and a start in
  nanoseconds, same 150 ms rule, start written before the flag goes up). The PTY reader drains what
  is already readable, up to 32 KB, before parsing and applying (`read_batch`); printable ASCII
  skips grapheme segmentation and the second counting pass; the cursor epoch and dirty flag are
  written once per parser batch; the grid's blank row is built only when the grid is short
  (`resize_with`); delete-chars and insert-chars bound their count to the row. Tests:
  `sync_state_follows_the_rules_the_two_fields_had`, `a_batch_bumps_the_cursor_epoch_once`,
  `a_batch_takes_everything_already_readable`, `bounded_insert_and_delete_chars_match_the_unbounded_loop`,
  bench `bench_parse_throughput`.
- **22, glyphs — done.** Texture coordinates are atlas pixels, divided in the vertex shader with
  `precise::divide` (correctly rounded, as the CPU division was), the atlas size passed per frame
  with `setVertexBytes` so a frame in flight keeps its size; an atlas that grows no longer bumps the
  generation or invalidates any cached pane. The two trace-only computations run only when trace
  logging is on; the built-in bitmap is allocated only in U+2500–259F. Proof: the snapshot format was
  first switched to print UVs × atlas size (the diff touched 876 lines, all UV fields only), then the
  code switched to pixels and every snapshot stayed identical. One difference: the right and bottom
  UV edges are now `(x + w) / W` where they were `x / W + w / W`, at most one ulp apart, half a
  texel from any sample point. Test: `nothing_outside_the_builtin_range_is_drawn_by_the_builtin_drawer`.
- **18 (log level) and 21 (display link) — not done**, as asked.

### Files touched

`Cargo.toml`, `shaders/terminal.metal`, `docs/ipc.md`, `skill/SKILL.md`; new `src/agent_scan.rs`,
`src/renderer/frame_decision.rs`, `src/renderer/frame_stats.rs`, `src/renderer/frame_tests.rs`,
`src/renderer/gpu_ring.rs`; changed `src/agent_session.rs`, `src/app.rs`, `src/codex_session.rs`,
`src/embed.rs`, `src/ipc.rs`, `src/lib.rs`, `src/omp_session.rs`, `src/pane.rs`, `src/pi_session.rs`,
`src/raf.rs`, `src/session.rs`, `src/tazu_session.rs`, `src/renderer/{blink,context,glyph_atlas,layer,mod,pane_renderer}.rs`,
`src/terminal/{mod,parser,paste_block,pty}.rs`, `src/window/{attention,dock_view,ipc_handlers,mod,overlays,recent_projects_overlay,search_palette,switcher,tabs,tick}.rs`,
and the 15 vertex snapshots (UV format; `selection` also for item 10).

Baseline note: before any change, one test failed once under load and passed alone
(`capi::tests::shutdown_leaves_no_process_behind`, "the job never started", a 10 s spawn
deadline); it passed in every later full run.

## How to read the tags

- **measured**: a command was run on 2026-11-28 and its output is quoted.
- **read**: the lines cited were opened and say what the item says. The cost is then
  arithmetic on the code, not a timing.
- **assumed**: depends on a system default or on a unit cost nobody timed here.

Sizes use one unit: a quad (one glyph or one rectangle) is 6 vertices of 48 bytes
(`src/renderer/vertex.rs:3-8`), so 288 bytes. A 200×50 pane with a glyph in every cell is
10 000 quads, 2.88 MB. Real panes are less full; how much less was not counted.

## What was measured

Two timing tests already in the repo, run in release mode:

```
cargo test --release --lib -- --ignored --nocapture bench_resize_reflow search_lines_full_scrollback_timing
```

- Re-wrapping one pane with a full 10 000-line scrollback at 200 columns: **28.6 ms** for
  one width change, **15.4 ms per step** on average over 30 steps (min 11.8, max 24.7).
  Same pane on the alternate screen: 21.4 ms. A height-only change: 6 to 25 µs.
- The Ctrl+F search over 10 000 lines of 120 columns: 3.5 ms per run.

Counts in the logs under `~/Library/Logs/Kova/`: `kova.log` (3 `Kova starting` lines, the
first at 22:19; the rotated file before it was last written on 2026-11-24 at 22:19) and
`kova.log.1` (6 `Kova starting` lines, 21.9 MB). Log lines carry a time and no date.

- `RESIZE:` — the one timing of per-frame work the display path logs, written when a
  resize pass over the panes takes 8 ms or more (`src/window/resize.rs:184-190`): **0 lines** in `kova.log`,
  **9 lines** in `kova.log.1`, mean 12.5 ms, median 10.1 ms, max 20.8 ms (a pass that
  resized 4 panes), 2 of the 9 above 16.7 ms.
- `Atlas grew` in `kova.log`: 10 lines; 9 of them in three groups of three, each group
  within about two minutes, and one alone later.
- `exceeds buffer` (the vertex buffer growing past 8 MB) in `kova.log`: 0 lines.
- `[DEBUG]` lines in `kova.log`: 7 160 out of 19 408.

Nothing else is timed. There is no frame-time or frames-per-second counter in the code
(item 20), so apart from the resize pass no item below can say "this costs N ms per
frame" from evidence.

## Conclusion first

The design is sound where it was already worked on: one draw call per pane, a per-pane
vertex cache, merged backgrounds, glyph uploads by sub-rectangle, a reader thread that
takes one write lock per chunk. What is left falls into four groups.

1. **Frames are drawn when nothing visible changed.** The cursor blink of a hidden cursor,
   output in a pane that is minimized or scrolled off screen, an open overlay, a memory
   figure refreshed every 2 s, in every window including the ones in the background.
2. **A drawn frame costs as much as everything on screen, not as much as what changed.**
   Every drawn frame copies the vertices of every visible pane again, and one changed cell
   rebuilds its whole pane. By reading, the idle and streaming cost is group 1 (how often)
   times group 2 (how much each time); neither factor is timed.
3. **Main-thread work that has nothing to do with drawing lands inside frames.**
   Process-table scans, a git walk for every pane, file reads for Cmd+P, and the
   scrollback re-wrap during a width resize. The re-wrap is the one item with two
   measurements, and they disagree on how much it matters: the bench says 15 ms per pane
   per step on a full scrollback, the logs show only 9 slow passes, none above 21 ms.
4. **Almost nothing measures any of it.** A frame counter by cause is the first thing to
   add; without it the ranking below is by reading, and a fix cannot be shown to work.

Suggested order: item 20 (instrument), then the cheap gates of group 1 (items 1 to 4),
then item 6 (per-pane GPU buffers), then items 14-15 (scans off the main thread). Item 13
(defer the re-wrap) is real in the bench and rare in the logs: cheap variant (b) only,
unless the counters say otherwise. Per-row damage and instancing (item 7, and the old
instancing item) are the large jobs and should wait for numbers.

---

## Group 1 — Frames drawn for nothing

### 1. The cursor blink rebuilds the whole focused pane twice a second, even when the cursor is hidden — read

- **What**: the blink phase is part of the pane's cache key (`show_blink`,
  `src/renderer/pane_renderer.rs:122`, set at `:195` for the focused pane whatever the
  cursor state). The cursor is only tested inside the build (`term.cursor_visible &&
  blink_on`, `:615`). So each phase flip changes the key, the cache is refused (`:155`),
  and the pane is rebuilt in full. When the program in the pane has hidden the terminal
  cursor, the rebuild still happens and nothing on screen changes.
- **Also**: `blink_changed` alone forces a frame (`src/renderer/mod.rs:1213`), and it is
  sampled per window with no test of whether the window is key (`mod.rs:1119-1124`).
  "Focused" here is the tab's focused pane, not the window's focus
  (`src/window/tick.rs:865`). Every window therefore draws 2 frames a second forever.
- **Size**: with the default period of 60 frames at 60 fps (`src/config.rs:286-287`,
  `src/renderer/blink.rs:93-100`), 2 full builds of the focused pane per second, plus the
  whole-frame copy of item 6 each time.
- **Fix**: in `draw_key`, the terminal read guard is already held (`:189`): set
  `show_blink` to the phase only when the pane is focused, the cursor is visible and it is
  inside the viewport, `true` otherwise. Then drop `blink_changed` from the skip test,
  since the key comparison (`mod.rs:1193-1199`) already catches the flip when it matters.
  Next step: draw the focused cursor in the overlay pass, the way the attention banner is
  (`mod.rs:1462-1464`), so a blink rebuilds nothing. Whether a non-key window should keep
  blinking is a behavior choice, not a fix.
- **Risk**: low for the key change (vertex snapshot tests cover the build).

### 2. Output in a pane nobody can see forces a full frame on every tick — read

- **What**: the "is anything dirty" scan covers every pane of the active tab
  (`src/renderer/mod.rs:1174-1190`), and the list it scans includes minimized panes and
  panes scrolled off screen (`src/window/tick.rs:857-904` pushes them all). A frame is
  then drawn, and `rebuild_pane_draws` skips exactly those panes and drops their cache
  (`mod.rs:1001-1010`).
- **When**: on each tick where such a pane received output: a build log or an agent
  streaming in a minimized pane, or in a column scrolled out of view.
- **Size**: up to 60 full frames a second (drawable, copy of all visible panes, encode,
  present) with no visible difference.
- **Fix**: skip minimized and off-screen panes in the scan (`layer.drawableSize()` can be
  read before the scan). Their cache is already dropped, so they rebuild when they return.
- **Risk**: low, with one thing to check: the bars show counters fed by those panes
  (unread, working agents). Today the pane's dirty flag is also what redraws the bars, so
  those counters need their own trigger (see item 9).

### 3. Five overlays keep the window drawing at 60 fps for as long as they are open — read

- **What**: the skip test refuses to skip while the Ctrl+F filter, the help, the memory
  report, the recent projects list or the search palette is open
  (`src/renderer/mod.rs:1216-1220`). Every tick then re-encodes all panes from cache,
  rebuilds the overlay glyph by glyph and copies the whole frame, with nothing changing.
  The pane switcher (Cmd+P) is not in that list and repaints when its handlers ask for a
  frame (15 `mark_dirty()` calls in `src/window/switcher.rs`), so an overlay can work
  without an entry in the test.
- **Two aggravating details for the filter**: its render data clones the full list of
  matches on every tick (`src/window/overlays.rs:69`, called at `src/window/tick.rs:270`),
  although only the visible rows are drawn; and the focused pane's cache is dropped every
  frame while it is open (`mod.rs:1012-1015`).
- **Fix**: remove the five from the test and repaint on input, on worker results (search
  palette), or when the filter's throttled refresh (`overlays.rs:36`) actually changes the
  matches. Make the filter data borrow the visible window of matches.
- **Risk**: low to medium. One input path that forgets to ask for a frame leaves an
  overlay stale until the next key.

### 4. The memory figure forces a full frame every 2 s in every window, changed or not — read

- **What**: `rss_changed` turns true every 2-second epoch without comparing the new
  strings to the old ones (`src/renderer/mod.rs:1148-1164`), and is in the skip test
  (`:1215`). The same block calls `foreground_process_count`, one `tcgetpgrp` per PTY of
  the whole app (`src/terminal/pty.rs:869-872`), and each window's renderer does it.
- **Size**: 0.5 frame per second per window at idle, plus (PTYs × windows) syscalls every
  2 s. The clock adds one frame a minute, which is fine.
- **Fix**: compare the strings and set the flag only on a difference; compute the figure
  once per app tick, not once per window.
- **Risk**: low.

### 5. A synchronized-output burst forces frames that show nothing new — read

- **What**: while a pane is inside a DEC 2026 burst it is drawn from its cached previous
  frame, and `any_sync_deferred` alone forces a frame (`src/renderer/mod.rs:1178-1180`,
  `:1212`). The sync state is also read twice per frame, each read taking the terminal
  read lock and the clock (`mod.rs:1178`, `:1243`, `pane_renderer.rs:171-175`).
- **Size**: one or more full frames per burst, up to the 150 ms cap (about 9 frames).
- **Fix**: when sync-deferred panes are the only reason for the frame and their cache is
  a coherent one, skip the frame.
- **Risk**: low.

---

## Group 2 — What a drawn frame costs

### 6. Every drawn frame copies the vertices of every visible pane again — read

- **What**: pane vertices live in a per-pane cache, but each frame copies all of them,
  plus the bars, into one shared buffer (`src/renderer/mod.rs:1752-1764`), which
  alternates between two buffers (`:1722-1723`).
- **Why it matters**: this is what turns every item of group 1 into megabytes per tick. A
  frame drawn because one status counter moved copies the whole screen.
- **Size**: quads on screen × 288 bytes, per drawn frame. Eight panes of 100×50 with every
  cell filled would be 11.5 MB; real fill is lower and not counted.
- **Fix**: one GPU buffer per pane, written only when that pane is rebuilt. A clean pane
  then costs one draw call and no bytes. The buffer must not be rewritten while the GPU
  still reads the previous frame, so each pane needs two (or a small ring), or the write
  waits on the command buffer's completion.
- **Risk**: medium-low. It also settles the old "two buffers with no guard" item below.

### 7. One changed cell rebuilds the whole pane, under the terminal read lock — read

- **What**: damage is one flag per terminal (`dirty`, `src/terminal/mod.rs:250`), set
  after every batch of output (`src/terminal/parser.rs:552`). A dirty pane is rebuilt
  whole, and the read lock is held for the entire build (`pane_renderer.rs:270-271`),
  glyph rasterization included (`:372-381`). While it is held, that pane's reader thread
  waits to write.
- **The build itself** walks the grid four times (five with a selection): a pass that
  only looks for glyphs missing from the atlas (`:344-370`), backgrounds (`:421-433`), the
  paste-block scan (`:471-474`), then glyphs (`:477-601`). Per non-blank cell: two lookups
  in a `HashMap<char, _>` with the default hasher (`:357`, `:539`, map declared at
  `src/renderer/glyph_atlas.rs:27`), four divisions for texture coordinates (`:554-557`),
  and a row position recomputed per cell (`:550`).
- **Allocations per build**: a fresh vertex `Vec` reserved for the worst case, rows × cols
  × 6 vertices (`:407`, 2.88 MB for 200×50), while the previous one is dropped (`:287`);
  one `Vec` per row with coloured cells (`mod.rs:786-798`); and in the paste-block scan a
  `String` grown character by character plus a trimmed copy, for every visible row
  (`src/terminal/paste_block.rs:100-111`).
- **Fix, cheap first**: reuse the previous `Vec` and reserve what the last build used;
  drop the missing-glyph pass by rasterizing on a miss in the glyph pass (needs item 22's
  UV change, or a restart of the build on a miss); an array for ASCII glyphs; hoist the
  per-row and per-atlas constants; let the paste scan reject a row from its first
  characters without building a `String`. Then per-row damage, so only changed rows are
  rebuilt: a large change, worth it only once item 20 gives a number.
- **Risk**: low for the cheap ones, high for per-row damage.

### 8. Moving a pane on screen rebuilds it — read

- **What**: vertices are in absolute pixels (`pane_renderer.rs:401-402`) and the viewport
  position is in the cache key (`:191`). Horizontal scrolling across columns changes the
  offset on every event (`src/window/mod.rs:654-657`), so every visible pane is rebuilt on
  every frame of the gesture. Same for dragging a divider.
- **Fix**: build vertices relative to the pane and pass the origin per draw call (a small
  buffer the vertex shader adds), then take x and y out of the key.
- **Risk**: medium. Every builder writes absolute positions today, and pixel rounding
  currently includes the pane origin.

### 9. The tab bar and Cmd+P have no "please redraw" of their own: they borrow the focused pane's dirty flag — read

- **What**: `mark_dirty` sets the focused terminal's dirty flag
  (`src/window/mod.rs:2052-2060`); `grep -rn 'mark_dirty()' src` counts 90 call sites. A
  dirty pane cannot reuse its cache, so a change that only concerns an overlay (an arrow
  key in Cmd+P) rebuilds the focused pane's grid.
- **What already has its own signal**: a pane's status bar, through the cache key
  (`src/renderer/mod.rs:1193-1199`); the clock and the memory figure; the tooltip, the
  pane flash, the help hint and the loading bar, each named in the skip test
  (`mod.rs:1205-1225`). The tab bar, the pane switcher, send-to-window and tab rename are
  not in the test; the switcher goes through `mark_dirty` (15 calls in
  `src/window/switcher.rs`), the other three were not traced.
- **Also**: Cmd+P draws an opaque backdrop over the whole window
  (`src/renderer/mod.rs:2939-2947`), and the panes underneath are still built, copied and
  drawn.
- **Fix**: a window-level "needs a frame" flag read by the skip test next to the pane
  flags. This is the prerequisite of items 2 and 3. Under an opaque overlay, skip the
  panes without consuming their dirty flags.
- **Risk**: low per site, but each of the 90 has to be sorted into "pane content" or
  "bars and overlays".

### 10. A text selection costs one test and one quad per selected cell — read

- **What**: for every row and every column the build asks `is_selected`
  (`pane_renderer.rs:436-441`), which re-orders the selection each call
  (`src/terminal/mod.rs:2471-2496`), and pushes one quad per selected cell. Extending the
  selection marks the pane dirty even when the mouse stayed in the same cell
  (`terminal/mod.rs:2756`).
- **Size**: a full-screen selection on 200×50 is 10 000 calls and 2.88 MB of extra
  vertices, on each build of the pane while the selection exists.
- **Fix**: compute the selected column range once per row and push one quad, as
  backgrounds already do; mark dirty only when the end cell changed.
- **Risk**: low (same pixels; the vertex snapshots change).

### 11. The bars are rebuilt from scratch on every drawn frame — read

- **What**: the overlay vertex list starts as an empty `Vec` each frame
  (`src/renderer/mod.rs:1274`), and the tab bar, global bar and subject strip are
  re-rendered glyph by glyph (`mod.rs:1840`, `:2182`, `:2240`), each string walked twice
  (`src/renderer/context.rs:123-132`). The tab titles are built as `String`s on every
  tick, drawn or not (`src/window/tick.rs:1005-1018`).
- **Size**: small next to items 6 and 7.
- **Fix**: keep the `Vec` in the renderer; cache the bars' vertices behind a key.
- **Risk**: low. Do it after item 9, which gives the bars their change signal.

### 12. The drawable is taken before the frame is built — read, effect assumed

- **What**: `nextDrawable` is called at `src/renderer/mod.rs:1230`, the CPU build starts
  at `:1263`. The drawable is held for the whole build.
- **Effect**: with the layer's default settings, `nextDrawable` can block the main thread
  when no drawable is free (assumed: system behavior, not read in code).
- **Fix**: build first, acquire last. The dirty flags are consumed only once the frame is
  certain (`:1246-1258`), so that logic moves with it.
- **Risk**: low.

---

## Group 3 — Main-thread work that lands inside frames

### 13. A width resize re-wraps the full scrollback of every visible pane, once per frame — measured, and rare in the logs

- **What**: each step of a live window resize asks for a pane resize, run once per frame
  (`src/window/resize.rs:281-282`, `:89-100`). For every on-screen pane whose column count
  changed, the write lock is taken and the terminal re-wraps scrollback and grid as one
  stream (`resize.rs:154-158`, `src/terminal/mod.rs:2040-2171`; alternate-screen panes
  re-wrap their scrollback too, `:1956-1965`). Dragging a column divider takes the same
  path (`src/window/mod.rs:823-832`). So does switching to a tab that was not resized with the window
  (`src/window/tabs.rs:72`).
- **Size, in the bench**: 15 ms per pane per step on average, 29 ms for a single step,
  for a full scrollback at 200 columns. One such pane uses most of a 16.7 ms frame; four
  would take 62 ms per step, about 16 frames a second. Each pane's reader thread is
  stalled for the time of its own re-wrap.
- **Size, in real use**: far less often than the bench suggests. The resize pass logs
  itself when it takes 8 ms or more, and the two log files hold 9 such lines in all, the
  slowest at 20.8 ms for 4 panes. Why real panes are cheaper than the bench pane was not
  established (shorter scrollbacks, shorter lines and fewer width changes are candidates,
  none checked).
- **Fix, in order**: (a) during a resize burst, resize only the visible grid and re-wrap
  the scrollback once when the burst settles (a settle countdown already exists for the
  repaint repair, `resize.rs:170-177`); (b) emit rows already trimmed instead of padding
  to the new width then trimming and shrinking (`terminal/mod.rs:2168-2170`); (c) re-wrap
  on a worker and swap in.
- **Risk**: (a) medium: the line that wraps across the scrollback/grid boundary, and the
  absolute line indices held by the selection and the filter, must survive the delay;
  `notes/display-glitches.md` has the history. (b) low, the reflow tests guard it.

### 14. Twice a second the main thread probes every pane's processes, and about once a second it lists the whole process table several times — read

- **What**: every 30 ticks, about 0.5 s (`src/window/tick.rs:959-966`), `check_running` runs for every
  pane of every tab and calls `agent_session::for_shell` (`src/surface.rs:652-655`,
  `:583-585`). For a pane with no Claude session it falls through four more scanners
  (`src/agent_session.rs:84-129`), each with its own 1-second cache
  (`codex_session.rs:27`, `omp_session.rs:35`, `tazu_session.rs:25`, `pi_session.rs:44`).
  When a cache expires, each of the four lists every process: Codex with its own call
  (`codex_session.rs:153-160`), Pi, omp and Tazu through Pi's `live_pids`
  (`pi_session.rs:551-577`; omp by a wrapper, `omp_session.rs:682-684`; Tazu directly,
  `tazu_session.rs:269`). On top of that, the Pi and omp lookups each run an uncached
  probe of the shell's children for every pane they do not know, on every pass
  (`pi_session.rs:647-649`, `detect` at `:655-674`; `omp_session.rs:653-655`, `detect` at
  `:660-679`).
- **Size**: not timed. It is a burst in one tick, proportional to the number of processes
  on the machine and to the number of panes that run no agent.
- **Fix**: one shared process listing for all scanners, taken on a background thread; the
  tick reads a snapshot.
- **Risk**: low to medium (how fast a pane that just started an agent is recognized).

### 15. Every 2 s, the git branch is re-read from disk for every pane of every tab — read

- **What**: `poll_git_branches` (`src/window/tick.rs:677-690`, interval set at `:137`)
  calls `refresh_git_branch` for all panes (`src/surface.rs:827-840`), which walks up the
  directory tree testing `.git` at each level (`src/terminal/parser.rs:18-43`).
- **Size**: panes × directory depth × two or three filesystem calls, in one tick. A
  working directory on a slow mount blocks the frame.
- **Fix**: only the active tab's panes, plus a refresh when the directory changes; or off
  the main thread; or spread the panes over several ticks.
- **Risk**: low.

### 16. Cmd+P reads files on the main thread, and rebuilds its whole list on every bell — read

- **What**: opening the switcher loads the bookmarks and the anchors
  (`src/window/switcher.rs:1086-1087`) and one small JSON file per pane
  (`:1174-1177`); the memory view walks each pane's process tree (`:1144`). While it is
  open, every change of attention state re-runs the whole opening
  (`:1053-1061`, `:1017-1028`, polled from `src/app.rs:273`). And while it is open, every
  tick rebuilds two hash maps over all panes and the full list of render rows
  (`src/window/tick.rs:407-435`), on ticks where the renderer then skips the frame as
  well as on the others.
- **Fix**: cache the per-conversation counts; on an attention change, patch the flags in
  the existing rows; store the subject colour in the row when the list is built.
- **Risk**: low.

### 17. A docked pane view is serialized and cloned on every tick — read

- **What**: `sync_docks` runs at the start of every tick (`src/window/tick.rs:175`). For
  each visible docked view it deep-clones the view (`src/window/dock_view.rs:784`, again
  at `:491`) and builds its change key by serializing all its cards to JSON
  (`:480-486`). When the key or the width (by a point or more) differs, the list's
  subviews are all removed and built again (`:500-518`).
- **Size**: proportional to the view; microseconds for a few cards, not timed.
- **Fix**: a version counter bumped when the view is set, compared instead of the JSON.
- **Risk**: low.

### 18. The log level defaults to Debug, so scrolling writes to disk on the main thread — read (level), measured (share of debug lines), assumed (cost)

- **What**: `src/main.rs:147` falls back to `LevelFilter::Debug` when `RUST_LOG` is not
  set, and the file logger writes each line as it comes (`main.rs:159`). `CLAUDE.md` says
  the default is INFO. The current log holds 7 160 `[DEBUG]` lines out of 19 408. When
  the wheel scrolls the scrollback instead of being forwarded to the program (the `else`
  of `mouse_mode >= 1000 && sgr`, `src/input.rs:716`), every wheel event that moves at
  least one line logs one debug line under the terminal write
  lock (`input.rs:727-729`), and scrolling logs an info line per page crossed (`src/terminal/mod.rs:696-716`).
- **Fix**: decide which of the code and the doc is right; if Debug stays, buffer the
  writer.
- **Risk**: low.

---

## Group 4 — Output path, presentation, glyphs

### 19. The render thread takes terminal locks just to read flags — read; lock fairness assumed

- **What**: `dirty` and the cursor epoch are atomics, but they are fields of the
  `RwLock`-protected terminal (`src/terminal/mod.rs:248`, `:250`), and the sync state is a
  plain `bool` and an `Option<Instant>` next to them (`:268-269`). Reading any of them
  takes a read lock: the cursor epoch
  (`src/renderer/mod.rs:1113-1117`), the sync check (`pane_renderer.rs:171-175`), the
  dirty peek (`mod.rs:1182-1186`), the key (`pane_renderer.rs:189`), the dirty swap
  (`mod.rs:1251-1256`). The reader thread takes the write lock once per chunk of at most
  4 KB (`src/terminal/pty.rs:455`, `:551-552`, `src/terminal/parser.rs:268`), with no
  budget and no batching across chunks. A read queued behind a waiting writer waits for
  it: that is the lock's policy as the comment at `src/window/mod.rs:2054-2055` describes
  it, not something tested here.
- **Under the write lock**: grapheme segmentation of all printed text, with a second pass
  to count characters (`parser.rs:281-283`), which `notes/vt-parser-batching.md` planned
  to do before the lock ("splitting graphemes" is listed under the parsing that "happens
  without a lock"); two atomic writes per printed character (`terminal/mod.rs:828`,
  `:1781-1784`); and per call of `scroll_up` a blank row built only to be the
  argument of a `resize` that needs it only when the grid is short of rows (`:1222-1225`).
- **Size**: not timed. The count of lock acquisitions equals the count of chunks.
- **Fix**: move the two atomics to a small shared struct outside the lock; give the sync
  state an atomic form there (a flag and a start time in milliseconds), which is a small
  redesign and not a move; read with a larger buffer and drain what is available before
  applying, capped by size or time; write ASCII runs without segmentation; bump the epoch
  once per batch; build that row only when needed (`resize_with`).
- **Risk**: low for each, except the sync state: medium, since the frame logic reads it
  twice and a burst ending between the two reads is the case the code guards against
  (`src/renderer/mod.rs:1239-1240`).
- **Hostile case, same file**: delete-chars and insert-chars loop `n` times over an
  O(columns) shift with `n` taken from the sequence (`terminal/mod.rs:1668-1673`,
  `:1688-1693`). Clamp `n` to the columns left of the row.

### 20. No frame is ever timed or counted — read

- **What**: the display path logs two timings, the pane-open milestones (`PANE-OPEN`,
  `src/surface.rs:64-82`) and the resize pass when it takes 8 ms or more
  (`src/window/resize.rs:184-190`). A search for
  `Instant::now` and `elapsed()` in `src/app.rs`, `src/window/tick.rs`,
  `src/window/resize.rs` and four files of `src/renderer/` (`mod.rs`, `pane_renderer.rs`,
  `context.rs`, `layer.rs`) finds no tick duration, no count of frames presented or skipped, and no
  record of what caused a frame.
- **Fix**: time `tick()` and `render_panes`; count frames per cause (output, blink,
  memory figure, overlay, sync, key change), panes rebuilt and bytes copied; expose them
  over the socket or log them once a minute. The memory report overlay is a natural place
  to show them.
- **Risk**: none. This is what turns the "read" tags of this note into numbers.

### 21. Frames follow a 60 Hz timer, not the display — read, effect assumed

- **What**: one `NSTimer` at `1 / fps` drives everything (`src/app.rs:231-237`, added in
  common run-loop modes at `:530`); in the app, the window's `tick()` is called from
  there only (`app.rs:251`), and the handlers that want a frame set a flag for the next
  tick (`mark_dirty`, `src/window/mod.rs:2052-2060`). A search of `src/` for `CADisplayLink`, `displaySyncEnabled`,
  `presentsWithTransaction`, `maximumDrawableCount`, `addCompletedHandler` and
  `setNeedsDisplay` finds nothing. Frames end with `presentDrawable` and `commit`
  (`src/renderer/mod.rs:1794-1795`).
- **Effect (assumed)**: a keystroke waits 0 to 16.7 ms for the next tick, then for the
  display's refresh; on a 120 Hz screen the app draws at 60. During a live resize the
  layer is resized at once (`src/window/resize.rs:212-216`) and the matching frame comes
  on the next tick.
- **Fix**: a display link paused when idle, plus an immediate tick when the focused pane
  receives output. Several countdowns count frames, not time, and would need converting.
- **Risk**: medium.

### 22. Glyph misses are rasterized inside the frame, and an atlas grow rebuilds every pane — read, frequency measured

- **What**: a character not yet in the atlas is rasterized during the pane build, on the
  main thread, with the terminal lock held (`pane_renderer.rs:372-381`). Each call
  allocates a bitmap for the built-in shapes before knowing the character is one
  (`src/renderer/glyph_atlas.rs:973`), creates a bitmap context per glyph (`:993`), and
  counts non-zero bytes for a trace line whatever the log level (`:1030`). The fallback
  path asks the font for its display name for another trace line (`:626`).
- **Atlas grow**: texture coordinates are divided by the atlas height
  (`pane_renderer.rs:555`), so doubling the height (`glyph_atlas.rs:1319`, `:1366`)
  invalidates every cached pane (`src/renderer/mod.rs:1068-1074`, `:1646-1657`). The
  shader already receives the atlas size and does not use it
  (`shaders/terminal.metal:29`).
- **Frequency (measured)**: 10 grows in a log that holds three launches. The first group
  of three comes within 32 s of a `Kova starting` line; the start times of the other two
  launches were not read.
- **Fix**: drop the two trace-only computations; allocate the built-in bitmap only for
  built-in characters; store texture coordinates in pixels and divide in the shader, so a
  grow invalidates nothing.
- **Risk**: low. Low priority: 10 grows in the whole current log.

---

## Looked at and not kept

- **A character no font has, looked up again on every draw**: the code path exists
  (`glyph_atlas.rs:646` logs a warning and caches no failure), but the warning appears 0
  times in `kova.log` and `kova.log.1`. Not observed.
- **The Metal layer is not marked opaque**: the only `setOpaque` in `src/` is on the
  question card's panel (`src/ask_card.rs:506`), but the layer's default and the
  compositor gain were not checked.
- **Overdraw**: blending is on for everything (`src/renderer/pipeline.rs:37-41`) and a
  dimmed pane adds one full-pane quad (`pane_renderer.rs:655-666`). The fragment shader is
  two branches and one nearest sample (`shaders/terminal.metal:52-67`). Not measured, and
  nothing read points at it.
- **Vertical scrollback scrolling**: a wheel event moves an offset, marks the pane dirty
  and resets the blink (`src/terminal/mod.rs:661-720`, `cursor_moved` at `:719`). Nothing
  in it grows with the scrollback length; the pane is rebuilt once per frame like any
  other change (item 7), and it logs as item 18 says.

## Already good, keep

- Dirty flags are only peeked before the skip decision and consumed once a drawable is in
  hand (`src/renderer/mod.rs:1166-1258`).
- One clear, one encoder, one pipeline, one draw per pane with a scissor, one for the bars
  (`mod.rs:1688-1789`).
- A clean pane is drawn from its cache, and a pane inside a synchronized burst from its
  last coherent frame (`pane_renderer.rs:141-157`).
- Backgrounds are one quad per run of same-colour cells (`mod.rs:786-798`).
- A resize is coalesced to one per frame, sizes are compared under the read lock first,
  off-screen panes are deferred, only the active tab is touched
  (`src/window/resize.rs:89-100`, `:144-153`, `:129`).
- One write lock per chunk on the reader thread, PTY answers written after it is released
  (`src/terminal/parser.rs:258-268`, `:554-557`).
- The Ctrl+F re-search is throttled (`src/window/overlays.rs:36`) and costs 3.5 ms on a
  full scrollback (measured).

## Where the earlier notes' open items stand

From `todo_optims.md`, display section:

- **Instancing**: unchanged. A vertex is 48 bytes, the shader indexes by vertex id, the
  draw is `drawPrimitives` (`src/renderer/vertex.rs:3-8`, `shaders/terminal.metal:26-32`,
  `src/renderer/mod.rs:1783`).
- **Double glyph lookup**: unchanged (item 7).
- **Allocations per build**: unchanged, and larger than noted (item 7).
- **Two vertex buffers with no GPU guard**: unchanged (`mod.rs:1722-1723`, grow at
  `:1736-1747`); item 6 would replace them.
- **PTY capture on by default**: unchanged (`src/terminal/pty.rs:472-475`, write at
  `:546-548`).
- **Measure**: unchanged (item 20).

From `perf-audit-2026-11-19.md`, section 3:

- **No early-out in the tick, every pane of every tab swept**: unchanged
  (`src/window/tick.rs:964-966` and the sweeps around it). Only the GPU step is skipped.
- **No occlusion or minimized-window check**: unchanged; a search of `src/` for
  `occlusion` and `isMiniaturized` finds nothing.
- **Reader threads poll every 100 ms**: unchanged (`src/terminal/pty.rs:511`).
- **Agent scanners walk the process table**: unchanged (item 14).

From `pane-open-perf.md`:

- **Resize after a split**: the write lock is now taken only when the size changed
  (`src/window/resize.rs:144-154`); the scrollback re-wrap is still synchronous (item 13).
- **No immediate redraw after input, IPC drained after the tick**: unchanged
  (`src/app.rs:251`, `:278-282`).
