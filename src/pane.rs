use std::cell::Cell;
use std::sync::atomic::Ordering;

use crate::config::Config;
use crate::renderer::PaneViewport;

pub use crate::surface::PaneId;
use crate::surface::{RunningState, Surface};

/// Distribute `total` among entries by weight, giving minimized entries zero.
/// Minimized panes take no layout space at all — they are reachable through
/// the pane switcher and the status-bar minimized counter instead.
pub fn distribute_visible(weights: &[f32], minimized: &[bool], total: f32) -> Vec<f32> {
    let visible_sum: f32 = weights
        .iter()
        .zip(minimized.iter())
        .filter(|&(_, &m)| !m)
        .map(|(w, _)| w)
        .sum();
    let visible_count = minimized.iter().filter(|&&m| !m).count();
    weights
        .iter()
        .zip(minimized.iter())
        .map(|(w, &m)| {
            if m {
                0.0
            } else if visible_sum > 0.0 {
                total * w / visible_sum
            } else {
                total / visible_count.max(1) as f32
            }
        })
        .collect()
}

/// Sum of the weights that actually occupy layout space. A minimized entry
/// keeps its weight (so it can come back to its old size) but renders at zero,
/// so every ratio must be taken against this sum — never against the raw total.
fn visible_weight_sum(weights: &[f32], minimized: &[bool]) -> f32 {
    weights
        .iter()
        .zip(minimized.iter())
        .filter(|&(_, &m)| !m)
        .map(|(w, _)| *w)
        .sum()
}

/// Indices of the entries that occupy layout space, in order.
fn visible_indices(minimized: &[bool]) -> Vec<usize> {
    minimized
        .iter()
        .enumerate()
        .filter(|&(_, &m)| !m)
        .map(|(i, _)| i)
        .collect()
}

/// Index pairs of adjacent *visible* entries — one per boundary actually drawn
/// on screen. A minimized entry between two visible ones is skipped over
/// instead of hiding the separator that sits there.
fn adjacent_visible_pairs(minimized: &[bool]) -> Vec<(usize, usize)> {
    let vis = visible_indices(minimized);
    vis.windows(2).map(|w| (w[0], w[1])).collect()
}

/// Weight for a newly inserted entry so it renders at the same size as the
/// entries already on screen: the average of the *visible* weights.
fn new_entry_weight(weights: &[f32], minimized: &[bool]) -> f32 {
    let visible = visible_indices(minimized).len();
    if visible == 0 {
        let n = weights.len().max(1);
        return weights.iter().sum::<f32>() / n as f32;
    }
    let avg = visible_weight_sum(weights, minimized) / visible as f32;
    if avg > 0.0 { avg } else { 1.0 }
}

/// Largest share of the rendered space taken by a single entry, as a fraction
/// of the total (0.0–1.0).
fn max_visible_fraction(weights: &[f32], minimized: &[bool]) -> f32 {
    let sum = visible_weight_sum(weights, minimized);
    if sum <= 0.0 {
        return 1.0;
    }
    weights
        .iter()
        .zip(minimized.iter())
        .filter(|&(_, &m)| !m)
        .map(|(w, _)| w / sum)
        .fold(0.0, f32::max)
}

/// Shrink the weights of the entries wider than `max_px` so they render at
/// exactly `max_px`, leaving the others alone. Shrinking one entry grows every
/// other one's share, so the sum is re-read at each step.
fn clamp_weights_to_max(weights: &mut [f32], minimized: &[bool], total: f32, max_px: f32) {
    if total <= 0.0 || max_px <= 0.0 || max_px >= total {
        return;
    }
    for i in 0..weights.len() {
        if minimized[i] {
            continue;
        }
        let sum = visible_weight_sum(weights, minimized);
        if sum <= 0.0 {
            return;
        }
        if total * weights[i] / sum <= max_px {
            continue;
        }
        let others = sum - weights[i];
        if others <= 0.0 {
            // Sole visible entry: it always fills the space, whatever its
            // weight. Capping it is the caller's job (shrink the total).
            continue;
        }
        weights[i] = max_px * others / (total - max_px);
    }
}

/// Rewrite the weights so that every entry except `idx` keeps its current pixel
/// size while the total goes from `old_total` to `new_total` — `idx` absorbs the
/// whole change (edge grow). Weights come out in pixel units.
fn reweight_for_edge_grow(
    weights: &mut [f32],
    minimized: &[bool],
    idx: usize,
    old_total: f32,
    new_total: f32,
) {
    if idx >= weights.len() || old_total <= 0.0 || new_total <= 0.0 {
        return;
    }
    let sum = visible_weight_sum(weights, minimized);
    if sum <= 0.0 {
        return;
    }
    // Only the visible entries share `old_total`, so only they set the pixel
    // value of one weight unit — and only they have a size to preserve.
    let px_per_weight = old_total / sum;
    let others_px: f32 = weights
        .iter()
        .enumerate()
        .filter(|&(i, _)| i != idx && !minimized[i])
        .map(|(_, w)| *w * px_per_weight)
        .sum();
    let target_px = (new_total - others_px).max(1.0);
    for (i, w) in weights.iter_mut().enumerate() {
        // Minimized entries are rescaled too, so the weight they hold stays
        // comparable with the others when they come back.
        *w = if i == idx { target_px } else { *w * px_per_weight };
    }
}

/// Move the separator sitting to the right of the visible entry `left_idx` by
/// `delta_px`. The entry the separator is pushed into shrinks and becomes
/// pinned; the freed space goes to the non-pinned entries on the other side
/// (or, if they are all pinned, to the adjacent one).
fn apply_separator_drag(
    weights: &mut [f32],
    custom: &mut [bool],
    minimized: &[bool],
    left_idx: usize,
    delta_px: f32,
    total: f32,
) {
    let vis = visible_indices(minimized);
    let p = match vis.iter().position(|&i| i == left_idx) {
        Some(p) if p + 1 < vis.len() => p,
        _ => return,
    };
    let right_idx = vis[p + 1];
    let sum = visible_weight_sum(weights, minimized);
    if sum <= 0.0 || total <= 0.0 {
        return;
    }
    // `total` is shared by the visible entries only: that is what turns a
    // cursor movement in pixels into the right amount of weight.
    let delta_weight = delta_px / total * sum;
    let min_weight = sum * 0.05;
    if delta_weight.abs() < 0.001 {
        return;
    }
    // delta > 0 → the separator moves right → the entry on its right is pushed
    // and the ones on its left absorb. delta < 0 → mirror image.
    let (pushed_idx, free): (usize, Vec<usize>) = if delta_weight > 0.0 {
        (right_idx, vis[..=p].to_vec())
    } else {
        (left_idx, vis[p + 1..].to_vec())
    };
    let new_pushed = (weights[pushed_idx] - delta_weight.abs()).max(min_weight);
    let actual_delta = weights[pushed_idx] - new_pushed;
    if actual_delta < 0.001 {
        return;
    }
    let free_unpinned: Vec<usize> = free.iter().copied().filter(|&i| !custom[i]).collect();
    weights[pushed_idx] = new_pushed;
    if free_unpinned.is_empty() {
        let adjacent = if delta_weight > 0.0 { left_idx } else { right_idx };
        weights[adjacent] += actual_delta;
    } else {
        let share = actual_delta / free_unpinned.len() as f32;
        for &i in &free_unpinned {
            weights[i] += share;
        }
    }
    custom[pushed_idx] = true;
}

/// Keyboard resize: push the edge of entry `idx` by `delta` (positive = to the
/// right / downward). Returns false when nothing could move.
fn apply_directional_resize(
    weights: &mut [f32],
    custom: &mut [bool],
    minimized: &[bool],
    idx: usize,
    delta: f32,
) -> bool {
    let vis = visible_indices(minimized);
    if vis.len() < 2 {
        return false;
    }
    let p = match vis.iter().position(|&i| i == idx) {
        Some(p) => p,
        None => return false,
    };
    // "Last" means last *on screen*: an entry followed only by minimized ones
    // controls its left edge, like any rightmost entry.
    let is_last = p == vis.len() - 1;
    let weight_sum = visible_weight_sum(weights, minimized);
    let min_weight = weight_sum * 0.05;
    let step = delta.abs() * 0.5;
    let growing = if is_last { delta < 0.0 } else { delta > 0.0 };
    // The "outer side" is where the other visible entries are, relative to the
    // controlled edge. Minimized entries are never a source nor a target: they
    // have no size to give or take.
    let (outer, fallback): (Vec<usize>, usize) = if is_last {
        (vis[..p].to_vec(), vis[p - 1])
    } else {
        (vis[p + 1..].to_vec(), vis[p + 1])
    };

    if growing {
        let unpinned: Vec<usize> = outer.iter().copied().filter(|&i| !custom[i]).collect();
        let sources = if unpinned.is_empty() { vec![fallback] } else { unpinned };
        let avail: f32 = sources.iter().map(|&i| weights[i] * 0.8).sum();
        let transfer = (step * weight_sum).min(avail);
        if transfer > 0.001 {
            weights[idx] += transfer;
            custom[idx] = true;
            redistribute_loss(weights, custom, transfer, &outer, fallback, min_weight);
            return true;
        }
    } else {
        let transfer = (step * weight_sum).min(weights[idx] * 0.8);
        if transfer > 0.001 {
            weights[idx] -= transfer;
            custom[idx] = true;
            redistribute_gain(weights, custom, transfer, &outer, fallback);
            return true;
        }
    }
    false
}

/// Hand `amount` of weight to the non-pinned entries of `targets` (equal
/// shares). If they are all pinned, `fallback` takes it all.
fn redistribute_gain(
    weights: &mut [f32],
    custom: &[bool],
    amount: f32,
    targets: &[usize],
    fallback: usize,
) {
    let unpinned: Vec<usize> = targets.iter().copied().filter(|&i| !custom[i]).collect();
    if unpinned.is_empty() {
        if fallback < weights.len() {
            weights[fallback] += amount;
        }
    } else {
        let share = amount / unpinned.len() as f32;
        for &i in &unpinned {
            weights[i] += share;
        }
    }
}

