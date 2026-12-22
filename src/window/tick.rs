//! The per-frame pass. `tick` is what the run-loop timer calls: it drains the
//! PTYs, keeps the tab list and the session file in step, and builds the render
//! data for every overlay that is open, then hands the whole frame to the
//! renderer. `setup_metal` is what puts the layer under it in the first place.

use super::*;

/// Keep the same tab after removals before it. If it closed, prefer the next
/// surviving tab, falling back to the previous one at the end of the strip.
fn active_tab_after_removals(active: usize, removed: &[usize], remaining: usize) -> usize {
    let removed_before = removed.iter().filter(|&&idx| idx < active).count();
    active.saturating_sub(removed_before).min(remaining.saturating_sub(1))
}

use crate::surface::pane_attention;

/// The focus outline only tells which pane has the keyboard when there is
/// another pane on screen to tell it from; around a lone pane it is noise.
fn outlines_focused_pane(panes_on_screen: usize) -> bool {
    panes_on_screen > 1
}

/// Whether a pane is drawn this frame: not minimized and not scrolled
/// entirely out of the strip (the test `Renderer::rebuild_pane_draws` skips on).
fn is_on_screen(minimized: bool, x: f32, width: f32, screen_width: f32) -> bool {
    !minimized && x + width > 0.0 && x < screen_width
}

/// The panes of `(id, minimized, x, width)` this frame draws (`is_on_screen`).
fn shown_pane_ids(panes: impl Iterator<Item = (PaneId, bool, f32, f32)>, screen_width: f32) -> Vec<PaneId> {
    panes
        .filter(|&(_, minimized, x, width)| is_on_screen(minimized, x, width, screen_width))
        .map(|(id, ..)| id)
        .collect()
}

/// How many panes sit entirely off-screen, left and right of the visible strip.
///
/// Fed `(x, width, minimized)` per pane, in the tab's own pixel space. Minimized
/// panes are skipped rather than counted: they are zero-sized by design, not
/// pushed out of sight by horizontal scroll, and the status bar's `‹N` / `N›`
/// hints are about what scrolling would bring back.
fn hidden_pane_counts(
    panes: impl Iterator<Item = (f32, f32, bool)>,
    screen_width: f32,
) -> (usize, usize) {
    let mut left = 0usize;
    let mut right = 0usize;
    for (x, width, minimized) in panes {
        if minimized {
            continue;
        }
        if x + width <= 0.0 {
            left += 1;
        } else if x >= screen_width {
            right += 1;
        }
    }
    (left, right)
}

/// The vertical line the boundary flash paints when a navigation ran into the
/// edge of the layout: the focused pane's right or left side, full height.
fn boundary_flash_line(vp: &PaneViewport, is_right: bool) -> (f32, f32, f32, f32, bool) {
    let edge_x = if is_right { vp.x + vp.width } else { vp.x };
    (edge_x, vp.y, vp.y + vp.height, 1.0, is_right)
}

/// The loading bar's `(ready, total)`, or `None` once the restore is over.
///
/// A tab still waiting its turn holds the bar up even when every pane already
/// spawned is ready, which is what keeps it from flashing away and back on a
/// session restored in batches.
fn loading_progress(ready: u32, fixed_total: u32, deferred_remaining: u32) -> Option<(u32, u32)> {
    (ready < fixed_total || deferred_remaining > 0).then_some((ready, fixed_total))
}

/// Whether the pane at `position` (in tab, then pane order) has its git
/// branch refreshed on tick `tick` of each `interval`-tick cycle: every pane
/// once per cycle, the panes spread evenly over the ticks.
fn git_polled_on(position: u32, tick: u32, interval: u32) -> bool {
    position % interval == tick % interval
}

/// Everything the frame's panes contribute to `render_panes`, gathered in one
/// pass over the active tab so the borrow on the tab list is taken once.
struct FramePanes {
    pane_data: Vec<crate::renderer::PaneRenderData>,
    pty_ptr: Option<*const crate::terminal::pty::Pty>,
    focus_reporting: bool,
    tab_titles: Vec<(String, bool, Option<usize>, bool, bool, bool, bool)>,
    panes_vp: PaneViewport,
    /// Where the panes start: the home column's width, when it is shown.
    pane_left: f32,
    screen_width: f32,
    total_columns: usize,
    focused_column: usize,
    active_tab: usize,
    total_tabs: usize,
    active_tab_name: String,
    working_agents: usize,
    unread_panes: usize,
    sleeping_panes: usize,
    subject_strip: crate::renderer::SubjectStrip,
}

impl KovaView {
    /// Initialize Metal rendering with the given tabs.
    pub fn setup_metal(&self, _mtm: MainThreadMarker, config: &Config, tabs: Vec<Tab>, active_tab: usize) {
        log::info!("Setting up Metal");
        let device = MTLCreateSystemDefaultDevice()
            .expect("no Metal device");

        let layer = CAMetalLayer::new();
        layer.setDevice(Some(&device));
        layer.setPixelFormat(objc2_metal::MTLPixelFormat::BGRA8Unorm);
        layer.setFramebufferOnly(true);

        let frame = self.frame();
        let scale = if let Some(window) = self.window() {
            window.backingScaleFactor()
        } else {
            2.0
        };
        layer.setContentsScale(scale);
        layer.setDrawableSize(CGSize {
            width: frame.size.width * scale,
            height: frame.size.height * scale,
        });

        self.setWantsLayer(true);
        self.setLayer(Some(&layer));
        self.ivars().metal_layer.set(layer.clone()).ok();

        self.ivars().last_scale.set(scale);

        let terminal_for_renderer = tabs[active_tab].first_pane().terminal.clone();

        let renderer = Arc::new(parking_lot::RwLock::new(
            Renderer::new(&device, &layer, terminal_for_renderer, scale, config),
        ));

        self.ivars().renderer.set(renderer).ok();
        self.ivars().config.set(config.clone()).ok();
        self.ivars().keybindings.set(Keybindings::from_config(&config.keys)).ok();
        self.ivars().git_poll_interval.set(config.terminal.fps * 2);
        self.ivars().help_hint_frames.set(config.terminal.fps * 3);
        // Tabs restored from a session carry the pixel geometry of the display
        // they were saved on: convert it to this window's display.
        let mut tabs = tabs;
        for tab in tabs.iter_mut() {
            tab.adopt_geometry_scale(scale as f32);
        }
        *self.ivars().tabs.borrow_mut() = tabs;
        self.ivars().active_tab.set(active_tab);
    }

    /// Called by the global render timer in AppDelegate for each window.
    /// Handles all per-frame work: command injection, auto-scroll, git polling,
    /// pane reaping, rendering, focus reporting, and window title updates.
    /// Returns `false` if the window has no tabs left and should be closed.
    pub fn tick(&self) -> bool {
        let span = crate::renderer::frame_stats::Span::start();
        crate::renderer::frame_stats::phase_begin();
        let alive = self.tick_inner();
        crate::renderer::frame_stats::record_tick(span);
        alive
    }

