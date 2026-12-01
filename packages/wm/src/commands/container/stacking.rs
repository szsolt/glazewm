use anyhow::Context;
use wm_common::{StackStyle, StackStyleArg};

use super::{
  flatten_child_split_containers, flatten_split_container,
  wrap_in_split_container,
};
use crate::{
  commands::workspace::set_column_stack_style,
  models::{Container, SplitContainer, TilingWindow, WindowContainer},
  traits::{CommonGetters, TilingDirectionGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

/// Finds the nearest stack that holds the container, together with the
/// stack's child (the tab) that the container is in.
///
/// Returns `None` when the container is not inside a stack.
pub fn enclosing_stack(
  container: &Container,
) -> Option<(SplitContainer, Container)> {
  container.self_and_ancestors().find_map(|member| {
    member
      .parent()
      .and_then(|parent| parent.as_split().cloned())
      .filter(SplitContainer::is_stack)
      .map(|stack| (stack, member))
  })
}

/// Whether the container sits in a tab that is not the active one, in
/// any stack above it. Such containers are hidden.
pub fn is_hidden_stack_member(container: &Container) -> bool {
  container.self_and_ancestors().any(|member| {
    member
      .parent()
      .and_then(|parent| parent.as_split().cloned())
      .filter(SplitContainer::is_stack)
      .and_then(|stack| stack.active_child())
      .is_some_and(|active| Container::from(active) != member)
  })
}

/// The container itself if it is a window, else its most recently
/// focused window. This is the window a stack's tab shows and focuses.
pub fn focused_window_in(
  container: &Container,
) -> Option<WindowContainer> {
  std::iter::once(container.clone())
    .chain(container.descendant_focus_order())
    .find_map(|container| container.as_window_container().ok())
}

/// Where a new window opened next to `focused` joins a stack: the
/// stack, and the index right after the focused tab.
///
/// Returns `None` when `focused` is not inside a stack.
pub fn stack_insert_target(
  focused: &Container,
) -> Option<(Container, usize)> {
  enclosing_stack(focused)
    .map(|(stack, member)| (stack.into(), member.index() + 1))
}

/// What the `stack-style` command does to a stack's style.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackStyleChange {
  /// Sets the given style, or turns stacking off with `split`.
  Set(StackStyleArg),
  /// Moves one step along split, the default style, then on through
  /// tabbed, stacked and hidden back to split.
  Cycle,
  /// Sets the configured default style.
  Default,
}

impl StackStyleChange {
  /// Builds the change from the command's arguments. The CLI never
  /// passes both a style and `--cycle`.
  #[must_use]
  pub fn from_args(style: Option<StackStyleArg>, cycle: bool) -> Self {
    match (style, cycle) {
      (Some(style), _) => Self::Set(style),
      (None, true) => Self::Cycle,
      (None, false) => Self::Default,
    }
  }

  /// The style a stack moves to from `current`. `None` means a plain
  /// split.
  #[must_use]
  pub fn next_style(
    self,
    current: Option<StackStyle>,
    default_style: StackStyle,
  ) -> Option<StackStyle> {
    match self {
      Self::Set(style) => style.to_style(),
      Self::Cycle => StackStyle::cycle(current, default_style),
      Self::Default => Some(default_style),
    }
  }
}

/// Sets the stack style of the slot that holds `window`.
///
/// On a columns workspace this restyles the window's column in the
/// layout's spec instead (see `set_column_stack_style`).
///
/// The slot is the window's parent split, so stacks can nest. A window
/// directly under the workspace is first wrapped in a new split, unless
/// the change turns stacking off.
pub fn set_stack_style(
  window: &TilingWindow,
  change: StackStyleChange,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let workspace = window.workspace().context("No workspace.")?;

  if !set_column_stack_style(window, change, state, config)? {
    let parent_split = window
      .parent()
      .and_then(|parent| parent.as_split().cloned());

    let new_style = change.next_style(
      parent_split.as_ref().and_then(SplitContainer::stack_style),
      config.value.stacking.default_style,
    );

    // A window directly under the workspace is already a plain split, so
    // wrapping it just to turn stacking off would leave a stray split.
    if new_style.is_some() || parent_split.is_some() {
      let split = stack_slot(window, config)?;
      apply_stack_style(&split, new_style)?;
    }
  }

  // The border of the focused window depends on its stack's style.
  state
    .pending_sync
    .queue_container_to_redraw(workspace)
    .queue_focused_effect_update()
    .queue_cursor_jump();

  Ok(())
}

/// The split whose stack style `stack-style` changes for `window`: its
/// parent split, like i3's `layout` command, so a split inside a stack can
/// become a stack of its own. A window directly under the workspace is
/// wrapped in a new split first.
fn stack_slot(
  window: &TilingWindow,
  config: &UserConfig,
) -> anyhow::Result<SplitContainer> {
  let parent = window.parent().context("No parent.")?;

  if let Some(split) = parent.as_split() {
    return Ok(split.clone());
  }

  let direction = parent
    .as_direction_container()
    .map(|parent| parent.tiling_direction().inverse())?;

  let split = SplitContainer::new(direction, config.value.gaps.clone());
  wrap_in_split_container(&split, &parent, &[window.clone().into()])?;

  Ok(split)
}

/// Sets the style of `split`. Turning stacking off also removes the
/// split when it holds a single child, and merges it into its parent
/// when the two now run the same way.
fn apply_stack_style(
  split: &SplitContainer,
  style: Option<StackStyle>,
) -> anyhow::Result<()> {
  let was_stack = split.is_stack();
  split.set_stack_style(style);

  if was_stack && style.is_none() {
    let parent = split.parent().context("No parent.")?;

    if split.child_count() == 1 {
      flatten_split_container(split.clone())?;
    }

    flatten_child_split_containers(&parent)?;
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use wm_common::{StackStyle, StackStyleArg, TilingDirection};
  use wm_platform::Direction;

  use super::*;
  use crate::{
    commands::window::move_window_in_direction,
    models::{
      Container, Monitor, SplitContainer, TilingContainer, TilingWindow,
      Workspace,
    },
    test_utils::{mock_user_config, mock_wm_state},
    traits::PositionGetters,
  };

  /// Builds `H[a, b, c]` on a workspace and returns the windows.
  fn three_windows(
  ) -> (Workspace, TilingWindow, TilingWindow, TilingWindow) {
    let a = TilingWindow::mock().call();
    let b = TilingWindow::mock().call();
    let c = TilingWindow::mock().call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![
        a.clone().into(),
        b.clone().into(),
        c.clone().into(),
      ])
      .call();

    (workspace, a, b, c)
  }

  #[test]
  fn stacking_a_window_under_the_workspace_wraps_it() {
    let (workspace, a, _, _) = three_windows();
    let mut state = mock_wm_state();
    let config = mock_user_config();

    set_stack_style(
      &a,
      StackStyleChange::Set(StackStyleArg::Stacked),
      &mut state,
      &config,
    )
    .unwrap();

    let stack = a.parent().unwrap().as_split().cloned().unwrap();
    assert_eq!(stack.stack_style(), Some(StackStyle::Stacked));
    assert_eq!(stack.tiling_direction(), TilingDirection::Vertical);
    assert_eq!(workspace.tiling_children().count(), 3);
  }

  #[test]
  fn stack_children_fill_the_stack_below_the_strip() {
    let a = TilingWindow::mock().call();
    let b = TilingWindow::mock().call();
    let split = SplitContainer::mock()
      .tiling_containers(vec![a.clone().into(), b.clone().into()])
      .call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![split.clone().into()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![workspace]).call();

    let split_rect = split.to_rect().unwrap();

    for (style, rows) in [
      (StackStyle::Tabbed, 1),
      (StackStyle::Stacked, 2),
      (StackStyle::Hidden, 0),
    ] {
      split.set_stack_style(Some(style));
      let strip = rows * crate::models::STACK_ROW_HEIGHT;

      for window in [&a, &b] {
        let rect = window.to_rect().unwrap();
        assert_eq!(rect.x(), split_rect.x());
        assert_eq!(rect.y(), split_rect.y() + strip);
        assert_eq!(rect.width(), split_rect.width());
        assert_eq!(rect.height(), split_rect.height() - strip);
      }
    }
  }

  #[test]
  fn only_the_focused_tab_is_visible() {
    let a = TilingWindow::mock().call();
    let b = TilingWindow::mock().call();
    let split = SplitContainer::mock()
      .tiling_containers(vec![a.clone().into(), b.clone().into()])
      .call();
    let _workspace = Workspace::mock()
      .tiling_containers(vec![split.clone().into()])
      .call();
    split.set_stack_style(Some(StackStyle::Tabbed));

    crate::commands::container::set_focused_descendant(
      &b.clone().into(),
      None,
    );

    assert!(is_hidden_stack_member(&a.clone().into()));
    assert!(!is_hidden_stack_member(&b.clone().into()));
  }

  #[test]
  fn split_restores_direction_and_drops_a_one_window_stack() {
    let (workspace, a, _, _) = three_windows();
    let mut state = mock_wm_state();
    let config = mock_user_config();

    set_stack_style(&a, StackStyleChange::Cycle, &mut state, &config)
      .unwrap();
    assert!(a.parent().unwrap().as_split().is_some());

    // Tabbed -> stacked -> hidden -> split.
    for _ in 0..3 {
      set_stack_style(&a, StackStyleChange::Cycle, &mut state, &config)
        .unwrap();
    }

    assert_eq!(a.parent().unwrap(), workspace.clone().into());
    assert_eq!(workspace.tiling_children().count(), 3);
  }

  #[test]
  fn stacking_a_split_inside_a_stack_nests_a_stack() {
    let a = TilingWindow::mock().call();
    let b = TilingWindow::mock().call();
    let c = TilingWindow::mock().call();
    let inner = SplitContainer::mock()
      .tiling_containers(vec![b.clone().into(), c.clone().into()])
      .call();
    let outer = SplitContainer::mock()
      .tiling_containers(vec![
        a.clone().into(),
        TilingContainer::from(inner.clone()),
      ])
      .call();
    let _workspace = Workspace::mock()
      .tiling_containers(vec![outer.clone().into()])
      .call();
    outer.set_stack_style(Some(StackStyle::Tabbed));

    let mut state = mock_wm_state();
    let config = mock_user_config();

    set_stack_style(
      &b,
      StackStyleChange::Set(StackStyleArg::Hidden),
      &mut state,
      &config,
    )
    .unwrap();

    assert_eq!(outer.stack_style(), Some(StackStyle::Tabbed));
    assert_eq!(inner.stack_style(), Some(StackStyle::Hidden));
  }

  #[test]
  fn moving_reorders_along_the_stack_direction() {
    for (style, forward) in [
      (StackStyle::Tabbed, Direction::Right),
      (StackStyle::Stacked, Direction::Down),
      (StackStyle::Hidden, Direction::Down),
    ] {
      let a = TilingWindow::mock().call();
      let b = TilingWindow::mock().call();
      let c = TilingWindow::mock().call();
      let split = SplitContainer::mock()
        .tiling_containers(vec![
          a.clone().into(),
          b.clone().into(),
          c.clone().into(),
        ])
        .call();
      let workspace = Workspace::mock()
        .tiling_containers(vec![split.clone().into()])
        .call();
      let _monitor = Monitor::mock().workspaces(vec![workspace]).call();
      split.set_stack_style(Some(style));

      let mut state = mock_wm_state();
      let config = mock_user_config();

      move_window_in_direction(
        a.clone().into(),
        &forward,
        &mut state,
        &config,
      )
      .unwrap();

      let order = split.tiling_children().map(|child| child.id());
      assert_eq!(order.collect::<Vec<_>>(), vec![b.id(), a.id(), c.id()]);
    }
  }

  #[test]
  fn a_stack_running_the_same_way_as_its_parent_is_kept() {
    for style in [StackStyle::Tabbed, StackStyle::Stacked] {
      let a = TilingWindow::mock().call();
      let b = TilingWindow::mock().call();
      let c = TilingWindow::mock().call();
      let stack = SplitContainer::mock()
        .tiling_containers(vec![b.clone().into(), c.clone().into()])
        .call();
      // A stack wrapped in a redundant split of the same direction.
      let wrapper = SplitContainer::mock()
        .tiling_containers(vec![stack.clone().into()])
        .call();
      let workspace = Workspace::mock()
        .tiling_containers(vec![a.clone().into(), wrapper.clone().into()])
        .call();
      stack.set_stack_style(Some(style));
      workspace.set_tiling_direction(stack.tiling_direction());
      wrapper.set_tiling_direction(stack.tiling_direction());

      flatten_child_split_containers(&workspace.clone().into()).unwrap();

      assert_eq!(b.parent().unwrap(), stack.clone().into());
      assert_eq!(stack.parent().unwrap(), workspace.clone().into());
      assert_eq!(stack.stack_style(), Some(style));
    }
  }

  #[test]
  fn new_window_target_is_right_after_the_focused_tab() {
    let a = TilingWindow::mock().call();
    let b = TilingWindow::mock().call();
    let split = SplitContainer::mock()
      .tiling_containers(vec![a.clone().into(), b.clone().into()])
      .call();
    let _workspace = Workspace::mock()
      .tiling_containers(vec![split.clone().into()])
      .call();

    assert!(stack_insert_target(&a.clone().into()).is_none());

    split.set_stack_style(Some(StackStyle::Tabbed));
    let (parent, index) = stack_insert_target(&a.clone().into()).unwrap();

    assert_eq!(parent, split.into());
    assert_eq!(index, 1);
  }

  #[test]
  fn split_on_a_window_under_the_workspace_adds_no_split() {
    let (workspace, a, _, _) = three_windows();
    let mut state = mock_wm_state();
    let config = mock_user_config();

    set_stack_style(
      &a,
      StackStyleChange::Set(StackStyleArg::Split),
      &mut state,
      &config,
    )
    .unwrap();

    assert_eq!(a.parent().unwrap(), workspace.clone().into());
    assert!(workspace.children().iter().all(Container::is_tiling_window));
  }

  #[test]
  fn style_change_from_args_and_next_style() {
    let tabbed = Some(StackStyle::Tabbed);

    assert_eq!(
      StackStyleChange::from_args(Some(StackStyleArg::Hidden), false)
        .next_style(tabbed, StackStyle::Tabbed),
      Some(StackStyle::Hidden)
    );
    assert_eq!(
      StackStyleChange::from_args(Some(StackStyleArg::Split), false)
        .next_style(tabbed, StackStyle::Tabbed),
      None
    );
    assert_eq!(
      StackStyleChange::from_args(None, true)
        .next_style(tabbed, StackStyle::Hidden),
      Some(StackStyle::Stacked)
    );
    assert_eq!(
      StackStyleChange::from_args(None, true)
        .next_style(None, StackStyle::Hidden),
      Some(StackStyle::Hidden)
    );
    assert_eq!(
      StackStyleChange::from_args(None, false)
        .next_style(tabbed, StackStyle::Stacked),
      Some(StackStyle::Stacked)
    );
  }
}