/// Take `amount` of weight from the non-pinned entries of `targets` (equal
/// shares), never below `min_weight`. If they are all pinned, `fallback`
/// gives it all.
fn redistribute_loss(
    weights: &mut [f32],
    custom: &[bool],
    amount: f32,
    targets: &[usize],
    fallback: usize,
    min_weight: f32,
) {
    let unpinned: Vec<usize> = targets.iter().copied().filter(|&i| !custom[i]).collect();
    if unpinned.is_empty() {
        if fallback < weights.len() {
            weights[fallback] = (weights[fallback] - amount).max(min_weight);
        }
    } else {
        let share = amount / unpinned.len() as f32;
        for &i in &unpinned {
            weights[i] = (weights[i] - share).max(min_weight);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SplitDirection {
    Horizontal, // side by side (left | right)
    Vertical,   // stacked (top / bottom)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitAxis {
    Horizontal, // resize left/right
    Vertical,   // resize up/down
}

/// Info about a separator line, used for mouse hit-testing and dragging.
#[derive(Clone, Copy)]
pub struct SeparatorInfo {
    /// Pixel position of the separator line (x for column sep, y for row sep).
    pub pos: f32,
    /// Start of the separator extent on the cross-axis.
    pub cross_start: f32,
    /// End of the separator extent on the cross-axis.
    pub cross_end: f32,
    /// Whether this is a column separator (vertical line between columns).
    pub is_column_sep: bool,
    /// Parent dimension along the split axis (width for column, height for row).
    pub parent_dim: f32,
    /// Column separator index: Some(i) means separator between columns[i] and columns[i+1].
    pub column_sep_index: Option<usize>,
    /// Index of the column this separator belongs to.
    pub col_index: usize,
    /// Row separator index within the column: Some(i) means separator between panes[i] and panes[i+1].
    pub row_sep_index: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavDirection {
    Left,
    Right,
    Up,
    Down,
}


pub type TabId = u32;

static NEXT_TAB_ID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

pub(crate) fn alloc_tab_id() -> TabId {
    NEXT_TAB_ID.fetch_add(1, Ordering::Relaxed)
}

/// A tab: owns a flat list of columns and tracks which pane is focused.
#[allow(dead_code)]
/// Position one step away in a tab's traversal order — columns left to right,
/// rows top to bottom — given each column's pane count. Stepping past the last
/// row of a column lands on the first row of the next one; `None` at the two
/// ends of the whole order. Counts every pane, minimized ones included.
fn step_in_order(
    col_lens: &[usize],
    (col, row): (usize, usize),
    forward: bool,
) -> Option<(usize, usize)> {
    if forward {
        if row + 1 < *col_lens.get(col)? {
            Some((col, row + 1))
        } else if col + 1 < col_lens.len() {
            Some((col + 1, 0))
        } else {
            None
        }
    } else if row > 0 {
        Some((col, row - 1))
    } else if col > 0 {
        Some((col - 1, col_lens[col - 1].checked_sub(1)?))
    } else {
        None
    }
}

/// Traversal indices in Cmd+P order. Each subject occupies the position
/// of its first member. Unfiled panes each keep their own position in the
/// sequence of groups. The original index breaks ties inside a group.
pub(crate) fn subject_order<'a>(subjects: impl Iterator<Item = Option<&'a str>>) -> Vec<usize> {
    let mut first = std::collections::HashMap::new();
    let mut ranked: Vec<_> = subjects.enumerate().map(|(i, subject)| {
        let rank = subject.map_or(i, |name| *first.entry(name).or_insert(i));
        (rank, i)
    }).collect();
    ranked.sort_unstable();
    ranked.into_iter().map(|(_, i)| i).collect()
}

/// Append to `subjects` the names in `named` it does not hold yet, in the
/// order they come, each once.
pub fn heal_subject_list(subjects: &mut Vec<String>, named: impl IntoIterator<Item = String>) {
    for name in named {
        if !subjects.contains(&name) {
            subjects.push(name);
        }
    }
}

/// The palette entry a new subject gets: drawn at random among the colors
/// the tab's other subjects use least, so two subjects look alike only once
/// the palette is used up. `taken` holds those subjects' colors; `seed` is
/// the randomness, passed in so the choice can be tested.
pub fn pick_subject_color(taken: impl IntoIterator<Item = usize>, seed: u64) -> usize {
    pick_subject_color_except(taken, None, seed)
}

/// `pick_subject_color`, never returning `except`: "Draw another color" must
/// change the color, even when the one it has is among the least used.
pub fn pick_subject_color_except(taken: impl IntoIterator<Item = usize>, except: Option<usize>, seed: u64) -> usize {
    let n = crate::tab_colors::TAB_COLORS.len();
    let mut uses = vec![0usize; n];
    for c in taken {
        uses[c % n] += 1;
    }
    let allowed = |i: usize| Some(i) != except.map(|e| e % n);
    let least = (0..n).filter(|&i| allowed(i)).map(|i| uses[i]).min().unwrap_or(0);
    let candidates: Vec<usize> = (0..n).filter(|&i| allowed(i) && uses[i] == least).collect();
    candidates[(seed % candidates.len() as u64) as usize]
}

/// A fresh random number for `pick_subject_color`, from the std's per-process
/// random hash keys: Kova has no random crate, and a color needs no more.
fn random_seed() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    h.finish()
}

pub struct Tab {
    pub id: TabId,
    pub columns: Vec<Column>,
    pub column_weights: Vec<f32>,
    /// true = column was manually resized ("pinned"), keeps its weight during redistribution.
    pub custom_weights: Vec<bool>,
    pub focused_pane: PaneId,
    pub custom_title: Option<String>,
    /// Index into TAB_COLORS palette, None = default bg.
    pub color: Option<usize>,
    /// Bell received on a non-focused tab — show attention indicator.
    pub has_bell: bool,
    /// Command completed in a non-focused pane/tab — show completion indicator.
    pub has_completion: bool,
    /// A command is running in any pane of the tab (OSC 133;C/D or a
    /// foreground process other than the shell, e.g. claude, vim).
    pub has_running: bool,
    /// Cached "a pane has a foreground process" result — tcgetpgrp is an
    /// ioctl per pane, so it's refreshed on a throttle, not every tick.
    pub fg_running_cache: bool,
    /// FILO stack of minimized pane IDs.
    pub minimized_stack: Vec<PaneId>,
    /// Horizontal scroll offset in pixels (0 = no scroll).
    pub scroll_offset_x: f32,
    /// Manual override of virtual width (0.0 = auto from min_split_width).
    pub virtual_width_override: f32,
    /// Backing scale factor the two pixel fields above are expressed in. A pane
    /// must keep the same APPARENT width across displays, so when the tab lands
    /// on a display with another scale they are converted by the ratio (see
    /// `KovaView::normalize_tab_geometry`). 0.0 = not adopted yet.
    pub geometry_scale: f32,
    /// Cell height in pixels, used to snap row heights to cell boundaries.
    /// Set by the window before layout; 0.0 = no snapping.
    pub cell_h: Cell<f32>,
    /// What a docked UI view must leave its terminal, in pixels (see
    /// [`DockGeometry`]). Set by the window before layout, like `cell_h`.
    pub dock_geometry: Cell<DockGeometry>,
    /// Subjects of work filed in this tab, in creation order — empty ones
    /// included: Cmd+P lists them at the top of the tab until something is
    /// filed in them again. A pane names its own in `Pane::subject`.
    pub subjects: Vec<String>,
    /// Each subject's color, an index into `TAB_COLORS`: drawn at random when
    /// the subject is created, then kept (saved with the session) so a
    /// subject looks the same from one day to the next.
    pub subject_colors: std::collections::HashMap<String, usize>,
    /// Set on the home tab, the one kept first and alone (`crate::home`).
    pub home: Option<crate::home::HomeTab>,
}

/// Pixel conversion factor between the display a tab's geometry was expressed in
/// and the one it now lands on. `None` when there is nothing to convert: the tab
/// has not adopted a scale yet, or it is the same display.
/// The `virtual_width_override` a tab must be pinned to so its panes keep their
/// apparent size after a move to another screen, or `None` when nothing needs
/// pinning. Widths in, logical points; width out, physical pixels at `scale`.
///
/// A tab with no override derives its total width from the screen it is on, so
/// moving it to a narrower display shrinks every pane. The width it was laid out
/// at is what it has to keep — and it only has to be recorded when it no longer
/// fits the new screen, since a total at or below screen width is exactly what
/// the fallback already gives.
pub fn pinned_virtual_width(
    old_virtual_width: f32,
    new_screen_width: f32,
    scale: f32,
) -> Option<f32> {
    if old_virtual_width <= 0.0 || new_screen_width <= 0.0 || scale <= 0.0 {
        return None;
    }
    if old_virtual_width > new_screen_width + 0.5 {
        Some(old_virtual_width * scale)
    } else {
        None
    }
}

/// `path` when it is a directory, else the closest directory above it.
/// `None` for a relative path with nothing left to try.
fn nearest_dir(path: &str) -> Option<String> {
    std::path::Path::new(path)
        .ancestors()
        .find(|p| !p.as_os_str().is_empty() && p.is_dir())
        .map(|p| p.to_string_lossy().into_owned())
}

fn geometry_ratio(from: f32, to: f32) -> Option<f32> {
    if from > 0.0 && to > 0.0 && (from - to).abs() > 0.01 {
        Some(to / from)
    } else {
        None
    }
}

/// Rewrite column weights so that, after a horizontal split performed while
/// already scrolling, every existing column keeps its pre-split pixel width and
/// the just-inserted column (at `new_col_idx`) gets `new_col_px`. Weights are
/// stored in pixel units (Tab::column_widths normalizes by their sum), so the
/// returned value — the new virtual width, equal to the sum of the desired pixel
/// widths — reproduces those widths exactly when used as the override.
///
/// Returns `None` (no change) if the index is out of range or the pre-split
/// weight sum is non-positive.
fn reweight_for_scrolled_split(
    weights: &mut [f32],
    minimized: &[bool],
    new_col_idx: usize,
    old_virtual: f32,
    new_col_px: f32,
) -> Option<f32> {
    if new_col_idx >= weights.len() { return None; }
    // Old weight sum: the columns that shared `old_virtual` before the split,
    // so the just-inserted one and the minimized ones stay out of it. Dividing
    // by it reproduces each existing column's pre-split pixel width.
    let old_sum: f32 = weights.iter().enumerate()
        .filter(|&(i, _)| i != new_col_idx && !minimized[i])
        .map(|(_, w)| *w)
        .sum();
    if old_sum <= 0.0 { return None; }
    for (i, w) in weights.iter_mut().enumerate() {
        *w = if i == new_col_idx { new_col_px } else { *w / old_sum * old_virtual };
    }
    Some(old_virtual + new_col_px)
}

/// New virtual-width override after a column of `col_px` pixels became fully
/// hidden: the virtual space shrinks by exactly that width so the remaining
/// columns keep their pixel sizes, floored at the screen width (`0.0` means
/// "no override": the layout is screen-sized again).
fn shrink_virtual_for_hidden_column(old_virtual: f32, col_px: f32, screen: f32) -> f32 {
    let new_vw = old_virtual - col_px;
    if new_vw > screen { new_vw } else { 0.0 }
}

/// New virtual-width override after a fully-hidden column becomes visible
/// again: the virtual space grows by the pixel share the column takes
/// (`w_col` vs the `w_others` weight sum of the other visible columns), so
/// those columns keep their exact pixel sizes. Inverse of
/// `shrink_virtual_for_hidden_column` when weights are unchanged.
fn grow_virtual_for_restored_column(w_col: f32, w_others: f32, old_virtual: f32, screen: f32) -> f32 {
    let new_vw = old_virtual * (w_others + w_col) / w_others;
    if new_vw > screen { new_vw } else { 0.0 }
}

impl Tab {
    /// Create a new tab with a single pane.
    pub fn new(config: &Config) -> Result<Self, Box<dyn std::error::Error>> {
        let pane = Pane::spawn(config.terminal.columns, config.terminal.rows, config, None)?;
        let focused = pane.id;
        Ok(Tab {
            id: alloc_tab_id(),
            columns: vec![Column::new(pane)],
            column_weights: vec![1.0],
            custom_weights: vec![false],
            focused_pane: focused,
            custom_title: None,
            color: None,
            has_bell: false,
            has_completion: false,
            has_running: false,
            fg_running_cache: false,
            minimized_stack: Vec::new(),
            scroll_offset_x: 0.0,
            virtual_width_override: 0.0,
            geometry_scale: 0.0,
            cell_h: Cell::new(0.0),
            dock_geometry: Cell::new(DockGeometry::default()),
            subjects: Vec::new(),
            subject_colors: std::collections::HashMap::new(),
            home: None,
        })
    }

    /// A tab holding only `pane`, focused on it, with no title or color: the
    /// shape a pane broken out of its tab, or moved into a new tab, lands in.
    pub fn from_pane(pane: Pane, geometry_scale: f32) -> Self {
        let focused = pane.id;
        Tab {
            id: alloc_tab_id(),
            columns: vec![Column::new(pane)],
            column_weights: vec![1.0],
            custom_weights: vec![false],
            focused_pane: focused,
            custom_title: None,
            color: None,
            has_bell: false,
            has_completion: false,
            has_running: false,
            fg_running_cache: false,
            minimized_stack: Vec::new(),
            scroll_offset_x: 0.0,
            virtual_width_override: 0.0,
            geometry_scale,
            cell_h: Cell::new(0.0),
            dock_geometry: Cell::new(DockGeometry::default()),
            subjects: Vec::new(),
            subject_colors: std::collections::HashMap::new(),
            home: None,
        }
    }

    /// Test-only: a tab laid out from the given columns of panes, focused on its
    /// first pane.
    #[cfg(test)]
    pub fn with_columns(columns: Vec<Vec<Pane>>) -> Self {
        let focused = columns[0][0].id;
        let n = columns.len();
        let columns = columns
            .into_iter()
            .map(|panes| {
                let rows = panes.len();
                Column { panes, row_weights: vec![1.0; rows], custom_row_weights: vec![false; rows] }
            })
            .collect();
        Tab {
            id: alloc_tab_id(),
            columns,
            column_weights: vec![1.0; n],
            custom_weights: vec![false; n],
            focused_pane: focused,
            custom_title: None,
            color: None,
            has_bell: false,
            has_completion: false,
            has_running: false,
            fg_running_cache: false,
            minimized_stack: Vec::new(),
            scroll_offset_x: 0.0,
            virtual_width_override: 0.0,
            geometry_scale: 0.0,
            cell_h: Cell::new(0.0),
            dock_geometry: Cell::new(DockGeometry::default()),
            subjects: Vec::new(),
            subject_colors: std::collections::HashMap::new(),
            home: None,
        }
    }

    /// Create a placeholder tab with a dummy pane (no shell process).
    /// Used for deferred tab restore to avoid shell contention at startup.
    pub fn placeholder(config: &Config) -> Result<Self, Box<dyn std::error::Error>> {
        let pane = Pane::placeholder(config.terminal.columns, config.terminal.rows, config)?;
        let focused = pane.id;
        Ok(Tab {
            id: alloc_tab_id(),
            columns: vec![Column::new(pane)],
            column_weights: vec![1.0],
            custom_weights: vec![false],
            focused_pane: focused,
            custom_title: None,
            color: None,
            has_bell: false,
            has_completion: false,
            has_running: false,
            fg_running_cache: false,
            minimized_stack: Vec::new(),
            scroll_offset_x: 0.0,
            virtual_width_override: 0.0,
            geometry_scale: 0.0,
            cell_h: Cell::new(0.0),
            dock_geometry: Cell::new(DockGeometry::default()),
            subjects: Vec::new(),
            subject_colors: std::collections::HashMap::new(),
            home: None,
        })
    }

    /// Create a new tab inheriting the CWD from another pane.
    pub fn new_with_cwd(config: &Config, cwd: Option<&str>) -> Result<Self, Box<dyn std::error::Error>> {
        let pane = Pane::spawn(config.terminal.columns, config.terminal.rows, config, cwd)?;
        let focused = pane.id;
        Ok(Tab {
            id: alloc_tab_id(),
            columns: vec![Column::new(pane)],
            column_weights: vec![1.0],
            custom_weights: vec![false],
            focused_pane: focused,
            custom_title: None,
            color: None,
            has_bell: false,
            has_completion: false,
            has_running: false,
            fg_running_cache: false,
            minimized_stack: Vec::new(),
            scroll_offset_x: 0.0,
            virtual_width_override: 0.0,
            geometry_scale: 0.0,
            cell_h: Cell::new(0.0),
            dock_geometry: Cell::new(DockGeometry::default()),
            subjects: Vec::new(),
            subject_colors: std::collections::HashMap::new(),
            home: None,
        })
    }

    /// Compute the virtual width for this tab's split layout.
    /// If a manual override is set, use it. Otherwise: max(screen_width, visible columns * min_split_width).
    /// Fully-minimized columns take no space, so they don't extend the virtual width.
    pub fn virtual_width(&self, screen_width: f32, min_split_width: f32) -> f32 {
        if self.virtual_width_override > 0.0 {
            self.virtual_width_override.max(screen_width)
        } else {
            let n = self.num_visible_columns() as f32;
            (n * min_split_width).max(screen_width)
        }
    }

    /// Convert this tab's pixel geometry to a display whose backing scale is
    /// `scale`, so every pane keeps the same apparent width. Column weights are
    /// relative and need no conversion. No-op the first time (the tab simply
    /// adopts the scale it is displayed at).
    pub fn adopt_geometry_scale(&mut self, scale: f32) {
        if scale <= 0.0 {
            return;
        }
        if let Some(ratio) = geometry_ratio(self.geometry_scale, scale) {
            self.virtual_width_override *= ratio;
            self.scroll_offset_x *= ratio;
        }
        self.geometry_scale = scale;
    }

    /// Scale virtual_width_override proportionally when column count changes (e.g. pane close).
    pub fn scale_virtual_width(&mut self, old_columns: usize, new_columns: usize) {
        if self.virtual_width_override > 0.0 && old_columns > 0 {
            self.virtual_width_override *= new_columns as f32 / old_columns as f32;
        }
    }

    /// Clamp scroll_offset_x after a tree change.
    pub fn clamp_scroll(&mut self, screen_width: f32, min_split_width: f32) {
        let vw = self.virtual_width(screen_width, min_split_width);
        let max_scroll = (vw - screen_width).max(0.0);
        self.scroll_offset_x = self.scroll_offset_x.clamp(0.0, max_scroll);
    }

    /// Adjust scroll_offset_x so that the given pane viewport is fully visible.
    /// `pane_vp` is in virtual-space coordinates (from panes_viewport_for_tab).
    pub fn scroll_to_reveal(&mut self, pane_vp: &PaneViewport, screen_width: f32) {
        let pane_left = pane_vp.x + self.scroll_offset_x;
        let pane_right = pane_left + pane_vp.width;
        if pane_left < self.scroll_offset_x {
            self.scroll_offset_x = pane_left;
        } else if pane_right > self.scroll_offset_x + screen_width {
            self.scroll_offset_x = pane_right - screen_width;
        }
    }

    /// Title for this tab: custom title if set, then focused pane's display title, or "shell".
    pub fn title(&self) -> String {
        if let Some(ref custom) = self.custom_title {
            return custom.clone();
        }
        if let Some(pane) = self.pane(self.focused_pane) {
            return pane.display_title("shell");
        }
        "shell".to_string()
    }

    /// Accumulate pane bell flags into the tab-level flag. The per-pane flag
    /// is NOT consumed here — it stays set until the pane gets focus (cleared
    /// in the render loop) so the pane-level dot survives across frames.
    /// Returns true if this tab needs attention.
    pub fn check_bell(&mut self) -> bool {
        let mut any_bell = false;
        for col in &self.columns {
            col.for_each_pane(&mut |pane| {
                if pane.terminal.read().bell.load(std::sync::atomic::Ordering::Relaxed) {
                    any_bell = true;
                }
            });
        }
        if any_bell {
            self.has_bell = true;
        }
        self.has_bell
    }

    /// Clear the bell/attention flag (call when switching to this tab).
    pub fn clear_bell(&mut self) {
        self.has_bell = false;
    }

    /// Check unread completions in an inactive tab. Its selected pane is not
    /// being viewed either, so it must contribute to the tab-level flag.
    pub fn check_completion(&mut self) -> bool {
        let mut any = false;
        self.for_each_pane(&mut |pane| {
            if pane.terminal.read().unread_completion() {
                any = true;
            }
        });
        self.has_completion = any;
        self.has_completion
    }

    /// Check if any pane in the tab is running a command: each pane's
    /// `check_running` (see `Surface::check_running` for the two sources,
    /// OSC 133 and the foreground process group, and the stale-waiting reap
    /// it piggybacks), OR'd over the tab.
    /// Unlike completion, the focused pane counts too: the indicator says
    /// "something occupies this tab". Panes whose shell exited count as idle.
    pub fn check_running(&mut self, refresh_fg: bool) -> bool {
        let mut osc_any = false;
        let mut fg_any = false;
        self.for_each_pane(&mut |pane| {
            let state = pane.check_running(refresh_fg);
            osc_any |= state.command_running;
            fg_any |= state.fg_running;
        });
        if refresh_fg {
            self.fg_running_cache = fg_any;
        }
        self.has_running = osc_any || self.fg_running_cache;
        self.has_running
    }

    /// Minimize the pane with given id. Refuses if it's the last non-minimized pane.
    pub fn minimize_pane(&mut self, id: PaneId) -> bool {
        // Count non-minimized panes
        let mut non_minimized = 0;
        self.for_each_pane(&mut |p| {
            if !p.minimized { non_minimized += 1; }
        });
        if non_minimized <= 1 {
            return false; // can't minimize the last visible pane
        }
        if let Some(pane) = self.pane_mut(id) {
            if pane.minimized {
                return false; // already minimized
            }
            pane.minimized = true;
            self.minimized_stack.push(id);
            // Move focus to the nearest visible neighbor, not the first pane
            if self.focused_pane == id {
                if let Some(new_focus) = self.nearest_visible_neighbor(id) {
                    self.focused_pane = new_focus;
                }
            }
            true
        } else {
            false
        }
    }

    /// The visible pane that should take focus when `id` disappears:
    /// see `nearest_visible_slot`.
    fn nearest_visible_neighbor(&self, id: PaneId) -> Option<PaneId> {
        let col = self.column_index_of(id)?;
        let row = self.columns[col].pane_index_of(id)?;
        let grid: Vec<Vec<bool>> = self.columns.iter().map(|c| c.minimized_rows()).collect();
        let (c, r) = nearest_visible_slot(&grid, col, row)?;
        Some(self.columns[c].panes[r].id)
    }

    /// Restore a specific minimized pane.
    pub fn restore_pane(&mut self, id: PaneId) {
        if let Some(pane) = self.pane_mut(id) {
            pane.minimized = false;
        }
        self.minimized_stack.retain(|&pid| pid != id);
    }

    /// Restore the last minimized pane (FILO), adjusting the virtual space.
    pub fn restore_last_minimized(&mut self, screen_width: f32, min_split_width: f32) -> bool {
        if let Some(id) = self.minimized_stack.last().copied() {
            self.restore_pane_adjust_virtual(id, screen_width, min_split_width);
            true
        } else {
            false
        }
    }

    /// Minimize pane `id` and adjust the virtual space: while the tab is
    /// scrolling (virtual width > screen), a column that becomes fully hidden
    /// gives its pixel width back to the virtual space, so the remaining
    /// panes keep their exact sizes — never shrinking below the screen width.
    /// When not scrolling, the visible panes simply reshare the screen.
    pub fn minimize_pane_adjust_virtual(&mut self, id: PaneId, screen_width: f32, min_split_width: f32) -> bool {
        let old_vw = self.virtual_width(screen_width, min_split_width);
        let col_px = self
            .column_index_of(id)
            .and_then(|ci| self.column_widths(old_vw).get(ci).copied());
        if !self.minimize_pane(id) {
            return false;
        }
        if old_vw > screen_width {
            if let (Some(ci), Some(px)) = (self.column_index_of(id), col_px) {
                if self.columns[ci].is_fully_minimized() && px > 0.0 {
                    self.virtual_width_override =
                        shrink_virtual_for_hidden_column(old_vw, px, screen_width);
                }
            }
        }
        true
    }

    /// Restore pane `id` and adjust the virtual space: while the tab is
    /// scrolling, a fully-hidden column coming back grows the virtual width
    /// by the share it takes, so the already-visible panes keep their sizes.
    pub fn restore_pane_adjust_virtual(&mut self, id: PaneId, screen_width: f32, min_split_width: f32) {
        let old_vw = self.virtual_width(screen_width, min_split_width);
        let hidden_col = self
            .column_index_of(id)
            .filter(|&ci| self.columns[ci].is_fully_minimized());
        self.restore_pane(id);
        if let Some(ci) = hidden_col {
            if old_vw > screen_width {
                let mut w_col = self.column_weights.get(ci).copied().unwrap_or(0.0);
                let mut w_others: f32 = self
                    .column_weights
                    .iter()
                    .enumerate()
                    .filter(|&(i, _)| i != ci && !self.columns[i].is_fully_minimized())
                    .map(|(_, &w)| w)
                    .sum();
                if w_col <= 0.0 || w_others <= 0.0 {
                    // Degenerate weights: fall back to equal shares.
                    let others = self.num_visible_columns().saturating_sub(1);
                    if others == 0 {
                        return;
                    }
                    w_col = 1.0;
                    w_others = others as f32;
                }
                self.virtual_width_override =
                    grow_virtual_for_restored_column(w_col, w_others, old_vw, screen_width);
            }
        }
    }

    /// First non-minimized pane id, if any.
    pub fn first_visible_pane(&self) -> Option<PaneId> {
        let mut found = None;
        self.for_each_pane(&mut |p| {
            if !p.minimized && found.is_none() {
                found = Some(p.id);
            }
        });
        found
    }

    /// If no visible (non-minimized) pane remains, restore the most recently
    /// minimized one (FILO) and return its id. Used after closing the last
    /// visible pane so the tab never ends up showing nothing.
    pub fn ensure_visible_pane(&mut self) -> Option<PaneId> {
        if self.first_visible_pane().is_some() {
            return None;
        }
        let id = self
            .minimized_stack
            .last()
            .copied()
            .unwrap_or_else(|| self.first_pane().id);
        self.restore_pane(id);
        Some(id)
    }

    /// Rebuild minimized_stack from the columns (depth-first order). Used after session restore.
    pub fn rebuild_minimized_stack(&mut self) {
        self.minimized_stack.clear();
        let mut ids = Vec::new();
        for col in &self.columns {
            col.for_each_pane(&mut |p| {
                if p.minimized {
                    ids.push(p.id);
                }
            });
        }
        self.minimized_stack = ids;
    }

    /// Acknowledge the completion indicator (call when switching to this tab):
    /// every pane of the tab becomes visible at once, so all of them are "seen".
    /// Only the attention state is acked — `command_completed` itself stays set
    /// for IPC `wait-for-completion`.
    pub fn clear_completion(&mut self) {
        self.has_completion = false;
        self.for_each_pane(&mut |pane| {
            pane.terminal.read().ack_completion();
        });
    }

    // ---------------------------------------------------------------
    // Pane lookup (delegated to columns)
    // ---------------------------------------------------------------

    /// Find a pane by id across all columns.
    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        for col in &self.columns {
            if let Some(p) = col.pane(id) {
                return Some(p);
            }
        }
        None
    }

    /// Find a mutable pane by id across all columns.
    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        for col in &mut self.columns {
            if let Some(p) = col.pane_mut(id) {
                return Some(p);
            }
        }
        None
    }

    /// Check if any column contains a pane with the given id.
    pub fn contains(&self, id: PaneId) -> bool {
        self.columns.iter().any(|col| col.contains(id))
    }

    /// Return the first (leftmost/topmost) pane.
    pub fn first_pane(&self) -> &Pane {
        self.columns.first().unwrap().first_pane()
    }

    /// Return the last (rightmost/bottommost) pane.
    pub fn last_pane(&self) -> &Pane {
        self.columns.last().unwrap().last_pane()
    }

    /// Iterate over all panes (depth-first, left to right).
    pub fn for_each_pane<F: FnMut(&Pane)>(&self, f: &mut F) {
        for col in &self.columns {
            col.for_each_pane(f);
        }
    }

    /// Mark all panes as dirty (needs redraw).
    pub fn mark_all_dirty(&self) {
        self.for_each_pane(&mut |p| {
            p.terminal.read().dirty.store(true, std::sync::atomic::Ordering::Relaxed);
        });
    }

    /// Collect ids of all panes whose shell has exited.
    pub fn exited_pane_ids(&self) -> Vec<PaneId> {
        let mut ids = Vec::new();
        self.for_each_pane(&mut |p| {
            if !p.is_alive() {
                ids.push(p.id);
            }
        });
        ids
    }

    /// Return the 0-based column index containing the pane with given id.
    pub fn column_index_of(&self, id: PaneId) -> Option<usize> {
        self.columns.iter().position(|col| col.contains(id))
    }

    /// The record that lets the closed-pane undo put `id` back where it is
    /// right now: its slot (column and row) plus what a snapshot saves of it.
    ///
    /// Call it while the pane is still alive — the agent conversation is read
    /// off the running process (see [`crate::session::saved_pane`]).
    pub fn closed_pane_record(&self, id: PaneId) -> Option<crate::closed_pane::ClosedPane> {
        let column = self.column_index_of(id)?;
        let index = self.columns[column].pane_index_of(id)?;
        let pane = self.columns[column].panes.get(index)?;
        Some(crate::closed_pane::ClosedPane {
            saved: crate::session::saved_pane(pane),
            tab_id: self.id,
            column,
            index,
            tab_title: self.custom_title.clone(),
            tab_color: self.color,
        })
    }

    /// Put a pane back in the slot `column`/`index` a closed pane left, and
    /// return its id.
    ///
    /// Out-of-range values clamp instead of dropping the pane: the layout may
    /// have changed between the close and the undo (a split closed, a column
    /// gone), and losing the pane a second time would be worse than putting it
    /// at the end of the column it should have been in.
    pub fn restore_pane_at(&mut self, column: usize, index: usize, pane: Pane) -> PaneId {
        let column = if column < self.columns.len() {
            column
        } else {
            self.column_index_of(self.focused_pane).unwrap_or(0)
        };
        let id = pane.id;
        let col = &mut self.columns[column];
        let weight = new_entry_weight(&col.row_weights, &col.minimized_rows());
        let at = index.min(col.panes.len());
        col.panes.insert(at, pane);
        col.row_weights.insert(at, weight);
        col.custom_row_weights.insert(at, false);
        self.heal_subjects();
        id
    }

    // ---------------------------------------------------------------
    // Viewport computation
    // ---------------------------------------------------------------

    /// Per-column "takes no layout space" flags, in column order. Every weight
    /// computation needs these: a fully-minimized column keeps its weight but
    /// renders at zero width, so it must stay out of the sums and the ratios.
    fn minimized_columns(&self) -> Vec<bool> {
        self.columns.iter().map(|col| col.is_fully_minimized()).collect()
    }

    /// Compute column widths from weights and total width.
    /// Fully-minimized columns take zero width (no layout footprint).
    fn column_widths(&self, total_width: f32) -> Vec<f32> {
        distribute_visible(&self.column_weights, &self.minimized_columns(), total_width)
    }

    /// Number of columns that occupy layout space (not fully minimized).
    pub fn num_visible_columns(&self) -> usize {
        self.columns.iter().filter(|c| !c.is_fully_minimized()).count()
    }

    /// 1-based index of the pane's column among visible columns (for status bar).
    pub fn visible_column_index(&self, id: PaneId) -> Option<usize> {
        let idx = self.column_index_of(id)?;
        Some(
            self.columns[..idx]
                .iter()
                .filter(|c| !c.is_fully_minimized())
                .count()
                + 1,
        )
    }

    /// Count minimized panes across all columns.
    pub fn count_minimized(&self) -> usize {
        let mut n = 0;
        self.for_each_pane(&mut |p| if p.minimized { n += 1 });
        n
    }

    /// Walk columns, computing viewports for each pane.
    pub fn for_each_pane_with_viewport<F: FnMut(&Pane, PaneViewport)>(&self, vp: PaneViewport, f: &mut F) {
        let widths = self.column_widths(vp.width);
        let ch = self.cell_h.get();
        let mut x = vp.x;
        for (col, &w) in self.columns.iter().zip(widths.iter()) {
            let col_vp = PaneViewport { x, y: vp.y, width: w, height: vp.height };
            // A docked UI view takes part of its pane: everything that lays out,
            // draws, resizes or hit-tests the terminal gets the rest.
            let geometry = self.dock_geometry.get();
            col.for_each_pane_with_viewport(col_vp, ch, &mut |pane, full| f(pane, pane.terminal_viewport(full, geometry)));
            x += w;
        }
    }

    /// Each pane of this tab that docks a UI view, with the view's rectangle
    /// (and whether it is collapsed to its one-line bar). Minimized panes are
    /// left out: their view hides with them.
    pub fn for_each_dock<F: FnMut(&Pane, DockSplit)>(&self, vp: PaneViewport, f: &mut F) {
        let widths = self.column_widths(vp.width);
        let ch = self.cell_h.get();
        let geometry = self.dock_geometry.get();
        let mut x = vp.x;
        for (col, &w) in self.columns.iter().zip(widths.iter()) {
            let col_vp = PaneViewport { x, y: vp.y, width: w, height: vp.height };
            col.for_each_pane_with_viewport(col_vp, ch, &mut |pane, full| {
                if full.height <= 0.0 || full.width <= 0.0 {
                    return;
                }
                if let Some(split) = pane.dock_split(full, geometry) {
                    f(pane, split);
                }
            });
            x += w;
        }
    }

    /// Compute the viewport for a specific pane by id.
    pub fn viewport_for_pane(&self, id: PaneId, vp: PaneViewport) -> Option<PaneViewport> {
        let widths = self.column_widths(vp.width);
        let ch = self.cell_h.get();
        let mut x = vp.x;
        for (col, &w) in self.columns.iter().zip(widths.iter()) {
            let col_vp = PaneViewport { x, y: vp.y, width: w, height: vp.height };
            if let Some(result) = col.viewport_for_pane(id, col_vp, ch) {
                let geometry = self.dock_geometry.get();
                return Some(match self.pane(id) {
                    Some(pane) => pane.terminal_viewport(result, geometry),
                    None => result,
                });
            }
            x += w;
        }
        None
    }

    /// Hit-test: find which pane contains the pixel coordinate (x, y).
    pub fn hit_test(&self, x: f32, y: f32, vp: PaneViewport) -> Option<(&Pane, PaneViewport)> {
        let widths = self.column_widths(vp.width);
        let ch = self.cell_h.get();
        let mut col_x = vp.x;
        for (col, &w) in self.columns.iter().zip(widths.iter()) {
            let col_vp = PaneViewport { x: col_x, y: vp.y, width: w, height: vp.height };
            if let Some((pane, full)) = col.hit_test(x, y, col_vp, ch) {
                return Some((pane, pane.terminal_viewport(full, self.dock_geometry.get())));
            }
            col_x += w;
        }
        None
    }

    // ---------------------------------------------------------------
    // Separator collection
    // ---------------------------------------------------------------

    /// Collect separator lines between splits as (x1, y1, x2, y2) segments.
    /// Fully-minimized columns are zero-width: no separator is drawn for them
    /// (a visible column draws one only when a visible column precedes it).
    pub fn collect_separators(&self, vp: PaneViewport, out: &mut Vec<(f32, f32, f32, f32)>) {
        let widths = self.column_widths(vp.width);
        let minimized = self.minimized_columns();
        let ch = self.cell_h.get();
        // One vertical separator per boundary between two columns actually on
        // screen — minimized columns are zero-width and simply skipped over.
        for (left, _) in adjacent_visible_pairs(&minimized) {
            let x = vp.x + widths[..=left].iter().sum::<f32>();
            out.push((x, vp.y, x, vp.y + vp.height));
        }
        // Horizontal separators within each visible column
        let mut x = vp.x;
        for (col, &w) in self.columns.iter().zip(widths.iter()) {
            if !col.is_fully_minimized() {
                let col_vp = PaneViewport { x, y: vp.y, width: w, height: vp.height };
                col.collect_separators(col_vp, ch, out);
            }
            x += w;
        }
    }

    /// Collect separator info for mouse hit-testing and dragging. Every
    /// separator drawn by `collect_separators` is listed here, so none of them
    /// looks draggable without being so: `column_sep_index` is the visible
    /// column on the left of the separator, and its partner is the next visible
    /// one (a minimized column in between changes nothing).
    pub fn collect_separator_info(&self, vp: PaneViewport, out: &mut Vec<SeparatorInfo>) {
        let widths = self.column_widths(vp.width);
        let minimized = self.minimized_columns();
        let ch = self.cell_h.get();
        for (left, right) in adjacent_visible_pairs(&minimized) {
            let x = vp.x + widths[..=left].iter().sum::<f32>();
            out.push(SeparatorInfo {
                pos: x,
                cross_start: vp.y,
                cross_end: vp.y + vp.height,
                is_column_sep: true,
                parent_dim: vp.width,
                column_sep_index: Some(left),
                col_index: right,
                row_sep_index: None,
            });
        }
        let mut x = vp.x;
        for (i, (col, &w)) in self.columns.iter().zip(widths.iter()).enumerate() {
            if !col.is_fully_minimized() {
                let col_vp = PaneViewport { x, y: vp.y, width: w, height: vp.height };
                col.collect_separator_info(i, col_vp, ch, out);
            }
            x += w;
        }
    }

    // ---------------------------------------------------------------
    // Navigation
    // ---------------------------------------------------------------

    /// Find the neighbor pane in the given direction from the pane with `id`.
    pub fn neighbor(&self, id: PaneId, dir: NavDirection, total_vp: PaneViewport) -> Option<PaneId> {
        // Collect all non-minimized panes with their viewports
        let mut panes: Vec<(PaneId, PaneViewport)> = Vec::new();
        self.for_each_pane_with_viewport(total_vp, &mut |p, vp| {
            if !p.minimized {
                panes.push((p.id, vp));
            }
        });

        let source = panes.iter().find(|(pid, _)| *pid == id)?;
        let (_, src_vp) = source;
        let src_cx = src_vp.x + src_vp.width / 2.0;
        let src_cy = src_vp.y + src_vp.height / 2.0;

        let mut best_overlap: Option<(PaneId, f32)> = None;
        let mut best_fallback: Option<(PaneId, f32)> = None;
        for &(pid, ref vp) in &panes {
            if pid == id { continue; }
            let cx = vp.x + vp.width / 2.0;
            let cy = vp.y + vp.height / 2.0;

            let valid = match dir {
                NavDirection::Left => cx < src_cx,
                NavDirection::Right => cx > src_cx,
                NavDirection::Up => cy < src_cy,
                NavDirection::Down => cy > src_cy,
            };
            if !valid { continue; }

            let overlaps = match dir {
                NavDirection::Left | NavDirection::Right => {
                    let s_top = src_vp.y;
                    let s_bot = src_vp.y + src_vp.height;
                    let c_top = vp.y;
                    let c_bot = vp.y + vp.height;
                    s_top < c_bot && c_top < s_bot
                }
                NavDirection::Up | NavDirection::Down => {
                    let s_left = src_vp.x;
                    let s_right = src_vp.x + src_vp.width;
                    let c_left = vp.x;
                    let c_right = vp.x + vp.width;
                    s_left < c_right && c_left < s_right
                }
            };

            let main_dist = match dir {
                NavDirection::Left | NavDirection::Right => (cx - src_cx).abs(),
                NavDirection::Up | NavDirection::Down => (cy - src_cy).abs(),
            };

            if overlaps {
                if best_overlap.map_or(true, |(_, d)| main_dist < d) {
                    best_overlap = Some((pid, main_dist));
                }
            } else {
                let dist = (cx - src_cx).abs() + (cy - src_cy).abs();
                if best_fallback.map_or(true, |(_, d)| dist < d) {
                    best_fallback = Some((pid, dist));
                }
            }
        }
        best_overlap.or(best_fallback).map(|(pid, _)| pid)
    }

    // ---------------------------------------------------------------
    // Split operations
    // ---------------------------------------------------------------

    /// All anchored splits inherit the source pane's subject, including
    /// splits requested over IPC. A root split has no such anchor.
    pub fn insert_column_after(&mut self, anchor: PaneId, mut new_pane: Pane) -> Option<PaneId> {
        let (col, row) = self.position_of(anchor)?;
        new_pane.subject = self.columns[col].panes[row].subject.clone();
        let id = self.insert_column_at(col + 1, new_pane);
        // A column with several rows can end in a different subject.
        if row + 1 < self.columns[col].panes.len() {
            self.group_subjects();
        }
        Some(id)
    }

    /// Append a new column at the end.
    /// Returns the new pane's id.
    pub fn append_column(&mut self, new_pane: Pane) -> PaneId {
        let at = self.columns.len();
        self.insert_column_at(at, new_pane)
    }

    /// Insert a new column at the far left: a pane carried in from the next
    /// tab lands first in this one's order.
    pub fn prepend_column(&mut self, new_pane: Pane) -> PaneId {
        self.insert_column_at(0, new_pane)
    }

    /// The one place a column enters the layout: its weight and its
    /// custom-weight flag enter with it, so no caller can forget them.
    fn insert_column_at(&mut self, at: usize, new_pane: Pane) -> PaneId {
        let new_id = new_pane.id;
        let avg_weight = new_entry_weight(&self.column_weights, &self.minimized_columns());
        self.columns.insert(at, Column::new(new_pane));
        self.column_weights.insert(at, avg_weight);
        self.custom_weights.insert(at, false);
        new_id
    }

    /// Split the pane with target_id vertically (insert new pane below it within its column).
    pub fn vsplit_at_pane(&mut self, target_id: PaneId, mut new_pane: Pane) {
        if let Some((col, row)) = self.position_of(target_id) {
            new_pane.subject = self.columns[col].panes[row].subject.clone();
            self.columns[col].insert_pane_after(target_id, new_pane);
        }
    }

    /// Give UI pane `ui`, just opened next to `opener` (a column to its right
    /// or a row below it), `size` of the room `opener` had.
    pub fn share_with_ui_pane(&mut self, opener: PaneId, ui: PaneId, size: f32) {
        let (Some(oc), Some(uc)) = (self.column_index_of(opener), self.column_index_of(ui)) else { return };
        if oc != uc {
            share_with_ui(&mut self.column_weights, oc, uc, size);
            return;
        }
        let col = &mut self.columns[oc];
        if let (Some(o), Some(u)) = (col.pane_index_of(opener), col.pane_index_of(ui)) {
            share_with_ui(&mut col.row_weights, o, u, size);
        }
    }

    /// Split at the bottom of the column containing the focused pane.
    /// Appends the new pane at the bottom of the column.
    pub fn vsplit_root_at_column(&mut self, new_pane: Pane) {
        let focused_id = self.focused_pane;
        if let Some(idx) = self.column_index_of(focused_id) {
            self.columns[idx].append_pane(new_pane);
            self.group_subjects();
        }
    }

    // ---------------------------------------------------------------
    // Remove pane
    // ---------------------------------------------------------------

    /// Remove a pane by id. Returns true if the tab still has panes.
    /// Returns false if the tab became empty (caller should close it).
    pub fn remove_pane(&mut self, id: PaneId) -> bool {
        if let Some(col_idx) = self.column_index_of(id) {
            if self.columns[col_idx].panes.len() == 1 {
                // Sole pane in column — remove entire column
                self.columns.remove(col_idx);
                let removed_weight = self.column_weights.remove(col_idx);
                self.custom_weights.remove(col_idx);
                if self.columns.is_empty() {
                    return false;
                }
                // Redistribute weight proportionally
                let sum: f32 = self.column_weights.iter().sum();
                if sum > 0.0 {
                    let scale = (sum + removed_weight) / sum;
                    for w in &mut self.column_weights {
                        *w *= scale;
                    }
                }
            } else {
                // Multi-pane column — remove pane within column
                self.columns[col_idx].remove_pane(id);
            }
            true
        } else {
            true // pane not found, nothing to remove
        }
    }

    /// Extract a pane by id, returning it separately. The tab retains the remainder.
    /// The pane leaves its subject behind: subjects belong to this tab.
    pub fn extract_pane(&mut self, id: PaneId) -> Option<Pane> {
        let mut pane = self.extract_pane_keeping_subject(id)?;
        pane.subject = None;
        Some(pane)
    }

    fn extract_pane_keeping_subject(&mut self, id: PaneId) -> Option<Pane> {
        let col_idx = self.column_index_of(id)?;

        if self.columns[col_idx].panes.len() == 1 {
            // Sole pane in column — remove entire column, return the pane
            let col = self.columns.remove(col_idx);
            let removed_weight = self.column_weights.remove(col_idx);
            self.custom_weights.remove(col_idx);
            if !self.columns.is_empty() {
                let sum: f32 = self.column_weights.iter().sum();
                if sum > 0.0 {
                    let scale = (sum + removed_weight) / sum;
                    for w in &mut self.column_weights {
                        *w *= scale;
                    }
                }
            }
            col.panes.into_iter().next()
        } else {
            // Multi-pane column — extract pane from within
            self.columns[col_idx].extract_pane(id)
        }
    }

    // ---------------------------------------------------------------
    // Resize
    // ---------------------------------------------------------------

    /// Adjust split ratio directionally.
    pub fn adjust_ratio_directional(&mut self, id: PaneId, delta: f32, axis: SplitAxis) -> bool {
        match axis {
            SplitAxis::Horizontal => {
                // Horizontal resize: adjust column weights
                self.adjust_column_weight_directional(id, delta)
            }
            SplitAxis::Vertical => {
                // Vertical resize: delegate to column's row weights
                if let Some(col_idx) = self.column_index_of(id) {
                    self.columns[col_idx].adjust_row_weight_directional(id, delta)
                } else {
                    false
                }
            }
        }
    }

    /// Fallback: adjust nearest separator. Directional already handles all cases for flat columns.
    pub fn adjust_ratio_nearest(&mut self, id: PaneId, _delta: f32, axis: SplitAxis) -> bool {
        match axis {
            SplitAxis::Horizontal => false,
            SplitAxis::Vertical => {
                // Flat columns: directional handles all cases
                let _ = id;
                false
            }
        }
    }

    /// Adjust column weight by moving the controlled edge of the focused column.
    /// Controlled edge = right edge, except for the last column (left edge).
    /// delta > 0 (Right): push edge rightward.  delta < 0 (Left): push edge leftward.
    /// The focused column becomes pinned.
    fn adjust_column_weight_directional(&mut self, id: PaneId, delta: f32) -> bool {
        let col_idx = match self.column_index_of(id) {
            Some(i) => i,
            None => return false,
        };
        let minimized = self.minimized_columns();
        apply_directional_resize(
            &mut self.column_weights,
            &mut self.custom_weights,
            &minimized,
            col_idx,
            delta,
        )
    }

    /// Returns the maximum leaf width as a fraction of total width (0.0–1.0).
    pub fn max_leaf_width_fraction(&self) -> f32 {
        max_visible_fraction(&self.column_weights, &self.minimized_columns())
    }

    /// Post-validation: adjust weights so no leaf exceeds `max_w` pixels.
    pub fn clamp_pane_widths(&mut self, total: f32, max_w: f32) {
        let minimized = self.minimized_columns();
        clamp_weights_to_max(&mut self.column_weights, &minimized, total, max_w);
    }

    /// Scale ratios so that only `target_id` absorbs the size change (edge grow).
    pub fn scale_ratios_for_edge_grow(&mut self, target_id: PaneId, old_total: f32, new_total: f32) {
        let col_idx = match self.column_index_of(target_id) {
            Some(i) => i,
            None => return,
        };
        let minimized = self.minimized_columns();
        reweight_for_edge_grow(&mut self.column_weights, &minimized, col_idx, old_total, new_total);
    }

    /// After a horizontal split that happens while already scrolling (virtual
    /// width > screen), grow the virtual width by the new column's width instead
    /// of stealing space from the existing columns. Every existing column keeps
    /// the pixel width it had before the split; the just-inserted column (at
    /// `new_col_idx`) gets `new_col_px`.
    ///
    /// `old_virtual` is the virtual width before the split. Weights are stored in
    /// pixel units here (column_widths normalizes by their sum), so after this
    /// the new override equals the sum of the desired pixel widths and the layout
    /// reproduces them exactly.
    pub fn grow_virtual_for_scrolled_split(
        &mut self,
        new_col_idx: usize,
        old_virtual: f32,
        new_col_px: f32,
        screen: f32,
    ) {
        if new_col_idx >= self.columns.len() { return; }
        let minimized = self.minimized_columns();
        if let Some(new_virtual) = reweight_for_scrolled_split(
            &mut self.column_weights, &minimized, new_col_idx, old_virtual, new_col_px,
        ) {
            self.virtual_width_override = if new_virtual > screen { new_virtual } else { 0.0 };
        }
    }

    /// Set column weights by dragging a column separator.
    /// `col_idx` is the index of the visible column left of the separator (the
    /// right-hand partner is the next visible column, skipping minimized ones).
    ///
    /// Redistribution: the "pushed" column (on the side the separator moves toward) absorbs the
    /// delta directly and becomes pinned. The freed/consumed space is redistributed among all
    /// non-pinned columns on the opposite side. If all opposite columns are pinned, only the
    /// adjacent one absorbs (fallback).
    pub fn set_column_weights_by_drag(&mut self, col_idx: usize, delta_px: f32, total_width: f32) {
        let minimized = self.minimized_columns();
        apply_separator_drag(
            &mut self.column_weights,
            &mut self.custom_weights,
            &minimized,
            col_idx,
            delta_px,
            total_width,
        );
    }

    /// Column and row index of a pane in this tab, in traversal order.
    fn position_of(&self, id: PaneId) -> Option<(usize, usize)> {
        self.columns.iter().enumerate().find_map(|(c, col)| col.pane_index_of(id).map(|r| (c, r)))
    }

    /// Exchange the panes sitting at two positions, each keeping the height it
    /// had — the row weight travels with the pane, as it already does for a
    /// swap inside one column.
    fn swap_positions(&mut self, a: (usize, usize), b: (usize, usize)) {
        if a.0 == b.0 {
            let col = &mut self.columns[a.0];
            col.panes.swap(a.1, b.1);
            col.row_weights.swap(a.1, b.1);
            col.custom_row_weights.swap(a.1, b.1);
            return;
        }
        let (lo, hi) = if a.0 < b.0 { (a, b) } else { (b, a) };
        let (left, right) = self.columns.split_at_mut(hi.0);
        let (cl, cr) = (&mut left[lo.0], &mut right[0]);
        std::mem::swap(&mut cl.panes[lo.1], &mut cr.panes[hi.1]);
        std::mem::swap(&mut cl.row_weights[lo.1], &mut cr.row_weights[hi.1]);
        std::mem::swap(&mut cl.custom_row_weights[lo.1], &mut cr.custom_row_weights[hi.1]);
    }

    /// Move a pane one step in the tab's traversal order (columns left to
    /// right, rows top to bottom), swapping it with the pane it steps over.
    ///
    /// Minimized panes are steps like any other: this walks the order the pane
    /// switcher lists, so one press moves a row by exactly one line there. A
    /// swap never empties a column, so the layout keeps its shape — only the
    /// occupants change. Returns false at either end of the order.
    pub fn move_pane_in_order(&mut self, id: PaneId, forward: bool) -> bool {
        let (col, row) = match self.position_of(id) {
            Some(p) => p,
            None => return false,
        };
        let lens: Vec<usize> = self.columns.iter().map(|c| c.panes.len()).collect();
        let target = match step_in_order(&lens, (col, row), forward) {
            Some(t) => t,
            None => return false,
        };
        self.swap_positions((col, row), target);
        true
    }

    /// Exchange two panes of this tab in place, each landing where the other
    /// was — what Cmd+Up/Down does inside a subject whose members are not
    /// adjacent in the layout. False when either pane is not in this tab.
    pub fn swap_pane_positions(&mut self, a: PaneId, b: PaneId) -> bool {
        match (self.position_of(a), self.position_of(b)) {
            (Some(pa), Some(pb)) if pa != pb => {
                self.swap_positions(pa, pb);
                true
            }
            _ => false,
        }
    }

    /// Put the tab's panes in `order` (every pane id of the tab, each once),
    /// in traversal order. The layout keeps its shape: only the occupants of
    /// its places change, one swap at a time. False when `order` is not a
    /// permutation of the tab's panes; nothing moves then.
    pub fn reorder_panes(&mut self, order: &[PaneId]) -> bool {
        let mut current: Vec<_> = self.columns.iter().flat_map(|c| c.panes.iter().map(|p| p.id)).collect();
        let mut sorted_a = current.clone();
        let mut sorted_b = order.to_vec();
        sorted_a.sort_unstable();
        sorted_b.sort_unstable();
        if sorted_a != sorted_b {
            return false;
        }
        for (i, &want) in order.iter().enumerate() {
            if current[i] != want {
                let j = current.iter().position(|&id| id == want).unwrap();
                self.swap_pane_positions(current[i], want);
                current.swap(i, j);
            }
        }
        true
    }

    /// Every pane's id and subject, in traversal order — the order Cmd+P
    /// lists and `move_pane_in_order` walks.
    pub fn pane_subjects(&self) -> Vec<(PaneId, Option<String>)> {
        let mut out = Vec::new();
        self.for_each_pane(&mut |p| out.push((p.id, p.subject.clone())));
        out
    }

    /// Add to `subjects` every subject a pane names that the tab does not list
    /// yet: a session file edited by hand, or written by a build that lost the
    /// list, still shows every pane in its box.
    pub fn heal_subjects(&mut self) {
        let named: Vec<String> = self.pane_subjects().into_iter().filter_map(|(_, s)| s).collect();
        heal_subject_list(&mut self.subjects, named);
        self.heal_subject_colors();
        self.group_subjects();
    }

    /// Repair a fragmented subject after a layout change or restoring an
    /// older tab. Keep pane identities, focus, and the column/row structure.
    pub(crate) fn group_subjects(&mut self) -> bool {
        if !self.has_filed_panes() {
            return false;
        }
        let panes = self.columns.iter().flat_map(|c| &c.panes);
        let order = subject_order(panes.clone().map(|p| p.subject.as_deref()));
        if order.iter().copied().eq(0..order.len()) {
            return false;
        }
        let ids: Vec<_> = panes.map(|p| p.id).collect();
        let target: Vec<_> = order.into_iter().map(|i| ids[i]).collect();
        let moved = self.reorder_panes(&target);
        if moved {
            self.mark_all_dirty();
        }
        moved
    }

    /// Give a color to every subject that has none (a session saved before
    /// colors existed, a subject created by a path that only pushed its name),
    /// and forget the colors of names the tab no longer has.
    fn heal_subject_colors(&mut self) {
        let subjects = &self.subjects;
        self.subject_colors.retain(|name, _| subjects.contains(name));
        for name in self.subjects.clone() {
            if !self.subject_colors.contains_key(&name) {
                let color = pick_subject_color(self.subject_colors.values().copied(), random_seed());
                self.subject_colors.insert(name, color);
            }
        }
    }

    /// Add a subject to the tab, with its color. Returns false when the tab
    /// already has it.
    pub fn add_subject(&mut self, name: &str) -> bool {
        if self.subjects.iter().any(|s| s == name) {
            return false;
        }
        self.subjects.push(name.to_string());
        self.heal_subject_colors();
        true
    }

    /// Whether any pane of the tab is filed under a subject: the tab then
    /// gives up one row, under the tab bar, to the subject strip.
    pub fn has_filed_panes(&self) -> bool {
        self.columns.iter().any(|c| c.panes.iter().any(|p| p.subject.is_some()))
    }

    /// Give a subject a color chosen by hand (an index into `TAB_COLORS`).
    /// False when the tab has no such subject.
    pub fn set_subject_color(&mut self, name: &str, color: usize) -> bool {
        if !self.subjects.iter().any(|s| s == name) {
            return false;
        }
        self.subject_colors.insert(name.to_string(), color % crate::tab_colors::TAB_COLORS.len());
        true
    }

    /// Move a subject to the next color of the palette (Cmd+P's `c` on its
    /// header). Returns the new color.
    pub fn cycle_subject_color(&mut self, name: &str) -> Option<usize> {
        let next = (self.subject_color(name)? + 1) % crate::tab_colors::TAB_COLORS.len();
        self.set_subject_color(name, next);
        Some(next)
    }

    /// Draw a new random color for a subject, never the one it has, among the
    /// colors the tab's other subjects use least (the strip menu's "Draw
    /// another color"). Returns the new color.
    pub fn redraw_subject_color(&mut self, name: &str) -> Option<usize> {
        let current = self.subject_color(name)?;
        let others: Vec<usize> = self.subject_colors.iter().filter(|(n, _)| n.as_str() != name).map(|(_, c)| *c).collect();
        let color = pick_subject_color_except(others, Some(current), random_seed());
        self.set_subject_color(name, color);
        Some(color)
    }

    /// One entry per column for the subject strip, left to right: its x and
    /// width in `vp`, the subject of its first filed pane (top first) with
    /// that subject's color, and whether it holds `focused`. What the strip
    /// draws (`subject_strip_segments`) and what a right-click on it hits.
    pub fn subject_strip_columns(
        &self,
        vp: PaneViewport,
        focused: PaneId,
    ) -> Vec<(f32, f32, Option<(String, Option<usize>)>, bool)> {
        let mut columns: Vec<(f32, f32, Option<(String, Option<usize>)>, bool)> = Vec::new();
        self.for_each_pane_with_viewport(vp, &mut |pane, pvp| {
            let subject = pane.subject.as_ref().map(|n| (n.clone(), self.subject_color(n)));
            let is_focused = pane.id == focused;
            match columns.last_mut() {
                Some(col) if col.0 == pvp.x => {
                    if col.2.is_none() {
                        col.2 = subject;
                    }
                    col.3 |= is_focused;
                }
                _ => columns.push((pvp.x, pvp.width, subject, is_focused)),
            }
        });
        columns
    }

    /// The color of a subject of this tab, an index into `TAB_COLORS`.
    pub fn subject_color(&self, name: &str) -> Option<usize> {
        self.subject_colors.get(name).copied()
    }

    /// Rename a subject, its members following. A name the tab already has
    /// merges the two: the renamed subject's panes join the other one, which
    /// keeps its place in the list.
    pub fn rename_subject(&mut self, old: &str, new: &str) {
        if old == new {
            return;
        }
        // The color follows the name; merged into another subject, it is
        // that subject's color that stays.
        let color = self.subject_colors.remove(old);
        if self.subjects.iter().any(|s| s == new) {
            self.subjects.retain(|s| s != old);
        } else if let Some(s) = self.subjects.iter_mut().find(|s| *s == old) {
            *s = new.to_string();
            if let Some(color) = color {
                self.subject_colors.insert(new.to_string(), color);
            }
        }
        for col in &mut self.columns {
            for p in &mut col.panes {
                if p.subject.as_deref() == Some(old) {
                    p.subject = Some(new.to_string());
                }
            }
        }
    }

    /// Delete a subject. Its panes stay open where they are, out of any box.
    /// Returns how many panes it held.
    pub fn delete_subject(&mut self, name: &str) -> usize {
        self.subjects.retain(|s| s != name);
        self.subject_colors.remove(name);
        let mut freed = 0;
        for col in &mut self.columns {
            for p in &mut col.panes {
                if p.subject.as_deref() == Some(name) {
                    p.subject = None;
                    freed += 1;
                }
            }
        }
        freed
    }

    /// Columns joined across a subject boundary travel together when
    /// swapped with an outside column. Otherwise swapping the last member
    /// with its neighbour and regrouping would immediately undo the swap.
    fn column_block(&self, index: usize) -> std::ops::Range<usize> {
        let joined = |left: usize| {
            let subject = &self.columns[left].last_pane().subject;
            subject.is_some() && subject == &self.columns[left + 1].first_pane().subject
        };
        let mut start = index;
        let mut end = index + 1;
        while start > 0 && joined(start - 1) {
            start -= 1;
        }
        while end < self.columns.len() && joined(end - 1) {
            end += 1;
        }
        start..end
    }

    fn swap_column_blocks(&mut self, a: usize, b: usize) {
        let left = self.column_block(a.min(b));
        let right = self.column_block(a.max(b));
        if left == right || (left.len() == 1 && right.len() == 1) {
            self.columns.swap(a, b);
            self.column_weights.swap(a, b);
            self.custom_weights.swap(a, b);
            return;
        }
        // L M R → M L R → R M L. Keep the weights attached to the columns.
        fn exchange<T>(items: &mut [T], l: &std::ops::Range<usize>, r: &std::ops::Range<usize>) {
            items[l.start..r.start].rotate_left(l.len());
            items[l.start..r.end].rotate_right(r.len());
        }
        exchange(&mut self.columns, &left, &right);
        exchange(&mut self.column_weights, &left, &right);
        exchange(&mut self.custom_weights, &left, &right);
    }

    /// Swap the focused pane with its neighbor. For Left/Right, swap entire columns.
    pub fn swap_panes(&mut self, id1: PaneId, id2: PaneId, dir: NavDirection) -> bool {
        if id1 == id2 { return false; }
        let swapped = match dir {
            NavDirection::Left | NavDirection::Right => {
                // Swap entire columns
                let idx1 = match self.column_index_of(id1) { Some(i) => i, None => return false };
                let idx2 = match self.column_index_of(id2) { Some(i) => i, None => return false };
                if idx1 == idx2 {
                    // Same column: swap within VSplit
                    self.columns[idx1].swap_panes(id1, id2)
                } else {
                    self.swap_column_blocks(idx1, idx2);
                    true
                }
            }
            NavDirection::Up | NavDirection::Down => {
                // Swap within column's VSplit
                let idx = match self.column_index_of(id1) { Some(i) => i, None => return false };
                self.columns[idx].swap_panes(id1, id2)
            }
        };
        if swapped {
            self.group_subjects();
        }
        swapped
    }

    /// Reparent pane: move to adjacent column (Left/Right) or swap within column (Up/Down).
    pub fn reparent_pane(&mut self, focused_id: PaneId, dir: NavDirection) -> bool {
        let moved = match dir {
            NavDirection::Left | NavDirection::Right => {
                // Reparent across columns: move pane to adjacent column
                let col_idx = match self.column_index_of(focused_id) { Some(i) => i, None => return false };
                let target_idx = match dir {
                    NavDirection::Left if col_idx > 0 => col_idx - 1,
                    NavDirection::Right if col_idx + 1 < self.columns.len() => col_idx + 1,
                    _ => return false,
                };

                let is_sole_pane = self.columns[col_idx].panes.len() == 1;

                if is_sole_pane {
                    // Single pane column — remove column and append pane to target
                    let col = self.columns.remove(col_idx);
                    let _weight = self.column_weights.remove(col_idx);
                    self.custom_weights.remove(col_idx);
                    let adj_target = if target_idx > col_idx { target_idx - 1 } else { target_idx };
                    // Move the pane into the target column
                    let pane = col.panes.into_iter().next().unwrap();
                    self.columns[adj_target].append_pane(pane);
                } else {
                    // Extract pane from multi-pane column
                    if let Some(pane) = self.columns[col_idx].extract_pane(focused_id) {
                        // Add extracted pane to target column at bottom
                        self.columns[target_idx].append_pane(pane);
                    } else {
                        return false;
                    }
                }
                true
            }
            NavDirection::Up | NavDirection::Down => {
                // Reparent within column
                if let Some(col_idx) = self.column_index_of(focused_id) {
                    self.columns[col_idx].reparent_pane(focused_id, dir)
                } else {
                    false
                }
            }
        };
        if moved {
            self.group_subjects();
        }
        moved
    }

    /// Equalize: reset all column weights to 1.0 and all VSplit ratios proportionally (by leaf count).
    pub fn equalize(&mut self) {
        for w in &mut self.column_weights {
            *w = 1.0;
        }
        for cw in &mut self.custom_weights {
            *cw = false;
        }
        for col in &mut self.columns {
            col.equalize();
        }
    }

    /// Check if this tab has only a single pane.
    pub fn is_single_pane(&self) -> bool {
        self.columns.len() == 1 && self.columns[0].panes.len() == 1
    }
}