    fn tick_inner(&self) -> bool {
        use crate::renderer::frame_stats::phase;
        let ivars = self.ivars();
        if ivars.closing.get() {
            return false;
        }

        self.sample_focused_pane();
        phase("sample_focused_pane");

        let renderer = match ivars.renderer.get() {
            Some(r) => r.clone(),
            None => return true, // not yet initialized
        };
        let layer = match ivars.metal_layer.get() {
            Some(l) => l.clone(),
            None => return true,
        };

        // Resize asked by a live resize or a separator drag, once per frame.
        // First, so the commands injected below start at the pane's real size.
        self.flush_pending_resize();
        phase("flush_pending_resize");

        // Before anything reads the tab order or the panes' width.
        self.tick_home();
        phase("home_tab");

        // Docked native views follow their panes (splits, resize, tab switch).
        self.sync_docks();
        phase("sync_docks");

        self.ask_about_duplicate_session();
        phase("duplicate_session");

        self.inject_pending_commands();
        phase("inject_commands");

        self.restore_deferred_tabs();
        phase("restore_deferred_tabs");

        self.extend_drag_selection();
        phase("drag_selection");

        // The band a filter jump left on its line is cleared once it has run
        // its course. A pane without one pays a read lock and nothing else.
        {
            let tabs = ivars.tabs.borrow();
            for tab in tabs.iter() {
                tab.for_each_pane(&mut |pane| {
                    let showing = pane.terminal.read().highlight_line.is_some();
                    if showing {
                        pane.terminal.write().tick_highlight_line();
                    }
                });
            }
        }
        phase("highlight_lines");

        // --- Deferred winsize restores, debounced robust repaint after a
        // resize burst settles, post-restore hole check ---
        self.tick_resize_repairs();
        phase("resize_repairs");

        self.poll_git_branches();
        phase("git_branches");

        let reaped = self.reap_exited_panes();
        phase("reap_panes");
        if !reaped {
            return false;
        }

        // Build pane render list from active tab only
        let active_idx = ivars.active_tab.get();
        let split_min_w = ivars.config.get()
            .map(|c| c.splits.min_width)
            .unwrap_or(300.0)
            * ivars.last_scale.get().max(1.0) as f32;
        let FramePanes {
            pane_data,
            pty_ptr,
            focus_reporting,
            tab_titles,
            panes_vp: active_panes_vp,
            pane_left,
            screen_width,
            total_columns,
            focused_column,
            active_tab,
            total_tabs,
            active_tab_name,
            working_agents,
            unread_panes,
            sleeping_panes,
            subject_strip,
        } = match self.collect_frame_panes(&renderer, &layer, active_idx, split_min_w) {
            Some(f) => f,
            None => return false,
        };
        phase("collect_panes");

        self.report_app_focus(focus_reporting, pty_ptr);
        phase("app_focus");

        self.sync_window_title(&pane_data);
        phase("window_title");

        self.wake_shown_panes(active_idx, &pane_data, pane_left, screen_width);
        phase("wake_panes");

        // Collect split separators from active tab
        let separators = {
            let tabs = ivars.tabs.borrow();
            if let Some(tab) = tabs.get(active_idx) {
                let mut seps = Vec::new();
                tab.collect_separators(active_panes_vp, &mut seps);
                seps
            } else {
                Vec::new()
            }
        };

        let minimized_counts = self.minimized_counts(active_idx);

        // Decrement help hint countdown
        let help_hint_remaining = ivars.help_hint_frames.get();
        if help_hint_remaining > 0 {
            ivars.help_hint_frames.set(help_hint_remaining - 1);
        }
        let show_help = ivars.show_help.get();
        let show_mem_report = ivars.show_mem_report.get();

        // Build filter render data if active. Re-run the search first if the
        // pane's content changed: the matches hold absolute line indices that
        // shift as output trims the scrollback or a resize reflows it.
        phase("separators");
        self.refresh_filter_matches();
        phase("filter");
        let filter_guard = ivars.filter.borrow();
        let filter_data = filter_guard.as_ref().map(|f| f.render_data());

        // Compute left_inset from traffic light buttons
        let left_inset = {
            let inset = self.window()
                .and_then(|win| {
                    let scale = win.backingScaleFactor() as f32;
                    win.standardWindowButton(NSWindowButton::ZoomButton)
                        .map(|btn| {
                            let frame = btn.frame();
                            let right_edge = (frame.origin.x + frame.size.width) as f32;
                            (right_edge + 8.0) * scale
                        })
                })
                .unwrap_or(140.0);
            ivars.tab_bar_left_inset.set(inset);
            inset
        };
        // Output or a scroll may have slid other text under a still pointer.
        phase("left_inset");
        self.refresh_stale_url_hover();
        let (hover_segments, hover_text, hover_pane_id) = {
            let h = ivars.hovered_url.borrow();
            (
                h.as_ref().map(|(_, segs, _)| segs.clone()),
                h.as_ref().map(|(_, _, url)| url.clone()),
                h.as_ref().map(|(pid, _, _)| *pid),
            )
        };
        phase("url_hover");
        // Reads the cell size from the renderer: before the write lock.
        let home_column = self.home_column();
        let mut r = renderer.write();
        phase("renderer_lock");
        r.hovered_url = hover_segments;
        r.hovered_url_text = hover_text;
        r.hovered_url_pane_id = hover_pane_id;
        // Count hidden panes (fully off-screen). Minimized panes are excluded:
        // they are zero-sized by design, not hidden by horizontal scroll.
        let (hidden_left, hidden_right) = hidden_pane_counts(
            pane_data.iter().map(|p| (p.viewport.x - pane_left, p.viewport.width, p.minimized)),
            screen_width - pane_left,
        );
        let keys_config = ivars.config.get().map(|c| &c.keys);

        // Build recent projects render data if overlay is active (uses cached data)
        let rp_guard = ivars.recent_projects.borrow();
        let rp_entries: Vec<&crate::renderer::RecentProjectEntry> = rp_guard.as_ref()
            .map(|state| state.visible.iter().map(|&i| &state.items[i].render).collect())
            .unwrap_or_default();
        let rp_data = rp_guard.as_ref().map(|state| {
            crate::renderer::RecentProjectsRenderData {
                entries: &rp_entries,
                query: &state.query,
                cursor: state.cursor,
                total: state.items.len(),
                selected: state.selected,
                scroll: state.scroll,
            }
        });

        // Build search palette render data + decrement pane flash counter
        let sp_guard = ivars.search_palette.borrow();
        let sp_rows: Vec<crate::renderer::SearchRowRender> = sp_guard.as_ref()
            .map(|state| state.rows.iter().map(|r| match r {
                SearchRow::Header(t) => crate::renderer::SearchRowRender { text: t.as_str(), is_header: true },
                SearchRow::Hit(h) => crate::renderer::SearchRowRender { text: h.label.as_str(), is_header: false },
            }).collect())
            .unwrap_or_default();
        let sp_data = sp_guard.as_ref().map(|state| {
            crate::renderer::SearchPaletteRenderData {
                query: &state.query,
                cursor: state.cursor,
                submitted_query: &state.submitted_query,
                searching: state.searching,
                rows: &sp_rows,
                selected: state.selected,
                scroll: state.scroll,
            }
        });

        // Pane flash for search-palette jumps: pulse the matching pane's border
        // for the configured number of frames, then clear.
        r.pane_flash = None;
        r.pane_flash_label = None;
        let mut flash_slot = ivars.pane_flash.borrow_mut();
        if let Some(flash) = flash_slot.as_mut() {
            if flash.remaining_frames > 0 {
                flash.remaining_frames -= 1;
                if let Some(target) = pane_data.iter().find(|p| p.pane_id == flash.pane_id) {
                    let vp = &target.viewport;
                    // Linear fade from 1.0 → 0.0 over the last 30 frames; a
                    // longer flash simply holds at full opacity before it.
                    let alpha = (flash.remaining_frames as f32 / 30.0).clamp(0.0, 1.0);
                    r.pane_flash = Some((vp.x, vp.y, vp.width, vp.height, alpha));
                    r.pane_flash_label = flash
                        .label
                        .as_ref()
                        .map(|l| (l.name.clone(), l.parent.clone(), l.session.clone()));
                } else {
                    // Pane disappeared (e.g. closed) — drop the flash.
                    *flash_slot = None;
                }
            } else {
                *flash_slot = None;
            }
        }
        drop(flash_slot);

        // Build list-overlay render data (send-to-window or merge-tab)
        let stw_guard = ivars.send_to_window.borrow();
        let mt_guard = ivars.merge_tab.borrow();
        let overlay_labels: Vec<String> = if stw_guard.is_some() {
            stw_guard.as_ref().unwrap().entries.iter().map(|e| e.label.clone()).collect()
        } else if mt_guard.is_some() {
            mt_guard.as_ref().unwrap().entries.iter().map(|e| e.label.clone()).collect()
        } else {
            Vec::new()
        };
        let stw_data = if let Some(state) = stw_guard.as_ref() {
            Some(crate::renderer::SendToWindowRenderData {
                title: "Send Tab to Window",
                entries: &overlay_labels,
                selected: state.selected,
                has_new_entry: state.entries.last().map_or(false, |e| e.window_index.is_none()),
            })
        } else if let Some(state) = mt_guard.as_ref() {
            Some(crate::renderer::SendToWindowRenderData {
                title: "Merge Tab Into",
                entries: &overlay_labels,
                selected: state.selected,
                has_new_entry: false,
            })
        } else {
            None
        };

        // Build tab/pane switcher render data (one entry per column)
        let ps_guard = ivars.pane_switcher.borrow();
        // Each box is drawn in its subject's color: by tab and name for a
        // header, by pane for a member, read when the list opened.
        let empty_colors = super::switcher::SubjectColors::default();
        let colors = ps_guard.as_ref().map_or(&empty_colors, |s| &s.subject_colors);
        let (header_colors, member_colors) = (&colors.headers, &colors.members);
        let ps_cols_rows: Vec<Vec<crate::renderer::PaneSwitcherRowRender>> = ps_guard.as_ref()
            .map(|state| state.columns.iter().map(|col| col.iter().map(|r| match r {
                SwitcherRow::TabHeader(t) => crate::renderer::PaneSwitcherRowRender { text: t.as_str(), is_header: true, has_bell: false, has_completion: false, minimized: false, working: false, background: false, process: None, bookmarked: false, anchored: false, raf_todo: None, raf_idea: None, subject_header: false, in_subject: false, box_top: false, box_bottom: false, subject_color: None, pane_id: None },
                // A subject header opens its box; an empty subject's closes it too.
                SwitcherRow::SubjectHeader { name, empty, tab } => crate::renderer::PaneSwitcherRowRender { text: name.as_str(), is_header: true, has_bell: false, has_completion: false, minimized: false, working: false, background: false, process: None, bookmarked: false, anchored: false, raf_todo: None, raf_idea: None, subject_header: true, in_subject: false, box_top: true, box_bottom: *empty, subject_color: header_colors.get(&(*tab, name.clone())).copied(), pane_id: None },
                SwitcherRow::Pane { pane_id, title, has_bell, has_completion, minimized, working, background, process, bookmarked, anchored, raf_todo, raf_idea, subject, last_in_subject, .. } => crate::renderer::PaneSwitcherRowRender { text: title.as_str(), is_header: false, has_bell: *has_bell, has_completion: *has_completion, minimized: *minimized, working: *working, background: *background, process: process.as_deref(), bookmarked: *bookmarked, anchored: *anchored, raf_todo: raf_todo.as_deref(), raf_idea: raf_idea.as_deref(), subject_header: false, in_subject: subject.is_some(), box_top: false, box_bottom: *last_in_subject, subject_color: member_colors.get(pane_id).copied(), pane_id: Some(*pane_id) },
                // A bookmark row borrows the pane row's shape: its title on the
                // left, the project and agent dim on the right.
                SwitcherRow::Bookmark { title, detail, .. } => crate::renderer::PaneSwitcherRowRender { text: title.as_str(), is_header: false, has_bell: false, has_completion: false, minimized: false, working: false, background: false, process: detail.as_deref(), bookmarked: false, anchored: false, raf_todo: None, raf_idea: None, subject_header: false, in_subject: false, box_top: false, box_bottom: false, subject_color: None, pane_id: None },
                // An anchor row is the same shape, painted like a saved
                // conversation: it is one, and its section header is what says
                // it is today's.
                SwitcherRow::Anchor { title, detail, .. } => crate::renderer::PaneSwitcherRowRender { text: title.as_str(), is_header: false, has_bell: false, has_completion: false, minimized: false, working: false, background: false, process: detail.as_deref(), bookmarked: true, anchored: true, raf_todo: None, raf_idea: None, subject_header: false, in_subject: false, box_top: false, box_bottom: false, subject_color: None, pane_id: None },
            }).collect()).collect())
            .unwrap_or_default();
        let ps_columns: Vec<crate::renderer::PaneSwitcherColumnRender> = ps_guard.as_ref()
            .map(|state| ps_cols_rows.iter().enumerate().map(|(i, rows)| crate::renderer::PaneSwitcherColumnRender {
                rows,
                scroll: state.scroll.get(i).copied().unwrap_or(0),
            }).collect())
            .unwrap_or_default();
        let ps_data = ps_guard.as_ref().map(|state| crate::renderer::PaneSwitcherRenderData {
            columns: &ps_columns,
            selected_col: state.selected_col,
            selected_row: state.selected_row,
            filtered: state.filtered,
            show_bookmarks: state.view == super::switcher::SwitcherView::Bookmarks,
            show_working: !state.filtered && state.view == super::switcher::SwitcherView::Working,
            show_recent: !state.filtered && state.view == super::switcher::SwitcherView::Recent,
            memory_total: state.memory_total.map(|(bytes, panes)| (super::switcher::format_memory(bytes), panes)),
            pane_number: (!state.pane_number.is_empty()).then(|| (state.pane_number.as_str(), state.pane_number_exists)),
        });

        // Update resize feedback (decrement frames, build text)
        if let Some(mut fb) = ivars.resize_feedback.get() {
            if fb.remaining_frames > 0 {
                fb.remaining_frames -= 1;
                ivars.resize_feedback.set(Some(fb));
                let mode_str = match fb.mode {
                    ResizeMode::Ratio => "Ratio",
                    ResizeMode::Virtual => "Virtual",
                    ResizeMode::Edge => "Right Edge",
                };
                r.resize_feedback_text = Some(format!("{} — screen {}px — virtual {}px", mode_str, fb.screen_w, fb.virtual_w));
            } else {
                ivars.resize_feedback.set(None);
                r.resize_feedback_text = None;
            }
        } else {
            r.resize_feedback_text = None;
        }

        // Transient status message (e.g. Break Pane no-op) — takes priority over
        // the resize feedback slot in the global status bar while it lasts.
        {
            let mut ts = ivars.transient_status.borrow_mut();
            if let Some((msg, frames)) = ts.as_mut() {
                if *frames > 0 {
                    *frames -= 1;
                    r.resize_feedback_text = Some(msg.clone());
                } else {
                    *ts = None;
                }
            }
        }

        // Attention banner: the tier the last Cmd+J landed in, painted across the
        // focused pane's own status bar (the renderer places it there).
        {
            let mut banner = ivars.attention_banner.borrow_mut();
            match banner.as_mut() {
                Some((text, color, frames)) if *frames > 0 => {
                    *frames -= 1;
                    r.pane_banner = Some((text.clone(), *color));
                }
                Some(_) => {
                    *banner = None;
                    r.pane_banner = None;
                }
                None => r.pane_banner = None,
            }
        }

        // Update boundary flash (decrement frames, compute edge position)
        if let Some(mut flash) = ivars.boundary_flash.get() {
            if flash.remaining_frames > 0 {
                flash.remaining_frames -= 1;
                ivars.boundary_flash.set(Some(flash));
                // Find focused pane viewport to position the flash line
                if let Some(focused) = pane_data.iter().find(|p| p.is_focused) {
                    let is_right = flash.edge == NavDirection::Right;
                    r.boundary_flash = Some(boundary_flash_line(&focused.viewport, is_right));
                } else {
                    r.boundary_flash = None;
                }
            } else {
                ivars.boundary_flash.set(None);
                r.boundary_flash = None;
            }
        } else {
            r.boundary_flash = None;
        }

        // Update loading progress: count shell_ready (live PTYs only) against fixed total
        {
            let fixed_total = ivars.loading_total_panes.get();
            if fixed_total > 0 {
                let tabs = ivars.tabs.borrow();
                let deferred_remaining = ivars.deferred_tabs.borrow().len() as u32;
                let mut ready: u32 = 0;
                for tab in tabs.iter() {
                    tab.for_each_pane(&mut |pane| {
                        if pane.is_ready() && pane.pty.is_live() {
                            ready += 1;
                        }
                    });
                }
                r.loading_progress = loading_progress(ready, fixed_total, deferred_remaining);
                if r.loading_progress.is_none() {
                    // Clear so we don't keep checking
                    ivars.loading_total_panes.set(0);
                }
            }
        }

        r.subject_strip = subject_strip;
        r.home_column = home_column;
        phase("overlay_data");
        let drawn = r.render_panes(&layer, &pane_data, &separators, &tab_titles, filter_data.as_ref(), left_inset, hidden_left, hidden_right, focused_column, total_columns, active_tab, total_tabs, &active_tab_name, working_agents, unread_panes, sleeping_panes, minimized_counts, show_help, show_mem_report, rp_data.as_ref(), stw_data.as_ref(), sp_data.as_ref(), ps_data.as_ref(), help_hint_remaining, keys_config, self.frame_requested());
        phase("render");
        if drawn.is_some() {
            self.clear_frame_request();
        }
        true
    }

