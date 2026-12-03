//! The `columns` feature: declarative, centered-focus column layouts.
//!
//! Layout is split across three concerns:
//! - [`spec`]: pure parsing of a column `spec` and distribution of windows
//!   into columns (no tree dependency, unit-tested).
//! - [`grid`]: the [`ColumnGrid`] bridge that lifts the container tree
//!   into a flat grid and renders it back.
//! - this module: the commands and config resolution that drive the two.

mod grid;
mod spec;

use anyhow::Context;
use uuid::Uuid;
use wm_common::{
  ColumnBias, ColumnLayout, DefaultLayout, FocusAfterClose,
  InvokeColumnsCommand, NamedLayout, StackStyle, VecDequeExt,
  WorkspaceLayout,
};
use wm_platform::{Direction, Point, Rect};

pub(crate) use self::grid::restore_focus_order;
use self::{
  grid::ColumnGrid,
  spec::{
    center_fraction, clamp_center, column_widths, distribute_columns,
    laid_out_shape, next_layout_index, parse_columns_spec,
    split_spec_list, token_window_counts, with_swapped_tokens,
    with_token_style, ColumnKind, ColumnShape, WidthBasis,
  },
};
use crate::{
  commands::{
    container::{focus_container_by_id, StackStyleChange},
    window::move_to_workspace_in_direction,
  },
  models::{Container, TilingWindow, WindowContainer, Workspace},
  traits::{CommonGetters, PositionGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Arranges the focused workspace into a centered-focus layout described
/// by a comma-separated column `spec`, laid out left-to-right. Each token
/// is one column: a number is that many windows stacked, `*` claims an
/// even share of the leftover windows, and `C` is the wide center (the
/// focused window; at most one). E.g. `*,C,*` is a center flanked by two
/// even stacks, `C,*` drops the left band for a narrow monitor, and
/// `2,1,C,3` is fully explicit. `C` is optional: a spec without one (e.g.
/// `*,*` or `2,2`) lays the windows into plain columns with no wide
/// center — `center` is ignored and no window is privileged.
///
/// The center window fills the `C` column at its `C:<width>` from the
/// spec, else at `center` width (a fraction of the workspace, clamped to
/// `0.1..=0.99`). Columns with a `%` or `px` width take it next, and the
/// rest split what is left by their weights (equally by default). See
/// A manual resize of the center (`resized_center`) wins over both.
/// Windows are assigned in on-screen order,
/// left to right. When `*` columns can't split the leftovers evenly,
/// `bias` decides which end claims the odd window(s). Any window still
/// unplaced (fixed counts under-specify the total and there is no `*`) is
/// appended to the last non-center column. Columns that end up empty are
/// dropped and the widths renormalise, so a wide spec still degrades
/// cleanly on a small monitor.
///
/// Which window a columns layout puts in its `C` column.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CenterChoice {
  /// The window the workspace last recorded in its center, so a reapply
  /// that isn't meant to move the center (e.g. after a side window
  /// closes) leaves it in place.
  Keep,
  /// The focused window, e.g. on switch-in or when a new window opens.
  Focused,
  /// This window, e.g. one just moved onto the workspace.
  Window(Uuid),
}

/// The `C` column takes the window `center` picks when that window is
/// still present, otherwise the focused window, otherwise the middle
/// window by position.
pub fn apply_layout(
  workspace: &Workspace,
  layout: &ColumnLayout,
  center: CenterChoice,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let kinds = parse_columns_spec(&layout.spec)?;
  let bias = &layout.bias;

  let windows = tiling_windows_on_screen(workspace);

  // A lone window isn't laid out, but it must not stay in the split or
  // stack its column used to be, e.g. after the other windows close.
  if let [window] = windows.as_slice() {
    if window.parent() != Some(workspace.clone().into()) {
      ColumnGrid {
        columns: vec![vec![window.clone()]],
        widths: vec![1.0],
        center: kinds
          .iter()
          .any(|k| matches!(k, ColumnKind::Center { .. }))
          .then_some(0),
        styles: vec![None],
      }
      .render(workspace, state, config)?;
    }

    return Ok(());
  }

  if windows.len() < 2 {
    return Ok(());
  }

  let columns =
    if kinds.iter().any(|k| matches!(k, ColumnKind::Center { .. })) {
      // Center = the preferred center window if it's still present, else
      // the focused tiling window, else the middle one by position.
      let focused_id = focused_window_id(workspace);
      let preferred_center = match center {
        CenterChoice::Keep => workspace.center_window_id(),
        CenterChoice::Focused => None,
        CenterChoice::Window(id) => Some(id),
      };

      let center_index = preferred_center
        .and_then(|id| windows.iter().position(|window| window.id() == id))
        .or_else(|| {
          focused_id.and_then(|id| {
            windows.iter().position(|window| window.id() == id)
          })
        })
        .unwrap_or(windows.len() / 2);

      let center_window = windows[center_index].clone();

      // A different window is taking the center, so the one it phases out
      // becomes the `center` toggle's swap-back target.
      remember_outgoing_center(workspace, center_window.id());

      let rest = windows
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != center_index)
        .map(|(_, window)| window.clone())
        .collect::<Vec<_>>();

      distribute_columns(&kinds, Some(center_window), rest, bias)
    } else {
      // No `C`: every window flows into the columns in on-screen order and
      // none is pulled out as a privileged center.
      distribute_columns(&kinds, None, windows, bias)
    };

  let basis = width_basis(workspace)?;
  let center_width = layout.resized_center.map_or_else(
    || center_fraction(&kinds, layout.center, basis),
    clamp_center,
  );
  let widths = column_widths(&kinds, center_width, basis);
  let center = kinds
    .iter()
    .position(|k| matches!(k, ColumnKind::Center { .. }));

  ColumnGrid {
    columns,
    widths,
    center,
    styles: kinds.iter().map(ColumnKind::style).collect(),
  }
  .render(workspace, state, config)
}