/// A terminal pane as a window lays it out: its [`Surface`] (PTY, terminal
/// state, agent session, waiting flag) plus what only the window cares about.
/// Derefs to the surface, so `pane.terminal`, `pane.is_awaiting()`… read
/// through.
pub struct Pane {
    pub surface: Surface,
    /// Custom pane title set by user (overrides OSC title). Sticky, so it sits
    /// below the name of the agent session running here — see
    /// `derive_display_title`.
    pub custom_title: Option<String>,
    /// Whether this pane is minimized (collapsed to a thin bar).
    pub minimized: bool,
    /// The subject of its tab this pane is filed under in Cmd+P, by name (one
    /// of `Tab::subjects`). Filed by hand; a pane that leaves its tab loses it.
    pub subject: Option<String>,
    /// Whether the idle agent session in this pane has been looked at since it
    /// last did anything. Backs Cmd+J's third tier (see `is_idle_agent_unseen`):
    /// an open session nobody is using is a candidate exactly once, then drops
    /// out until it works again — the same drain rule as the waiting flag.
    idle_agent_seen: Cell<bool>,
    /// When the eye last landed on this pane, as a global visit sequence number
    /// (0 = never looked at since Kova started). This — not the pane id — is
    /// what orders every Cmd+J walk: the least recently seen pane comes first,
    /// so a tour visits all of them before handing any of them back.
    last_seen: Cell<u64>,
    /// A native UI view docked in this pane (`docs/pane-ui-spec.md` § 3.1):
    /// the terminal gives it part of its rectangle.
    pub dock: Cell<Option<Dock>>,
    /// The view this pane shows (docked, or the whole pane for a UI pane).
    /// Saved with the pane record: it is the only copy.
    pub ui_view: std::cell::RefCell<Option<crate::pane_ui::View>>,
    /// Stamp of the view last set (`set_ui_view`), from a process-wide
    /// counter: the docked view rebuilds its cards when it moves, where it
    /// used to serialize every card to JSON on every tick to find out.
    pub ui_view_version: Cell<u64>,
    /// A UI pane (§ 3.2): no terminal, the view takes the whole rectangle.
    pub ui_pane: Cell<bool>,
    /// Stable identity across relaunches (pane ids change): links a UI pane
    /// to the pane that opened it. Given at the first save without one.
    pub uid: std::cell::RefCell<String>,
    /// When the pane was created, in Unix seconds. Saved with the session, so
    /// a restored pane keeps its first date and the newest-first list in Cmd+P
    /// (`r`) is not reshuffled by a relaunch, which renumbers the panes.
    pub created_at: Cell<u64>,
}