    /// Hand every pane the command it was restored with, once its shell is up.
    fn inject_pending_commands(&self) {
        let ivars = self.ivars();
        {
            let tabs = ivars.tabs.borrow();
            for tab in tabs.iter() {
                tab.for_each_pane(&mut |pane| {
                    pane.inject_pending_command();
                });
            }
        }
    }

    /// Resume the agents a launch restore left asleep (`Surface::wake`) in the
    /// panes this frame draws. "Shown" is on screen in the window's active tab,
    /// focused or not: both halves of a split are in view, and a pane left
    /// asleep there would sit as a bare prompt next to the one being read.
    /// Click, Cmd+P, Cmd+J, a notification, a tab switch and `focus-pane` all
    /// end with the pane on screen, so this one place covers them.
    fn wake_shown_panes(&self, active_idx: usize, pane_data: &[crate::renderer::PaneRenderData], pane_left: f32, screen_width: f32) {
        let shown = shown_pane_ids(
            pane_data.iter().map(|p| (p.pane_id, p.minimized, p.viewport.x - pane_left, p.viewport.width)),
            screen_width - pane_left,
        );
        let tabs = self.ivars().tabs.borrow();
        let Some(tab) = tabs.get(active_idx) else { return };
        for id in shown {
            // A pane the user paused stays asleep on screen: only `p` wakes it.
            if tab.pane(id).is_some_and(|pane| !pane.is_paused() && pane.wake()) {
                log::info!("Restore: pane {} shown, resuming its agent", id);
            }
        }
    }