/// Sets the stack style of the column holding `window`, when its
/// workspace uses columns. The column's token in the layout's spec gets
/// the new `/t`, `/s` or `/h` suffix (or loses it), the result is stored
/// as the workspace's runtime layout, and the layout is applied again.
/// The center column can't be stacked, so on `C` this only logs a
/// warning.
///
/// Returns `false` when the workspace has no effective columns, leaving
/// the caller to stack the window's split instead.
pub fn set_column_stack_style(
  window: &TilingWindow,
  change: StackStyleChange,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<bool> {
  let workspace = window.workspace().context("No workspace.")?;
  let Some(layout) = effective_columns(&workspace, config)? else {
    return Ok(false);
  };

  // Lay the workspace out first, so its columns line up with the spec's
  // tokens that hold windows.
  apply_layout(&workspace, &layout, CenterChoice::Keep, state, config)?;

  let kinds = parse_columns_spec(&layout.spec)?;
  let grid = ColumnGrid::read(&workspace);
  let token = grid.find(window.id()).and_then(|(column, _)| {
    column_tokens(&kinds, &grid, &layout.bias)?
      .get(column)
      .copied()
  });

  let Some(token) = token else {
    tracing::warn!(
      "Window is not in a column of the layout `{}`.",
      layout.spec
    );
    return Ok(true);
  };

  if let ColumnKind::Center { .. } = kinds[token] {
    tracing::warn!("The center column can't be stacked.");
    return Ok(true);
  }

  let new_style = change
    .next_style(kinds[token].style(), config.value.stacking.default_style);
  let layout = ColumnLayout {
    spec: with_token_style(&layout.spec, token, new_style),
    ..layout
  };

  workspace
    .set_assigned_layout(Some(WorkspaceLayout::Columns(layout.clone())));
  apply_layout(&workspace, &layout, CenterChoice::Keep, state, config)?;

  Ok(true)
}

/// Assigns a column layout to the workspace and applies it immediately.
/// The assignment is stored as the workspace's runtime layout and
/// reapplied on window changes, and on focus when
/// `columns_behavior.reapply_on_focus` is set (see `focus_workspace`),
/// until it is unassigned or the config is reloaded. Runtime assignments
/// are ephemeral; edit `config.yaml` to persist.
pub fn assign_columns(
  workspace: &Workspace,
  spec: &str,
  center: f32,
  bias: &ColumnBias,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let layout = ColumnLayout {
    spec: spec.to_string(),
    center,
    bias: bias.clone(),
    resized_center: None,
  };

  workspace
    .set_assigned_layout(Some(WorkspaceLayout::Columns(layout.clone())));

  apply_layout(workspace, &layout, CenterChoice::Focused, state, config)
}

/// Makes dwindle the workspace's runtime layout, so new windows split the
/// focused window along its longer side. Existing windows stay where they
/// are. Cleared by `unassign-columns` or a config reload.
pub fn assign_dwindle(workspace: &Workspace) {
  workspace.set_assigned_layout(Some(WorkspaceLayout::Dwindle));
}

/// Clears the layout picked at runtime (columns or dwindle), so the
/// workspace falls back to its config and the monitor-shape defaults. The
/// current arrangement is left untouched.
pub fn unassign_columns(workspace: &Workspace) {
  workspace.set_assigned_layout(None);
}

/// Resolves the layout a workspace should currently use. The first of
/// these that applies wins:
///
/// 1. The layout picked at runtime (`assign-columns`, `assign-dwindle`,
///    `cycle-layout`).
/// 2. The workspace's own `columns` or `layout` config.
/// 3. The first `general.default_columns` rule whose aspect-ratio band
///    contains the current monitor's `width / height`.
/// 4. `general.default_layout`, where `columns` means plain tiling.
///
/// Re-resolved on every reapply, so a workspace moved to a
/// differently-shaped monitor picks up that monitor's default.
pub fn effective_layout(
  workspace: &Workspace,
  config: &UserConfig,
) -> anyhow::Result<WorkspaceLayout> {
  match workspace.assigned_layout() {
    Some(layout) => Ok(layout),
    None => configured_layout(workspace, config),
  }
}

/// The layout the workspace falls back to when none is picked at runtime:
/// steps 2 to 4 of [`effective_layout`].
pub fn configured_layout(
  workspace: &Workspace,
  config: &UserConfig,
) -> anyhow::Result<WorkspaceLayout> {
  let workspace_config = workspace.config();
  if let Some(columns) = workspace_config.columns {
    return Ok(WorkspaceLayout::Columns(columns));
  }

  if let Some(NamedLayout::Dwindle) = workspace_config.layout {
    return Ok(WorkspaceLayout::Dwindle);
  }

  if let Some(default_columns) = &config.value.general.default_columns {
    let monitor_rect =
      workspace.monitor().context("No monitor.")?.to_rect()?;
    #[allow(clippy::cast_precision_loss)]
    let aspect_ratio =
      monitor_rect.width() as f32 / monitor_rect.height() as f32;

    if let Some(layout) = default_columns.layout_for(aspect_ratio) {
      return Ok(layout);
    }
  }

  Ok(match config.value.general.default_layout {
    DefaultLayout::Columns => WorkspaceLayout::Plain,
    DefaultLayout::Dwindle => WorkspaceLayout::Dwindle,
  })
}

/// Whether the workspace currently uses the dwindle layout (see
/// [`effective_layout`]).
pub fn is_dwindle(
  workspace: &Workspace,
  config: &UserConfig,
) -> anyhow::Result<bool> {
  Ok(matches!(
    effective_layout(workspace, config)?,
    WorkspaceLayout::Dwindle
  ))
}

/// Resolves the columns a workspace should currently use (see
/// [`effective_layout`]).
///
/// Returns `None` when the workspace's layout is dwindle or plain tiling,
/// in which case the columns code leaves its windows alone.
pub fn effective_columns(
  workspace: &Workspace,
  config: &UserConfig,
) -> anyhow::Result<Option<ColumnLayout>> {
  Ok(match effective_layout(workspace, config)? {
    WorkspaceLayout::Columns(columns) => Some(columns),
    WorkspaceLayout::Dwindle | WorkspaceLayout::Plain => None,
  })
}

/// Reapplies the workspace's effective columns, if any (see
/// [`effective_columns`]: its own assignment, else a monitor-shape-derived
/// `general.default_columns` rule). Called when a workspace gains focus so
/// its layout re-asserts on switch-in. A no-op when nothing resolves or
/// the workspace has fewer than two tiling windows.
///
/// `center` picks which window lands in the `C` column (see
/// [`CenterChoice`]).
///
/// The `C` column is sized from the columns' stored width, which a manual
/// resize overrides at runtime (see [`store_center_width`]). Reading
/// from the stored template keeps the center width stable across reapplies
/// (window add/remove, switch-in) instead of drifting with the tree's
/// transient sizes; config reload restores the spec value by replacing the
/// config.
///
/// Returns whether a layout was reapplied (i.e. the workspace has
/// effective columns), so callers can follow up — e.g. resetting window
/// effects.
pub fn reapply_assigned_columns(
  workspace: &Workspace,
  center: CenterChoice,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<bool> {
  let Some(columns) = effective_columns(workspace, config)? else {
    return Ok(false);
  };

  apply_layout(workspace, &columns, center, state, config)?;

  Ok(true)
}

/// Reapplies assigned columns after a tiling window moves from `source` to
/// `target`. The source keeps its center, and the moved window becomes
/// the center of the target's layout. A no-op for either workspace that
/// has no assigned columns.
pub fn reapply_columns_after_move(
  source: &Workspace,
  target: &Workspace,
  moved_window_id: Uuid,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  reapply_assigned_columns(source, CenterChoice::Keep, state, config)?;
  reapply_assigned_columns(
    target,
    CenterChoice::Window(moved_window_id),
    state,
    config,
  )?;
  Ok(())
}

/// Id of the window currently in the workspace's center — the top of its
/// `C` column — if the layout has a center.
pub fn workspace_center_window_id(workspace: &Workspace) -> Option<Uuid> {
  ColumnGrid::read(workspace).center_window_id()
}

/// Window to focus when `window` closes, when
/// `general.columns_behavior.focus_after_close` asks for its neighbor in
/// the column grid. Call before unmanaging the window.
///
/// Returns `None` to keep the default focus target: the setting is off,
/// the window isn't focused, or its workspace has no effective columns.
pub fn column_focus_after_close(
  window: &WindowContainer,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<Option<TilingWindow>> {
  if config.value.general.columns_behavior.focus_after_close
    != FocusAfterClose::Neighbor
  {
    return Ok(None);
  }

  let WindowContainer::TilingWindow(tiling) = window else {
    return Ok(None);
  };

  let is_focused = state
    .focused_container()
    .is_some_and(|focused| focused.id() == tiling.id());

  let Some(workspace) = tiling.workspace() else {
    return Ok(None);
  };

  if !is_focused || effective_columns(&workspace, config)?.is_none() {
    return Ok(None);
  }

  Ok(ColumnGrid::read(&workspace).neighbor_of(tiling.id()))
}

/// On-screen rect of the workspace's wide center window — the top of its
/// `C` column — or `None` when the layout has no center. Capture this
/// before a drag drops a
/// window back into tiling so the follow-up reapply can tell whether the
/// drop landed on the center band and should take it over.
pub fn workspace_center_rect(workspace: &Workspace) -> Option<Rect> {
  let grid = ColumnGrid::read(workspace);
  grid.columns.get(grid.center?)?.first()?.to_rect().ok()
}

/// Remembers the window leaving the center as the `center` command's
/// swap-back target.
///
/// Given the `new_center` a layout is about to install, this records the
/// window currently in the center (when different) into
/// the workspace's `last_centered_out`, so pressing `center` on the
/// incoming window toggles back to the one it displaced — e.g. after a
/// freshly opened window auto-centers.
///
/// Must be called while the outgoing center is still in place, before the
/// workspace is rebuilt. A no-op when the center is unchanged or the
/// workspace has no center yet.
fn remember_outgoing_center(workspace: &Workspace, new_center: Uuid) {
  if let Some(previous) = workspace_center_window_id(workspace) {
    if previous != new_center {
      workspace.set_last_centered_out(Some(previous));
    }
  }
}

/// Current width fraction of the workspace's center column when it has a
/// laid-out center and at least two tiling windows.
///
/// Returns `None` for a workspace with fewer than two tiling windows,
/// where no meaningful center width exists.
fn workspace_center_width(workspace: &Workspace) -> Option<f32> {
  let grid = ColumnGrid::read(workspace);

  if grid.window_count() < 2 {
    return None;
  }

  grid.center_width()
}

/// Picks the column layout to apply next, so one binding can cycle
/// between layouts. `spec` may be a `;` list of specs (e.g.
/// `*,C:70%,*;1:3,C:45%,*`) and `centers` a list of center widths (e.g.
/// `0.7,0.99`), but not both at once.
///
/// Stateless: the workspace's current columns (window counts, widths and
/// center) are compared with what each candidate lays out to, which can
/// differ from the candidate's own widths when columns are empty or a
/// width is clamped. Picks the next distinct layout in list order, or the
/// first one when the current columns match none of them.
pub fn next_columns_layout(
  workspace: &Workspace,
  spec: &str,
  centers: &[f32],
  bias: &ColumnBias,
) -> anyhow::Result<ColumnLayout> {
  let specs = split_spec_list(spec)?;
  if specs.len() > 1 && centers.len() > 1 {
    anyhow::bail!(
      "A `;` list of column specs can't be combined with a list of \
       `--center` widths; set each center inside its spec (`C:45%`)."
    );
  }

  let candidates = specs
    .iter()
    .flat_map(|spec| {
      centers.iter().map(move |&center| ColumnLayout {
        spec: (*spec).to_string(),
        center,
        bias: bias.clone(),
        resized_center: None,
      })
    })
    .collect::<Vec<_>>();

  let grid = ColumnGrid::read(workspace);
  let shapes = candidate_shapes(workspace, &grid, &candidates)?;
  let index = next_layout_index(&shapes, grid.shape().as_ref());

  candidates
    .into_iter()
    .nth(index)
    .context("No column layout candidates.")
}

/// Index of the first of `specs` whose layout matches the workspace's
/// current columns, comparing shapes the way [`next_columns_layout`]
/// does. Each spec uses the default center width and bias.
///
/// Returns `None` when none matches, or with fewer than two tiling
/// windows.
pub fn matching_columns_spec(
  workspace: &Workspace,
  specs: &[&str],
) -> anyhow::Result<Option<usize>> {
  let candidates = specs
    .iter()
    .map(|spec| ColumnLayout {
      spec: (*spec).to_string(),
      center: InvokeColumnsCommand::DEFAULT_CENTER,
      bias: ColumnBias::default(),
      resized_center: None,
    })
    .collect::<Vec<_>>();

  let grid = ColumnGrid::read(workspace);
  let Some(current) = grid.shape() else {
    return Ok(None);
  };

  Ok(
    candidate_shapes(workspace, &grid, &candidates)?
      .iter()
      .position(|shape| {
        shape.as_ref().is_some_and(|shape| shape.matches(&current))
      }),
  )
}

/// Checks that `spec` is a single valid column spec.
pub fn check_columns_spec(spec: &str) -> anyhow::Result<()> {
  parse_columns_spec(spec).map(|_| ())
}

/// What each candidate layout would lay the grid's windows out to.
fn candidate_shapes(
  workspace: &Workspace,
  grid: &ColumnGrid,
  candidates: &[ColumnLayout],
) -> anyhow::Result<Vec<Option<ColumnShape>>> {
  let basis = width_basis(workspace)?;

  candidates
    .iter()
    .map(|layout| {
      let kinds = parse_columns_spec(&layout.spec)?;
      let center = center_fraction(&kinds, layout.center, basis);
      Ok(laid_out_shape(
        &kinds,
        grid.window_count(),
        center,
        &layout.bias,
        basis,
      ))
    })
    .collect()
}

/// Lays the workspace's tiling windows side by side in `windows` order,
/// one equal-width window per column, with every split and stack
/// removed. `windows` must hold every tiling window of the workspace.
pub fn retile_in_row(
  workspace: &Workspace,
  windows: Vec<TilingWindow>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  #[allow(clippy::cast_precision_loss)]
  let width = 1.0 / windows.len().max(1) as f32;

  ColumnGrid {
    widths: vec![width; windows.len()],
    styles: vec![None; windows.len()],
    columns: windows.into_iter().map(|window| vec![window]).collect(),
    center: None,
  }
  .render(workspace, state, config)
}

/// The workspace's tiling windows in on-screen order: left to right, then
/// top to bottom.
pub fn tiling_windows_on_screen(
  workspace: &Workspace,
) -> Vec<TilingWindow> {
  let mut windows = workspace
    .descendants()
    .filter_map(|container| match container {
      Container::TilingWindow(window) => Some(window),
      _ => None,
    })
    .collect::<Vec<_>>();

  windows.sort_by_key(|window| {
    window.to_rect().map_or((0, 0), |rect| (rect.x(), rect.y()))
  });

  windows
}

/// The workspace width and monitor scale factor that `%` and `px` column
/// widths resolve against.
fn width_basis(workspace: &Workspace) -> anyhow::Result<WidthBasis> {
  let monitor = workspace.monitor().context("No monitor.")?;

  Ok(WidthBasis {
    width_px: workspace.to_rect()?.width(),
    scale_factor: monitor.native_properties().scale_factor,
  })
}

/// Records the workspace's current center-column width into its assigned
/// columns, so a manual resize of the center becomes the width used by
/// later reapplies (window add/remove, switch-in), even over the spec's
/// own `C:<width>`. Call this after a user resize. The width goes into the
/// runtime layout when one is assigned, else into the workspace config;
/// either is reset by assigning a new layout, config reload or restart.
///
/// A no-op when the workspace has no assigned columns or no laid-out
/// center column (fewer than two tiling windows).
pub fn store_center_width(workspace: &Workspace) {
  let Some(width) = workspace_center_width(workspace) else {
    return;
  };

  match workspace.assigned_layout() {
    Some(WorkspaceLayout::Columns(mut columns)) => {
      columns.resized_center = Some(width);
      workspace
        .set_assigned_layout(Some(WorkspaceLayout::Columns(columns)));
    }
    Some(WorkspaceLayout::Dwindle | WorkspaceLayout::Plain) => {}
    None => {
      let mut config = workspace.config();
      if let Some(columns) = config.columns.as_mut() {
        columns.resized_center = Some(width);
        workspace.set_config(config);
      }
    }
  }
}

/// Id of the focused tiling window on the workspace, if any.
fn focused_window_id(workspace: &Workspace) -> Option<Uuid> {
  workspace.descendant_focus_order().find_map(
    |container| match container {
      Container::TilingWindow(window) => Some(window.id()),
      _ => None,
    },
  )
}

/// Rotates the windows of the focused workspace by one slot, keeping the
/// existing column layout (column count, per-column window counts, and
/// column widths) fixed — only the window occupying each slot changes.
///
/// Windows travel a clockwise loop around the center column: up the left
/// columns, across through the center, down the right columns, then
/// wrapping from the bottom-right slot back to the bottom-left. So for a
/// `*,C,*` layout with 2/1/2 windows the cycle is bottom-left → top-left →
/// center → top-right → bottom-right → back to bottom-left. Clockwise is
/// the default; `ccw` reverses it. The focused slot stays focused, so its
/// occupant changes under a steady highlight and repeated rotates cycle
/// every window through it.
pub fn apply_rotate(
  workspace: &Workspace,
  ccw: bool,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let grid = ColumnGrid::read(workspace);

  if grid.window_count() < 2 {
    return Ok(());
  }

  // Windows loop clockwise around the center column: the columns left of
  // center are traversed bottom-to-top (so `ring_slots` lists them
  // reversed), then the center and right columns top-to-bottom. A layout
  // without a center pivots on its last column.
  let center = grid
    .center
    .unwrap_or_else(|| grid.columns.len().saturating_sub(1));

  let mut ring_slots: Vec<(usize, usize)> = Vec::new();
  for (col, column) in grid.columns.iter().enumerate().take(center) {
    ring_slots.extend((0..column.len()).map(|row| (col, row)));
  }
  let left_len = ring_slots.len();
  ring_slots[..left_len].reverse();
  for (col, column) in grid.columns.iter().enumerate().skip(center) {
    ring_slots.extend((0..column.len()).map(|row| (col, row)));
  }

  // The window currently in each ring slot, in ring order.
  let ring: Vec<TilingWindow> = ring_slots
    .iter()
    .map(|&(c, r)| grid.columns[c][r].clone())
    .collect();

  // Remember which ring position holds focus so the same physical slot
  // stays focused after the windows rotate beneath it.
  let focused_pos = focused_window_id(workspace)
    .and_then(|id| ring.iter().position(|window| window.id() == id));

  // Clockwise: every window advances one slot, so slot `i` takes slot
  // `i-1`'s former occupant (last wraps to first). Counter-clockwise is
  // the reverse.
  let mut rotated = ring;
  if ccw {
    rotated.rotate_left(1);
  } else {
    rotated.rotate_right(1);
  }

  let focus_target = focused_pos.map(|pos| rotated[pos].id());

  // Place each rotated window back into its ring slot, preserving the
  // exact column shape.
  let mut columns: Vec<Vec<Option<TilingWindow>>> = grid
    .columns
    .iter()
    .map(|col| vec![None; col.len()])
    .collect();
  for (&(c, r), window) in ring_slots.iter().zip(rotated) {
    columns[c][r] = Some(window);
  }
  let columns = columns
    .into_iter()
    .map(|col| col.into_iter().flatten().collect())
    .collect::<Vec<Vec<TilingWindow>>>();

  ColumnGrid {
    columns,
    widths: grid.widths,
    center: grid.center,
    styles: grid.styles,
  }
  .render(workspace, state, config)?;

  if let Some(id) = focus_target {
    focus_container_by_id(&id, state)?;
  }

  Ok(())
}

/// Swaps a window into the center slot — the top of the `C` column.
///
/// When the focused window is *not* the center, it swaps into the center
/// and the old center takes its place; focus follows into the center. When
/// the focused window *is* the center, it swaps back with the window most
/// recently phased out of the center (`Workspace::last_centered_out`), so
/// pressing `center` repeatedly toggles between two windows. That target
/// is maintained wherever the center changes — including a freshly opened
/// window auto-centering (see `remember_outgoing_center`) — so the toggle
/// can return to the previous window even when it wasn't this command that
/// centered the current one. The window leaving the center is remembered
/// as the next toggle target, and whichever window lands in the center
/// gains focus. A no-op if there is no toggle target, it no longer exists,
/// or there is nothing to swap.
pub fn apply_center(
  workspace: &Workspace,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let mut grid = ColumnGrid::read(workspace);

  if grid.window_count() < 2 {
    return Ok(());
  }

  // Equal-width columns (a `C`-less layout) have no wide center to swap
  // into, so `center` is a no-op there.
  let Some(center) = grid.center else {
    return Ok(());
  };

  if grid.columns[center].is_empty() {
    return Ok(());
  }

  let Some(focused_id) = focused_window_id(workspace) else {
    return Ok(());
  };

  let center_id = grid.columns[center][0].id();

  // Pick the slot to swap with the center. Normally that's the focused
  // window; if the focused window already is the center, fall back to the
  // last window moved out of the center so `center` toggles between two.
  let partner = if focused_id == center_id {
    workspace.last_centered_out().and_then(|id| grid.find(id))
  } else {
    grid.find(focused_id)
  };

  let Some((pc, pr)) = partner else {
    return Ok(());
  };

  // Nothing to do if the partner already occupies the center.
  if (pc, pr) == (center, 0) {
    return Ok(());
  }

  let leaving = grid.columns[center][0].clone();
  let entering = grid.columns[pc][pr].clone();
  grid.columns[center][0] = entering.clone();
  grid.columns[pc][pr] = leaving.clone();

  grid.render(workspace, state, config)?;

  // Remember the window pushed out of the center as the next toggle
  // target, and move focus with the window that landed in the center.
  workspace.set_last_centered_out(Some(leaving.id()));
  focus_container_by_id(&entering.id(), state)?;

  Ok(())
}

/// Moves the focused window one slot within its workspace's assigned
/// columns grid, returning whether the move was handled here.
///
/// The workspace is treated as columns left-to-right, each holding windows
/// tiled top to bottom. Interior moves swap the focused window with a
/// neighbouring slot: `Up`/`Down` with the window above/below it in its
/// column, `Left`/`Right` with the nearest window (by row) in the adjacent
/// column. A tabbed column swaps along left/right instead, and up/down
/// leaves it for the monitor in that direction. Swapping keeps every
/// column's window count fixed, so the center column — a single-window
/// slot — always stays exactly one window: moving a side window into the
/// center displaces the old center out to the vacated side slot, and
/// moving the center window out promotes the side window it swaps with
/// into the center. The result is rendered directly
/// through `ColumnGrid::render`, so the declarative columns stay intact
/// and the spec is not re-derived from geometry, and focus follows the
/// moved window.
///
/// At a column's edge the window leaves the workspace for the monitor
/// stacked in that direction: `Up`/`Down` past the top/bottom of a column
/// and `Left`/`Right` past the outermost column both move the window to
/// the adjacent monitor's displayed workspace (a no-op when there is no
/// monitor there), re-tidying the columns left behind. This is handled
/// here rather than by the default mover, which would either reparent the
/// window into a new perpendicular split or re-column a window that has
/// stacked neighbours inside this workspace — both of which break the
/// declarative columns.
///
/// Returns `false` — leaving the caller to fall back to the default
/// directional mover — only when the workspace has no effective columns
/// (see [`effective_columns`]: its own assignment, else a monitor-shape
/// `general.default_columns` rule) or the subject is not a tiling window
/// in the grid.
pub fn move_window_in_columns(
  window: &WindowContainer,
  direction: &Direction,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<bool> {
  let WindowContainer::TilingWindow(tiling) = window else {
    return Ok(false);
  };

  let Some(workspace) = tiling.workspace() else {
    return Ok(false);
  };

  if effective_columns(&workspace, config)?.is_none() {
    return Ok(false);
  }

  let mut grid = ColumnGrid::read(&workspace);
  let Some((col, row)) = grid.find(tiling.id()) else {
    return Ok(false);
  };

  // A tabbed column reorders its windows left/right, like i3; any other
  // column reorders them up/down.
  let is_tabbed = grid.styles.get(col) == Some(&Some(StackStyle::Tabbed));
  let is_along_column = matches!(
    (direction, is_tabbed),
    (Direction::Up | Direction::Down, false)
      | (Direction::Left | Direction::Right, true)
  );

  let target_row = match direction {
    _ if !is_along_column => None,
    Direction::Up | Direction::Left => row.checked_sub(1),
    Direction::Down | Direction::Right => {
      Some(row + 1).filter(|&next| next < grid.columns[col].len())
    }
  };

  // Window swapped into the moved window's slot in another column.
  let mut displaced = None;

  if let Some(target_row) = target_row {
    grid.columns[col].swap(row, target_row);
  } else {
    match direction {
      Direction::Left | Direction::Right => {
        let target_col = match direction {
          Direction::Left if col > 0 => col - 1,
          Direction::Right if col + 1 < grid.columns.len() => col + 1,
          // Outermost column: leave for the adjacent monitor's workspace
          // in this direction (a no-op when there is none), which
          // re-tidies the columns we left behind. Handled here rather
          // than by the default mover, which would re-column the window
          // inside this workspace when it has stacked neighbours in its
          // column.
          _ => {
            move_to_workspace_in_direction(
              window, direction, state, config,
            )?;
            return Ok(true);
          }
        };
        // Swap with the target column's last focused window, which is
        // the tab a stack shows and where focus in this direction lands.
        // Both columns keep their window counts, so the center stays a
        // single window.
        let target_column = &grid.columns[target_col];
        let target_row = workspace
          .descendant_focus_order()
          .find_map(|focused| {
            target_column
              .iter()
              .position(|window| window.id() == focused.id())
          })
          .unwrap_or(0);

        let moved = grid.columns[col][row].clone();
        grid.columns[col][row] =
          grid.columns[target_col][target_row].clone();
        grid.columns[target_col][target_row] = moved;
        displaced = Some(grid.columns[col][row].clone());
      }
      // Top/bottom of the column, or up/down out of a tabbed column:
      // leave for the workspace of the monitor stacked in this direction
      // (a no-op when there is none), re-tidying the columns we leave
      // behind. As with the left/right edge, this is handled here rather
      // than by the default mover, which would reparent the window into a
      // new perpendicular split and break the declarative columns.
      Direction::Up | Direction::Down => {
        move_to_workspace_in_direction(window, direction, state, config)?;
        return Ok(true);
      }
    }
  }

  grid.render(&workspace, state, config)?;

  // The displaced window fills the slot the focused window left, so its
  // column shows it.
  if let Some((displaced, parent)) = displaced
    .and_then(|window| window.parent().map(|parent| (window, parent)))
  {
    parent
      .borrow_child_focus_order_mut()
      .shift_to_index(0, displaced.id());
  }

  focus_container_by_id(&tiling.id(), state)?;

  Ok(true)
}

/// Index of the spec token each of the grid's columns was laid out from.
///
/// Returns `None` when the grid's columns don't line up with the tokens
/// that hold windows, e.g. when the layout hasn't been applied.
fn column_tokens(
  kinds: &[ColumnKind],
  grid: &ColumnGrid,
  bias: &ColumnBias,
) -> Option<Vec<usize>> {
  let tokens = token_window_counts(kinds, grid.window_count(), bias)
    .into_iter()
    .enumerate()
    .filter(|(_, count)| *count > 0)
    .map(|(index, _)| index)
    .collect::<Vec<_>>();

  (tokens.len() == grid.columns.len()).then_some(tokens)
}

/// Swaps the stacked column holding `window` with the next side column
/// in `direction`, skipping over the center. The columns trade their
/// windows, window counts and stack styles, while widths stay with their
/// slots, so the center stays where it is. The swapped spec is stored as
/// the workspace's runtime layout, so later reapplies keep the swap.
///
/// A column at the edge, or moved up or down, stays where it is.
///
/// Returns `false` without changing anything when the workspace has no
/// effective columns or the window's column isn't stacked, leaving the
/// caller to move the window instead.
pub fn move_stacked_column(
  window: &TilingWindow,
  direction: &Direction,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<bool> {
  swap_stacked_column(
    window,
    |_, grid, col| {
      let mut side_columns = match direction {
        Direction::Left => (0..col).rev().collect::<Vec<_>>(),
        Direction::Right => (col + 1..grid.columns.len()).collect(),
        Direction::Up | Direction::Down => Vec::new(),
      }
      .into_iter()
      .filter(|&other| Some(other) != grid.center);

      side_columns.next()
    },
    state,
    config,
  )
}

/// Swaps the stacked column holding `window` with the side column under
/// `point`, as [`move_stacked_column`] swaps with its neighbour.
///
/// A drop onto the column itself, the center, or off the workspace's
/// columns changes nothing.
///
/// Returns `false` without changing anything when the workspace has no
/// effective columns or the window's column isn't stacked.
pub fn drop_stacked_column(
  window: &TilingWindow,
  point: &Point,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<bool> {
  swap_stacked_column(
    window,
    |workspace, grid, col| {
      workspace
        .tiling_children()
        .position(|column| {
          column.to_rect().is_ok_and(|rect| {
            point.x >= rect.x() && point.x < rect.x() + rect.width()
          })
        })
        .filter(|&target| target != col && Some(target) != grid.center)
    },
    state,
    config,
  )
}

/// Swaps the stacked column holding `window` with the column that
/// `pick_target` picks, given the laid out workspace, its grid and the
/// window's column. See [`move_stacked_column`].
fn swap_stacked_column(
  window: &TilingWindow,
  pick_target: impl FnOnce(&Workspace, &ColumnGrid, usize) -> Option<usize>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<bool> {
  let workspace = window.workspace().context("No workspace.")?;
  let Some(layout) = effective_columns(&workspace, config)? else {
    return Ok(false);
  };

  // Lay the workspace out first, so its columns line up with the spec's
  // tokens that hold windows.
  apply_layout(&workspace, &layout, CenterChoice::Keep, state, config)?;

  let mut grid = ColumnGrid::read(&workspace);
  let Some((col, _)) = grid.find(window.id()) else {
    return Ok(false);
  };

  if grid.styles.get(col).copied().flatten().is_none() {
    return Ok(false);
  }

  let Some(target) = pick_target(&workspace, &grid, col) else {
    return Ok(true);
  };

  let kinds = parse_columns_spec(&layout.spec)?;
  let Some(tokens) = column_tokens(&kinds, &grid, &layout.bias) else {
    tracing::warn!(
      "Columns don't line up with the layout `{}`.",
      layout.spec
    );
    return Ok(true);
  };

  let layout = ColumnLayout {
    spec: with_swapped_tokens(&layout.spec, tokens[col], tokens[target]),
    ..layout
  };
  workspace.set_assigned_layout(Some(WorkspaceLayout::Columns(layout)));

  grid.columns.swap(col, target);
  grid.styles.swap(col, target);
  grid.render(&workspace, state, config)?;

  focus_container_by_id(&window.id(), state)?;

  Ok(true)
}

#[cfg(test)]
mod tests {
  use uuid::Uuid;
  use wm_common::{
    ColumnBias, ColumnLayout, ParsedConfig, StackStyle, StackStyleArg,
    WorkspaceLayout,
  };
  use wm_platform::{Direction, Point, Rect};

  use super::{
    apply_center, apply_layout, apply_rotate, assign_columns,
    column_focus_after_close, drop_stacked_column, effective_columns,
    focused_window_id, grid::ColumnGrid, move_stacked_column,
    move_window_in_columns, next_columns_layout, reapply_assigned_columns,
    set_column_stack_style, store_center_width, unassign_columns,
    workspace_center_window_id, CenterChoice,
  };
  use crate::{
    commands::{
      container::{
        attach_container, focus_container_by_id, StackStyleChange,
      },
      window::unmanage_window,
      workspace::move_workspace_in_direction,
    },
    models::{
      Monitor, TilingContainer, TilingWindow, WindowContainer, Workspace,
    },
    test_utils::{mock_user_config, mock_wm_state},
    traits::{CommonGetters, PositionGetters, TilingSizeGetters},
    user_config::UserConfig,
    wm_state::WmState,
  };

  /// A workspace of `window_count` tiling windows, live under a fresh
  /// `WmState`'s root so id lookups and window rects resolve. Returns the
  /// state, workspace, and the windows (in attach order).
  fn setup(
    window_count: usize,
  ) -> (WmState, Workspace, Vec<TilingWindow>) {
    let state = mock_wm_state();

    let windows = (0..window_count)
      .map(|_| TilingWindow::mock().call())
      .collect::<Vec<_>>();

    let workspace = Workspace::mock()
      .tiling_containers(
        windows
          .iter()
          .cloned()
          .map(TilingContainer::TilingWindow)
          .collect(),
      )
      .call();

    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();
    attach_container(
      &monitor.into(),
      &state.root_container.clone().into(),
      None,
    )
    .unwrap();

    (state, workspace, windows)
  }

  /// Attaches a monitor at `bounds` holding one workspace of `count`
  /// tiling windows under `state`'s root. Returns the workspace and its
  /// windows. Use distinct, non-overlapping `bounds` to place monitors
  /// adjacently so `monitor_in_direction` resolves.
  fn add_monitor(
    state: &WmState,
    bounds: Rect,
    count: usize,
  ) -> (Workspace, Vec<TilingWindow>) {
    let windows = (0..count)
      .map(|_| TilingWindow::mock().call())
      .collect::<Vec<_>>();

    let workspace = Workspace::mock()
      .tiling_containers(
        windows
          .iter()
          .cloned()
          .map(TilingContainer::TilingWindow)
          .collect(),
      )
      .call();

    let monitor = Monitor::mock()
      .bounds(bounds)
      .workspaces(vec![workspace.clone()])
      .call();

    attach_container(
      &monitor.into(),
      &state.root_container.clone().into(),
      None,
    )
    .unwrap();

    (workspace, windows)
  }

  /// A `UserConfig` whose `general.default_columns` maps wide monitors to
  /// the given `spec` (the mock monitor's aspect ratio is ~1.6).
  fn config_with_default_columns(spec: &str) -> UserConfig {
    let yaml = format!(
      "general:\n  default_columns:\n    - min_aspect_ratio: 1.5\n      spec: '{spec}'\n"
    );
    let value: ParsedConfig = serde_yaml::from_str(&yaml).unwrap();
    UserConfig::mock(value)
  }

  /// Applies a one-shot layout of `spec` at `center` width.
  fn apply_columns(
    workspace: &Workspace,
    spec: &str,
    center: f32,
    bias: &ColumnBias,
    preferred_center: Option<Uuid>,
    state: &mut WmState,
    config: &UserConfig,
  ) -> anyhow::Result<()> {
    let layout = ColumnLayout {
      spec: spec.to_string(),
      center,
      bias: bias.clone(),
      resized_center: None,
    };
    let center =
      preferred_center.map_or(CenterChoice::Focused, CenterChoice::Window);
    apply_layout(workspace, &layout, center, state, config)
  }

  /// The number of windows in each column, left-to-right.
  fn column_counts(workspace: &Workspace) -> Vec<usize> {
    ColumnGrid::read(workspace)
      .columns
      .iter()
      .map(Vec::len)
      .collect()
  }

  /// The last window left in a stacked side column comes out of the
  /// stack instead of keeping a one-tab stack bar.
  #[test]
  fn lone_window_leaves_its_stacked_column() {
    let (mut state, workspace, windows) = setup(2);
    let config = config_with_default_columns("C,*/s");

    reapply_assigned_columns(
      &workspace,
      CenterChoice::Window(windows[0].id()),
      &mut state,
      &config,
    )
    .unwrap();
    let stack = windows[1].parent().unwrap();
    assert_eq!(
      stack.as_split().unwrap().stack_style(),
      Some(StackStyle::Stacked)
    );

    unmanage_window(windows[0].clone().into(), &mut state).unwrap();
    reapply_assigned_columns(
      &workspace,
      CenterChoice::Keep,
      &mut state,
      &config,
    )
    .unwrap();

    assert_eq!(windows[1].parent(), Some(workspace.clone().into()));
    assert_eq!(workspace.tiling_children().count(), 1);
    assert!((windows[1].tiling_size() - 1.0).abs() < 1e-4);
  }

  /// Each press of a `;` spec list applies the next spec, wrapping
  /// around.
  #[test]
  fn spec_list_cycles_on_each_press() {
    let (mut state, workspace, _windows) = setup(5);
    let config = mock_user_config();
    let spec = "*,C:70%,*;1:3,C:45%,*";

    let mut pressed = Vec::new();
    for _ in 0..4 {
      let layout =
        next_columns_layout(&workspace, spec, &[0.6], &ColumnBias::Left)
          .unwrap();
      apply_layout(
        &workspace,
        &layout,
        CenterChoice::Focused,
        &mut state,
        &config,
      )
      .unwrap();
      pressed.push(column_counts(&workspace));
    }

    assert_eq!(pressed, [[2, 1, 2], [1, 1, 3], [2, 1, 2], [1, 1, 3]]);
    let center = ColumnGrid::read(&workspace).center_width().unwrap();
    assert!((center - 0.45).abs() < 1e-3);
  }

  /// A spec list and a `--center` list can't both cycle.
  #[test]
  fn rejects_spec_list_with_center_list() {
    let (_state, workspace, _windows) = setup(3);

    assert!(next_columns_layout(
      &workspace,
      "*,C,*;C,*",
      &[0.6, 0.7],
      &ColumnBias::Left,
    )
    .is_err());
  }

  /// A manual resize of the center wins over the spec's own `C:<width>`
  /// on later reapplies.
  #[test]
  fn resize_wins_over_inline_center_width() {
    let (mut state, workspace, _windows) = setup(3);
    let config = mock_user_config();

    assign_columns(
      &workspace,
      "*,C:70%,*",
      0.6,
      &ColumnBias::Left,
      &mut state,
      &config,
    )
    .unwrap();

    let grid = ColumnGrid::read(&workspace);
    let center = &grid.columns[grid.center.unwrap()][0];
    center.set_tiling_size(0.5);
    store_center_width(&workspace);

    reapply_assigned_columns(
      &workspace,
      CenterChoice::Focused,
      &mut state,
      &config,
    )
    .unwrap();
    let width = ColumnGrid::read(&workspace).center_width().unwrap();
    assert!((width - 0.5).abs() < 1e-3, "{width}");
  }

  /// The window ids in each column, top-to-bottom, left-to-right.
  fn id_grid(workspace: &Workspace) -> Vec<Vec<Uuid>> {
    ColumnGrid::read(workspace)
      .columns
      .iter()
      .map(|column| column.iter().map(CommonGetters::id).collect())
      .collect()
  }

  /// The focused window that becomes the center keeps focus across the
  /// layout rebuild — the columns layer never drops focus on its own.
  #[test]
  fn apply_columns_preserves_focused_window() {
    let (mut state, workspace, windows) = setup(5);
    let config = mock_user_config();
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    focus_container_by_id(&ids[0], &mut state).unwrap();
    apply_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      None,
      &mut state,
      &config,
    )
    .unwrap();

    assert_eq!(focused_window_id(&workspace), Some(ids[0]));
  }

  /// `*,C,*` lays 5 windows into 2/1/2 columns with the preferred center
  /// in the wide middle column at its configured width.
  #[test]
  fn applies_star_center_star_layout() {
    let (mut state, workspace, windows) = setup(5);
    let config = mock_user_config();
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &config,
    )
    .unwrap();

    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[0], ids[1]], vec![ids[2]], vec![ids[3], ids[4]]]
    );

    let grid = ColumnGrid::read(&workspace);
    assert_eq!(grid.center, Some(1));
    assert!((grid.center_width().unwrap() - 0.6).abs() < 1e-3);
    assert!((grid.widths[0] - 0.2).abs() < 1e-3);
    assert!((grid.widths[2] - 0.2).abs() < 1e-3);
  }

  /// `2,C,*` fixes the left column at two windows, centers the preferred
  /// window, and lets the `*` column absorb the remaining three.
  #[test]
  fn applies_fixed_column_layout() {
    let (mut state, workspace, windows) = setup(6);
    let config = mock_user_config();
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "2,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &config,
    )
    .unwrap();

    assert_eq!(
      id_grid(&workspace),
      vec![
        vec![ids[0], ids[1]],
        vec![ids[2]],
        vec![ids[3], ids[4], ids[5]],
      ]
    );

    let grid = ColumnGrid::read(&workspace);
    assert_eq!(grid.center, Some(1));
    assert!((grid.center_width().unwrap() - 0.6).abs() < 1e-3);
    assert!((grid.widths[0] - 0.2).abs() < 1e-3);
    assert!((grid.widths[2] - 0.2).abs() < 1e-3);
  }

  /// A spec with no `C` lays every window into equal-width columns and
  /// pulls none of them out as a wide center.
  #[test]
  fn applies_equal_width_columns_without_center() {
    let (mut state, workspace, windows) = setup(4);
    let config = mock_user_config();
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*,*",
      0.6,
      &ColumnBias::Left,
      None,
      &mut state,
      &config,
    )
    .unwrap();

    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[0], ids[1]], vec![ids[2], ids[3]]]
    );

    let grid = ColumnGrid::read(&workspace);
    assert_eq!(grid.center, None);
    assert!((grid.widths[0] - 0.5).abs() < 1e-3);
    assert!((grid.widths[1] - 0.5).abs() < 1e-3);
  }

  /// `center` has no wide column to swap into under an equal-width layout,
  /// so it leaves the grid untouched even with a window focused.
  #[test]
  fn center_is_noop_without_center() {
    let (mut state, workspace, windows) = setup(4);
    let config = mock_user_config();
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*,*",
      0.6,
      &ColumnBias::Left,
      None,
      &mut state,
      &config,
    )
    .unwrap();

    focus_container_by_id(&ids[0], &mut state).unwrap();
    let before = id_grid(&workspace);
    apply_center(&workspace, &mut state, &config).unwrap();

    assert_eq!(id_grid(&workspace), before);
  }

  /// Clockwise rotate advances every window one slot around the center
  /// while the 2/1/2 column shape stays fixed.
  #[test]
  fn rotates_windows_clockwise_keeping_shape() {
    let (mut state, workspace, windows) = setup(5);
    let config = mock_user_config();
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &config,
    )
    .unwrap();

    apply_rotate(&workspace, false, &mut state, &config).unwrap();

    // Ring bottom-left → top-left → center → top-right → bottom-right,
    // each slot taking its predecessor's occupant (last wraps to first).
    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[1], ids[4]], vec![ids[0]], vec![ids[2], ids[3]]]
    );
  }

  /// Counter-clockwise rotate is the exact reverse.
  #[test]
  fn rotates_windows_counter_clockwise() {
    let (mut state, workspace, windows) = setup(5);
    let config = mock_user_config();
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &config,
    )
    .unwrap();

    apply_rotate(&workspace, true, &mut state, &config).unwrap();

    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[2], ids[0]], vec![ids[3]], vec![ids[4], ids[1]]]
    );
  }

  /// `center` swaps the focused side window into the center (focus
  /// follows), then toggles back to the displaced window on a repeat
  /// press.
  #[test]
  fn center_swaps_focused_then_toggles_back() {
    let (mut state, workspace, windows) = setup(5);
    let config = mock_user_config();
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &config,
    )
    .unwrap();

    // Focus a side window and center it: it swaps with the old center.
    focus_container_by_id(&ids[0], &mut state).unwrap();
    apply_center(&workspace, &mut state, &config).unwrap();

    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[2], ids[1]], vec![ids[0]], vec![ids[3], ids[4]]]
    );
    assert_eq!(focused_window_id(&workspace), Some(ids[0]));
    assert_eq!(workspace.last_centered_out(), Some(ids[2]));

    // Focused window is now the center, so `center` toggles it back with
    // the window it displaced.
    apply_center(&workspace, &mut state, &config).unwrap();

    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[0], ids[1]], vec![ids[2]], vec![ids[3], ids[4]]]
    );
    assert_eq!(focused_window_id(&workspace), Some(ids[2]));
    assert_eq!(workspace.last_centered_out(), Some(ids[0]));
  }

  /// `Up`/`Down` swaps a window with its vertical neighbour in the column.
  #[test]
  fn moves_window_within_column() {
    let (mut state, workspace, windows) = setup(5);
    // `move_window_in_columns` only runs when the workspace has effective
    // columns; a matching `default_columns` rule provides that.
    let config = config_with_default_columns("*,C,*");
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &config,
    )
    .unwrap();

    let window = WindowContainer::TilingWindow(windows[1].clone());
    let handled =
      move_window_in_columns(&window, &Direction::Up, &mut state, &config)
        .unwrap();

    assert!(handled);
    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[1], ids[0]], vec![ids[2]], vec![ids[3], ids[4]]]
    );
  }

  /// A tabbed column reorders its windows left/right and swaps with the
  /// neighbouring column past its last tab; a stacked one uses up/down.
  #[test]
  fn tabbed_column_moves_left_and_right() {
    let (mut state, workspace, windows) = setup(4);
    let config = config_with_default_columns("C,*/t");
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "C,*/t",
      0.6,
      &ColumnBias::Left,
      Some(ids[0]),
      &mut state,
      &config,
    )
    .unwrap();
    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[0]], vec![ids[1], ids[2], ids[3]]]
    );

    let window = WindowContainer::TilingWindow(windows[1].clone());
    for direction in [Direction::Right, Direction::Down] {
      move_window_in_columns(&window, &direction, &mut state, &config)
        .unwrap();
    }
    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[0]], vec![ids[2], ids[1], ids[3]]]
    );

    for direction in [Direction::Left, Direction::Left] {
      move_window_in_columns(&window, &direction, &mut state, &config)
        .unwrap();
    }
    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[1]], vec![ids[0], ids[2], ids[3]]]
    );
  }

  /// Id of the window shown by the stack in column `col`.
  fn shown_tab(workspace: &Workspace, col: usize) -> Option<Uuid> {
    workspace
      .tiling_children()
      .nth(col)
      .and_then(|column| column.as_split().cloned())
      .and_then(|stack| stack.active_child())
      .map(|tab| tab.id())
  }

  /// Moving into a stacked column swaps with the tab it shows, and moving
  /// back leaves the displaced window shown. Reapplying the layout keeps
  /// the shown tab.
  #[test]
  fn moves_swap_with_the_shown_tab() {
    let (mut state, workspace, windows) = setup(4);
    let config = config_with_default_columns("C,*/s");
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "C,*/s",
      0.6,
      &ColumnBias::Left,
      Some(ids[0]),
      &mut state,
      &config,
    )
    .unwrap();

    // Show the middle tab, then go back to the center.
    focus_container_by_id(&ids[2], &mut state).unwrap();
    focus_container_by_id(&ids[0], &mut state).unwrap();

    reapply_assigned_columns(
      &workspace,
      CenterChoice::Keep,
      &mut state,
      &config,
    )
    .unwrap();
    assert_eq!(shown_tab(&workspace, 1), Some(ids[2]));

    let center = WindowContainer::TilingWindow(windows[0].clone());
    move_window_in_columns(
      &center,
      &Direction::Right,
      &mut state,
      &config,
    )
    .unwrap();
    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[2]], vec![ids[1], ids[0], ids[3]]]
    );
    assert_eq!(shown_tab(&workspace, 1), Some(ids[0]));

    move_window_in_columns(&center, &Direction::Left, &mut state, &config)
      .unwrap();
    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[0]], vec![ids[1], ids[2], ids[3]]]
    );
    assert_eq!(shown_tab(&workspace, 1), Some(ids[2]));
  }

  /// Moving a stacked column swaps it with the next side column past the
  /// center, taking its stack style along, and the swap survives a
  /// reapply. At the edge, or up and down, it stays put; an unstacked
  /// column is left to the window mover.
  #[test]
  fn stacked_column_swaps_past_the_center() {
    let (mut state, workspace, windows) = setup(4);
    let config = config_with_default_columns("*/t,C,1");
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*/t,C,1",
      0.6,
      &ColumnBias::Left,
      Some(ids[0]),
      &mut state,
      &config,
    )
    .unwrap();
    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[1], ids[2]], vec![ids[0]], vec![ids[3]]]
    );

    let moved = move_stacked_column(
      &windows[1],
      &Direction::Right,
      &mut state,
      &config,
    )
    .unwrap();
    assert!(moved);

    let swapped = vec![vec![ids[3]], vec![ids[0]], vec![ids[1], ids[2]]];
    assert_eq!(id_grid(&workspace), swapped);
    assert_eq!(
      ColumnGrid::read(&workspace).styles,
      vec![None, None, Some(StackStyle::Tabbed)]
    );
    assert_eq!(
      effective_columns(&workspace, &config)
        .unwrap()
        .map(|c| c.spec),
      Some("1,C,*/t".to_string())
    );

    reapply_assigned_columns(
      &workspace,
      CenterChoice::Keep,
      &mut state,
      &config,
    )
    .unwrap();
    assert_eq!(id_grid(&workspace), swapped);

    for direction in [Direction::Right, Direction::Up, Direction::Down] {
      let moved =
        move_stacked_column(&windows[1], &direction, &mut state, &config)
          .unwrap();
      assert!(moved);
      assert_eq!(id_grid(&workspace), swapped);
    }

    let moved = move_stacked_column(
      &windows[3],
      &Direction::Right,
      &mut state,
      &config,
    )
    .unwrap();
    assert!(!moved);
  }

  /// Center of the workspace's column at `col`.
  fn column_center(workspace: &Workspace, col: usize) -> Point {
    workspace
      .tiling_children()
      .nth(col)
      .unwrap()
      .to_rect()
      .unwrap()
      .center_point()
  }

  /// A stacked column dropped onto a side column swaps with it, while a
  /// drop onto the center or onto itself changes nothing.
  #[test]
  fn stacked_column_drops_onto_the_column_under_the_cursor() {
    let (mut state, workspace, windows) = setup(4);
    let config = config_with_default_columns("*/t,C,1");
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*/t,C,1",
      0.6,
      &ColumnBias::Left,
      Some(ids[0]),
      &mut state,
      &config,
    )
    .unwrap();

    let point = column_center(&workspace, 2);
    assert!(
      drop_stacked_column(&windows[1], &point, &mut state, &config)
        .unwrap()
    );

    let swapped = vec![vec![ids[3]], vec![ids[0]], vec![ids[1], ids[2]]];
    assert_eq!(id_grid(&workspace), swapped);

    for col in [1, 2] {
      let point = column_center(&workspace, col);
      assert!(drop_stacked_column(
        &windows[1],
        &point,
        &mut state,
        &config
      )
      .unwrap());
      assert_eq!(id_grid(&workspace), swapped);
    }
  }

  /// Cycling a column through every stack style keeps the focused window
  /// shown and focused, and moving out of the stack and back returns the
  /// window to it.
  #[test]
  fn style_changes_keep_the_focused_tab_shown() {
    let (mut state, workspace, windows) = setup(4);
    let config = config_with_default_columns("C,*");
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[0]),
      &mut state,
      &config,
    )
    .unwrap();
    focus_container_by_id(&ids[2], &mut state).unwrap();

    for style in [
      StackStyleArg::Stacked,
      StackStyleArg::Tabbed,
      StackStyleArg::Hidden,
      StackStyleArg::Split,
      StackStyleArg::Tabbed,
    ] {
      set_column_stack_style(
        &windows[2],
        StackStyleChange::Set(style),
        &mut state,
        &config,
      )
      .unwrap();
      assert_eq!(focused_window_id(&workspace), Some(ids[2]));
      assert_eq!(
        id_grid(&workspace),
        vec![vec![ids[0]], vec![ids[1], ids[2], ids[3]]]
      );
      if style != StackStyleArg::Split {
        assert_eq!(shown_tab(&workspace, 1), Some(ids[2]));
      }
    }

    // Left walks to the first tab, then out to the center; right comes
    // back into the shown tab's slot.
    let moved = WindowContainer::TilingWindow(windows[2].clone());
    for _ in 0..2 {
      move_window_in_columns(
        &moved,
        &Direction::Left,
        &mut state,
        &config,
      )
      .unwrap();
    }
    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[2]], vec![ids[0], ids[1], ids[3]]]
    );
    assert_eq!(shown_tab(&workspace, 1), Some(ids[0]));
    assert_eq!(focused_window_id(&workspace), Some(ids[2]));

    move_window_in_columns(&moved, &Direction::Right, &mut state, &config)
      .unwrap();
    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[0]], vec![ids[2], ids[1], ids[3]]]
    );
    assert_eq!(shown_tab(&workspace, 1), Some(ids[2]));
    assert_eq!(focused_window_id(&workspace), Some(ids[2]));
  }

  /// Moving a window up or down its column keeps the column's row
  /// heights in place, as columns keep their widths.
  #[test]
  fn moves_keep_row_heights() {
    let (mut state, workspace, windows) = setup(3);
    let config = config_with_default_columns("C,*");
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[0]),
      &mut state,
      &config,
    )
    .unwrap();

    windows[1].set_tiling_size(0.7);
    windows[2].set_tiling_size(0.3);

    let top = WindowContainer::TilingWindow(windows[1].clone());
    move_window_in_columns(&top, &Direction::Down, &mut state, &config)
      .unwrap();

    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[0]], vec![ids[2], ids[1]]]
    );
    assert!((windows[2].tiling_size() - 0.7).abs() < 1e-6);
    assert!((windows[1].tiling_size() - 0.3).abs() < 1e-6);
  }

  /// Moving a side window into the center displaces the old center out to
  /// the vacated slot, keeping the center a single window.
  #[test]
  fn moves_into_center_keeps_it_single_window() {
    let (mut state, workspace, windows) = setup(5);
    let config = config_with_default_columns("*,C,*");
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &config,
    )
    .unwrap();

    let window = WindowContainer::TilingWindow(windows[0].clone());
    let handled = move_window_in_columns(
      &window,
      &Direction::Right,
      &mut state,
      &config,
    )
    .unwrap();

    assert!(handled);
    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[2], ids[1]], vec![ids[0]], vec![ids[3], ids[4]]]
    );
  }

  /// `move` within a fixed-column layout swaps window-for-window: `Down`
  /// reorders the fixed column's stack, and `Right` into the center keeps
  /// the fixed column at two windows and the center at one.
  #[test]
  fn moves_within_fixed_column_layout() {
    let (mut state, workspace, windows) = setup(6);
    let config = config_with_default_columns("2,C,*");
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "2,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &config,
    )
    .unwrap();

    // `Down` swaps the two windows stacked in the fixed left column.
    let top = WindowContainer::TilingWindow(windows[0].clone());
    assert!(move_window_in_columns(
      &top,
      &Direction::Down,
      &mut state,
      &config
    )
    .unwrap());
    assert_eq!(
      id_grid(&workspace),
      vec![
        vec![ids[1], ids[0]],
        vec![ids[2]],
        vec![ids[3], ids[4], ids[5]],
      ]
    );

    // `Right` moves the fixed column's bottom window into the center,
    // displacing the old center into the vacated slot. Counts are
    // preserved: the fixed column keeps two, the center keeps one.
    let bottom = WindowContainer::TilingWindow(windows[0].clone());
    assert!(move_window_in_columns(
      &bottom,
      &Direction::Right,
      &mut state,
      &config
    )
    .unwrap());
    assert_eq!(
      id_grid(&workspace),
      vec![
        vec![ids[1], ids[2]],
        vec![ids[0]],
        vec![ids[3], ids[4], ids[5]],
      ]
    );
  }

  /// Moving off the outermost column sends the window to the adjacent
  /// monitor's workspace: the source re-tidies keeping its center, and the
  /// moved window becomes the target's center. (`Left` is symmetric.)
  #[test]
  fn moves_out_to_horizontally_adjacent_monitor() {
    let mut state = mock_wm_state();
    let config = config_with_default_columns("*,C,*");

    // Two 1680x1050 monitors side by side (aspect ~1.6, so both match the
    // default-columns rule).
    let (ws_left, wins_left) =
      add_monitor(&state, Rect::from_xy(0, 0, 1680, 1050), 5);
    let (ws_right, _wins_right) =
      add_monitor(&state, Rect::from_xy(1680, 0, 1680, 1050), 2);
    let ids = wins_left.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &ws_left,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &config,
    )
    .unwrap();

    // `ids[3]` sits in the rightmost column; moving it `Right` leaves the
    // workspace for the monitor to the right.
    let window = WindowContainer::TilingWindow(wins_left[3].clone());
    let handled = move_window_in_columns(
      &window,
      &Direction::Right,
      &mut state,
      &config,
    )
    .unwrap();

    assert!(handled);
    assert_eq!(
      wins_left[3].workspace().map(|w| w.id()),
      Some(ws_right.id())
    );
    // Source keeps its center; target adopts the arrival as its center.
    assert_eq!(workspace_center_window_id(&ws_left), Some(ids[2]));
    assert_eq!(workspace_center_window_id(&ws_right), Some(ids[3]));
  }

  /// The same edge hand-off works vertically: moving off the bottom row
  /// sends the window to the monitor below. (`Up` is symmetric.)
  #[test]
  fn moves_out_to_vertically_adjacent_monitor() {
    let mut state = mock_wm_state();
    let config = config_with_default_columns("*,C,*");

    // Two monitors stacked top/bottom.
    let (ws_top, wins_top) =
      add_monitor(&state, Rect::from_xy(0, 0, 1680, 1050), 5);
    let (ws_bottom, _wins_bottom) =
      add_monitor(&state, Rect::from_xy(0, 1050, 1680, 1050), 2);
    let ids = wins_top.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &ws_top,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &config,
    )
    .unwrap();

    // `ids[1]` is the bottom of the left column; `Down` leaves for the
    // monitor below.
    let window = WindowContainer::TilingWindow(wins_top[1].clone());
    let handled = move_window_in_columns(
      &window,
      &Direction::Down,
      &mut state,
      &config,
    )
    .unwrap();

    assert!(handled);
    assert_eq!(
      wins_top[1].workspace().map(|w| w.id()),
      Some(ws_bottom.id())
    );
    assert_eq!(workspace_center_window_id(&ws_top), Some(ids[2]));
    assert_eq!(workspace_center_window_id(&ws_bottom), Some(ids[1]));
  }

  /// Moving a workspace to a differently-shaped monitor via the real
  /// `move_workspace_in_direction` command re-resolves its
  /// `general.default_columns` and reapplies that monitor's layout. This
  /// covers the command's own reparent + reapply wiring, not just the
  /// resolution in isolation.
  #[test]
  fn workspace_recolumns_when_moved_to_monitor_with_different_aspect() {
    let mut state = mock_wm_state();

    // Ultrawide (2.1+) → `*,C,*`; standard widescreen (1.5+) → `C,*`.
    let yaml = "general:\n  default_columns:\n    - min_aspect_ratio: 2.1\n      spec: '*,C,*'\n    - min_aspect_ratio: 1.5\n      spec: 'C,*'\n";
    let value: ParsedConfig = serde_yaml::from_str(yaml).unwrap();
    let config = UserConfig::mock(value);

    // Ultrawide 3440x1440 (~2.39) with the workspace under test plus a
    // second workspace, so moving the first out doesn't empty the monitor
    // (which would need a workspace config to backfill). Standard
    // 1920x1080 (~1.78) sits to its right.
    let (workspace, _wins) =
      add_monitor(&state, Rect::from_xy(0, 0, 3440, 1440), 3);
    let ultrawide = workspace.monitor().unwrap();
    let filler = Workspace::mock().name("filler".to_string()).call();
    attach_container(&filler.into(), &ultrawide.clone().into(), None)
      .unwrap();
    add_monitor(&state, Rect::from_xy(3440, 0, 1920, 1080), 0);

    // On the ultrawide, the workspace resolves and applies the 3-column
    // layout.
    reapply_assigned_columns(
      &workspace,
      CenterChoice::Focused,
      &mut state,
      &config,
    )
    .unwrap();
    assert_eq!(ColumnGrid::read(&workspace).columns.len(), 3);

    // Move it right onto the standard monitor with the real command.
    move_workspace_in_direction(
      &workspace,
      &Direction::Right,
      &mut state,
      &config,
    )
    .unwrap();

    // The command re-resolved the layout for the new monitor: a 2-column
    // `C,*`, with the moved window kept centered.
    assert_eq!(
      effective_columns(&workspace, &config)
        .unwrap()
        .map(|c| c.spec),
      Some("C,*".to_string())
    );
    assert_eq!(ColumnGrid::read(&workspace).columns.len(), 2);
  }

  /// Without effective columns the move is not handled here, so the caller
  /// falls back to the default directional mover.
  #[test]
  fn move_without_columns_is_not_handled() {
    let (mut state, _workspace, windows) = setup(3);
    let config = mock_user_config();

    let window = WindowContainer::TilingWindow(windows[0].clone());
    let handled = move_window_in_columns(
      &window,
      &Direction::Left,
      &mut state,
      &config,
    )
    .unwrap();

    assert!(!handled);
  }

  /// A workspace with no assignment inherits the monitor-shape default.
  #[test]
  fn effective_columns_uses_default_when_unassigned() {
    let (_state, workspace, _windows) = setup(2);
    let config = config_with_default_columns("C,*");

    let columns = effective_columns(&workspace, &config).unwrap();
    assert_eq!(columns.map(|c| c.spec), Some("C,*".to_string()));
  }

  /// An explicit assignment wins over the monitor-shape default.
  #[test]
  fn effective_columns_prefers_assignment() {
    let (mut state, workspace, _windows) = setup(2);
    let config = config_with_default_columns("*,C,*");

    assign_columns(
      &workspace,
      "1,C",
      0.6,
      &ColumnBias::Left,
      &mut state,
      &config,
    )
    .unwrap();

    let columns = effective_columns(&workspace, &config).unwrap();
    assert_eq!(columns.map(|c| c.spec), Some("1,C".to_string()));
  }

  /// Unassigning clears the workspace's columns so it no longer resolves
  /// an assignment.
  #[test]
  fn unassign_clears_assignment() {
    let (mut state, workspace, _windows) = setup(2);
    let config = mock_user_config();

    assign_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      &mut state,
      &config,
    )
    .unwrap();
    assert!(workspace.assigned_layout().is_some());

    unassign_columns(&workspace);
    assert!(workspace.assigned_layout().is_none());
    assert_eq!(effective_columns(&workspace, &config).unwrap(), None);
  }

  /// The center window id is the top of the `C` column.
  #[test]
  fn reports_center_window_id() {
    let (mut state, workspace, windows) = setup(5);
    let config = mock_user_config();
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &config,
    )
    .unwrap();

    assert_eq!(workspace_center_window_id(&workspace), Some(ids[2]));
  }

  /// A manual resize of the center is captured into the assignment so
  /// later reapplies use the new width.
  #[test]
  fn store_center_width_records_resize() {
    let (mut state, workspace, windows) = setup(5);
    let config = mock_user_config();

    assign_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      &mut state,
      &config,
    )
    .unwrap();

    // Simulate the user widening the center column (a single-window
    // column, so its window's tiling size is the column width).
    let center_id = workspace_center_window_id(&workspace).unwrap();
    let center = windows
      .iter()
      .find(|window| window.id() == center_id)
      .unwrap();
    center.set_tiling_size(0.7);
    store_center_width(&workspace);

    let Some(WorkspaceLayout::Columns(stored)) =
      workspace.assigned_layout()
    else {
      panic!("Expected assigned columns.");
    };
    let stored = stored.resized_center;
    assert!((stored.unwrap() - 0.7).abs() < 1e-3);
  }

  /// A center narrower than its side columns is still found as the
  /// center, so center commands and width cycling act on the right
  /// window.
  #[test]
  fn narrow_center_is_still_the_center() {
    let (mut state, workspace, windows) = setup(3);
    let config = mock_user_config();
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*,C,*",
      0.2,
      &ColumnBias::Left,
      Some(ids[1]),
      &mut state,
      &config,
    )
    .unwrap();

    let grid = ColumnGrid::read(&workspace);
    assert_eq!(grid.center, Some(1));
    assert!((grid.center_width().unwrap() - 0.2).abs() < 1e-3);
    assert_eq!(workspace_center_window_id(&workspace), Some(ids[1]));

    // `center` swaps the focused side window into the narrow center.
    focus_container_by_id(&ids[0], &mut state).unwrap();
    apply_center(&workspace, &mut state, &config).unwrap();
    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[1]], vec![ids[0]], vec![ids[2]]]
    );
    assert_eq!(workspace_center_window_id(&workspace), Some(ids[0]));
  }

  /// Closing a side window re-tidies the rest in their existing order,
  /// keeping the center in place.
  #[test]
  fn closing_a_window_keeps_window_order() {
    let (mut state, workspace, windows) = setup(6);
    let config = config_with_default_columns("*,C,*");
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &config,
    )
    .unwrap();
    assert_eq!(
      id_grid(&workspace),
      vec![
        vec![ids[0], ids[1], ids[3]],
        vec![ids[2]],
        vec![ids[4], ids[5]],
      ]
    );

    for closed in [1, 4] {
      unmanage_window(windows[closed].clone().into(), &mut state).unwrap();
      reapply_assigned_columns(
        &workspace,
        CenterChoice::Keep,
        &mut state,
        &config,
      )
      .unwrap();
    }

    assert_eq!(
      id_grid(&workspace),
      vec![vec![ids[0], ids[3]], vec![ids[2]], vec![ids[5]]]
    );
  }

  /// The close neighbor is the next window in the column, else the one
  /// above, else the top of the nearest column (left on a tie).
  #[test]
  fn finds_neighbor_of_closing_window() {
    let (mut state, workspace, windows) = setup(5);
    let config = mock_user_config();
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    apply_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &config,
    )
    .unwrap();

    let grid = ColumnGrid::read(&workspace);
    let neighbor =
      |index: usize| grid.neighbor_of(ids[index]).map(|w| w.id());
    assert_eq!(neighbor(0), Some(ids[1]));
    assert_eq!(neighbor(1), Some(ids[0]));
    assert_eq!(neighbor(2), Some(ids[0]));
    assert_eq!(neighbor(4), Some(ids[3]));
  }

  /// `focus_after_close: neighbor` picks the grid neighbor of the focused
  /// window, and leaves unfocused windows and the default setting alone.
  #[test]
  fn focus_after_close_follows_setting() {
    let (mut state, workspace, windows) = setup(5);
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();
    let yaml = "general:\n  default_columns:\n    - min_aspect_ratio: 1.5\n      spec: '*,C,*'\n  columns_behavior:\n    focus_after_close: neighbor\n";
    let neighbor_config =
      UserConfig::mock(serde_yaml::from_str(yaml).unwrap());
    let default_config = config_with_default_columns("*,C,*");

    apply_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      Some(ids[2]),
      &mut state,
      &neighbor_config,
    )
    .unwrap();
    focus_container_by_id(&ids[3], &mut state).unwrap();

    let target = |index: usize, config: &UserConfig| {
      let window = WindowContainer::TilingWindow(windows[index].clone());
      column_focus_after_close(&window, &state, config)
        .unwrap()
        .map(|w| w.id())
    };
    assert_eq!(target(3, &neighbor_config), Some(ids[4]));
    assert_eq!(target(0, &neighbor_config), None);
    assert_eq!(target(3, &default_config), None);
  }

  /// The stack style of each top-level column, left to right.
  fn column_styles(workspace: &Workspace) -> Vec<Option<StackStyle>> {
    ColumnGrid::read(workspace).styles
  }

  /// A stacked column keeps its style as windows open and close, down to
  /// a single window.
  #[test]
  fn stacked_column_survives_open_and_close() {
    let (mut state, workspace, windows) = setup(5);
    let config = mock_user_config();
    let ids = windows.iter().map(CommonGetters::id).collect::<Vec<_>>();

    assign_columns(
      &workspace,
      "*,C,*/t",
      0.6,
      &ColumnBias::Left,
      &mut state,
      &config,
    )
    .unwrap();
    assert_eq!(column_counts(&workspace), vec![2, 1, 2]);

    let stacked = ColumnGrid::read(&workspace).columns[2]
      .iter()
      .map(CommonGetters::id)
      .collect::<Vec<_>>();

    for (closed, counts) in
      stacked.iter().take(2).zip([vec![2, 1, 1], vec![1, 1, 1]])
    {
      let index = ids.iter().position(|id| id == closed).unwrap();
      unmanage_window(windows[index].clone().into(), &mut state).unwrap();
      reapply_assigned_columns(
        &workspace,
        CenterChoice::Keep,
        &mut state,
        &config,
      )
      .unwrap();

      assert_eq!(column_counts(&workspace), counts);
      assert_eq!(
        column_styles(&workspace),
        vec![None, None, Some(StackStyle::Tabbed)]
      );
    }

    let opened = TilingWindow::mock().call();
    attach_container(&opened.into(), &workspace.clone().into(), None)
      .unwrap();
    reapply_assigned_columns(
      &workspace,
      CenterChoice::Keep,
      &mut state,
      &config,
    )
    .unwrap();

    assert_eq!(column_counts(&workspace), vec![2, 1, 1]);
    assert_eq!(
      column_styles(&workspace),
      vec![None, None, Some(StackStyle::Tabbed)]
    );
  }

  /// Re-applying an unchanged layout around its current center leaves
  /// every window in its slot, with or without a stacked column.
  #[test]
  fn reapply_keeps_window_order() {
    for spec in ["*,C,*", "*/t,C,*", "*/s,C,*", "*/h,C,*/t"] {
      let (mut state, workspace, _) = setup(8);
      let config = mock_user_config();
      assign_columns(
        &workspace,
        spec,
        0.6,
        &ColumnBias::Right,
        &mut state,
        &config,
      )
      .unwrap();

      let slots = |workspace: &Workspace| {
        ColumnGrid::read(workspace)
          .columns
          .iter()
          .map(|column| {
            column.iter().map(CommonGetters::id).collect::<Vec<_>>()
          })
          .collect::<Vec<_>>()
      };
      let before = slots(&workspace);

      for _ in 0..3 {
        reapply_assigned_columns(
          &workspace,
          CenterChoice::Keep,
          &mut state,
          &config,
        )
        .unwrap();
        assert_eq!(slots(&workspace), before, "spec {spec}");
      }
    }
  }

  /// `stack-style` on a columns workspace restyles the window's column in
  /// the stored spec, and leaves the center alone.
  #[test]
  fn stack_style_rewrites_the_column_token() {
    let (mut state, workspace, windows) = setup(4);
    let config = mock_user_config();

    assign_columns(
      &workspace,
      "*,C,*",
      0.6,
      &ColumnBias::Left,
      &mut state,
      &config,
    )
    .unwrap();
    assert_eq!(column_counts(&workspace), vec![2, 1, 1]);

    let grid = ColumnGrid::read(&workspace);
    let right = grid.columns[2][0].clone();
    let center = grid.columns[1][0].clone();
    let assigned_spec =
      |workspace: &Workspace| match workspace.assigned_layout() {
        Some(WorkspaceLayout::Columns(layout)) => layout.spec,
        other => panic!("Unexpected layout {other:?}."),
      };

    assert!(set_column_stack_style(
      &right,
      StackStyleChange::Set(StackStyleArg::Tabbed),
      &mut state,
      &config,
    )
    .unwrap());
    assert_eq!(assigned_spec(&workspace), "*,C,*/t");
    assert_eq!(column_counts(&workspace), vec![2, 1, 1]);
    assert_eq!(
      column_styles(&workspace),
      vec![None, None, Some(StackStyle::Tabbed)]
    );

    set_column_stack_style(
      &center,
      StackStyleChange::Cycle,
      &mut state,
      &config,
    )
    .unwrap();
    assert_eq!(assigned_spec(&workspace), "*,C,*/t");

    set_column_stack_style(
      &right,
      StackStyleChange::Cycle,
      &mut state,
      &config,
    )
    .unwrap();
    assert_eq!(assigned_spec(&workspace), "*,C,*/s");

    assert!(windows.iter().all(|window| window.workspace().is_some()));
  }

  /// `stack-style` on a columns workspace refreshes the focused window's
  /// border, which depends on its stack's style.
  #[test]
  fn stack_style_in_columns_refreshes_the_border() {
    let (mut state, workspace, _) = setup(3);
    let config = mock_user_config();

    assign_columns(
      &workspace,
      "C,*",
      0.6,
      &ColumnBias::Left,
      &mut state,
      &config,
    )
    .unwrap();
    let side = ColumnGrid::read(&workspace).columns[1][0].clone();

    crate::commands::container::set_stack_style(
      &side,
      StackStyleChange::Set(StackStyleArg::Hidden),
      &mut state,
      &config,
    )
    .unwrap();

    assert!(state.pending_sync.needs_focused_effect_update());
  }
}