/// Which edge of its pane a docked UI view takes.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DockSide {
    Bottom,
    Right,
}

/// A docked view's place: its edge, and the share of the pane it asks for
/// (of the height for `Bottom`, of the width for `Right`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Dock {
    pub side: DockSide,
    pub size: f32,
}

/// What docking must respect, in pixels: the terminal keeps at least
/// `min_terminal` (20 columns × 6 rows, padding and status bar included); the
/// view needs `min_view` to be drawn, else it collapses to a `bar` high strip.
/// All zero before the window measured its cells: nothing is kept then.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DockGeometry {
    pub min_terminal: (f32, f32),
    pub min_view: f32,
    pub bar: f32,
}

/// A pane split between its terminal and its docked view.
#[derive(Clone, Copy)]
pub struct DockSplit {
    pub terminal: PaneViewport,
    pub view: PaneViewport,
    /// Not enough room left for the view: it shows as a one-line bar.
    pub collapsed: bool,
}

/// Split `full` between the terminal and a docked view. The view gets
/// `dock.size` of the pane, clamped so the terminal keeps `min_terminal`;
/// when less than `min_view` would remain, the view collapses to a bar of
/// `bar` pixels and the terminal keeps the rest.
pub fn split_dock(full: PaneViewport, dock: Dock, g: DockGeometry) -> DockSplit {
    let (total, keep) = match dock.side {
        DockSide::Bottom => (full.height, g.min_terminal.1),
        DockSide::Right => (full.width, g.min_terminal.0),
    };
    let room = (total - keep).max(0.0);
    let (view, collapsed) = if room < g.min_view {
        (g.bar.min(total), true)
    } else {
        ((total * dock.size.clamp(0.0, 1.0)).min(room).round(), false)
    };
    let view = view.max(0.0);
    let split = match dock.side {
        DockSide::Bottom => {
            let term_h = total - view;
            (
                PaneViewport { x: full.x, y: full.y, width: full.width, height: term_h },
                PaneViewport { x: full.x, y: full.y + term_h, width: full.width, height: view },
            )
        }
        DockSide::Right => {
            let term_w = total - view;
            (
                PaneViewport { x: full.x, y: full.y, width: term_w, height: full.height },
                PaneViewport { x: full.x + term_w, y: full.y, width: view, height: full.height },
            )
        }
    };
    DockSplit { terminal: split.0, view: split.1, collapsed }
}