    /// Spawn the next batch of tabs a restored session still owes, keeping the
    /// number of shells starting at once bounded.
    fn restore_deferred_tabs(&self) {
        let ivars = self.ivars();
        // Allow up to MAX_CONCURRENT_SHELLS non-ready shells at once.
        // This gives parallelism without the 30+ shell stampede.
        {
            const MAX_CONCURRENT_SHELLS: u32 = 4;

            let mut deferred = ivars.deferred_tabs.borrow_mut();
            if !deferred.is_empty() {
                // Count shells currently loading (live PTY, not yet ready)
                let tabs = ivars.tabs.borrow();
                let mut loading: u32 = 0;
                for tab in tabs.iter() {
                    tab.for_each_pane(&mut |pane| {
                        if !pane.is_ready() && pane.pty.is_live() {
                            loading += 1;
                        }
                    });
                }
                drop(tabs);

                // Restore tabs until we hit the concurrency limit
                while !deferred.is_empty() && loading < MAX_CONCURRENT_SHELLS {
                    let (tab_id, saved_tab) = deferred.pop().unwrap();
                    let pane_count = crate::session::count_panes_in_saved_tab(&saved_tab);
                    // The placeholder may have been closed by the user while
                    // waiting — skip the entry instead of restoring it.
                    if !ivars.tabs.borrow().iter().any(|t| t.id == tab_id) {
                        log::info!("Deferred-restore: placeholder tab {:?} was closed; skipping", tab_id);
                        ivars.tab_backup.borrow_mut().remove(&tab_id);
                        let cur = ivars.loading_total_panes.get();
                        ivars.loading_total_panes.set(cur.saturating_sub(pane_count as u32));
                        continue;
                    }
                    let config = ivars.config.get().unwrap();
                    let cols = config.terminal.columns;
                    let rows = config.terminal.rows;
                    match crate::session::restore_saved_tab(&saved_tab, cols, rows, config, true) {
                        Some(mut tab) => {
                            tab.adopt_geometry_scale(self.backing_scale());
                            loading += pane_count as u32;
                            let mut tabs = ivars.tabs.borrow_mut();
                            if let Some(pos) = tabs.iter().position(|t| t.id == tab_id) {
                                tabs[pos] = tab;
                                // Drop the placeholder's backup entry — its data
                                // has been replaced by the live restored tab.
                                ivars.tab_backup.borrow_mut().remove(&tab_id);
                            } else {
                                log::warn!(
                                    "Deferred-restore: placeholder tab {:?} disappeared during restore; dropping restored tab",
                                    tab_id
                                );
                                let cur = ivars.loading_total_panes.get();
                                ivars.loading_total_panes.set(cur.saturating_sub(pane_count as u32));
                            }
                            drop(tabs);
                            self.resize_all_panes();
                        }
                        None => {
                            log::warn!("Failed to restore deferred tab {:?}", tab_id);
                            // The placeholder stays put — its tab_backup entry
                            // already preserves the original SavedTab, so save
                            // won't overwrite the user's data. But the loading
                            // counter would otherwise hang forever, so drop
                            // these panes from the expected total.
                            let cur = ivars.loading_total_panes.get();
                            ivars.loading_total_panes.set(cur.saturating_sub(pane_count as u32));
                        }
                    }
                }
            }
        }
    }

