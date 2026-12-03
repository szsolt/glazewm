//! The dwindle layout: each new tiling window splits the focused window in
//! half, along its longer side.

use anyhow::Context;
use wm_common::TilingDirection;

use super::{is_dwindle, retile_in_row, tiling_windows_on_screen};
use crate::{
  commands::container::{
    flatten_child_split_containers, flatten_split_container,
    stack_insert_target, wrap_in_split_container,
  },
  models::{
    Container, SplitContainer, TilingContainer, TilingWindow, Workspace,
  },
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters,
    TilingSizeGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

/// Where a tiling window goes on a dwindle workspace: right after the
/// workspace's focused tiling window (the anchor), which it splits in
/// half.
///
/// Made in two steps so every way a window enters a workspace (a new
/// window, `move --workspace`, floating back to tiling) can attach it with
/// its own helper in between: [`DwindleInsert::prepare`] picks the spot,
/// the caller attaches the window at [`DwindleInsert::target`], then
/// [`DwindleInsert::finish`] sets the exact halves.
///
/// When the anchor is inside a stack, the window joins that stack as a
/// new tab right after the anchor's tab instead, and nothing is halved.
#[derive(Debug)]
pub struct DwindleInsert {
  parent: Container,
  index: usize,
  /// The window being split and its parent's sizes, or `None` when the
  /// window joins a stack.
  halving: Option<Halving>,
}

/// What [`DwindleInsert::finish`] needs to split the anchor in half.
#[derive(Debug)]
struct Halving {
  anchor: TilingWindow,
  /// Tiling sizes of the target parent's children before the window is
  /// attached, so `finish` can undo the even re-spread `attach_container`
  /// does.
  sizes: Vec<(TilingContainer, f32)>,
}

impl DwindleInsert {
  /// Picks where a tiling window entering `workspace` should go.
  ///
  /// Returns `None` when the workspace isn't dwindle or has no tiling
  /// window; callers then use their usual spot.
  ///
  /// When the anchor's parent tiles the other way, this wraps the anchor
  /// in a new split right away, so call it just before attaching.
  pub fn prepare(
    workspace: &Workspace,
    config: &UserConfig,
  ) -> anyhow::Result<Option<Self>> {
    if !is_dwindle(workspace, config)? {
      return Ok(None);
    }

    let Some(anchor) = workspace
      .descendant_focus_order()
      .find_map(|container| container.as_tiling_window().cloned())
    else {
      return Ok(None);
    };

    if let Some((parent, index)) =
      stack_insert_target(&anchor.clone().into())
    {
      return Ok(Some(Self {
        parent,
        index,
        halving: None,
      }));
    }

    let rect = anchor.to_rect()?;
    let direction = if rect.width() >= rect.height() {
      TilingDirection::Horizontal
    } else {
      TilingDirection::Vertical
    };

    let parent = anchor
      .direction_container()
      .context("No direction container.")?;

    // Alone in its parent, the anchor can just turn the parent around
    // instead of adding a split level.
    if parent.tiling_direction() == direction
      || anchor.tiling_siblings().count() == 0
    {
      parent.set_tiling_direction(direction);
      let sizes = sizes_of(&parent.clone().into());

      return Ok(Some(Self {
        parent: parent.into(),
        index: anchor.index() + 1,
        halving: Some(Halving { anchor, sizes }),
      }));
    }

    let split = SplitContainer::new(direction, config.value.gaps.clone());
    wrap_in_split_container(
      &split,
      &parent.into(),
      &[anchor.clone().into()],
    )?;

    let split: Container = split.into();
    let sizes = sizes_of(&split);

    Ok(Some(Self {
      parent: split,
      index: 1,
      halving: Some(Halving { anchor, sizes }),
    }))
  }

  /// Parent and index to attach the window at.
  pub fn target(&self) -> (Container, usize) {
    (self.parent.clone(), self.index)
  }

  /// Sets the sizes once `window` is attached at [`Self::target`]: the
  /// anchor and the window share the anchor's old size equally, and every
  /// other sibling keeps its size. A no-op when the window joined a
  /// stack.
  pub fn finish(&self, window: &TilingContainer) {
    let Some(Halving { anchor, sizes }) = &self.halving else {
      return;
    };

    let mut anchor_size = 1.0;

    for (container, size) in sizes {
      if container.id() == anchor.id() {
        anchor_size = *size;
      } else {
        container.set_tiling_size(*size);
      }
    }

    anchor.set_tiling_size(anchor_size / 2.0);
    window.set_tiling_size(anchor_size / 2.0);
  }
}

/// Tiling sizes of a container's tiling children.
fn sizes_of(parent: &Container) -> Vec<(TilingContainer, f32)> {
  parent
    .tiling_children()
    .map(|child| {
      let size = child.tiling_size();
      (child, size)
    })
    .collect()
}

/// Rebuilds the workspace's tiling windows into a dwindle spiral, as if
/// they had been opened one by one on a dwindle workspace: the focused
/// window takes the first half along the workspace's longer side, the
/// next window in on-screen order half of what is left, and so on. Every
/// existing split and stack is removed.
pub fn retile_dwindle(
  workspace: &Workspace,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let mut windows = tiling_windows_on_screen(workspace);
  let focused = workspace
    .descendant_focus_order()
    .find_map(|container| container.as_tiling_window().cloned());

  if let Some(index) = focused.and_then(|focused| {
    windows
      .iter()
      .position(|window| window.id() == focused.id())
  }) {
    let focused = windows.remove(index);
    windows.insert(0, focused);
  }

  // Start from one flat row, then nest the spiral into it.
  retile_in_row(workspace, windows.clone(), state, config)?;

  let Some((last, placed)) = windows.split_last() else {
    return Ok(());
  };

  let rect = workspace.to_rect()?;
  let (mut width, mut height) = (rect.width(), rect.height());
  let longer_side = |width: i32, height: i32| {
    if width >= height {
      TilingDirection::Horizontal
    } else {
      TilingDirection::Vertical
    }
  };

  let mut direction = longer_side(width, height);
  workspace.set_tiling_direction(direction.clone());
  let mut parent: Container = workspace.clone().into();
  // Share of `parent` still held by the windows not yet placed.
  let mut remaining = 1.0;

  for (index, window) in placed.iter().enumerate() {
    window.set_tiling_size(remaining / 2.0);
    remaining /= 2.0;

    match direction {
      TilingDirection::Horizontal => width /= 2,
      TilingDirection::Vertical => height /= 2,
    }

    // The rest splits along its own longer side. Running the same way
    // as `parent`, it just keeps going there; otherwise it needs its own
    // split, unless only one window is left.
    let next_direction = longer_side(width, height);
    if next_direction != direction && index + 2 < windows.len() {
      let split = SplitContainer::new(
        next_direction.clone(),
        config.value.gaps.clone(),
      );
      let unplaced = windows[index + 1..]
        .iter()
        .map(|window| window.clone().into())
        .collect::<Vec<TilingContainer>>();

      wrap_in_split_container(&split, &parent, &unplaced)?;
      split.set_tiling_size(remaining);

      parent = split.into();
      remaining = 1.0;
      direction = next_direction;
    }
  }

  last.set_tiling_size(remaining);

  Ok(())
}

/// Flattens every split on a dwindle workspace that is left holding a
/// single child, so a closed window's space goes back to the window it
/// was split from and the next split happens where the user expects.
///
/// A no-op on other layouts.
pub fn flatten_dwindle_leftovers(
  workspace: &Workspace,
  config: &UserConfig,
) -> anyhow::Result<()> {
  if !is_dwindle(workspace, config)? {
    return Ok(());
  }

  // Flattening can leave a same-direction split behind in the parent,
  // which `flatten_child_split_containers` merges; repeat until stable.
  while let Some(split) = workspace.descendants().find_map(|container| {
    container
      .as_split()
      .filter(|split| split.child_count() == 1 && !split.is_stack())
      .cloned()
  }) {
    let parent = split.parent().context("No parent.")?;
    flatten_split_container(split)?;
    flatten_child_split_containers(&parent)?;
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use wm_common::{
    ParsedConfig, StackStyleArg, TilingDirection, WorkspaceLayout,
  };

  use super::{flatten_dwindle_leftovers, DwindleInsert};
  use crate::{
    commands::{
      container::{
        attach_container, set_focused_descendant, set_stack_style,
        StackStyleChange,
      },
      window::unmanage_window,
      workspace::{
        assign_columns, assign_dwindle, effective_layout,
        reapply_assigned_columns, unassign_columns, CenterChoice,
      },
    },
    models::{
      Container, Monitor, TilingContainer, TilingWindow, Workspace,
    },
    test_utils::mock_wm_state,
    traits::{CommonGetters, TilingDirectionGetters, TilingSizeGetters},
    user_config::UserConfig,
    wm_state::WmState,
  };

  /// A config parsed from `yaml`.
  fn config(yaml: &str) -> UserConfig {
    let value: ParsedConfig = serde_yaml::from_str(yaml).unwrap();
    UserConfig::mock(value)
  }

  /// A config whose default layout is dwindle.
  fn dwindle_config() -> UserConfig {
    config("general:\n  default_layout: dwindle\n")
  }

  /// A live workspace (1680x1000 working area) holding `count` tiling
  /// windows side by side, the first one focused.
  fn setup(count: usize) -> (WmState, Workspace, Vec<TilingWindow>) {
    let state = mock_wm_state();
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

    let monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();
    attach_container(
      &monitor.into(),
      &state.root_container.clone().into(),
      None,
    )
    .unwrap();

    if let Some(first) = windows.first() {
      set_focused_descendant(&first.clone().into(), None);
    }

    (state, workspace, windows)
  }

  /// Opens a new tiling window the way `create_window` does on a dwindle
  /// workspace, and focuses it.
  fn open(workspace: &Workspace, config: &UserConfig) -> TilingWindow {
    let dwindle = DwindleInsert::prepare(workspace, config)
      .unwrap()
      .expect("Workspace should be dwindle.");

    let window = TilingWindow::mock().call();
    let (parent, index) = dwindle.target();
    attach_container(&window.clone().into(), &parent, Some(index))
      .unwrap();
    dwindle.finish(&window.clone().into());
    set_focused_descendant(&window.clone().into(), None);

    window
  }

  fn assert_size(container: &impl TilingSizeGetters, expected: f32) {
    let size = container.tiling_size();
    assert!((size - expected).abs() < 1e-4, "size {size} != {expected}");
  }

  #[test]
  fn default_layout_picks_dwindle() {
    let (_state, workspace, _) = setup(1);

    let layout = effective_layout(&workspace, &dwindle_config()).unwrap();
    assert_eq!(layout, WorkspaceLayout::Dwindle);

    let plain = effective_layout(&workspace, &config("{}")).unwrap();
    assert_eq!(plain, WorkspaceLayout::Plain);
  }

  #[test]
  fn monitor_rule_beats_default_layout() {
    let (_state, workspace, _) = setup(1);
    let config = config(
      "general:\n  default_layout: dwindle\n  default_columns:\n    - min_aspect_ratio: 1.5\n      spec: none\n",
    );

    let layout = effective_layout(&workspace, &config).unwrap();
    assert_eq!(layout, WorkspaceLayout::Plain);
  }

  #[test]
  fn monitor_rule_picks_dwindle() {
    let (_state, workspace, _) = setup(1);
    let config = config(
      "general:\n  default_columns:\n    - min_aspect_ratio: 1.5\n      layout: dwindle\n",
    );

    let layout = effective_layout(&workspace, &config).unwrap();
    assert_eq!(layout, WorkspaceLayout::Dwindle);
  }

  #[test]
  fn workspace_config_beats_monitor_rule() {
    let (_state, workspace, _) = setup(1);
    let config = config(
      "general:\n  default_columns:\n    - min_aspect_ratio: 1.5\n      spec: '*,C,*'\n",
    );

    let mut workspace_config = workspace.config();
    workspace_config.layout = Some(wm_common::NamedLayout::Dwindle);
    workspace.set_config(workspace_config);

    let layout = effective_layout(&workspace, &config).unwrap();
    assert_eq!(layout, WorkspaceLayout::Dwindle);
  }

  #[test]
  fn runtime_choice_wins_until_unassigned() {
    let (mut state, workspace, _) = setup(2);
    let config = dwindle_config();

    assign_columns(
      &workspace,
      "*,*",
      0.6,
      &wm_common::ColumnBias::Left,
      &mut state,
      &config,
    )
    .unwrap();
    assert!(matches!(
      effective_layout(&workspace, &config).unwrap(),
      WorkspaceLayout::Columns(_)
    ));

    unassign_columns(&workspace);
    assert_eq!(
      effective_layout(&workspace, &config).unwrap(),
      WorkspaceLayout::Dwindle
    );

    let plain = self::config("{}");
    assign_dwindle(&workspace);
    assert_eq!(
      effective_layout(&workspace, &plain).unwrap(),
      WorkspaceLayout::Dwindle
    );
  }

  #[test]
  fn columns_reapply_skips_dwindle() {
    let (mut state, workspace, _) = setup(3);
    let config = dwindle_config();

    let reapplied = reapply_assigned_columns(
      &workspace,
      CenterChoice::Focused,
      &mut state,
      &config,
    )
    .unwrap();
    assert!(!reapplied);
  }

  #[test]
  fn not_dwindle_returns_none() {
    let (_state, workspace, _) = setup(1);

    let dwindle =
      DwindleInsert::prepare(&workspace, &config("{}")).unwrap();
    assert!(dwindle.is_none());
  }

  /// A wide window splits side by side into exact halves.
  #[test]
  fn wide_window_splits_horizontally() {
    let (_state, workspace, windows) = setup(1);
    let config = dwindle_config();

    let new = open(&workspace, &config);

    assert_eq!(workspace.tiling_direction(), TilingDirection::Horizontal);
    assert_eq!(new.parent(), Some(workspace.clone().into()));
    assert_eq!(new.index(), 1);
    assert_size(&windows[0], 0.5);
    assert_size(&new, 0.5);
  }

  /// Splitting along the parent's direction keeps the other siblings'
  /// sizes and halves the focused one.
  #[test]
  fn same_direction_split_keeps_sibling_sizes() {
    let (_state, workspace, windows) = setup(2);
    let config = dwindle_config();
    windows[0].set_tiling_size(0.8);
    windows[1].set_tiling_size(0.2);

    let new = open(&workspace, &config);

    assert_eq!(new.index(), 1);
    assert_size(&windows[0], 0.4);
    assert_size(&new, 0.4);
    assert_size(&windows[1], 0.2);
  }

  /// Three windows end up as left half, top right and bottom right.
  #[test]
  fn repeated_opens_build_the_spiral() {
    let (_state, workspace, windows) = setup(1);
    let config = dwindle_config();

    let second = open(&workspace, &config);
    let third = open(&workspace, &config);

    // H[first, V[second, third]]
    let split = third.parent().unwrap();
    let split = split.as_split().unwrap();
    assert_eq!(split.tiling_direction(), TilingDirection::Vertical);
    assert_eq!(split.parent(), Some(workspace.clone().into()));
    assert_eq!(second.parent(), Some(split.clone().into()));
    assert_eq!(second.index(), 0);
    assert_eq!(third.index(), 1);
    assert_size(&windows[0], 0.5);
    assert_size(split, 0.5);
    assert_size(&second, 0.5);
    assert_size(&third, 0.5);
  }

  /// Closing a window flattens the split it leaves behind, giving its
  /// space back to the window it was split from.
  #[test]
  fn close_gives_space_back() {
    let (mut state, workspace, windows) = setup(1);
    let config = dwindle_config();

    let second = open(&workspace, &config);
    let third = open(&workspace, &config);

    unmanage_window(third.into(), &mut state).unwrap();
    flatten_dwindle_leftovers(&workspace, &config).unwrap();

    let children = workspace.children();
    assert_eq!(children.len(), 2);
    assert!(children.iter().all(Container::is_tiling_window));
    assert_eq!(second.parent(), Some(workspace.clone().into()));
    assert_size(&windows[0], 0.5);
    assert_size(&second, 0.5);
  }

  /// A window opened while the focused window sits alone in a stack
  /// joins that stack as its next tab instead of splitting it.
  #[test]
  fn open_beside_a_one_window_stack_joins_it() {
    let (mut state, workspace, windows) = setup(1);
    let config = dwindle_config();

    set_stack_style(
      &windows[0],
      StackStyleChange::Set(StackStyleArg::Tabbed),
      &mut state,
      &config,
    )
    .unwrap();
    let stack = windows[0].parent().unwrap();

    let new = open(&workspace, &config);

    assert_eq!(new.parent(), Some(stack.clone()));
    assert_eq!(new.index(), 1);
    assert_eq!(workspace.tiling_children().count(), 1);
  }
}