/// The share of `full` a docked view gets when the user drags the edge
/// between it and the terminal to `pos` (pixels: y for `Bottom`, x for
/// `Right`). The view keeps at least `min_view`, the terminal `min_terminal`.
pub fn dragged_dock_size(full: PaneViewport, side: DockSide, pos: f32, g: DockGeometry) -> f32 {
    let (start, total, keep) = match side {
        DockSide::Bottom => (full.y, full.height, g.min_terminal.1),
        DockSide::Right => (full.x, full.width, g.min_terminal.0),
    };
    if total <= 0.0 {
        return 0.4;
    }
    let least = g.min_view.min(total);
    let most = (total - keep).max(least);
    let view = (start + total - pos).clamp(least, most);
    view / total
}

/// Give a UI pane `size` of the room its opener had: `weights[opener]` is
/// split between the two, the other entries keep theirs.
fn share_with_ui(weights: &mut [f32], opener: usize, ui: usize, size: f32) {
    if opener >= weights.len() || ui >= weights.len() || opener == ui {
        return;
    }
    let size = size.clamp(0.05, 0.95);
    let room = weights[opener];
    weights[ui] = room * size;
    weights[opener] = room * (1.0 - size);
}

impl std::ops::Deref for Pane {
    type Target = Surface;

    fn deref(&self) -> &Surface {
        &self.surface
    }
}