    /// Keep a selection growing while the pointer is held past a pane's edge.
    fn extend_drag_selection(&self) {
        let ivars = self.ivars();
        let speed = ivars.input.autoscroll_speed();
        if speed == 0 {
            return;
        }
        // A release intercepted by another view must not keep the timer
        // scrolling a local selection after the button is up.
        if NSEvent::pressedMouseButtons() & 1 == 0 {
            ivars.input.end_drag();
            return;
        }
        let Some(id) = ivars.drag_pane.get() else { return };
        let tabs = ivars.tabs.borrow();
        if let Some(pane) = tabs.get(ivars.active_tab.get()).and_then(|tab| tab.pane(id)) {
            pane.autoscroll_selection(speed);
        }
    }

    /// Refresh the git branch shown in every pane's status bar, on its own
    /// slower cadence than the frame: each pane once per `git_poll_interval`
    /// ticks (2 s), spread over the ticks rather than all panes of all tabs
    /// in one of them — each refresh walks the directory tree up to `.git`,
    /// and a tick that did it for every pane landed inside a frame.
    fn poll_git_branches(&self) {
        let ivars = self.ivars();
        let interval = ivars.git_poll_interval.get().max(1);
        let tick = ivars.git_poll_counter.get();
        ivars.git_poll_counter.set((tick + 1) % interval);
        let tabs = ivars.tabs.borrow();
        let mut position = 0u32;
        for tab in tabs.iter() {
            tab.for_each_pane(&mut |pane| {
                if git_polled_on(position, tick, interval) {
                    pane.refresh_git_branch();
                }
                position += 1;
            });
        }
    }

    /// Once-a-frame sampling of the pane under the eye: it feeds the visit
    /// history, and marks what a Cmd+J tier has to stop offering because it
    /// has now been looked at.
    fn sample_focused_pane(&self) {
        let ivars = self.ivars();
        // --- Feed the pane visit history ---
        // Sampling the focused pane of the key window once per frame catches
        // every way of landing on a pane (keyboard, mouse, IPC, tab switch)
        // without each of those paths having to record anything itself.
        if self.window().is_some_and(|w| w.isKeyWindow()) {
            let focused = {
                let tabs = ivars.tabs.borrow();
                tabs.get(ivars.active_tab.get()).map(|tab| tab.focused_pane)
            };
            if let Some(id) = focused {
                crate::pane_history::record(id, &pane_history_state);
            }
        }

        // --- A read pane stops pulling Cmd+J back to itself ---
        // Same sampling rule as the visit history: the focused pane of the key
        // window is the one under the eye. The waiting flag itself stays up
        // (retracting it is for answering, see `Pane::clear_awaiting`): nothing
        // in the UI draws it any more, but IPC clients still read it, and
        // `awaiting_seen` is what tells them the pane has been looked at.
        if self.window().is_some_and(|w| w.isKeyWindow()) {
            let tabs = ivars.tabs.borrow();
            if let Some(tab) = tabs.get(ivars.active_tab.get()) {
                if let Some(pane) = tab.pane(tab.focused_pane) {
                    pane.mark_awaiting_seen();
                    pane.mark_idle_agent_seen();
                    // The visit stamp Cmd+J orders its candidates by: stamped
                    // every frame the pane is under the eye, so the freshest
                    // stamp is always the pane being looked at right now.
                    pane.mark_seen_now();
                }
            }
        }
    }

    /// Remove the panes whose shell has exited, and the tabs they empty.
    ///
    /// Returns false when the window has nothing left to show — the caller
    /// then ends the frame and lets the window close.
    fn reap_exited_panes(&self) -> bool {
        let ivars = self.ivars();
            // --- Reap exited panes across ALL tabs ---
            let mut any_removed = false;
            let mut tabs_to_remove: Vec<usize> = Vec::new();
            {
                let mut tabs = ivars.tabs.borrow_mut();
                for (tab_idx, tab) in tabs.iter_mut().enumerate() {
                    let exited = tab.exited_pane_ids();
                    if exited.is_empty() {
                        continue;
                    }
                    any_removed = true;
                    log::debug!("Reaping exited panes in tab {}: {:?}", tab_idx, exited);
                    for id in &exited {
                        let old_cols = tab.num_visible_columns();
                        if !tab.remove_pane(*id) {
                            tabs_to_remove.push(tab_idx);
                            break;
                        }
                        let new_cols = tab.num_visible_columns();
                        tab.scale_virtual_width(old_cols, new_cols);
                        tab.minimized_stack.retain(|&pid| pid != *id);
                    }
                    if !tabs_to_remove.contains(&tab_idx) {
                        // If only minimized panes remain, restore the last minimized one
                        if let Some(restored) = tab.ensure_visible_pane() {
                            tab.focused_pane = restored;
                        } else if exited.contains(&tab.focused_pane) {
                            tab.focused_pane = tab
                                .first_visible_pane()
                                .unwrap_or_else(|| tab.first_pane().id);
                        }
                    }
                }
                for &idx in tabs_to_remove.iter().rev() {
                    tabs.remove(idx);
                }
            }

            // Adjust active_tab if needed; signal close if no tabs left
            if any_removed {
                let mut tabs = ivars.tabs.borrow_mut();
                if tabs.is_empty() {
                    drop(tabs);
                    return false;
                }
                let active = active_tab_after_removals(
                    ivars.active_tab.get(), &tabs_to_remove, tabs.len(),
                );
                ivars.active_tab.set(active);
                let tab = &mut tabs[active];
                let screen_w = self.pane_area_width();
                tab.clamp_scroll(screen_w, self.min_split_width_px());
                self.scroll_to_reveal_pane(tab, tab.focused_pane);
                tab.mark_all_dirty();
                drop(tabs);
                self.resize_all_panes();
            }
        true
    }

