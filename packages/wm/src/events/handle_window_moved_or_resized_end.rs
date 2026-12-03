use anyhow::Context;
use uuid::Uuid;
use wm_common::{
  try_warn, FullscreenStateConfig, TilingDirection, WindowState,
};
use wm_platform::{LengthValue, Point, Rect};

use crate::{
  commands::{
    container::{move_container_within_tree, wrap_in_split_container},
    window::{set_window_size, update_window_state},
    workspace::{
      reapply_assigned_columns, reapply_columns_after_move,
      workspace_center_rect, CenterChoice,
    },
  },
  events::update_floating_window_position,
  models::{
    Container, DirectionContainer, NonTilingWindow, SplitContainer,
    TilingContainer, WindowContainer, Workspace,
  },
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters, WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

/// Handles the event for when a window is finished being moved or resized
/// by the user (e.g. via the window's drag handles).
///
/// This resizes the window if it's a tiling window and attach a dragged
/// floating window.
///
/// TODO: Move this to a better location - maybe a new `active_drag_ext`
/// mod.
pub fn handle_window_moved_or_resized_end(
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(active_drag) = window.active_drag() else {
    return Ok(());
  };

  match &window {
    WindowContainer::NonTilingWindow(window) => {
      let is_maximized = try_warn!(window.native().is_maximized());

      window.update_native_properties(|properties| {
        properties.is_maximized = is_maximized;
      });

      let nearest_monitor = state
        .nearest_monitor(&window.native())
        .context("Failed to get workspace of nearest monitor.")?;

      let should_fullscreen = window.should_fullscreen(
        &nearest_monitor
          .displayed_workspace()
          .context("No workspace.")?,
      )?;

      if is_maximized || should_fullscreen {
        let fullscreen_state = if let WindowState::Fullscreen(
          fullscreen_state,
        ) = window.state()
        {
          fullscreen_state
        } else {
          config
            .value
            .window_behavior
            .state_defaults
            .fullscreen
            .clone()
        };

        let window = update_window_state(
          window.clone().into(),
          WindowState::Fullscreen(FullscreenStateConfig {
            maximized: is_maximized,
            ..fullscreen_state
          }),
          state,
          config,
        )?;

        window.set_active_drag(None);

        if is_maximized {
          // Dequeue the window from redraw if it's maximized, since the
          // window is already in the correct state.
          state
            .pending_sync
            .dequeue_container_from_redraw(window.clone());
        } else {
          // Force a redraw to snap the window to the monitor edges.
          // TODO: Skip redraw if it's already matches fullscreen frame.
          state.pending_sync.queue_container_to_redraw(window.clone());
        }

        return Ok(());
      }

      if active_drag.is_from_floating {
        update_floating_window_position(
          window,
          window.native_properties().frame,
          &nearest_monitor,
          state,
        )?;
        window.set_active_drag(None);
      } else {
        // Window is a temporary floating window that should be
        // reverted back to tiling.

        // Capture the rect the source workspace's center fills before the
        // drop mutates the tree, so the center can go to the dropped
        // window when it lands on the center band.
        let source_workspace = window.workspace();
        let center_rect =
          source_workspace.as_ref().and_then(workspace_center_rect);
        let drop_x =
          state.dispatcher.cursor_position().ok().map(|point| point.x);

        let window = drop_as_tiling_window(window, state, config)?;
        window.set_active_drag(None);

        reapply_columns_after_drop(
          source_workspace.as_ref(),
          dropped_onto_center(center_rect, drop_x),
          &window,
          state,
          config,
        )?;
      }
    }
    WindowContainer::TilingWindow(window) => {
      tracing::info!(
        "Tiling window move/resize ended: {}",
        window.as_window_container()?
      );

      let frame = window.native_properties().frame;

      // Update the window's size based on the new frame position. This
      // means we use the actual window dimensions as the source of truth.
      set_window_size(
        window.clone().into(),
        Some(LengthValue::from_px(frame.width())),
        Some(LengthValue::from_px(frame.height())),
        state,
      )?;

      window.set_active_drag(None);

      // Force a redraw of the window to snap it back to its original
      // position. This is necessary when:
      // - The window is the only tiling window in the workspace.
      // - The window is not past the movement threshold for transitioning
      //   to floating while being dragged.
      // - Resizing in a direction that doesn't change the window's tiling
      //   size.
      state.pending_sync.queue_container_to_redraw(window.clone());
    }
  }

  Ok(())
}

/// Reintegrates a window that was just dropped back into tiling into its
/// workspace's columns layout, replacing the ad-hoc splits from
/// [`drop_as_tiling_window`] with the declarative grid.
///
/// Dropped within its `source_workspace`, the window takes the center when
/// it landed on the center band (`onto_center`), otherwise it falls into
/// the nearest column by position while the center stays.
/// Dropped onto a different columns workspace, it takes that workspace's
/// center like a grid move. A no-op when neither workspace has columns.
fn reapply_columns_after_drop(
  source_workspace: Option<&Workspace>,
  onto_center: bool,
  window: &WindowContainer,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let Some(dest_workspace) = window.workspace() else {
    return Ok(());
  };

  match source_workspace {
    Some(source) if source.id() != dest_workspace.id() => {
      reapply_columns_after_move(
        source,
        &dest_workspace,
        window.id(),
        state,
        config,
      )
    }
    _ => {
      // Dropped onto the wide center → the window takes the center,
      // displacing the old one into a side column; otherwise keep the
      // pre-drop center and let the window slot in by position.
      let center = if onto_center {
        CenterChoice::Window(window.id())
      } else {
        CenterChoice::Keep
      };

      reapply_assigned_columns(&dest_workspace, center, state, config)
        .map(|_| ())
    }
  }
}

/// Handles transition from temporary floating window to tiling window on
/// drag end.
fn drop_as_tiling_window(
  moved_window: &NonTilingWindow,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  tracing::info!(
    "Tiling window drag ended: {}",
    moved_window.as_window_container()?
  );

  let mouse_pos = state.dispatcher.cursor_position()?;
  let mouse_workspace = state
    .monitor_at_point(&mouse_pos)
    .and_then(|monitor| monitor.displayed_workspace())
    .or_else(|| moved_window.workspace())
    .context("Couldn't find workspace for window drop.")?;

  let target = find_drop_target(
    &mouse_workspace,
    &mouse_pos,
    moved_window.id(),
    state,
  )?;

  // If the target parent has no children (i.e. an empty workspace), then
  // add the window directly.
  if target.sibling.is_none() {
    move_container_within_tree(
      &moved_window.clone().into(),
      &target.parent.clone().into(),
      0,
      state,
    )?;

    moved_window.set_insertion_target(None);

    return update_window_state(
      moved_window.as_window_container()?,
      WindowState::Tiling,
      state,
      config,
    );
  }

  let moved_window = update_window_state(
    moved_window.clone().into(),
    WindowState::Tiling,
    state,
    config,
  )?;

  insert_at_drop_target(
    &moved_window.as_tiling_container()?,
    target,
    state,
    config,
  )?;

  Ok(moved_window)
}

/// Moves `stack`, dragged by its title strip with Alt held, to where it
/// was released at `point`, by the same rules as a dropped window.
///
/// Dropped onto itself, it stays put.
pub fn drop_stack(
  stack: &SplitContainer,
  point: &Point,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if stack.to_rect()?.contains_point(point) {
    return Ok(());
  }

  tracing::info!("Stack dropped: {}", stack.id());

  let source_workspace = stack.workspace().context("No workspace.")?;
  let workspace = state
    .monitor_at_point(point)
    .and_then(|monitor| monitor.displayed_workspace())
    .unwrap_or_else(|| source_workspace.clone());

  let target = find_drop_target(&workspace, point, stack.id(), state)?;
  insert_at_drop_target(&stack.clone().into(), target, state, config)?;

  // The windows left behind fill the stack's old space.
  state
    .pending_sync
    .queue_container_to_redraw(source_workspace);

  reapply_assigned_columns(&workspace, CenterChoice::Keep, state, config)
    .map(|_| ())
}

/// Where a dragged container lands in the tiling tree.
struct DropTarget {
  /// Direction container the dragged container joins.
  parent: DirectionContainer,

  /// Child of `parent` the drop lands next to, and on which of its sides.
  /// `None` when `parent` has no tiling children.
  sibling: Option<(TilingContainer, DropPosition)>,

  /// Whether the drop landed on a stack's title strip, so the dragged
  /// container joins the stack as a tab.
  is_stack_drop: bool,
}

/// Finds where a container dragged to `point` on `workspace` lands. The
/// dragged container (`dragged_id`) and everything in it are ignored.
fn find_drop_target(
  workspace: &Workspace,
  point: &Point,
  dragged_id: Uuid,
  state: &WmState,
) -> anyhow::Result<DropTarget> {
  // Get the workspace, split containers, and other windows under the
  // cursor.
  let containers_at_pos = state
    .containers_at_point(&workspace.clone().into(), point)
    .into_iter()
    .filter(|container| {
      !container
        .self_and_ancestors()
        .any(|ancestor| ancestor.id() == dragged_id)
    });

  // Get the deepest direction container under the cursor.
  let deepest: DirectionContainer = containers_at_pos
    .filter_map(|container| container.as_direction_container().ok())
    .fold(workspace.clone().into(), |acc, container| {
      if container.ancestors().count() > acc.ancestors().count() {
        container
      } else {
        acc
      }
    });

  // A stack is dropped onto as a whole, ignoring any splits inside it:
  // its title strip takes the container as a tab after the shown one,
  // while its body places the container beside the stack, as it would
  // beside a window.
  let stack = outermost_stack(&deepest);
  let is_stack_drop = match &stack {
    Some(stack) => strip_contains(stack, point)?,
    None => false,
  };

  let (parent, sibling) = match stack {
    Some(stack) if is_stack_drop => {
      let shown_tab = stack.active_child();
      (stack.into(), shown_tab)
    }
    Some(stack) => {
      let parent = stack
        .parent()
        .and_then(|parent| parent.as_direction_container().ok())
        .context("Stack has no direction container parent.")?;

      (parent, Some(stack.into()))
    }
    None => (deepest, None),
  };

  let sibling = match sibling {
    Some(sibling) => Some(sibling),
    None => nearest_child(&parent, point, dragged_id)?,
  };

  let sibling = sibling
    .map(|sibling| {
      let position = drop_position(point, &sibling.to_rect()?);
      anyhow::Ok((sibling, position))
    })
    .transpose()?;

  Ok(DropTarget {
    parent,
    sibling,
    is_stack_drop,
  })
}

/// Moves `container` into the tree at `target`, splitting with the
/// sibling when dropped on its side across the parent's direction.
fn insert_at_drop_target(
  container: &TilingContainer,
  target: DropTarget,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let DropTarget {
    parent,
    sibling,
    is_stack_drop,
  } = target;

  let Some((sibling, drop_position)) = sibling else {
    move_container_within_tree(
      &container.clone().into(),
      &parent.clone().into(),
      0,
      state,
    )?;

    state.pending_sync.queue_container_to_redraw(parent);
    return Ok(());
  };

  let tiling_direction = parent.tiling_direction();

  // Only a window or a whole stack is split around; a drop beside a
  // plain split goes next to it.
  let is_stack = sibling.as_split().is_some_and(SplitContainer::is_stack);

  let should_split = !is_stack_drop
    && (sibling.is_tiling_window() || is_stack)
    && match tiling_direction {
      TilingDirection::Horizontal => {
        drop_position == DropPosition::Top
          || drop_position == DropPosition::Bottom
      }
      TilingDirection::Vertical => {
        drop_position == DropPosition::Left
          || drop_position == DropPosition::Right
      }
    };

  if should_split {
    let split_container = SplitContainer::new(
      tiling_direction.inverse(),
      config.value.gaps.clone(),
    );

    wrap_in_split_container(
      &split_container,
      &parent.clone().into(),
      &[sibling],
    )?;

    let target_index = match drop_position {
      DropPosition::Top | DropPosition::Left => 0,
      _ => 1,
    };

    move_container_within_tree(
      &container.clone().into(),
      &split_container.into(),
      target_index,
      state,
    )?;
  } else {
    let mut target_index = match drop_position {
      _ if is_stack_drop => sibling.index() + 1,
      DropPosition::Top | DropPosition::Left => sibling.index(),
      _ => sibling.index() + 1,
    };

    // The index counts the container itself while it is still a child
    // of the parent, before the sibling.
    let parent_container: Container = parent.clone().into();
    if container.parent().as_ref() == Some(&parent_container)
      && container.index() < target_index
    {
      target_index -= 1;
    }

    move_container_within_tree(
      &container.clone().into(),
      &parent_container,
      target_index,
      state,
    )?;
  }

  state.pending_sync.queue_container_to_redraw(parent);

  Ok(())
}

/// Tiling child of `parent` nearest to `point`, other than the one with
/// `excluded_id`. `None` when there is no such child.
fn nearest_child(
  parent: &DirectionContainer,
  point: &Point,
  excluded_id: Uuid,
) -> anyhow::Result<Option<TilingContainer>> {
  parent
    .children()
    .into_iter()
    .filter(|container| container.id() != excluded_id)
    .filter_map(|container| container.as_tiling_container().ok())
    .try_fold(None, |acc: Option<TilingContainer>, container| match acc {
      Some(acc) => {
        let is_nearer = acc.to_rect()?.distance_to_point(point)
          < container.to_rect()?.distance_to_point(point);

        anyhow::Ok(Some(if is_nearer { acc } else { container }))
      }
      None => Ok(Some(container)),
    })
}

/// Outermost stack holding `container` (or `container` itself), if any.
///
/// Splits inside a stack are hidden behind its shown tab, so drops go to
/// the outermost stack.
fn outermost_stack(
  container: &DirectionContainer,
) -> Option<SplitContainer> {
  container
    .self_and_ancestors()
    .filter_map(|ancestor| ancestor.as_split().cloned())
    .filter(SplitContainer::is_stack)
    .last()
}

/// Whether `point` lies on the title strip of `stack`.
///
/// Always `false` for a stack without a strip (hidden stacks, and every
/// stack on macOS).
fn strip_contains(
  stack: &SplitContainer,
  point: &Point,
) -> anyhow::Result<bool> {
  let rect = stack.to_rect()?;
  let strip_height = stack.strip_height().min(rect.height());

  Ok(point.y >= rect.y() && point.y < rect.y() + strip_height)
}

/// Represents where the window was dropped over another.
#[derive(Debug, Clone, PartialEq)]
enum DropPosition {
  Top,
  Bottom,
  Left,
  Right,
}

/// Gets the drop position for a window based on the mouse position.
///
/// This approach divides the window rect into an "X", creating four
/// triangular quadrants, to determine which side the cursor is closest to.
fn drop_position(mouse_pos: &Point, rect: &Rect) -> DropPosition {
  let delta_x = mouse_pos.x - rect.center_point().x;
  let delta_y = mouse_pos.y - rect.center_point().y;

  if delta_x.abs() > delta_y.abs() {
    // Window is in the left or right triangle.
    if delta_x > 0 {
      DropPosition::Right
    } else {
      DropPosition::Left
    }
  } else {
    // Window is in the top or bottom triangle.
    if delta_y > 0 {
      DropPosition::Bottom
    } else {
      DropPosition::Top
    }
  }
}

/// Whether a window dropped at horizontal position `drop_x` landed on the
/// wide center column, given the `center_rect` its window filled before
/// the drop. True only when the workspace has a center and `drop_x` falls
/// within that column's horizontal band, so the dropped window should take
/// the center; otherwise the pre-drop center stays and the window slots
/// into the nearest side column by position. `None` for either input (no
/// center column, or no cursor reading) never takes the center.
fn dropped_onto_center(
  center_rect: Option<Rect>,
  drop_x: Option<i32>,
) -> bool {
  let (Some(rect), Some(x)) = (center_rect, drop_x) else {
    return false;
  };

  x >= rect.x() && x < rect.x() + rect.width()
}

#[cfg(test)]
mod tests {
  use wm_common::{StackStyle, TilingDirection};
  use wm_platform::{Point, Rect};

  use super::{drop_stack, dropped_onto_center};
  use crate::{
    commands::container::attach_container,
    models::{Monitor, SplitContainer, TilingWindow, Workspace},
    test_utils::{mock_user_config, mock_wm_state},
    traits::{CommonGetters, PositionGetters, TilingDirectionGetters},
  };

  /// Ids of the children of `container`.
  fn child_ids(container: &impl CommonGetters) -> Vec<uuid::Uuid> {
    container.children().iter().map(CommonGetters::id).collect()
  }

  /// Point just inside the left (or right) edge of `window`, halfway
  /// down.
  fn edge_point(window: &TilingWindow, is_right: bool) -> Point {
    let rect = window.to_rect().unwrap();
    let x = if is_right {
      rect.x() + rect.width() - 5
    } else {
      rect.x() + 5
    };

    Point {
      x,
      y: rect.center_point().y,
    }
  }

  /// A stack dropped beside a window lands on that side of it, stays put
  /// when dropped onto itself, and splits with a window when dropped on
  /// its bottom.
  #[test]
  fn stack_drops_like_a_window() {
    let mut state = mock_wm_state();
    let config = mock_user_config();

    let outside = TilingWindow::mock().call();
    let other = TilingWindow::mock().call();
    let stack = SplitContainer::mock()
      .tiling_containers(vec![
        TilingWindow::mock().call().into(),
        TilingWindow::mock().call().into(),
      ])
      .call();
    stack.set_stack_style(Some(StackStyle::Tabbed));

    let workspace = Workspace::mock()
      .tiling_containers(vec![
        outside.clone().into(),
        stack.clone().into(),
        other.clone().into(),
      ])
      .call();
    workspace.set_tiling_direction(TilingDirection::Horizontal);

    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();
    attach_container(
      &monitor.into(),
      &state.root_container.clone().into(),
      None,
    )
    .unwrap();

    let point = edge_point(&other, true);
    drop_stack(&stack, &point, &mut state, &config).unwrap();
    assert_eq!(
      child_ids(&workspace),
      vec![outside.id(), other.id(), stack.id()]
    );

    let point = stack.to_rect().unwrap().center_point();
    drop_stack(&stack, &point, &mut state, &config).unwrap();
    assert_eq!(
      child_ids(&workspace),
      vec![outside.id(), other.id(), stack.id()]
    );

    let point = edge_point(&outside, false);
    drop_stack(&stack, &point, &mut state, &config).unwrap();
    assert_eq!(
      child_ids(&workspace),
      vec![stack.id(), outside.id(), other.id()]
    );

    let rect = other.to_rect().unwrap();
    let point = Point {
      x: rect.center_point().x,
      y: rect.y() + rect.height() - 5,
    };
    drop_stack(&stack, &point, &mut state, &config).unwrap();

    let split = other.parent().unwrap();
    assert_eq!(child_ids(&workspace), vec![outside.id(), split.id()]);
    assert_eq!(child_ids(&split), vec![other.id(), stack.id()]);
  }

  /// A center column spanning x in `[600, 1000)`.
  fn center() -> Rect {
    Rect::from_xy(600, 0, 400, 1080)
  }

  #[test]
  fn drop_within_center_band_takes_center() {
    assert!(dropped_onto_center(Some(center()), Some(600)));
    assert!(dropped_onto_center(Some(center()), Some(700)));
  }

  #[test]
  fn drop_outside_center_band_keeps_center() {
    // Left of the band, and the right edge is exclusive.
    assert!(!dropped_onto_center(Some(center()), Some(200)));
    assert!(!dropped_onto_center(Some(center()), Some(1000)));
  }

  #[test]
  fn no_center_or_no_cursor_never_takes_center() {
    assert!(!dropped_onto_center(None, Some(700)));
    assert!(!dropped_onto_center(Some(center()), None));
  }
}