impl Pane {
    /// Replace the view this pane shows, stamping it with a new version
    /// (`ui_view_version`). Every change of its cards goes through here.
    pub fn set_ui_view(&self, view: Option<crate::pane_ui::View>) {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        *self.ui_view.borrow_mut() = view;
        self.ui_view_version.set(NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    }

    pub fn spawn(cols: u16, rows: u16, config: &Config, working_dir: Option<&str>) -> Result<Self, Box<dyn std::error::Error>> {
        // A directory deleted since (a removed git worktree) must not cost the
        // pane: a restored tab is dropped whole when one of its panes fails.
        let dir = working_dir.and_then(nearest_dir);
        if let (Some(asked), Some(dir)) = (working_dir, dir.as_deref()) {
            if asked != dir {
                log::warn!("Pane: {} no longer exists, opening in {}", asked, dir);
            }
        }
        Ok(Self::new(Surface::spawn(cols, rows, config, dir.as_deref())?))
    }

    /// Create a lightweight placeholder pane with a dummy PTY (no shell process).
    /// Used for deferred tab restore — avoids spawning a shell that would
    /// compete with the active tab's shells for zshrc loading time.
    pub fn placeholder(cols: u16, rows: u16, config: &Config) -> Result<Self, Box<dyn std::error::Error>> {
        Ok(Self::new(Surface::placeholder(cols, rows, config)?))
    }

    /// Test-only: a pane without a shell whose PTY input is readable on the
    /// returned fd (see [`Pty::capture`](crate::terminal::pty::Pty::capture)).
    #[cfg(test)]
    pub fn capture(cols: u16, rows: u16) -> (Self, std::os::fd::OwnedFd) {
        let (surface, reader) = Surface::capture(cols, rows);
        (Self::new(surface), reader)
    }

    /// A visible pane around `surface`, never looked at yet.
    fn new(surface: Surface) -> Self {
        Pane {
            surface,
            custom_title: None,
            minimized: false,
            subject: None,
            idle_agent_seen: Cell::new(false),
            last_seen: Cell::new(0),
            dock: Cell::new(None),
            ui_view: std::cell::RefCell::new(None),
            ui_view_version: Cell::new(0),
            ui_pane: Cell::new(false),
            uid: std::cell::RefCell::new(String::new()),
            created_at: Cell::new(crate::ask::now_secs()),
        }
    }

    /// The part of `full` its terminal gets: all of it, unless a UI view is docked.
    pub fn terminal_viewport(&self, full: PaneViewport, geometry: DockGeometry) -> PaneViewport {
        self.dock_split(full, geometry).map_or(full, |s| s.terminal)
    }

    /// How this pane's rectangle is shared with its view, if it shows one: a
    /// UI pane gives it all (an empty terminal rectangle at its corner).
    pub fn dock_split(&self, full: PaneViewport, geometry: DockGeometry) -> Option<DockSplit> {
        if self.minimized {
            return None;
        }
        if self.ui_pane.get() {
            let terminal = PaneViewport { x: full.x, y: full.y, width: 0.0, height: 0.0 };
            return Some(DockSplit { terminal, view: full, collapsed: false });
        }
        self.dock.get().map(|dock| split_dock(full, dock, geometry))
    }

    /// The stable id of this pane, created on first use.
    pub fn ensure_uid(&self) -> String {
        let mut uid = self.uid.borrow_mut();
        if uid.is_empty() {
            *uid = crate::ask::new_question_id();
        }
        uid.clone()
    }

    /// Display title for this pane: agent session name > custom title > OSC
    /// title > foreground process > CWD basename > fallback.
    pub fn display_title(&self, fallback: &str) -> String {
        self.surface.display_title(self.custom_title.as_deref(), fallback)
    }

    /// The surface's throttled probe pass ([`Surface::check_running`]), plus
    /// the Cmd+J bookkeeping it feeds. `Tab::check_running` calls this on
    /// every pane.
    pub fn check_running(&self, refresh_fg: bool) -> RunningState {
        let state = self.surface.check_running(refresh_fg);
        // Cmd+J's idle-Claude tier re-arms as soon as the pane stops
        // being a session sitting still: one that went back to work, or
        // whose Claude is gone, is a new state — a "already looked at"
        // flag kept from before would hide it for good. An exited shell
        // has just dropped its session, so it always re-arms.
        if (state.exited || refresh_fg) && (!self.has_agent_session() || self.is_working()) {
            self.rearm_idle_agent();
        }
        state
    }

    /// The same, minus the sessions already looked at since they fell idle —
    /// Cmd+J's draining third tier. The flag is set when the pane gets focus and
    /// re-armed in `check_running` as soon as the session works again or
    /// goes away, so a walk that covered everything hands straight over to the
    /// non-draining loop.
    pub fn is_idle_agent_unseen(&self) -> bool {
        !self.idle_agent_seen.get() && self.is_idle_agent()
    }

    /// Record that the idle Claude session here has been looked at (called by the
    /// frame loop on the focused pane, alongside `mark_awaiting_seen`).
    pub fn mark_idle_agent_seen(&self) {
        self.idle_agent_seen.set(true);
    }

    /// Stamp the pane as just looked at, with a number no other pane will get
    /// again. Called by the frame loop on the focused pane of the key window,
    /// alongside `mark_awaiting_seen`.
    pub fn mark_seen_now(&self) {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        self.last_seen.set(SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
    }

    /// Visit stamp of this pane: 0 for a pane the eye has never landed on, and
    /// otherwise the higher the more recently it was looked at. What Cmd+J
    /// sorts its candidates by.
    pub fn last_seen(&self) -> u64 {
        self.last_seen.get()
    }

    /// Put this pane back in the idle-Claude tier next time it falls idle.
    pub fn rearm_idle_agent(&self) {
        self.idle_agent_seen.set(false);
    }
}

// (split_sizes removed — replaced by Column::row_heights)

/// A column: flat list of panes stacked vertically with proportional weights.
pub struct Column {
    pub panes: Vec<Pane>,
    pub row_weights: Vec<f32>,
    pub custom_row_weights: Vec<bool>,
}

impl Column {
    /// Create a column with a single pane.
    pub fn new(pane: Pane) -> Self {
        Column { panes: vec![pane], row_weights: vec![1.0], custom_row_weights: vec![false] }
    }

    /// Returns true if all panes in this column are minimized.
    pub fn is_fully_minimized(&self) -> bool {
        self.panes.iter().all(|p| p.minimized)
    }

    pub fn pane(&self, id: PaneId) -> Option<&Pane> {
        self.panes.iter().find(|p| p.id == id)
    }

    pub fn pane_mut(&mut self, id: PaneId) -> Option<&mut Pane> {
        self.panes.iter_mut().find(|p| p.id == id)
    }

    pub fn first_pane(&self) -> &Pane {
        self.panes.first().unwrap()
    }

    pub fn last_pane(&self) -> &Pane {
        self.panes.last().unwrap()
    }

    pub fn for_each_pane<F: FnMut(&Pane)>(&self, f: &mut F) {
        for p in &self.panes { f(p); }
    }

    pub fn contains(&self, id: PaneId) -> bool {
        self.panes.iter().any(|p| p.id == id)
    }

    /// Find the index of a pane by id.
    pub fn pane_index_of(&self, id: PaneId) -> Option<usize> {
        self.panes.iter().position(|p| p.id == id)
    }

    /// Compute pixel heights for each pane from row_weights. Minimized panes
    /// get zero height (no layout footprint).
    /// When cell_h > 0, snap non-minimized heights to multiples of cell_h so that
    /// pane y-offsets always land on cell boundaries (prevents prompt drift during resize).
    /// Per-pane "takes no layout space" flags, in row order.
    fn minimized_rows(&self) -> Vec<bool> {
        self.panes.iter().map(|p| p.minimized).collect()
    }

    pub fn row_heights(&self, total_height: f32, cell_h: f32) -> Vec<f32> {
        let n = self.panes.len();
        let minimized = self.minimized_rows();
        let mut heights = distribute_visible(&self.row_weights, &minimized, total_height);
        // Snap non-minimized heights to multiples of cell_h
        if cell_h > 0.0 {
            let mut snapped_total = 0.0f32;
            let mut last_non_min = None;
            for i in 0..n {
                if !minimized[i] {
                    heights[i] = (heights[i] / cell_h).floor() * cell_h;
                    snapped_total += heights[i];
                    last_non_min = Some(i);
                }
            }
            // Give remaining pixels to the last non-minimized pane
            if let Some(last) = last_non_min {
                let leftover = total_height - snapped_total;
                if leftover > 0.0 {
                    heights[last] += leftover;
                }
            }
        }
        heights
    }

    pub fn for_each_pane_with_viewport<F: FnMut(&Pane, PaneViewport)>(&self, vp: PaneViewport, cell_h: f32, f: &mut F) {
        let heights = self.row_heights(vp.height, cell_h);
        let mut y = vp.y;
        for (i, pane) in self.panes.iter().enumerate() {
            f(pane, PaneViewport { x: vp.x, y, width: vp.width, height: heights[i] });
            y += heights[i];
        }
    }

    pub fn viewport_for_pane(&self, id: PaneId, vp: PaneViewport, cell_h: f32) -> Option<PaneViewport> {
        let heights = self.row_heights(vp.height, cell_h);
        let mut y = vp.y;
        for (i, pane) in self.panes.iter().enumerate() {
            if pane.id == id {
                return Some(PaneViewport { x: vp.x, y, width: vp.width, height: heights[i] });
            }
            y += heights[i];
        }
        None
    }

    pub fn hit_test(&self, x: f32, y: f32, vp: PaneViewport, cell_h: f32) -> Option<(&Pane, PaneViewport)> {
        if x < vp.x || x >= vp.x + vp.width || y < vp.y || y >= vp.y + vp.height {
            return None;
        }
        let heights = self.row_heights(vp.height, cell_h);
        let mut cur_y = vp.y;
        for (i, pane) in self.panes.iter().enumerate() {
            let pane_vp = PaneViewport { x: vp.x, y: cur_y, width: vp.width, height: heights[i] };
            if y >= cur_y && y < cur_y + heights[i] {
                return Some((pane, pane_vp));
            }
            cur_y += heights[i];
        }
        // Fallback: last visible pane (minimized panes are zero-height and unhittable)
        self.panes
            .iter()
            .enumerate()
            .rev()
            .find(|(_, p)| !p.minimized)
            .map(|(i, p)| {
                let last_y = vp.y + vp.height - heights[i];
                (p, PaneViewport { x: vp.x, y: last_y, width: vp.width, height: heights[i] })
            })
    }

    pub fn collect_separators(&self, vp: PaneViewport, cell_h: f32, out: &mut Vec<(f32, f32, f32, f32)>) {
        let heights = self.row_heights(vp.height, cell_h);
        // Minimized panes are zero-height: one separator per boundary between
        // two panes actually on screen.
        for (top, _) in adjacent_visible_pairs(&self.minimized_rows()) {
            let y = vp.y + heights[..=top].iter().sum::<f32>();
            out.push((vp.x, y, vp.x + vp.width, y));
        }
    }

    pub fn collect_separator_info(&self, col_index: usize, vp: PaneViewport, cell_h: f32, out: &mut Vec<SeparatorInfo>) {
        let heights = self.row_heights(vp.height, cell_h);
        for (top, _) in adjacent_visible_pairs(&self.minimized_rows()) {
            let y = vp.y + heights[..=top].iter().sum::<f32>();
            out.push(SeparatorInfo {
                pos: y,
                cross_start: vp.x,
                cross_end: vp.x + vp.width,
                is_column_sep: false,
                parent_dim: vp.height,
                column_sep_index: None,
                col_index,
                row_sep_index: Some(top),
            });
        }
    }

    /// Insert a new pane after the pane with target_id.
    pub fn insert_pane_after(&mut self, target_id: PaneId, new_pane: Pane) {
        let idx = self.pane_index_of(target_id).unwrap_or(self.panes.len() - 1);
        let avg = new_entry_weight(&self.row_weights, &self.minimized_rows());
        self.panes.insert(idx + 1, new_pane);
        self.row_weights.insert(idx + 1, avg);
        self.custom_row_weights.insert(idx + 1, false);
    }

    /// Append a new pane at the bottom.
    pub fn append_pane(&mut self, new_pane: Pane) {
        let avg = new_entry_weight(&self.row_weights, &self.minimized_rows());
        self.panes.push(new_pane);
        self.row_weights.push(avg);
        self.custom_row_weights.push(false);
    }

    /// Remove a pane by id. Returns true if the column still has panes.
    pub fn remove_pane(&mut self, id: PaneId) -> bool {
        if let Some(idx) = self.pane_index_of(id) {
            self.panes.remove(idx);
            let removed_weight = self.row_weights.remove(idx);
            self.custom_row_weights.remove(idx);
            if !self.panes.is_empty() {
                let sum: f32 = self.row_weights.iter().sum();
                if sum > 0.0 {
                    let scale = (sum + removed_weight) / sum;
                    for w in &mut self.row_weights { *w *= scale; }
                }
            }
            !self.panes.is_empty()
        } else {
            true
        }
    }

    /// Extract a pane by id, returning it. Returns None if not found or sole pane.
    pub fn extract_pane(&mut self, id: PaneId) -> Option<Pane> {
        let idx = self.pane_index_of(id)?;
        if self.panes.len() < 2 { return None; }
        let pane = self.panes.remove(idx);
        let removed_weight = self.row_weights.remove(idx);
        self.custom_row_weights.remove(idx);
        let sum: f32 = self.row_weights.iter().sum();
        if sum > 0.0 {
            let scale = (sum + removed_weight) / sum;
            for w in &mut self.row_weights { *w *= scale; }
        }
        Some(pane)
    }

    pub fn equalize(&mut self) {
        for w in &mut self.row_weights { *w = 1.0; }
        for cw in &mut self.custom_row_weights { *cw = false; }
    }

    /// Adjust row weight by moving the controlled edge of the focused pane.
    /// Same logic as Tab::adjust_column_weight_directional but for the vertical axis.
    pub fn adjust_row_weight_directional(&mut self, id: PaneId, delta: f32) -> bool {
        let row_idx = match self.pane_index_of(id) {
            Some(i) => i,
            None => return false,
        };
        let minimized = self.minimized_rows();
        apply_directional_resize(
            &mut self.row_weights,
            &mut self.custom_row_weights,
            &minimized,
            row_idx,
            delta,
        )
    }

    /// Set row weights by dragging a row separator.
    /// `row_idx` is the index of the visible pane above the separator (the pane
    /// below is the next visible one, skipping minimized ones).
    pub fn set_row_weights_by_drag(&mut self, row_idx: usize, delta_px: f32, total_height: f32) {
        let minimized = self.minimized_rows();
        apply_separator_drag(
            &mut self.row_weights,
            &mut self.custom_row_weights,
            &minimized,
            row_idx,
            delta_px,
            total_height,
        );
    }

    /// Swap two panes within this column.
    pub fn swap_panes(&mut self, id1: PaneId, id2: PaneId) -> bool {
        if id1 == id2 { return false; }
        let idx1 = match self.pane_index_of(id1) { Some(i) => i, None => return false };
        let idx2 = match self.pane_index_of(id2) { Some(i) => i, None => return false };
        self.panes.swap(idx1, idx2);
        self.row_weights.swap(idx1, idx2);
        self.custom_row_weights.swap(idx1, idx2);
        true
    }

    /// Reparent pane within column (Up/Down swap with neighbor).
    pub fn reparent_pane(&mut self, focused_id: PaneId, dir: NavDirection) -> bool {
        let idx = match self.pane_index_of(focused_id) { Some(i) => i, None => return false };
        match dir {
            NavDirection::Down if idx + 1 < self.panes.len() => {
                self.panes.swap(idx, idx + 1);
                self.row_weights.swap(idx, idx + 1);
                self.custom_row_weights.swap(idx, idx + 1);
                true
            }
            NavDirection::Up if idx > 0 => {
                self.panes.swap(idx, idx - 1);
                self.row_weights.swap(idx, idx - 1);
                self.custom_row_weights.swap(idx, idx - 1);
                true
            }
            _ => false,
        }
    }

}

/// Where focus goes when the pane at (`col`, `row`) is hidden. `grid[c][r]`
/// is true when that pane is minimized (the hidden pane included). Order: the pane below in the same
/// column, then above; then the nearest column on the right, then on the
/// left, picking in that column the visible row closest to `row`.
fn nearest_visible_slot(grid: &[Vec<bool>], col: usize, row: usize) -> Option<(usize, usize)> {
    let closest_row = |rows: &[bool]| -> Option<usize> {
        (0..rows.len())
            .filter(|&r| !rows[r])
            .min_by_key(|&r| (r.abs_diff(row), r < row))
    };
    if let Some(r) = closest_row(&grid[col]) {
        return Some((col, r));
    }
    for d in 1..grid.len() {
        for c in [col.checked_add(d), col.checked_sub(d)].into_iter().flatten() {
            if let Some(r) = grid.get(c).and_then(|rows| closest_row(rows)) {
                return Some((c, r));
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::nearest_visible_slot;
    use super::{adjacent_visible_pairs, geometry_ratio, pinned_virtual_width, apply_directional_resize, apply_separator_drag, clamp_weights_to_max, distribute_visible, grow_virtual_for_restored_column, max_visible_fraction, new_entry_weight, reweight_for_edge_grow, reweight_for_scrolled_split, shrink_virtual_for_hidden_column};

    #[test]
    fn hiding_a_pane_focuses_its_right_neighbor_not_the_first_pane() {
        // Columns [A, B(hidden), C]: focus goes to C, not A.
        let grid = vec![vec![false], vec![true], vec![false]];
        assert_eq!(nearest_visible_slot(&grid, 1, 0), Some((2, 0)));
    }

    #[test]
    fn hiding_the_rightmost_pane_focuses_its_left_neighbor() {
        let grid = vec![vec![false], vec![false], vec![true]];
        assert_eq!(nearest_visible_slot(&grid, 2, 0), Some((1, 0)));
    }

    #[test]
    fn hiding_a_pane_skips_already_hidden_neighbors() {
        // [A, B(hidden), C(hidden), D(just hidden)] → B and C skipped, A.
        let grid = vec![vec![false], vec![true], vec![true], vec![true]];
        assert_eq!(nearest_visible_slot(&grid, 3, 0), Some((0, 0)));
    }

    #[test]
    fn hiding_a_pane_prefers_its_own_column_below_then_above() {
        let grid = vec![vec![false], vec![false, true, false]];
        assert_eq!(nearest_visible_slot(&grid, 1, 1), Some((1, 2)));
        let grid = vec![vec![false], vec![false, true]];
        assert_eq!(nearest_visible_slot(&grid, 1, 1), Some((1, 0)));
    }

    #[test]
    fn hiding_a_pane_lands_on_the_closest_row_of_the_next_column() {
        // Hidden pane at row 2 of col 0; col 1 has rows 0..3 → row 2.
        let grid = vec![vec![true, true, true], vec![false, false, false, false]];
        assert_eq!(nearest_visible_slot(&grid, 0, 2), Some((1, 2)));
    }

    // ------------------------------------------------------------------
    // Minimized entries must not pollute the layout of the visible ones.
    //
    // A minimized column keeps its weight so it can come back at its old
    // size, but it renders at zero width. Every one of these tests puts a
    // minimized entry next to visible ones and checks the visible ones are
    // laid out exactly as if it were not there.
    // ------------------------------------------------------------------

    /// Rendered sizes, minimized entries included (0.0 each).
    fn rendered(weights: &[f32], minimized: &[bool], total: f32) -> Vec<f32> {
        distribute_visible(weights, minimized, total)
    }

    #[test]
    fn split_while_scrolling_keeps_the_visible_widths_with_a_minimized_column() {
        // Columns [A, M(minimized)], A alone fills the 2000px virtual space.
        // Splitting A inserts N between them, born at A's width (2000px), and
        // the virtual space grows to hold both: A and N keep 2000px each.
        let mut weights = vec![1.0, 1.0, 1.0];
        let minimized = [false, false, true]; // [A, N, M]
        let new_virtual =
            reweight_for_scrolled_split(&mut weights, &minimized, 1, 2000.0, 2000.0).unwrap();
        assert!((new_virtual - 4000.0).abs() < 0.01, "virtual = {}", new_virtual);
        let px = rendered(&weights, &minimized, new_virtual);
        assert!((px[0] - 2000.0).abs() < 1.0, "A = {}px, expected 2000", px[0]);
        assert!((px[1] - 2000.0).abs() < 1.0, "N = {}px, expected 2000", px[1]);
    }

    #[test]
    fn a_new_column_is_born_the_size_of_the_visible_ones() {
        // One wide visible column (weight 3) and two minimized leftovers.
        // The new column should share the space with the visible one: 50/50.
        let weights = [3.0, 0.5, 0.5];
        let minimized = [false, true, true];
        let w = new_entry_weight(&weights, &minimized);
        let after = [3.0, w, 0.5, 0.5];
        let after_min = [false, false, true, true];
        let px = rendered(&after, &after_min, 1000.0);
        assert!((px[0] - 500.0).abs() < 1.0, "old = {}px, expected 500", px[0]);
        assert!((px[1] - 500.0).abs() < 1.0, "new = {}px, expected 500", px[1]);
    }

    #[test]
    fn dragging_a_separator_follows_the_cursor_with_a_minimized_column() {
        // Two visible columns at 500px each, plus a minimized one holding
        // weight 2. Dragging the separator 100px right must move it 100px.
        let mut weights = vec![1.0, 1.0, 2.0];
        let mut custom = vec![false, false, false];
        let minimized = [false, false, true];
        apply_separator_drag(&mut weights, &mut custom, &minimized, 0, 100.0, 1000.0);
        let px = rendered(&weights, &minimized, 1000.0);
        assert!((px[0] - 600.0).abs() < 1.0, "left = {}px, expected 600", px[0]);
        assert!((px[1] - 400.0).abs() < 1.0, "right = {}px, expected 400", px[1]);
    }

    #[test]
    fn the_widest_visible_column_is_measured_against_the_rendered_space() {
        // Visible weights 1 and 3 → the wide one takes 3/4 of the screen.
        // The minimized weight-4 column must not dilute that fraction.
        let frac = max_visible_fraction(&[1.0, 3.0, 4.0], &[false, false, true]);
        assert!((frac - 0.75).abs() < 0.001, "fraction = {}, expected 0.75", frac);
    }

    #[test]
    fn clamping_caps_the_width_actually_rendered() {
        // Same layout: the wide column renders at 750px of a 1000px space.
        // Capping at 600px must bring it to 600px on screen.
        let mut weights = vec![1.0, 3.0, 4.0];
        let minimized = [false, false, true];
        clamp_weights_to_max(&mut weights, &minimized, 1000.0, 600.0);
        let px = rendered(&weights, &minimized, 1000.0);
        assert!(px[1] <= 601.0, "wide column = {}px, expected ≤ 600", px[1]);
    }

    #[test]
    fn edge_grow_leaves_the_other_visible_column_alone() {
        // Two visible columns at 500px each in a 1000px space (plus a
        // minimized one). Growing the first to a 1200px total: it takes the
        // whole +200px, the second stays at 500px.
        let mut weights = vec![1.0, 1.0, 2.0];
        let minimized = [false, false, true];
        reweight_for_edge_grow(&mut weights, &minimized, 0, 1000.0, 1200.0);
        let px = rendered(&weights, &minimized, 1200.0);
        assert!((px[0] - 700.0).abs() < 1.0, "grown = {}px, expected 700", px[0]);
        assert!((px[1] - 500.0).abs() < 1.0, "other = {}px, expected 500", px[1]);
    }

    #[test]
    fn keyboard_resize_only_moves_weight_between_visible_columns() {
        // Growing the first column must take from the visible column next to
        // it, never from the minimized one hiding behind.
        let mut weights = vec![1.0, 1.0, 1.0];
        let mut custom = vec![false, false, false];
        let minimized = [false, false, true];
        let before_visible = weights[0] + weights[1];
        assert!(apply_directional_resize(&mut weights, &mut custom, &minimized, 0, 1.0));
        assert!((weights[2] - 1.0).abs() < 0.001, "minimized weight moved: {}", weights[2]);
        assert!(
            ((weights[0] + weights[1]) - before_visible).abs() < 0.001,
            "visible weight sum changed: {} → {}",
            before_visible,
            weights[0] + weights[1]
        );
        assert!(weights[0] > 1.0, "focused column did not grow: {}", weights[0]);
    }

    #[test]
    fn the_last_visible_column_resizes_from_its_left_edge() {
        // Column 1 is the last one on screen (column 2 is minimized), so it
        // controls its left edge: Right shrinks it.
        let mut weights = vec![1.0, 1.0, 1.0];
        let mut custom = vec![false, false, false];
        let minimized = [false, false, true];
        assert!(apply_directional_resize(&mut weights, &mut custom, &minimized, 1, 1.0));
        assert!(weights[1] < 1.0, "last visible column grew instead: {}", weights[1]);
        assert!(weights[0] > 1.0, "its left neighbour did not grow: {}", weights[0]);
    }

    #[test]
    fn a_minimized_column_does_not_swallow_the_separator_it_sits_on() {
        // [A, M(minimized), B] draws one separator, between A and B.
        assert_eq!(adjacent_visible_pairs(&[false, true, false]), vec![(0, 2)]);
        // Trailing and leading minimized entries add no separator.
        assert_eq!(adjacent_visible_pairs(&[false, false, true]), vec![(0, 1)]);
        assert_eq!(adjacent_visible_pairs(&[true, false]), vec![]);
    }

    #[test]
    fn shrink_virtual_gives_back_hidden_column_width() {
        // Scrolling at 2×screen, a half-screen column hides → virtual shrinks by it.
        assert!((shrink_virtual_for_hidden_column(2000.0, 500.0, 1000.0) - 1500.0).abs() < 0.01);
    }

    #[test]
    fn shrink_virtual_floors_at_screen_width() {
        // Shrinking to (or below) the screen clears the override entirely.
        assert_eq!(shrink_virtual_for_hidden_column(1200.0, 400.0, 1000.0), 0.0);
        assert_eq!(shrink_virtual_for_hidden_column(1200.0, 200.0, 1000.0), 0.0);
    }

    #[test]
    fn grow_virtual_adds_restored_column_share() {
        // 3 visible columns (weight 3) at 1500px, restoring a weight-1 column:
        // grows by 500px so the restored column gets its 1/4 share of 2000px.
        assert!((grow_virtual_for_restored_column(1.0, 3.0, 1500.0, 1000.0) - 2000.0).abs() < 0.01);
    }

    #[test]
    fn grow_virtual_inverts_shrink_with_unchanged_weights() {
        // Round trip: minimize a column then restore it → original virtual width.
        // Weights [1, 1, 2], virtual 2000px, screen 1000px; hide the weight-2
        // column (1000px wide), then restore it.
        let after_min = shrink_virtual_for_hidden_column(2000.0, 1000.0, 1000.0);
        assert!((after_min - 1000.0).abs() < 0.01 || after_min == 0.0);
        // Still-scrolling variant: weights [1, 1, 1, 1], virtual 2000px, hide
        // one 500px column (→ 1500px), restore it (w_col=1 vs w_others=3).
        let after_min = shrink_virtual_for_hidden_column(2000.0, 500.0, 1000.0);
        let restored = grow_virtual_for_restored_column(1.0, 3.0, after_min, 1000.0);
        assert!((restored - 2000.0).abs() < 0.01);
    }

    #[test]
    fn distribute_visible_gives_minimized_zero_space() {
        // One minimized entry: it gets 0, the others share the full total by weight.
        let w = distribute_visible(&[1.0, 1.0, 2.0], &[false, true, false], 900.0);
        assert_eq!(w[1], 0.0);
        assert!((w[0] - 300.0).abs() < 0.01);
        assert!((w[2] - 600.0).abs() < 0.01);
        // Total is fully used by visible entries.
        assert!((w.iter().sum::<f32>() - 900.0).abs() < 0.01);
    }

    #[test]
    fn distribute_visible_no_minimized_is_plain_weights() {
        let w = distribute_visible(&[1.0, 3.0], &[false, false], 800.0);
        assert!((w[0] - 200.0).abs() < 0.01);
        assert!((w[1] - 600.0).abs() < 0.01);
    }

    #[test]
    fn distribute_visible_zero_weights_split_evenly() {
        // Degenerate zero weights: visible entries share evenly, minimized stays 0.
        let w = distribute_visible(&[0.0, 0.0, 0.0], &[false, true, false], 600.0);
        assert_eq!(w[1], 0.0);
        assert!((w[0] - 300.0).abs() < 0.01);
        assert!((w[2] - 300.0).abs() < 0.01);
    }

    #[test]
    fn pinned_virtual_width_keeps_the_wide_screen_layout() {
        // Six panes filling a 2560pt display, moved to a 1728pt retina one at 2x:
        // without pinning the tab would fall back to 1728pt and every pane would
        // lose a third of its width. Pinned, it keeps 2560pt worth, in 2x pixels.
        assert_eq!(pinned_virtual_width(2560.0, 1728.0, 2.0), Some(5120.0));
    }

    #[test]
    fn pinned_virtual_width_is_silent_on_a_wider_screen() {
        // Moving to a display at least as wide: the screen-width fallback already
        // gives the panes their size back, nothing to record.
        assert_eq!(pinned_virtual_width(1728.0, 2560.0, 1.0), None);
        assert_eq!(pinned_virtual_width(1728.0, 1728.0, 2.0), None);
    }

    #[test]
    fn pinned_virtual_width_refuses_unusable_inputs() {
        assert_eq!(pinned_virtual_width(0.0, 1728.0, 2.0), None, "no width to keep");
        assert_eq!(pinned_virtual_width(2560.0, 0.0, 2.0), None, "unknown screen");
        assert_eq!(pinned_virtual_width(2560.0, 1728.0, 0.0), None, "unknown scale");
    }

    // Emulate Tab::column_widths for the no-minimized fast path.
    fn col_widths(weights: &[f32], total: f32) -> Vec<f32> {
        let sum: f32 = weights.iter().sum();
        weights.iter().map(|w| total * w / sum).collect()
    }

    #[test]
    fn scrolled_split_keeps_existing_pixel_widths() {
        // 3 columns at 900px each, scrolling (virtual 2700 > screen 1512).
        // A 4th column was just inserted at the end with the average weight;
        // it should be born at the focused pane's width (900), like a sibling.
        let old_virtual = 2700.0;
        let new_col_px = 900.0; // focused pane width
        let mut weights = vec![900.0, 900.0, 900.0, 900.0]; // last = just-inserted (avg)
        let minimized = [false; 4];
        let new_virtual = reweight_for_scrolled_split(&mut weights, &minimized, 3, old_virtual, new_col_px).unwrap();
        assert_eq!(new_virtual, 3600.0);
        let widths = col_widths(&weights, new_virtual);
        // All four columns end up at the same width, nothing shrunk.
        assert!((widths[0] - 900.0).abs() < 0.01);
        assert!((widths[1] - 900.0).abs() < 0.01);
        assert!((widths[2] - 900.0).abs() < 0.01);
        assert!((widths[3] - 900.0).abs() < 0.01);
    }

    #[test]
    fn scrolled_split_insert_in_middle_preserves_others() {
        // Unequal columns: 1200, 600, scrolling; insert a new column at idx 1.
        let old_virtual = 1800.0;
        let new_col_px = 600.0;
        let mut weights = vec![1200.0, 900.0, 600.0]; // idx 1 = just-inserted (avg of 1200+600)
        let minimized = [false; 3];
        let new_virtual = reweight_for_scrolled_split(&mut weights, &minimized, 1, old_virtual, new_col_px).unwrap();
        assert_eq!(new_virtual, 2400.0);
        let widths = col_widths(&weights, new_virtual);
        assert!((widths[0] - 1200.0).abs() < 0.01);
        assert!((widths[1] - 600.0).abs() < 0.01); // new column
        assert!((widths[2] - 600.0).abs() < 0.01);
    }

    #[test]
    fn scrolled_split_bad_index_is_noop() {
        let mut weights = vec![1.0, 1.0];
        assert!(reweight_for_scrolled_split(&mut weights, &[false, false], 5, 1000.0, 300.0).is_none());
        assert_eq!(weights, vec![1.0, 1.0]);
    }

    #[test]
    fn a_pane_whose_program_reports_working_is_counted_by_the_status_bar() {
        // The status bar's `✳N` counts `Pane::is_working()` per pane across the
        // window (window/tick.rs). Pi reports through OSC 7501 instead of
        // animating its title, so that record is what puts it in the count.
        let (pane, _fd) = super::Pane::capture(10, 2);
        assert!(!pane.is_working(), "a pane nobody says anything about is idle");
        pane.terminal.write().program_status = Some(crate::terminal::program_status::ProgramStatus {
            state: Some(crate::terminal::program_status::ProgramState::Working),
            app: Some("pi".into()),
            ..Default::default()
        });
        assert!(pane.is_working(), "the pane of a working Pi is busy");
    }

    #[test]
    fn a_foreground_probe_on_a_bare_shell_retracts_a_live_record_but_not_a_result() {
        use crate::terminal::program_status::{ProgramState, ProgramStatus};
        let (pane, _fd) = super::Pane::capture(10, 2);
        let report = |state| {
            pane.terminal.write().program_status =
                Some(ProgramStatus { state: Some(state), app: Some("pi".into()), ..Default::default() });
        };

        report(ProgramState::Working);
        pane.check_running(false);
        assert!(pane.is_working(), "no probe, no verdict on the program");
        assert!(!pane.check_running(true).fg_running);
        assert!(!pane.is_working(), "a Pi killed mid-run is not busy");

        report(ProgramState::Blocked);
        pane.check_running(true);
        assert_eq!(pane.terminal.read().program_status, None, "nor is it still blocked");

        report(ProgramState::Done);
        pane.check_running(true);
        assert!(pane.terminal.read().program_status.is_some(), "the result still waits for the eye");
    }

    #[test]
    fn a_bare_shell_gets_back_a_terminal_without_mouse_reporting() {
        // A program frozen by `kill -STOP` leaves mode 1003 on: every mouse
        // move then reached the zsh prompt as `35;67;1M`.
        let (pane, _fd) = super::Pane::capture(10, 2);
        {
            let mut t = pane.terminal.write();
            t.mouse_mode = 1003;
            t.sgr_mouse = true;
            t.focus_reporting = true;
            t.kitty_keyboard_flags.push(1);
        }
        pane.check_running(false);
        assert_eq!(pane.terminal.read().mouse_mode, 1003, "no probe, no reset");
        assert!(!pane.check_running(true).fg_running);
        let t = pane.terminal.read();
        assert_eq!(t.mouse_mode, 0);
        assert!(!t.sgr_mouse && !t.focus_reporting && t.kitty_keyboard_flags.is_empty());
    }

    #[test]
    fn background_shells_are_work_without_making_the_agent_busy() {
        let (pane, _fd) = super::Pane::capture(10, 2);
        assert!(!pane.has_background_work());
        pane.set_agent_session(Some(claude_session()));
        assert!(!pane.has_background_work(), "a Claude at rest with no shell");
        let mut session = claude_session();
        session.background_shells = true;
        pane.set_agent_session(Some(session));
        assert!(pane.has_background_work(), "closing this pane would kill the shells");
        assert!(!pane.is_working(), "Cmd+J still sees an agent free to answer");
    }

    fn claude_session() -> crate::agent_session::AgentSession {
        crate::agent_session::AgentSession {
            pid: None,
            agent: crate::agent_session::Agent::Claude,
            id: "claude-id".into(),
            name: None,
            peer_name: None,
            config_dir: None,
            background_shells: false,
        }
    }

    #[test]
    fn a_pane_remembers_its_last_claude_session_after_claude_exits() {
        use crate::agent_session::{Agent, AgentSession};
        let (pane, _fd) = super::Pane::capture(10, 2);
        assert_eq!(pane.last_claude_session_id(), None);
        pane.set_agent_session(Some(claude_session()));
        assert_eq!(pane.last_claude_session_id().as_deref(), Some("claude-id"));
        // `/exit`: the probe finds nothing, the id stays.
        pane.set_agent_session(None);
        assert_eq!(pane.claude_session_id(), None);
        assert_eq!(pane.last_claude_session_id().as_deref(), Some("claude-id"));
        // A Codex conversation is not a Claude one: the Claude id stays.
        pane.set_agent_session(Some(AgentSession {
            pid: None,
            agent: Agent::Codex,
            id: "codex-id".into(),
            name: None,
            peer_name: None,
            config_dir: None,
            background_shells: false,
        }));
        assert_eq!(pane.last_claude_session_id().as_deref(), Some("claude-id"));
        // The next Claude conversation replaces it.
        pane.set_agent_session(Some(AgentSession {
            pid: None,
            agent: Agent::Claude,
            id: "next-id".into(),
            name: None,
            peer_name: None,
            config_dir: None,
            background_shells: false,
        }));
        assert_eq!(pane.last_claude_session_id().as_deref(), Some("next-id"));
        // A dead shell keeps it too.
        pane.shell_exited.store(true, std::sync::atomic::Ordering::Relaxed);
        pane.check_running(false);
        assert_eq!(pane.last_claude_session_id().as_deref(), Some("next-id"));
    }

    #[test]
    fn a_pane_whose_shell_exited_forgets_its_program_and_rearms_cmd_j() {
        let (pane, _fd) = super::Pane::capture(10, 2);
        pane.agent_session.replace(Some(claude_session()));
        pane.set_awaiting();
        pane.mark_idle_agent_seen();
        pane.terminal.read().command_running.store(true, std::sync::atomic::Ordering::Relaxed);
        pane.shell_exited.store(true, std::sync::atomic::Ordering::Relaxed);

        // Even without a foreground re-probe, a dead shell drops everything.
        let state = pane.check_running(false);
        assert_eq!(state, super::RunningState { exited: true, command_running: false, fg_running: false });
        assert!(!pane.is_awaiting(), "a dead shell cannot be waiting");
        assert!(!pane.has_agent_session());
        assert_eq!(pane.fg_process(), None);
        // Re-armed: a session that comes back later is a candidate again.
        pane.agent_session.replace(Some(claude_session()));
        assert!(pane.is_idle_agent_unseen());
    }

    #[test]
    fn a_pass_without_a_foreground_probe_only_reads_the_osc_flag() {
        let (pane, _fd) = super::Pane::capture(10, 2);
        pane.agent_session.replace(Some(claude_session()));
        pane.set_awaiting();
        pane.mark_idle_agent_seen();

        assert_eq!(pane.check_running(false), super::RunningState::default());
        pane.terminal.read().command_running.store(true, std::sync::atomic::Ordering::Relaxed);
        let state = pane.check_running(false);
        assert!(state.command_running && !state.fg_running && !state.exited);
        // Nothing re-probed, so nothing reaped or re-armed.
        assert!(pane.is_awaiting());
        assert!(pane.has_agent_session());
        assert!(!pane.is_idle_agent_unseen(), "the Cmd+J read flag survives an unprobed pass");
    }

    #[test]
    fn every_view_set_on_a_pane_gets_a_new_version() {
        let (p, _f) = super::Pane::capture(10, 2);
        let doc = crate::decision_card::ViewDoc { version: 1, title: "t".into(), cards: Vec::new(), close_when_empty: false };
        let view = crate::pane_ui::View::new("v".into(), doc, crate::pane_ui::Placement::DockBottom, 0.4, crate::ask::Asker::default());
        let v0 = p.ui_view_version.get();
        p.set_ui_view(Some(view.clone()));
        let v1 = p.ui_view_version.get();
        assert_ne!(v1, v0);
        // Even the same view again: the docked list cannot tell, so it rebuilds.
        p.set_ui_view(Some(view));
        assert_ne!(p.ui_view_version.get(), v1);
        p.set_ui_view(None);
        assert!(p.ui_view.borrow().is_none());
    }

    #[test]
    fn a_tab_runs_when_any_live_pane_runs() {
        let (a, _fa) = super::Pane::capture(10, 2);
        let (b, _fb) = super::Pane::capture(10, 2);
        b.terminal.read().command_running.store(true, std::sync::atomic::Ordering::Relaxed);
        let mut tab = super::Tab::with_columns(vec![vec![a], vec![b]]);
        assert!(tab.check_running(false));

        // The running pane's shell dies: its stranded OSC flag no longer counts.
        let b_id = tab.columns[1].panes[0].id;
        tab.pane(b_id).unwrap().shell_exited.store(true, std::sync::atomic::Ordering::Relaxed);
        assert!(!tab.check_running(false));
    }

    #[test]
    fn a_column_inserted_after_a_given_pane_lands_next_to_it_and_not_next_to_the_focus() {
        let (a, _fa) = super::Pane::capture(10, 2);
        let (b, _fb) = super::Pane::capture(10, 2);
        let (c, _fc) = super::Pane::capture(10, 2);
        let (n, _fn) = super::Pane::capture(10, 2);
        let (spare, _fs) = super::Pane::capture(10, 2);
        let ic = c.id;
        // `with_columns` focuses the first column, so a column landing after the
        // last one can only come from the anchor being followed.
        let mut tab = super::Tab::with_columns(vec![vec![a], vec![b], vec![c]]);
        let new_id = tab.insert_column_after(ic, n).expect("the tab holds that pane");
        assert_eq!(tab.column_index_of(new_id), Some(3), "right after the anchor, not after the focus");
        assert_eq!(tab.columns.len(), 4);
        assert_eq!(tab.column_weights.len(), 4, "the weight enters with the column");
        assert_eq!(tab.custom_weights.len(), 4);

        assert_eq!(
            tab.insert_column_after(9999, spare),
            None,
            "a pane the tab does not hold inserts nothing"
        );
        assert_eq!(tab.columns.len(), 4);
    }

    #[test]
    fn unfiled_splits_keep_the_anchor_focus_and_pending_command() {
        let (a, _fa) = super::Pane::capture(10, 2);
        let (b, _fb) = super::Pane::capture(10, 2);
        let anchor = a.id;
        let mut tab = super::Tab::with_columns(vec![vec![a], vec![b]]);
        let (right, _fr) = super::Pane::capture(10, 2);
        let (below, _fd) = super::Pane::capture(10, 2);
        let (r, d) = (right.id, below.id);
        right.pending_command.set(Some("echo example".into()));
        tab.insert_column_after(anchor, right).unwrap();
        tab.vsplit_at_pane(anchor, below);
        assert_eq!(tab.focused_pane, anchor);
        assert_eq!(tab.position_of(r), Some((1, 0)));
        assert_eq!(tab.position_of(d), Some((0, 1)));
        assert_eq!(tab.pane(r).unwrap().pending_command.take().as_deref(), Some("echo example"));
        assert!(!tab.has_filed_panes());
    }

    fn subject_tab(names: &[Option<&str>]) -> (super::Tab, Vec<super::PaneId>) {
        let mut ids = Vec::new();
        let columns = names.iter().map(|name| {
            let (mut pane, _reader) = super::Pane::capture(10, 2);
            pane.subject = name.map(str::to_string);
            ids.push(pane.id);
            vec![pane]
        }).collect();
        (super::Tab::with_columns(columns), ids)
    }

    fn layout_ids(tab: &super::Tab) -> Vec<super::PaneId> {
        tab.pane_subjects().into_iter().map(|(id, _)| id).collect()
    }

    #[test]
    fn both_split_directions_inherit_the_anchor_subject_in_the_middle_of_a_group() {
        let (mut tab, ids) = subject_tab(&[None, Some("api"), Some("api"), None]);
        let (right, _fr) = super::Pane::capture(10, 2);
        let (below, _fb) = super::Pane::capture(10, 2);
        let (r, b) = (right.id, below.id);
        tab.insert_column_after(ids[1], right).unwrap();
        tab.vsplit_at_pane(ids[1], below);
        assert_eq!(layout_ids(&tab), [ids[0], ids[1], b, r, ids[2], ids[3]]);
        for id in [r, b] {
            assert_eq!(tab.pane(id).unwrap().subject.as_deref(), Some("api"));
        }
        assert!(!tab.group_subjects());
    }

    #[test]
    fn restoring_fragmented_subjects_matches_the_switcher_and_keeps_unfiled_panes() {
        let (mut tab, ids) = subject_tab(&[Some("a"), None, None, Some("a"), Some("b"), None, Some("b")]);
        tab.focused_pane = ids[5];
        tab.pane_mut(ids[3]).unwrap().minimized = true;
        tab.subjects = vec!["empty".into(), "b".into()];
        tab.heal_subjects();
        assert_eq!(layout_ids(&tab), [ids[0], ids[3], ids[1], ids[2], ids[4], ids[6], ids[5]]);
        assert_eq!(tab.focused_pane, ids[5]);
        assert!(tab.pane(ids[5]).unwrap().subject.is_none());
        assert!(tab.pane(ids[3]).unwrap().minimized);
        assert_eq!(tab.subjects, ["empty", "b", "a"]);
        assert!(!tab.group_subjects(), "already grouped");
    }

    #[test]
    fn swaps_move_whole_groups_across_other_columns_and_members_inside_a_group() {
        use super::NavDirection::Right;
        let (mut tab, ids) = subject_tab(&[Some("a"), Some("a"), None, Some("b"), Some("b"), Some("b")]);
        tab.column_weights = vec![1., 2., 3., 4., 5., 6.];
        tab.custom_weights[0] = true;
        assert!(tab.swap_panes(ids[4], ids[1], Right));
        assert_eq!(layout_ids(&tab), [ids[3], ids[4], ids[5], ids[2], ids[0], ids[1]]);
        assert_eq!(tab.column_weights, [4., 5., 6., 3., 1., 2.]);
        assert!(tab.custom_weights[4]);
        assert!(tab.swap_panes(ids[2], ids[0], Right));
        assert_eq!(layout_ids(&tab), [ids[3], ids[4], ids[5], ids[0], ids[1], ids[2]]);
        assert!(tab.swap_panes(ids[0], ids[1], Right));
        assert_eq!(layout_ids(&tab), [ids[3], ids[4], ids[5], ids[1], ids[0], ids[2]]);
    }

    #[test]
    fn reopening_or_reparenting_cannot_leave_an_outsider_between_members() {
        let (mut tab, ids) = subject_tab(&[Some("a"), Some("a"), None]);
        let (outsider, _fd) = super::Pane::capture(10, 2);
        let reopened = tab.restore_pane_at(0, 1, outsider);
        assert_eq!(layout_ids(&tab), [ids[0], ids[1], reopened, ids[2]]);
        assert!(tab.reparent_pane(ids[1], super::NavDirection::Right));
        assert_eq!(layout_ids(&tab), [ids[0], ids[1], reopened, ids[2]]);
        assert!(!tab.group_subjects());
    }

    #[test]
    fn a_pane_broken_out_of_its_tab_leaves_its_subject_behind() {
        let (a, _fa) = super::Pane::capture(10, 2);
        let (mut b, _fb) = super::Pane::capture(10, 2);
        b.subject = Some("auth".into());
        let b_id = b.id;
        let mut tab = super::Tab::with_columns(vec![vec![a, b]]);
        tab.subjects.push("auth".into());
        let out = tab.extract_pane(b_id).expect("the pane comes out");
        assert_eq!(out.subject, None, "subjects belong to the tab");
        assert_eq!(tab.subjects, vec!["auth".to_string()], "the subject stays, empty");
    }

    #[test]
    fn renaming_a_subject_carries_its_panes_and_merges_into_an_existing_name() {
        let (mut a, _fa) = super::Pane::capture(10, 2);
        let (mut b, _fb) = super::Pane::capture(10, 2);
        let (c, _fc) = super::Pane::capture(10, 2);
        a.subject = Some("auth".into());
        b.subject = Some("api".into());
        let mut tab = super::Tab::with_columns(vec![vec![a, b, c]]);
        tab.subjects = vec!["auth".into(), "api".into(), "idle".into()];

        tab.rename_subject("auth", "login");
        assert_eq!(tab.subjects, ["login", "api", "idle"], "renamed in place");
        let subjects = |t: &super::Tab| t.pane_subjects().into_iter().map(|(_, s)| s).collect::<Vec<_>>();
        assert_eq!(subjects(&tab), [Some("login".into()), Some("api".into()), None]);

        tab.rename_subject("login", "api");
        assert_eq!(tab.subjects, ["api", "idle"], "a taken name merges, the other keeps its place");
        assert_eq!(subjects(&tab), [Some("api".into()), Some("api".into()), None]);
    }

    #[test]
    fn a_new_subject_takes_a_color_the_tab_uses_least() {
        let n = crate::tab_colors::TAB_COLORS.len();
        // Every color but 2 taken once: 2 is the only least-used one.
        let taken: Vec<usize> = (0..n).filter(|&c| c != 2).collect();
        for seed in 0..20 {
            assert_eq!(super::pick_subject_color(taken.clone(), seed), 2);
        }
        // Nothing taken: any color, chosen by the seed.
        let picks: std::collections::HashSet<usize> = (0..50).map(|seed| super::pick_subject_color([], seed)).collect();
        assert_eq!(picks.len(), n, "every color can come out");
    }

    #[test]
    fn a_subject_color_set_cycled_or_redrawn_by_hand() {
        let (a, _fa) = super::Pane::capture(10, 2);
        let mut tab = super::Tab::with_columns(vec![vec![a]]);
        tab.add_subject("auth");
        assert!(tab.set_subject_color("auth", 3));
        assert_eq!(tab.subject_color("auth"), Some(3));
        assert!(!tab.set_subject_color("nope", 3), "no such subject");
        let n = crate::tab_colors::TAB_COLORS.len();
        tab.set_subject_color("auth", n - 1);
        assert_eq!(tab.cycle_subject_color("auth"), Some(0), "the last color wraps to the first");
        assert_eq!(tab.cycle_subject_color("nope"), None);
        for _ in 0..30 {
            let before = tab.subject_color("auth").unwrap();
            let after = tab.redraw_subject_color("auth").unwrap();
            assert_ne!(before, after, "drawing another color always changes it");
        }
        // The excluded color never comes out, even when it is the least used.
        for seed in 0..50 {
            assert_ne!(super::pick_subject_color_except([0, 1, 3, 4, 5], Some(2), seed), 2);
        }
    }

    #[test]
    fn subject_colors_follow_creation_rename_merge_and_deletion() {
        let (a, _fa) = super::Pane::capture(10, 2);
        let mut tab = super::Tab::with_columns(vec![vec![a]]);
        assert!(tab.add_subject("auth"));
        assert!(!tab.add_subject("auth"), "already there");
        assert!(tab.add_subject("api"));
        let (auth, api) = (tab.subject_color("auth").unwrap(), tab.subject_color("api").unwrap());
        assert_ne!(auth, api, "the palette is not used up: two subjects, two colors");

        tab.rename_subject("auth", "login");
        assert_eq!(tab.subject_color("login"), Some(auth), "the color follows the name");
        assert_eq!(tab.subject_color("auth"), None);
        tab.rename_subject("login", "api");
        assert_eq!(tab.subject_color("api"), Some(api), "merged: the kept subject keeps its color");
        assert_eq!(tab.subject_colors.len(), 1);
        tab.delete_subject("api");
        assert!(tab.subject_colors.is_empty());

        // A restored tab whose subjects have no color yet gets one each.
        tab.subjects = vec!["x".into(), "y".into()];
        tab.heal_subjects();
        assert!(tab.subject_color("x").is_some() && tab.subject_color("y").is_some());
    }

    #[test]
    fn deleting_a_subject_leaves_its_panes_open_out_of_any_box() {
        let (mut a, _fa) = super::Pane::capture(10, 2);
        let (b, _fb) = super::Pane::capture(10, 2);
        a.subject = Some("auth".into());
        let mut tab = super::Tab::with_columns(vec![vec![a, b]]);
        tab.subjects = vec!["auth".into(), "idle".into()];
        assert_eq!(tab.delete_subject("auth"), 1);
        assert_eq!(tab.subjects, ["idle"]);
        assert_eq!(tab.pane_subjects().len(), 2, "no pane closes");
        assert!(tab.pane_subjects().iter().all(|(_, s)| s.is_none()));
        assert_eq!(tab.delete_subject("idle"), 0, "an empty subject just goes");
        assert!(tab.subjects.is_empty());
    }

    #[test]
    fn a_closed_pane_goes_back_into_its_own_slot() {
        let (a, _fa) = super::Pane::capture(10, 2);
        let (b, _fb) = super::Pane::capture(10, 2);
        let (c, _fc) = super::Pane::capture(10, 2);
        let (ia, ib, ic) = (a.id, b.id, c.id);
        let mut tab = super::Tab::with_columns(vec![vec![a, b, c]]);
        let record = tab.closed_pane_record(ib).expect("a pane in the tab has a slot");
        assert_eq!((record.column, record.index), (0, 1));
        assert!(tab.remove_pane(ib));
        let (again, _f) = super::Pane::capture(10, 2);
        let id = tab.restore_pane_at(record.column, record.index, again);
        assert_eq!(id, tab.columns[0].panes[1].id, "the slot it left, not the end");
        let ids: Vec<super::PaneId> = tab.columns[0].panes.iter().map(|p| p.id).collect();
        assert_eq!(ids, vec![ia, id, ic]);
    }

    #[test]
    fn a_pane_restored_into_a_layout_that_moved_lands_at_the_edge() {
        let (a, _fa) = super::Pane::capture(10, 2);
        let (b, _fb) = super::Pane::capture(10, 2);
        let ia = a.id;
        let mut tab = super::Tab::with_columns(vec![vec![a], vec![b]]);
        let (p, _fp) = super::Pane::capture(10, 2);
        let id = tab.restore_pane_at(0, 99, p);
        assert_eq!(tab.columns[0].panes.last().map(|p| p.id), Some(id), "a row index past the end clamps");
        assert_eq!(tab.columns.len(), 2, "no column is invented");
        // A column that no longer exists sends the pane to the focused one
        // rather than dropping it.
        let (q, _fq) = super::Pane::capture(10, 2);
        tab.focused_pane = ia;
        let id = tab.restore_pane_at(9, 0, q);
        assert_eq!(tab.columns[0].panes[0].id, id);
    }

    #[test]
    fn reordering_panes_keeps_the_layout_shape() {
        let (a, _fa) = super::Pane::capture(10, 2);
        let (b, _fb) = super::Pane::capture(10, 2);
        let (c, _fc) = super::Pane::capture(10, 2);
        let (ia, ib, ic) = (a.id, b.id, c.id);
        let mut tab = super::Tab::with_columns(vec![vec![a, b], vec![c]]);
        assert!(tab.reorder_panes(&[ic, ia, ib]));
        let order: Vec<_> = tab.pane_subjects().into_iter().map(|(id, _)| id).collect();
        assert_eq!(order, vec![ic, ia, ib]);
        assert_eq!(tab.columns.iter().map(|c| c.panes.len()).collect::<Vec<_>>(), [2, 1]);
        assert!(!tab.reorder_panes(&[ia, ib]), "not every pane: nothing moves");
        assert!(!tab.reorder_panes(&[ia, ia, ib]));
        let order: Vec<_> = tab.pane_subjects().into_iter().map(|(id, _)| id).collect();
        assert_eq!(order, vec![ic, ia, ib]);
    }

    #[test]
    fn swapping_two_panes_exchanges_their_places_and_nothing_else() {
        let (a, _fa) = super::Pane::capture(10, 2);
        let (b, _fb) = super::Pane::capture(10, 2);
        let (c, _fc) = super::Pane::capture(10, 2);
        let (ia, ib, ic) = (a.id, b.id, c.id);
        let mut tab = super::Tab::with_columns(vec![vec![a, b], vec![c]]);
        assert!(tab.swap_pane_positions(ia, ic));
        let order: Vec<_> = tab.pane_subjects().into_iter().map(|(id, _)| id).collect();
        assert_eq!(order, vec![ic, ib, ia]);
        assert!(!tab.swap_pane_positions(ia, ia), "a pane does not swap with itself");
    }

    #[test]
    fn healing_appends_the_subjects_panes_name_once_each() {
        let mut subjects = vec!["a".to_string()];
        super::heal_subject_list(&mut subjects, ["b", "a", "c", "b"].map(String::from));
        assert_eq!(subjects, ["a", "b", "c"]);
    }

    #[test]
    fn codex_rename_reaches_the_title_without_leaking_into_claude_fields() {
        use crate::agent_session::{Agent, AgentSession};
        let mut pane = super::Pane::placeholder(80, 24, &crate::config::Config::default()).unwrap();
        pane.custom_title = Some("sticky".into());
        pane.terminal.write().title = Some("Codex".into());
        pane.agent_session.replace(Some(AgentSession {
            pid: None,
            agent: Agent::Codex,
            id: "codex-id".into(),
            name: Some("premier nom".into()),
            peer_name: Some("leak".into()),
            config_dir: None,
            background_shells: false,
        }));
        assert_eq!(pane.display_title("shell"), "premier nom");
        assert_eq!(pane.agent_session_name().as_deref(), Some("premier nom"));
        assert_eq!(pane.agent_session_id().as_deref(), Some("codex-id"));
        assert_eq!(pane.claude_session_name(), None);
        assert_eq!(pane.claude_session_id(), None);
        assert_eq!(pane.claude_peer_name(), None);

        pane.agent_session.borrow_mut().as_mut().unwrap().name = Some("renommé 🦀".into());
        assert_eq!(pane.display_title("shell"), "renommé 🦀");
        pane.agent_session.borrow_mut().as_mut().unwrap().name = None;
        assert_eq!(pane.display_title("shell"), "sticky");
        pane.custom_title = None;
        assert_eq!(pane.display_title("shell"), "Codex");

        pane.agent_session.replace(Some(AgentSession {
            pid: None,
            agent: Agent::Claude,
            id: "claude-id".into(),
            name: Some("Claude nommé".into()),
            peer_name: Some("Claude nommé".into()),
            config_dir: None,
            background_shells: false,
        }));
        assert_eq!(pane.display_title("shell"), "Claude nommé");
        assert_eq!(pane.agent_session_name(), pane.claude_session_name());
        assert_eq!(pane.claude_session_name().as_deref(), Some("Claude nommé"));
        assert_eq!(pane.agent_session_id(), pane.claude_session_id());
        assert_eq!(pane.claude_peer_name().as_deref(), Some("Claude nommé"));

        // Never renamed: no session name, so the title falls back, but the
        // derived peer name is still exposed for SendMessage.
        pane.agent_session.replace(Some(AgentSession {
            pid: None,
            agent: Agent::Claude,
            id: "claude-id".into(),
            name: None,
            peer_name: Some("myproject-f1".into()),
            config_dir: None,
            background_shells: false,
        }));
        assert_eq!(pane.claude_session_name(), None);
        assert_eq!(pane.claude_peer_name().as_deref(), Some("myproject-f1"));
        assert_eq!(pane.display_title("shell"), "Codex");
    }

    /// A tab moved from a 2x display to a 1x one must keep the same APPARENT
    /// width: half as many pixels for the same physical size on screen.
    #[test]
    fn geometry_converts_when_the_tab_changes_display() {
        assert_eq!(geometry_ratio(2.0, 1.0), Some(0.5));
        assert_eq!(geometry_ratio(1.0, 2.0), Some(2.0));
        // A 4000px virtual width on retina is 2000px on the external display,
        // and the round trip is lossless.
        let there = 4000.0 * geometry_ratio(2.0, 1.0).unwrap();
        assert_eq!(there, 2000.0);
        assert_eq!(there * geometry_ratio(1.0, 2.0).unwrap(), 4000.0);
    }

    #[test]
    fn geometry_ignores_a_scale_that_did_not_change_or_makes_no_sense() {
        assert_eq!(geometry_ratio(2.0, 2.0), None, "same display, nothing to convert");
        assert_eq!(geometry_ratio(0.0, 2.0), None, "no scale adopted yet");
        assert_eq!(geometry_ratio(2.0, 0.0), None, "unknown target display");
    }
}


#[cfg(test)]
mod dock_tests {
    use super::{dragged_dock_size, share_with_ui, split_dock, Dock, DockGeometry, DockSide};
    use crate::renderer::PaneViewport;

    fn full() -> PaneViewport {
        PaneViewport { x: 100.0, y: 50.0, width: 1000.0, height: 800.0 }
    }
    const G: DockGeometry = DockGeometry { min_terminal: (400.0, 300.0), min_view: 160.0, bar: 40.0 };

    #[test]
    fn bottom_dock_takes_its_share_below_the_terminal() {
        let s = split_dock(full(), Dock { side: DockSide::Bottom, size: 0.4 }, G);
        assert!(!s.collapsed);
        assert_eq!((s.terminal.y, s.terminal.height, s.terminal.width), (50.0, 480.0, 1000.0));
        assert_eq!((s.view.y, s.view.height, s.view.x), (530.0, 320.0, 100.0));
    }

    #[test]
    fn right_dock_takes_its_share_beside_the_terminal() {
        let s = split_dock(full(), Dock { side: DockSide::Right, size: 0.5 }, G);
        assert_eq!((s.terminal.x, s.terminal.width, s.terminal.height), (100.0, 500.0, 800.0));
        assert_eq!((s.view.x, s.view.width), (600.0, 500.0));
    }

    #[test]
    fn the_terminal_keeps_its_minimum() {
        let s = split_dock(full(), Dock { side: DockSide::Bottom, size: 0.7 }, G);
        assert_eq!((s.terminal.height, s.view.height), (300.0, 500.0), "560 asked, 500 left");
        let s = split_dock(full(), Dock { side: DockSide::Right, size: 0.7 }, G);
        assert_eq!((s.terminal.width, s.view.width), (400.0, 600.0), "700 asked, 600 left");
    }

    #[test]
    fn too_small_a_pane_collapses_the_view_to_a_bar() {
        let small = PaneViewport { x: 0.0, y: 0.0, width: 1000.0, height: 420.0 };
        let s = split_dock(small, Dock { side: DockSide::Bottom, size: 0.4 }, G);
        assert!(s.collapsed, "120 left < 160");
        assert_eq!((s.terminal.height, s.view.height, s.view.y), (380.0, 40.0, 380.0));
    }

    #[test]
    fn before_the_cells_are_measured_nothing_is_kept() {
        let s = split_dock(full(), Dock { side: DockSide::Bottom, size: 0.4 }, DockGeometry::default());
        assert!(!s.collapsed);
        assert_eq!(s.view.height, 320.0);
    }

    #[test]
    fn dragging_the_edge_sets_the_view_share() {
        // full: y 50..850 (800 high), x 100..1100 (1000 wide).
        assert_eq!(dragged_dock_size(full(), DockSide::Bottom, 450.0, G), 0.5);
        assert_eq!(dragged_dock_size(full(), DockSide::Right, 850.0, G), 0.25);
        // The dragged size survives a split_dock round trip.
        let s = split_dock(full(), Dock { side: DockSide::Bottom, size: dragged_dock_size(full(), DockSide::Bottom, 600.0, G) }, G);
        assert_eq!(s.view.y, 600.0);
    }

    #[test]
    fn a_dragged_edge_keeps_both_minimums() {
        // Dragged up to the top: the terminal keeps 300 of 800.
        assert_eq!(dragged_dock_size(full(), DockSide::Bottom, 0.0, G), 500.0 / 800.0);
        // Dragged down past the bottom: the view keeps 160.
        assert_eq!(dragged_dock_size(full(), DockSide::Bottom, 2000.0, G), 160.0 / 800.0);
        assert_eq!(dragged_dock_size(full(), DockSide::Right, 1090.0, G), 160.0 / 1000.0);
    }

    #[test]
    fn a_ui_pane_takes_its_share_of_the_openers_room() {
        // Opener at 2.0, the UI pane inserted after it with an average weight.
        let mut w = vec![1.0, 2.0, 1.33, 1.0];
        share_with_ui(&mut w, 1, 2, 0.3);
        assert_eq!(w[0], 1.0);
        assert_eq!(w[3], 1.0);
        assert!((w[1] - 1.4).abs() < 1e-5 && (w[2] - 0.6).abs() < 1e-5, "{w:?}");
        // Out of range or the same entry: nothing moves.
        let mut w = vec![1.0, 1.0];
        share_with_ui(&mut w, 0, 5, 0.3);
        share_with_ui(&mut w, 1, 1, 0.3);
        assert_eq!(w, vec![1.0, 1.0]);
    }
}

#[cfg(test)]
mod order_tests {
    use super::step_in_order;

    #[test]
    fn walks_rows_then_crosses_to_the_next_column() {
        let lens = [2, 3];
        assert_eq!(step_in_order(&lens, (0, 0), true), Some((0, 1)));
        assert_eq!(step_in_order(&lens, (0, 1), true), Some((1, 0)));
        assert_eq!(step_in_order(&lens, (1, 2), true), None);
    }

    #[test]
    fn walks_backwards_into_the_last_row_of_the_previous_column() {
        let lens = [2, 3];
        assert_eq!(step_in_order(&lens, (1, 0), false), Some((0, 1)));
        assert_eq!(step_in_order(&lens, (0, 1), false), Some((0, 0)));
        assert_eq!(step_in_order(&lens, (0, 0), false), None);
    }

    #[test]
    fn single_pane_tab_has_nowhere_to_go() {
        assert_eq!(step_in_order(&[1], (0, 0), true), None);
        assert_eq!(step_in_order(&[1], (0, 0), false), None);
    }
}