    /// Walk the active tab once and collect what the frame needs from its
    /// panes. `None` means the window has no tab left to draw.
    fn collect_frame_panes(
        &self,
        renderer: &Arc<parking_lot::RwLock<Renderer>>,
        layer: &CAMetalLayer,
        active_idx: usize,
        split_min_w: f32,
    ) -> Option<FramePanes> {
        let ivars = self.ivars();
        let window_focused = self.window().is_some_and(|w| w.isKeyWindow())
            && NSApplication::sharedApplication(MainThreadMarker::from(self)).isActive();
                let mut tabs = ivars.tabs.borrow_mut();
                if tabs.is_empty() {
                    return None;
                }
                let tab = &mut tabs[active_idx];
                let focused_id = tab.focused_pane;

                let mut pane_data: Vec<crate::renderer::PaneRenderData> = Vec::new();
                // Cached set, not the file: this runs for every pane of every frame.
                let bookmark_keys = ivars.bookmark_keys.borrow();
                let anchor_keys = ivars.anchor_keys.borrow();
                let ((cell_w, cell_h), status_bar) = {
                    let r = renderer.read();
                    (r.cell_size(), r.status_bar_enabled())
                };
                tab.cell_h.set(cell_h);
                tab.dock_geometry.set(self.dock_geometry(cell_w, cell_h, status_bar));
                let tab_bar_h = (cell_h * 2.0).round();
                let drawable_size = layer.drawableSize();
                let screen_width = drawable_size.width as f32;
                // Same rule as `home_inset`, which the input and resize paths read.
                let pane_left = if self.has_home_column(tab) { crate::home::column_width(screen_width, cell_w) } else { 0.0 };
                let virtual_width = tab.virtual_width(screen_width - pane_left, split_min_w);
                let global_bar_h = cell_h;
                // Same rule as `subject_strip_height`, which the input and
                // resize paths read: a row only where a pane is filed.
                let strip_h = if tab.has_filed_panes() { cell_h } else { 0.0 };
                let panes_vp = PaneViewport {
                    x: pane_left - tab.scroll_offset_x,
                    y: tab_bar_h + strip_h,
                    width: virtual_width,
                    height: drawable_size.height as f32 - tab_bar_h - strip_h - global_bar_h,
                };
                let subject_strip = if strip_h > 0.0 {
                    let columns = tab.subject_strip_columns(panes_vp, focused_id);
                    crate::renderer::SubjectStrip {
                        y: tab_bar_h,
                        height: strip_h,
                        segments: crate::renderer::subject_strip_segments(&columns),
                    }
                } else {
                    crate::renderer::SubjectStrip::default()
                };
                if ivars.subject_strip_shown.replace(strip_h > 0.0) != (strip_h > 0.0) {
                    // The panes gain or lose the strip's row: their terminals
                    // follow at the start of the next frame.
                    self.request_resize_all_panes();
                }
                tab.for_each_pane_with_viewport(panes_vp, &mut |pane, vp| {
                    // A UI pane has no terminal: its native view covers it.
                    if pane.ui_pane.get() {
                        return;
                    }
                    // First frame this pane is submitted to the renderer = it becomes
                    // visible (loading overlay or content). "time to rectangle".
                    pane.open_timer.mark_first_paint(pane.id);
                    let is_focused = pane.id == focused_id;
                    let term = pane.terminal.read();
                    let (completed, has_bell) = pane_attention(&term, is_focused && window_focused);
                    let signals = term.signals();
                    drop(term);
                    pane_data.push(crate::renderer::PaneRenderData {
                        terminal: pane.terminal.clone(),
                        signals,
                        viewport: vp,
                        shell_ready: pane.is_ready(),
                        is_focused,
                        // Set below, once every pane's viewport is known.
                        outlined: false,
                        // The tab's focused pane is never faded (`is_focused`
                        // above); the others are, as Kova.app has always drawn
                        // them — a lone pane is that focus, so nothing fades.
                        dim_unfocused: true,
                        pane_id: pane.id,
                        custom_title: pane.custom_title.clone(),
                        has_completion: completed,
                        has_bell,
                        minimized: pane.minimized,
                        input_chars: pane.pty.input_chars.clone(),
                        // Name only: the status bar is the densest line in the app,
                        // and the version has room in the pane switcher instead.
                        fg_process: pane.fg_process().map(|p| p.name),
                        // Same key a bookmark is stored under: the conversation
                        // id when the pane runs an agent, its directory otherwise.
                        // An anchored pane is painted like a bookmarked one:
                        // both mean "this conversation is one you asked to keep",
                        // and the status bar has room for one band, not two.
                        bookmarked: match pane.agent_session.borrow().as_ref() {
                            Some(session) => {
                                bookmark_keys.contains(&session.id) || anchor_keys.contains(&session.id)
                            }
                            None => pane.cached_cwd().is_some_and(|cwd| {
                                bookmark_keys.contains(&cwd) || anchor_keys.contains(&cwd)
                            }),
                        },
                        paused: pane.is_paused().then(|| pane.paused_title().unwrap_or_default()),
                    });
                });

                let on_screen = pane_data
                    .iter()
                    .filter(|p| is_on_screen(p.minimized, p.viewport.x - pane_left, p.viewport.width, screen_width - pane_left))
                    .count();
                if outlines_focused_pane(on_screen) {
                    for entry in pane_data.iter_mut().filter(|p| p.is_focused) {
                        entry.outlined = true;
                    }
                }

                // Propagate OSC 1 sticky titles to pane custom_title
                for entry in &mut pane_data {
                    let has_osc1 = entry.terminal.read().osc1_title.is_some();
                    if has_osc1 {
                        let sticky = entry.terminal.write().osc1_title.take().unwrap();
                        let title = if sticky.is_empty() { None } else { Some(sticky) };
                        if let Some(pane) = tab.pane_mut(entry.pane_id) {
                            pane.custom_title = title.clone();
                        }
                        entry.custom_title = title;
                    }
                }

                // Override custom_title for focused pane when rename_pane is active
                {
                    let rename_pane = ivars.rename_pane.borrow();
                    if let Some(ref rs) = *rename_pane {
                        for entry in &mut pane_data {
                            if entry.is_focused {
                                let before: String = rs.input.chars().take(rs.cursor).collect();
                                let after: String = rs.input.chars().skip(rs.cursor).collect();
                                entry.custom_title = Some(format!("{}▏{}", before, after));
                            }
                        }
                    }
                }

                let focused = tab.pane(focused_id);
                // Auto-pause measures idleness from the last time a pane was
                // in front of the user; an auto-paused one comes back as soon
                // as it is (`crate::auto_pause`).
                if window_focused {
                    if let Some(p) = focused {
                        p.touch_active();
                        if p.resume_if_auto_paused() {
                            log::info!("Auto-pause: pane {} focused, resuming its agent", p.id);
                            p.terminal.read().dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                }
                let pty_ptr = focused.map(|p| &p.pty as *const crate::terminal::pty::Pty);
                let focus_reporting = focused.map_or(false, |p| p.terminal.read().focus_reporting);

                // Probe foreground process groups every ~0.5s (30 ticks @60fps);
                // OSC-based running state is still refreshed every tick.
                let fg_count = ivars.fg_poll_counter.get() + 1;
                let refresh_fg = fg_count >= 30;
                ivars.fg_poll_counter.set(if refresh_fg { 0 } else { fg_count });
                for (i, t) in tabs.iter_mut().enumerate() {
                    t.check_bell();
                    t.check_running(refresh_fg);
                    // Skip active tab: completion already read into pane_data
                    if i != active_idx {
                        t.check_completion();
                    }
                }
                if refresh_fg {
                    if let Some(delay) = crate::auto_pause::settings().delay() {
                        let now = std::time::Instant::now();
                        for t in tabs.iter() {
                            t.for_each_pane(&mut |p| {
                                if p.auto_pause_if_due(now, Some(delay)) {
                                    p.terminal.read().dirty.store(true, std::sync::atomic::Ordering::Relaxed);
                                }
                            });
                        }
                    }
                }
                // One conversation in two panes: raised here, where the ids
                // have just been refreshed, and asked about at the top of the
                // next tick — an alert cannot run with the tabs borrowed.
                if refresh_fg && ivars.duplicate_session.get().is_none() {
                    let mut sessions: Vec<(PaneId, Option<String>)> = Vec::new();
                    for t in tabs.iter() {
                        t.for_each_pane(&mut |p| sessions.push((p.id, p.agent_session_id())));
                    }
                    let alive: std::collections::HashSet<PaneId> =
                        sessions.iter().map(|(id, _)| *id).collect();
                    let mut accepted = ivars.accepted_duplicates.borrow_mut();
                    accepted.retain(|id| alive.contains(id));
                    ivars
                        .duplicate_session
                        .set(crate::window::duplicates::duplicate_session(&sessions, &accepted));
                }
                tabs[active_idx].clear_bell();
                // Derive active tab's completion from pane_data (avoids double atomic read)
                tabs[active_idx].has_completion = pane_data.iter().any(|p| p.has_completion);

                let rename = ivars.rename_tab.borrow();
                let tab_titles: Vec<(String, bool, Option<usize>, bool, bool, bool, bool)> = tabs.iter().enumerate()
                    .map(|(i, t)| {
                        let is_renaming = i == active_idx && rename.is_some();
                        let title = if is_renaming {
                            let rs = rename.as_ref().unwrap();
                            let before: String = rs.input.chars().take(rs.cursor).collect();
                            let after: String = rs.input.chars().skip(rs.cursor).collect();
                            format!("{}▏{}", before, after)
                        } else if t.home.is_some() {
                            format!("{} {}", crate::home::TAB_MARK, t.title())
                        } else {
                            t.title()
                        };
                        (title, i == active_idx, t.color, is_renaming, t.has_bell, t.has_completion, t.has_running)
                    })
                    .collect();
                drop(rename);
                // Status-bar column indicator: count only columns that occupy
                // layout space (fully-minimized columns are zero-width, invisible).
                let total_columns = tabs[active_idx].num_visible_columns();
                let focused_column = tabs[active_idx].visible_column_index(tabs[active_idx].focused_pane).unwrap_or(1);
                let active_tab_1based = active_idx + 1;
                let total_tabs = tabs.len();
                let active_tab_name = tabs[active_idx].title();
                // Count panes across every tab of this window whose app is busy —
                // Claude Code's OSC-title spinner, or a `working` record from the
                // Program Status Protocol (OSC 7501, what Pi sends) — or whose
                // agent rests at its prompt with background shells still running.
                let mut working_agents = 0usize;
                // Panes carrying output nobody has looked at: a bell, or a command
                // that finished while the eye was elsewhere — the same signal as the
                // per-pane dot and as Cmd+J's first tier.
                let mut unread_panes = 0usize;
                // Agent panes a launch restore left asleep (`Surface::wake`).
                let mut sleeping_panes = 0usize;
                for t in tabs.iter() {
                    t.for_each_pane(&mut |p| {
                        if p.is_working() || p.has_background_work() { working_agents += 1; }
                        if p.dormant_session_id().is_some() { sleeping_panes += 1; }
                        let term = p.terminal.read();
                        if term.bell.load(std::sync::atomic::Ordering::Relaxed) || term.unread_completion() {
                            unread_panes += 1;
                        }
                    });
                }
        Some(FramePanes {
            pane_data,
            pty_ptr,
            focus_reporting,
            tab_titles,
            panes_vp,
            pane_left,
            screen_width,
            total_columns,
            focused_column,
            active_tab: active_tab_1based,
            total_tabs,
            active_tab_name,
            working_agents,
            unread_panes,
            sleeping_panes,
            subject_strip,
        })
    }

    /// Tell the focused pane that the app gained or lost focus, when it asked
    /// to hear about it (DEC mode 1004). Only the transition is reported.
    fn report_app_focus(&self, focus_reporting: bool, pty_ptr: Option<*const crate::terminal::pty::Pty>) {
        let ivars = self.ivars();
        unsafe {
            let mtm = MainThreadMarker::new_unchecked();
            let app = NSApplication::sharedApplication(mtm);
            let focused = app.isActive();
            let prev = ivars.last_focused.replace(focused);
            if let Some(seq) = crate::input::focus_report(prev, focused, focus_reporting) {
                if let Some(pty_ptr) = pty_ptr {
                    (*pty_ptr).write(seq);
                }
            }
        }
    }

    /// Mirror the focused pane's OSC 0/2 title into the window title bar,
    /// only when it actually changed.
    fn sync_window_title(&self, pane_data: &[crate::renderer::PaneRenderData]) {
        let ivars = self.ivars();
        if let Some(focused_pane) = pane_data.iter().find(|p| p.is_focused) {
            let term = focused_pane.terminal.read();
            let current = term.title.clone();
            drop(term);
            let mut prev = ivars.last_title.borrow_mut();
            if current != *prev {
                if let Some(win) = self.window() {
                    let title_str = match current {
                        Some(ref t) => format!("Kova — {}", t),
                        None => "Kova".to_string(),
                    };
                    win.setTitle(&NSString::from_str(&title_str));
                }
                *prev = current;
            }
        }
    }

    /// Minimized panes, as the global status bar shows them: how many in the
    /// active tab of this window, and how many across every window.
    fn minimized_counts(&self, active_idx: usize) -> (usize, usize) {
        let ivars = self.ivars();
        let current = ivars.tabs.borrow()[active_idx].count_minimized();
        let mut total = 0usize;
        let mtm = unsafe { MainThreadMarker::new_unchecked() };
        let ad = crate::app::app_delegate(mtm);
        for win in ad.ivars().windows.borrow().iter() {
            if let Some(view) = crate::app::kova_view(win) {
                for tab in view.ivars().tabs.borrow().iter() {
                    total += tab.count_minimized();
                }
            }
        }
        (current, total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_pane_has_its_git_branch_polled_once_per_cycle() {
        let interval = 120;
        for panes in [1u32, 7, 120, 300] {
            let mut polls = vec![0u32; panes as usize];
            let mut busiest_tick = 0;
            for tick in 0..interval {
                let n = (0..panes).filter(|&p| git_polled_on(p, tick, interval)).count();
                busiest_tick = busiest_tick.max(n);
                for p in 0..panes {
                    if git_polled_on(p, tick, interval) {
                        polls[p as usize] += 1;
                    }
                }
            }
            assert!(polls.iter().all(|&n| n == 1), "{panes} panes: {polls:?}");
            // Before: every pane in one tick. Now at most ceil(panes/interval).
            assert_eq!(busiest_tick as u32, panes.div_ceil(interval));
        }
    }

    #[test]
    fn closing_background_tabs_preserves_the_selected_tab() {
        // A/B/C, B selected: removing A leaves B selected at index 0.
        assert_eq!(active_tab_after_removals(1, &[0], 2), 0);
        // Removal after the selection must not move it.
        assert_eq!(active_tab_after_removals(1, &[2], 2), 1);
        // Multiple shells can exit in the same frame, on either side.
        assert_eq!(active_tab_after_removals(3, &[0, 2, 4], 3), 1);
    }

    #[test]
    fn closing_the_selected_tab_prefers_next_then_previous() {
        assert_eq!(active_tab_after_removals(1, &[1], 2), 1);
        assert_eq!(active_tab_after_removals(2, &[2], 2), 1);
        assert_eq!(active_tab_after_removals(2, &[0, 2, 3], 1), 0);
    }

    #[test]
    fn background_frames_preserve_attention_until_the_pane_is_seen() {
        use std::sync::atomic::Ordering::Relaxed;
        let config = Config::default();
        let pane = Pane::placeholder(80, 24, &config).unwrap();
        let term = pane.terminal.read();
        term.bell.store(true, Relaxed);
        term.command_completed.store(true, Relaxed);
        term.dirty.store(false, Relaxed);

        for _ in 0..3 {
            assert_eq!(pane_attention(&term, false), (true, true));
        }
        assert_eq!(pane_attention(&term, true), (false, false));
        assert!(term.command_completed.load(Relaxed), "IPC completion must stay sticky");
        assert!(term.dirty.load(Relaxed), "the indicators must be repainted when read");
        assert_eq!(pane_attention(&term, false), (false, false));

        // A new command completion must become unread again.
        term.completion_seen.store(false, Relaxed);
        assert_eq!(pane_attention(&term, false), (true, false));
    }

    #[test]
    fn inactive_single_pane_tab_reports_completion_until_acknowledged() {
        use std::sync::atomic::Ordering::Relaxed;
        let mut tab = Tab::placeholder(&Config::default()).unwrap();
        assert!(!tab.check_completion());
        tab.first_pane().terminal.read().command_completed.store(true, Relaxed);
        assert!(tab.check_completion());
        tab.first_pane().terminal.read().ack_completion();
        assert!(!tab.check_completion());
        assert!(tab.first_pane().terminal.read().command_completed.load(Relaxed));
    }

    #[test]
    fn the_focus_outline_needs_a_second_visible_pane() {
        assert!(!outlines_focused_pane(0));
        assert!(!outlines_focused_pane(1));
        assert!(outlines_focused_pane(2));
        assert!(outlines_focused_pane(5));
    }

    #[test]
    fn a_pane_scrolled_out_or_minimized_is_not_on_screen() {
        assert!(is_on_screen(false, 0.0, 500.0, 1000.0));
        assert!(is_on_screen(false, -300.0, 500.0, 1000.0), "partly visible counts");
        assert!(!is_on_screen(false, -500.0, 500.0, 1000.0), "touching the left edge is out");
        assert!(!is_on_screen(false, 1000.0, 500.0, 1000.0), "touching the right edge is out");
        assert!(!is_on_screen(true, 0.0, 500.0, 1000.0));
    }

    #[test]
    fn hidden_pane_counts_splits_the_panes_that_scrolled_out_of_sight() {
        // A 1000pt screen: one pane wholly left of it, one wholly right, two
        // visible (one of them straddling the right edge, so still visible).
        let panes = [
            (-600.0, 300.0, false),
            (0.0, 500.0, false),
            (900.0, 300.0, false),
            (1000.0, 300.0, false),
        ];
        assert_eq!(hidden_pane_counts(panes.into_iter(), 1000.0), (1, 1));
    }

    #[test]
    fn every_pane_on_screen_is_shown_focused_or_not() {
        // Two splits in view, one scrolled out to the right, one minimized.
        let panes = [
            (1, false, 0.0, 500.0),
            (2, false, 500.0, 500.0),
            (3, false, 1000.0, 500.0),
            (4, true, 0.0, 0.0),
        ];
        assert_eq!(shown_pane_ids(panes.into_iter(), 1000.0), vec![1, 2]);
    }

    #[test]
    fn hidden_pane_counts_ignores_minimized_panes() {
        // Zero-sized by design and sitting at the far left: not "scrolled away".
        let panes = [(-600.0, 0.0, true), (-600.0, 300.0, false)];
        assert_eq!(hidden_pane_counts(panes.into_iter(), 1000.0), (1, 0));
    }

    #[test]
    fn hidden_pane_counts_treats_a_pane_touching_the_edge_as_hidden() {
        // Exactly flush with either edge counts as out: its last column is not
        // drawn, so scrolling is what brings it back.
        assert_eq!(hidden_pane_counts([(-300.0, 300.0, false)].into_iter(), 1000.0), (1, 0));
        assert_eq!(hidden_pane_counts([(1000.0, 300.0, false)].into_iter(), 1000.0), (0, 1));
    }

    #[test]
    fn boundary_flash_lands_on_the_side_the_navigation_ran_into() {
        let vp = PaneViewport { x: 100.0, y: 20.0, width: 400.0, height: 300.0 };
        // Rightward: the pane's right edge, from its top to its bottom.
        assert_eq!(boundary_flash_line(&vp, true), (500.0, 20.0, 320.0, 1.0, true));
        // Leftward: the left edge, same span.
        assert_eq!(boundary_flash_line(&vp, false), (100.0, 20.0, 320.0, 1.0, false));
    }

    #[test]
    fn loading_progress_holds_until_every_pane_and_tab_has_landed() {
        // Still spawning.
        assert_eq!(loading_progress(3, 8, 0), Some((3, 8)));
        // Every spawned pane is ready, but a tab has yet to be restored: the
        // bar stays up rather than flashing away and back.
        assert_eq!(loading_progress(8, 8, 2), Some((8, 8)));
        // Nothing left on either side.
        assert_eq!(loading_progress(8, 8, 0), None);
    }
}
