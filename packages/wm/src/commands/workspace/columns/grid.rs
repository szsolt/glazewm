//! The `ColumnGrid`: the single bridge between the window container tree
//! and the flat column grid the column commands manipulate.

use uuid::Uuid;
use wm_common::{StackStyle, TilingDirection};

use super::spec::ColumnShape;
use crate::{
  commands::container::{
    move_container_within_tree, wrap_in_split_container,
  },
  models::{
    Container, SplitContainer, TilingContainer, TilingWindow, Workspace,
  },
  traits::{CommonGetters, TilingDirectionGetters, TilingSizeGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// A workspace's tiling windows viewed as a left-to-right sequence of
/// columns, each a top-to-bottom stack of windows, paired with each
/// column's current width fraction.
///
/// This is the one place that knows how the declarative columns map onto
/// the container tree: [`ColumnGrid::read`] lifts the tree into the grid
/// and [`ColumnGrid::render`] rebuilds the tree from it. The commands
/// operate purely on the grid in between. The layout's center is the
/// column holding the workspace's recorded center window (see
/// [`ColumnGrid::read`]).
pub(super) struct ColumnGrid {
  /// Columns left-to-right, each a top-to-bottom stack of windows.
  pub columns: Vec<Vec<TilingWindow>>,

  /// Width fraction of each column, index-aligned with `columns`.
  pub widths: Vec<f32>,

  /// Index of the `C` column, or `None` for a layout without a center.
  pub center: Option<usize>,

  /// Stack style of each column, index-aligned with `columns`. `None`
  /// leaves the column a plain vertical split.
  pub styles: Vec<Option<StackStyle>>,
}

impl ColumnGrid {
  /// Reads the workspace's top-level columns — each a top-to-bottom list
  /// of windows — paired with their current widths.
  ///
  /// The center is the column holding the window recorded by the last
  /// render. If that window has left the workspace, it falls back to a
  /// single strictly-widest column, if any. A workspace whose last render
  /// had no center has none, since weighted columns can be unequal.
  pub fn read(workspace: &Workspace) -> Self {
    let mut columns: Vec<Vec<TilingWindow>> = Vec::new();
    let mut widths: Vec<f32> = Vec::new();
    let mut styles: Vec<Option<StackStyle>> = Vec::new();

    for child in workspace.tiling_children() {
      match child {
        TilingContainer::TilingWindow(window) => {
          widths.push(window.tiling_size());
          styles.push(None);
          columns.push(vec![window]);
        }
        TilingContainer::Split(split) => {
          widths.push(split.tiling_size());
          styles.push(split.stack_style());
          columns.push(
            split
              .descendants()
              .filter_map(|container| match container {
                Container::TilingWindow(window) => Some(window),
                _ => None,
              })
              .collect(),
          );
        }
      }
    }

    let center = workspace.center_window_id().and_then(|id| {
      columns
        .iter()
        .position(|column| column.iter().any(|window| window.id() == id))
        .or_else(|| strictly_widest(&widths))
    });

    Self {
      columns,
      widths,
      center,
      styles,
    }
  }

  /// Total number of tiling windows across all columns.
  pub fn window_count(&self) -> usize {
    self.columns.iter().map(Vec::len).sum()
  }

  /// The grid's shape (window counts, widths and center), for telling
  /// which candidate layout it was laid out from.
  ///
  /// Returns `None` with fewer than two windows, which are never laid
  /// out.
  pub fn shape(&self) -> Option<ColumnShape> {
    let counts = self.columns.iter().map(Vec::len).collect::<Vec<_>>();
    (self.window_count() >= 2)
      .then(|| ColumnShape::new(&counts, &self.widths, self.center))
  }

  /// Id of the window in the center column's top slot, if the layout has
  /// a center.
  pub fn center_window_id(&self) -> Option<Uuid> {
    self
      .columns
      .get(self.center?)
      .and_then(|col| col.first())
      .map(CommonGetters::id)
  }

  /// Current width fraction of the center column, if the layout has a
  /// center.
  pub fn center_width(&self) -> Option<f32> {
    self.widths.get(self.center?).copied()
  }

  /// Window to focus when the window with `id` closes: the next window in
  /// its column, else the previous one, else the top of the nearest other
  /// column (the left one on a tie).
  pub fn neighbor_of(&self, id: Uuid) -> Option<TilingWindow> {
    let (col, row) = self.find(id)?;
    let column = &self.columns[col];

    if let Some(window) = column
      .get(row + 1)
      .or_else(|| row.checked_sub(1).and_then(|above| column.get(above)))
    {
      return Some(window.clone());
    }

    (0..self.columns.len())
      .filter(|&other| other != col && !self.columns[other].is_empty())
      .min_by_key(|&other| (other.abs_diff(col), other))
      .and_then(|other| self.columns[other].first().cloned())
  }

  /// `(column, row)` position of the window with `id`, if present.
  pub fn find(&self, id: Uuid) -> Option<(usize, usize)> {
    self.columns.iter().enumerate().find_map(|(col, windows)| {
      windows
        .iter()
        .position(|window| window.id() == id)
        .map(|row| (col, row))
    })
  }

  /// Rebuilds `workspace` into these columns (left-to-right), sized to
  /// their widths and stacked in their styles. Empty columns are dropped
  /// and widths renormalised. A column keeps its row heights when its row
  /// count is unchanged, else its rows are split evenly.
  /// Records the center column's top window on the workspace.
  ///
  /// Uses only the existing tree primitives — `move_container_within_tree`
  /// to gather windows and `wrap_in_split_container` to form columns — so
  /// windows stay tiled and the workspace is redrawn once at the end (no
  /// flicker).
  #[allow(clippy::cast_precision_loss)]
  pub fn render(
    self,
    workspace: &Workspace,
    state: &mut WmState,
    config: &UserConfig,
  ) -> anyhow::Result<()> {
    workspace.set_center_window_id(self.center_window_id());

    // Row heights of the columns now on screen, so a column that keeps
    // its row count keeps its heights slot by slot, as columns keep their
    // widths.
    let mut old_heights = workspace
      .tiling_children()
      .map(|child| match child {
        TilingContainer::Split(split) => split
          .tiling_children()
          .map(|row| row.tiling_size())
          .collect(),
        TilingContainer::TilingWindow(_) => vec![1.0],
      })
      .collect::<Vec<Vec<f32>>>()
      .into_iter();

    // Drop empty columns, pairing each surviving column with its width
    // and row heights.
    let mut cols: Vec<Vec<TilingWindow>> = Vec::new();
    let mut fracs: Vec<f32> = Vec::new();
    let mut styles: Vec<Option<StackStyle>> = Vec::new();
    let mut heights: Vec<Vec<f32>> = Vec::new();
    for ((column, width), style) in
      self.columns.into_iter().zip(self.widths).zip(self.styles)
    {
      let old = old_heights.next().unwrap_or_default();
      if !column.is_empty() {
        heights.push(if old.len() == column.len() {
          old
        } else {
          vec![1.0 / column.len() as f32; column.len()]
        });
        cols.push(column);
        fracs.push(width);
        styles.push(style);
      }
    }

    if cols.is_empty() {
      return Ok(());
    }

    // Normalise so column fractions sum to 1.
    let total = fracs.iter().sum::<f32>().max(f32::EPSILON);
    for frac in &mut fracs {
      *frac /= total;
    }

    // Columns sit side-by-side, so the workspace must tile horizontally.
    workspace.set_tiling_direction(TilingDirection::Horizontal);
    let workspace_container: Container = workspace.clone().into();

    // The rebuild below reorders focus by tree position, so note the
    // current order to restore once the columns are rebuilt.
    let focus_order = workspace
      .descendant_focus_order()
      .map(|container| container.id())
      .collect::<Vec<_>>();

    // Phase 1: pull every window up to the workspace in the final flat
    // order (columns left-to-right, windows top-to-bottom). Moving windows
    // out of their old split containers flattens those splits away.
    let flat = cols.iter().flatten().cloned().collect::<Vec<_>>();
    for (index, window) in flat.iter().enumerate() {
      let container: Container = window.clone().into();
      move_container_within_tree(
        &container,
        &workspace_container,
        index,
        state,
      )?;
    }

    // Phase 2: wrap every column into a vertical split, except a single
    // unstacked window, which already sits directly under the workspace.
    let mut column_entities: Vec<Container> = Vec::new();
    for ((column, style), heights) in
      cols.iter().zip(&styles).zip(&heights)
    {
      if column.len() == 1 && style.is_none() {
        column_entities.push(column[0].clone().into());
        continue;
      }

      let split = SplitContainer::new(
        TilingDirection::Vertical,
        config.value.gaps.clone(),
      );

      let children = column
        .iter()
        .map(|window| window.clone().into())
        .collect::<Vec<TilingContainer>>();

      wrap_in_split_container(&split, &workspace_container, &children)?;
      split.set_stack_style(*style);

      for (window, height) in column.iter().zip(heights) {
        window.set_tiling_size(*height);
      }

      column_entities.push(split.into());
    }

    // Phase 3: set each column's width.
    for (entity, frac) in column_entities.iter().zip(&fracs) {
      if let Ok(tiling) = entity.as_tiling_container() {
        tiling.set_tiling_size(*frac);
      }
    }

    // Restore the focus order, so each stack keeps its shown tab and
    // focusing into a column lands on its last focused window.
    for entity in
      std::iter::once(&workspace_container).chain(&column_entities)
    {
      restore_focus_order(entity, &focus_order);
    }

    // One atomic redraw of the whole workspace.
    state
      .pending_sync
      .queue_container_to_redraw(workspace_container);

    Ok(())
  }
}

/// Sorts the container's child focus order by `focus_order`, ranking each
/// child by its most recently focused descendant (or itself). Children
/// missing from `focus_order` keep their relative order at the end.
pub(crate) fn restore_focus_order(
  container: &Container,
  focus_order: &[Uuid],
) {
  let rank = |child: &Container| {
    child
      .self_and_descendants()
      .filter_map(|descendant| {
        focus_order.iter().position(|&id| id == descendant.id())
      })
      .min()
      .unwrap_or(usize::MAX)
  };

  let mut ids = container
    .borrow_child_focus_order()
    .iter()
    .copied()
    .collect::<Vec<_>>();

  ids.sort_by_cached_key(|id| {
    container
      .child_by_id(id)
      .map_or(usize::MAX, |child| rank(&child))
  });

  *container.borrow_child_focus_order_mut() = ids.into();
}

/// Index of the single strictly-widest column, if any. Equal-width columns
/// have none.
fn strictly_widest(widths: &[f32]) -> Option<usize> {
  let max = widths.iter().copied().reduce(f32::max)?;
  let mut widest = widths
    .iter()
    .enumerate()
    .filter(|(_, &width)| (max - width).abs() < 1e-4)
    .map(|(index, _)| index);

  match (widest.next(), widest.next()) {
    (Some(index), None) => Some(index),
    _ => None,
  }
}
