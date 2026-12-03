use std::{collections::HashMap, fs, mem, path::PathBuf};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use wm_common::{
  StackStyle, TilingDirection, WindowState, WorkspaceLayout,
};
use wm_platform::WindowId;

use crate::{
  commands::{
    container::{
      move_container_within_tree, set_focused_descendant,
      wrap_in_split_container,
    },
    window::{move_window_to_workspace, update_window_state},
    workspace::{
      activate_workspace, deactivate_workspace, effective_layout,
      restore_focus_order, retile_dwindle,
    },
  },
  models::{
    Container, SplitContainer, TilingContainer, TilingWindow,
    WindowContainer, Workspace, WorkspaceTarget,
  },
  traits::{
    CommonGetters, TilingDirectionGetters, TilingSizeGetters,
    WindowGetters,
  },
  user_config::UserConfig,
  wm_state::WmState,
};

/// Where windows and workspaces were when the WM last ran, so a restart
/// can put them back.
///
/// Saved to `state.json` next to the user config.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct Session {
  /// Active workspaces, in the order monitors list them.
  pub workspaces: Vec<SavedWorkspace>,

  /// Managed windows, in tree order. Workspaces refer to them by their
  /// position in this list.
  pub windows: Vec<SavedWindow>,
}

/// An active workspace, its layout and how its tiling windows were
/// arranged.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SavedWorkspace {
  pub name: String,

  /// Index of the monitor showing the workspace.
  pub monitor_index: usize,

  /// Whether the workspace was the one shown on its monitor.
  pub is_displayed: bool,

  /// Layout set by a command such as `cycle-layout`. `None` means the
  /// workspace followed its config.
  pub layout: Option<WorkspaceLayout>,

  pub direction: TilingDirection,

  /// The workspace's tiling children, splits and stacks included.
  pub tiling: Vec<SavedTiling>,

  /// The window a column layout keeps in its center column.
  pub center: Option<usize>,

  /// The workspace's windows, most recently focused first. Decides which
  /// window each stack shows.
  pub focus_order: Vec<usize>,
}

/// A tiling container saved as part of a workspace's tree.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SavedTiling {
  Window {
    /// Position of the window in `Session::windows`.
    window: usize,
    size: f32,
  },
  Split {
    /// Direction of the split when it is not a stack.
    direction: TilingDirection,
    stack_style: Option<StackStyle>,
    size: f32,
    children: Vec<SavedTiling>,
  },
}

/// A managed window and where it lived.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct SavedWindow {
  pub id: WindowId,

  /// Guards against a closed window's handle being reused by another
  /// program.
  pub process_name: String,

  pub workspace: String,
  pub state: WindowState,
}

impl Session {
  /// Records the current workspaces and windows.
  pub fn capture(state: &WmState) -> Self {
    let live_windows = state
      .windows()
      .into_iter()
      .filter_map(|window| {
        let saved = SavedWindow {
          id: window.native().id(),
          process_name: window.native_properties().process_name,
          workspace: window.workspace()?.config().name,
          state: window.state(),
        };
        Some((window.id(), saved))
      })
      .collect::<Vec<_>>();

    let window_index = live_windows
      .iter()
      .enumerate()
      .map(|(index, (id, _))| (*id, index))
      .collect::<HashMap<_, _>>();

    let index_of =
      |container: &Container| window_index.get(&container.id()).copied();

    let workspaces = state
      .monitors()
      .iter()
      .flat_map(|monitor| {
        monitor
          .workspaces()
          .into_iter()
          .map(|workspace| SavedWorkspace {
            name: workspace.config().name,
            monitor_index: monitor.index(),
            is_displayed: workspace.is_displayed(),
            layout: workspace.assigned_layout(),
            direction: workspace.tiling_direction(),
            tiling: capture_tiling(&workspace.clone().into(), &index_of),
            center: workspace
              .center_window_id()
              .and_then(|id| {
                workspace.descendants().find(|child| child.id() == id)
              })
              .and_then(|window| index_of(&window)),
            focus_order: workspace
              .descendant_focus_order()
              .filter_map(|container| index_of(&container))
              .collect(),
          })
      })
      .collect();

    Self {
      workspaces,
      windows: live_windows.into_iter().map(|(_, saved)| saved).collect(),
    }
  }

  /// Path of the session file, next to the user config.
  pub fn path(config: &UserConfig) -> PathBuf {
    config.path.with_file_name("state.json")
  }

  /// Reads the session file. Returns `None` if there is none.
  pub fn load(config: &UserConfig) -> anyhow::Result<Option<Self>> {
    let path = Self::path(config);

    if !path.exists() {
      return Ok(None);
    }

    let content = fs::read_to_string(&path)
      .with_context(|| format!("Failed to read {}.", path.display()))?;

    serde_json::from_str(&content)
      .map(Some)
      .with_context(|| format!("Failed to parse {}.", path.display()))
  }

  /// Writes the session file.
  pub fn save(&self, config: &UserConfig) -> anyhow::Result<()> {
    let path = Self::path(config);

    fs::write(&path, serde_json::to_string_pretty(self)?)
      .with_context(|| format!("Failed to write {}.", path.display()))
  }

  /// Position in `windows` of the saved entry for a window, if any.
  pub fn window_index(
    &self,
    id: WindowId,
    process_name: &str,
  ) -> Option<usize> {
    self.windows.iter().position(|saved| {
      saved.id == id && saved.process_name == process_name
    })
  }

  /// Activates the saved workspaces on their monitors and gives them back
  /// their runtime layouts. Call before managing windows, so restored
  /// windows have their workspace to go to.
  ///
  /// Workspaces that no longer exist in the config, or whose monitor is
  /// gone, are skipped.
  pub fn restore_workspaces(
    &self,
    state: &mut WmState,
    config: &UserConfig,
  ) {
    for saved in &self.workspaces {
      if state.workspace_by_name(&saved.name).is_none() {
        let Some(monitor) =
          state.monitors().get(saved.monitor_index).cloned()
        else {
          continue;
        };

        if let Err(err) = activate_workspace(
          Some(&saved.name),
          Some(monitor),
          state,
          config,
        ) {
          tracing::warn!(
            "Not restoring workspace '{}': {err:?}",
            saved.name
          );
          continue;
        }
      }

      if let Some(workspace) = state.workspace_by_name(&saved.name) {
        workspace.set_assigned_layout(saved.layout.clone());
      }
    }
  }

  /// Puts managed windows back the way the session had them: their state
  /// (tiling, floating or fullscreen), their workspace even if a window
  /// rule moved them, their place in splits and stacks, and which
  /// workspace each monitor shows. Empty workspaces that startup created
  /// but the session did not show are removed.
  ///
  /// `windows` pairs each restored window with its position in
  /// `Session::windows`.
  pub fn restore_layout(
    &self,
    windows: Vec<(usize, WindowContainer)>,
    state: &mut WmState,
    config: &UserConfig,
  ) -> anyhow::Result<()> {
    let mut tiling_windows = HashMap::new();

    for (index, window) in windows {
      let saved = &self.windows[index];
      let window = restore_window(window, saved, state, config)?;

      if let WindowContainer::TilingWindow(window) = window {
        tiling_windows.insert(index, window);
      }
    }

    for saved in &self.workspaces {
      if let Some(workspace) = state.workspace_by_name(&saved.name) {
        restore_tiling(&workspace, saved, &tiling_windows, state, config)?;
      }
    }

    for saved in self.workspaces.iter().filter(|saved| saved.is_displayed)
    {
      if let Some(workspace) = state.workspace_by_name(&saved.name) {
        let monitor = workspace.monitor().context("No monitor.")?;
        set_focused_descendant(&workspace.into(), Some(&monitor.into()));
      }
    }

    for workspace in state.workspaces() {
      if !workspace.is_displayed()
        && !workspace.has_children()
        && !workspace.config().keep_alive
      {
        deactivate_workspace(workspace, state)?;
      }
    }

    Ok(())
  }
}

/// Saves the tiling children of a container, recursing into splits.
fn capture_tiling(
  container: &Container,
  index_of: &impl Fn(&Container) -> Option<usize>,
) -> Vec<SavedTiling> {
  container
    .tiling_children()
    .filter_map(|child| match &child {
      TilingContainer::TilingWindow(window) => Some(SavedTiling::Window {
        window: index_of(&window.clone().into())?,
        size: window.tiling_size(),
      }),
      TilingContainer::Split(split) => Some(SavedTiling::Split {
        direction: split.unstacked_direction(),
        stack_style: split.stack_style(),
        size: split.tiling_size(),
        children: capture_tiling(&split.clone().into(), index_of),
      }),
    })
    .collect()
}

/// Gives a restored window its saved state and moves it back to its saved
/// workspace. Returns the window, which is a new container if its state
/// changed between tiling and non-tiling.
///
/// Minimized windows are left alone, since the OS decides whether they
/// are minimized.
fn restore_window(
  window: WindowContainer,
  saved: &SavedWindow,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<WindowContainer> {
  let current = window.state();
  let is_restorable = mem::discriminant(&current)
    != mem::discriminant(&saved.state)
    && current != WindowState::Minimized
    && saved.state != WindowState::Minimized;

  let window = if is_restorable {
    update_window_state(window, saved.state.clone(), state, config)?
  } else {
    window
  };

  let is_moved = window
    .workspace()
    .is_some_and(|workspace| workspace.config().name != saved.workspace);

  if is_moved && state.workspace_by_name(&saved.workspace).is_some() {
    move_window_to_workspace(
      window.clone(),
      WorkspaceTarget::Name(saved.workspace.clone()),
      state,
      config,
    )?;
  }

  Ok(window)
}

/// A saved tiling container matched to the live windows that still
/// exist.
enum LiveTiling {
  Window(TilingWindow, f32),
  Split {
    direction: TilingDirection,
    stack_style: Option<StackStyle>,
    size: f32,
    children: Vec<LiveTiling>,
  },
}

impl LiveTiling {
  /// Matches saved containers to live windows. Windows that are gone are
  /// dropped, as are splits left empty; a plain split left with one child
  /// is replaced by that child.
  fn resolve(
    saved: &[SavedTiling],
    windows: &HashMap<usize, TilingWindow>,
  ) -> Vec<Self> {
    saved
      .iter()
      .filter_map(|saved| match saved {
        SavedTiling::Window { window, size } => {
          Some(Self::Window(windows.get(window)?.clone(), *size))
        }
        SavedTiling::Split {
          direction,
          stack_style,
          size,
          children,
        } => {
          let mut children = Self::resolve(children, windows);

          match (children.len(), stack_style) {
            (0, _) => None,
            (1, None) => {
              children.pop().map(|child| child.with_size(*size))
            }
            _ => Some(Self::Split {
              direction: direction.clone(),
              stack_style: *stack_style,
              size: *size,
              children,
            }),
          }
        }
      })
      .collect()
  }

  /// The saved size, relative to the container's siblings.
  fn size(&self) -> f32 {
    match self {
      Self::Window(_, size) | Self::Split { size, .. } => *size,
    }
  }

  /// The same container with a different saved size.
  fn with_size(self, size: f32) -> Self {
    match self {
      Self::Window(window, _) => Self::Window(window, size),
      Self::Split {
        direction,
        stack_style,
        children,
        ..
      } => Self::Split {
        direction,
        stack_style,
        size,
        children,
      },
    }
  }

  /// The windows inside, in tree order.
  fn windows(&self) -> Vec<TilingWindow> {
    match self {
      Self::Window(window, _) => vec![window.clone()],
      Self::Split { children, .. } => {
        children.iter().flat_map(Self::windows).collect()
      }
    }
  }
}

/// Rebuilds a workspace's saved splits and stacks from the restored
/// windows. A workspace with nothing saved that still exists is left as
/// it is, except that a dwindle workspace is rebuilt into its spiral.
fn restore_tiling(
  workspace: &Workspace,
  saved: &SavedWorkspace,
  windows: &HashMap<usize, TilingWindow>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let nodes = LiveTiling::resolve(&saved.tiling, windows);

  if nodes.is_empty() {
    if effective_layout(workspace, config)? == WorkspaceLayout::Dwindle
      && workspace.tiling_children().next().is_some()
    {
      retile_dwindle(workspace, state, config)?;
    }

    return Ok(());
  }

  let workspace_container: Container = workspace.clone().into();

  // Pull every window up to the workspace in tree order. Moving windows
  // out of their old splits flattens those splits away.
  let flat = nodes.iter().flat_map(LiveTiling::windows);
  for (index, window) in flat.enumerate() {
    move_container_within_tree(
      &window.into(),
      &workspace_container,
      index,
      state,
    )?;
  }

  build_splits(&workspace_container, &nodes, config)?;
  workspace.set_tiling_direction(saved.direction.clone());

  workspace.set_center_window_id(
    saved
      .center
      .and_then(|index| windows.get(&index))
      .map(CommonGetters::id),
  );

  let focus_order = saved
    .focus_order
    .iter()
    .filter_map(|index| windows.get(index).map(CommonGetters::id))
    .collect::<Vec<_>>();

  for container in workspace.self_and_descendants() {
    restore_focus_order(&container, &focus_order);
  }

  state
    .pending_sync
    .queue_container_to_redraw(workspace_container);

  Ok(())
}

/// Wraps the windows of each saved split into a new split container and
/// gives every child its saved size.
///
/// The windows of `nodes` must be the first tiling children of `parent`,
/// in tree order. Tiling children after them (windows the session did
/// not know) keep an equal share.
fn build_splits(
  parent: &Container,
  nodes: &[LiveTiling],
  config: &UserConfig,
) -> anyhow::Result<()> {
  for node in nodes {
    if let LiveTiling::Split {
      direction,
      stack_style,
      children,
      ..
    } = node
    {
      let split =
        SplitContainer::new(direction.clone(), config.value.gaps.clone());

      let windows = node
        .windows()
        .into_iter()
        .map(Into::into)
        .collect::<Vec<TilingContainer>>();

      wrap_in_split_container(&split, parent, &windows)?;
      split.set_stack_style(*stack_style);
      build_splits(&split.into(), children, config)?;
    }
  }

  let count = parent.tiling_children().count();
  #[allow(clippy::cast_precision_loss)]
  let (extra_share, node_share) = {
    let extra_share = 1.0 / count as f32;
    (
      extra_share,
      1.0 - (count - nodes.len()) as f32 * extra_share,
    )
  };
  let total = nodes
    .iter()
    .map(LiveTiling::size)
    .sum::<f32>()
    .max(f32::EPSILON);

  for (index, child) in parent.tiling_children().enumerate() {
    child.set_tiling_size(
      nodes
        .get(index)
        .map_or(extra_share, |node| node.size() / total * node_share),
    );
  }

  Ok(())
}

#[cfg(test)]
mod tests {
  use std::collections::HashMap;

  use wm_common::{
    ColumnBias, ColumnLayout, FloatingStateConfig, StackStyle,
    TilingDirection, WindowState, WorkspaceLayout,
  };
  use wm_platform::NativeWindow;

  use super::{
    restore_tiling, SavedTiling, SavedWindow, SavedWorkspace, Session,
  };
  use crate::{
    commands::container::{
      attach_container, set_focused_descendant, wrap_in_split_container,
    },
    models::{
      Monitor, SplitContainer, TilingContainer, TilingWindow, Workspace,
    },
    test_utils::{mock_user_config, mock_wm_state},
    traits::{CommonGetters, TilingDirectionGetters, TilingSizeGetters},
    wm_state::WmState,
  };

  /// A live workspace holding the given tiling windows side by side, the
  /// first one focused.
  fn setup(windows: &[TilingWindow]) -> (WmState, Workspace) {
    let state = mock_wm_state();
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

    (state, workspace)
  }

  fn mock_windows(count: usize) -> Vec<TilingWindow> {
    (0..count).map(|_| TilingWindow::mock().call()).collect()
  }

  /// A saved workspace with the given tiling tree.
  fn saved_workspace(tiling: Vec<SavedTiling>) -> SavedWorkspace {
    SavedWorkspace {
      name: "1".into(),
      monitor_index: 0,
      is_displayed: true,
      layout: None,
      direction: TilingDirection::Horizontal,
      tiling,
      center: None,
      focus_order: vec![],
    }
  }

  /// Window 2 beside a stacked column holding windows 0 and 1.
  fn window_beside_stack() -> Vec<SavedTiling> {
    vec![
      SavedTiling::Window {
        window: 2,
        size: 0.7,
      },
      SavedTiling::Split {
        direction: TilingDirection::Vertical,
        stack_style: Some(StackStyle::Stacked),
        size: 0.3,
        children: vec![
          SavedTiling::Window {
            window: 0,
            size: 0.5,
          },
          SavedTiling::Window {
            window: 1,
            size: 0.5,
          },
        ],
      },
    ]
  }

  fn assert_size(container: &impl TilingSizeGetters, expected: f32) {
    let actual = container.tiling_size();
    assert!(
      (actual - expected).abs() < 1e-4,
      "expected size {expected}, got {actual}"
    );
  }

  #[test]
  fn round_trips_through_json() {
    let mut workspace = saved_workspace(window_beside_stack());
    workspace.layout = Some(WorkspaceLayout::Columns(ColumnLayout {
      spec: "*,C,*".into(),
      center: 0.6,
      bias: ColumnBias::Left,
      resized_center: None,
    }));

    let session = Session {
      workspaces: vec![workspace],
      windows: vec![SavedWindow {
        id: NativeWindow::mock().id(),
        process_name: "wezterm".into(),
        workspace: "1".into(),
        state: WindowState::Floating(FloatingStateConfig::default()),
      }],
    };

    let json = serde_json::to_string(&session).unwrap();
    assert_eq!(serde_json::from_str::<Session>(&json).unwrap(), session);
  }

  #[test]
  fn finds_window_by_id_and_process() {
    let session = Session {
      workspaces: vec![],
      windows: vec![SavedWindow {
        id: NativeWindow::mock().id(),
        process_name: "wezterm".into(),
        workspace: "3".into(),
        state: WindowState::Tiling,
      }],
    };

    let id = NativeWindow::mock().id();
    assert_eq!(session.window_index(id, "wezterm"), Some(0));
    assert_eq!(session.window_index(id, "notepad"), None);
  }

  #[test]
  fn captures_splits_stacks_and_layout() {
    let windows = ["wezterm", "firefox", "code"]
      .into_iter()
      .map(|name| TilingWindow::mock().process_name(name.into()).call())
      .collect::<Vec<_>>();
    let (state, workspace) = setup(&windows);
    workspace.set_assigned_layout(Some(WorkspaceLayout::Dwindle));

    let split = SplitContainer::new(
      TilingDirection::Vertical,
      mock_user_config().value.gaps.clone(),
    );
    wrap_in_split_container(
      &split,
      &workspace.clone().into(),
      &[windows[1].clone().into(), windows[2].clone().into()],
    )
    .unwrap();
    split.set_stack_style(Some(StackStyle::Tabbed));

    let session = Session::capture(&state);
    let saved = &session.workspaces[0];

    assert!(saved.is_displayed);
    assert_eq!(saved.layout, Some(WorkspaceLayout::Dwindle));
    assert_eq!(
      session
        .windows
        .iter()
        .map(|w| w.process_name.as_str())
        .collect::<Vec<_>>(),
      ["wezterm", "firefox", "code"],
    );
    assert_eq!(saved.focus_order.first(), Some(&0));

    let [SavedTiling::Window { window: 0, .. }, SavedTiling::Split {
      direction,
      stack_style,
      children,
      ..
    }] = saved.tiling.as_slice()
    else {
      panic!("unexpected tree: {:?}", saved.tiling);
    };
    // The direction from before stacking is saved, not the stack's own.
    assert_eq!(*direction, TilingDirection::Vertical);
    assert_eq!(*stack_style, Some(StackStyle::Tabbed));
    assert_eq!(children.len(), 2);
  }

  #[test]
  fn restores_stack_and_sizes() {
    let windows = mock_windows(3);
    let (mut state, workspace) = setup(&windows);
    let live = windows
      .iter()
      .cloned()
      .enumerate()
      .collect::<HashMap<_, _>>();

    let mut saved = saved_workspace(window_beside_stack());
    saved.focus_order = vec![1, 2, 0];

    restore_tiling(
      &workspace,
      &saved,
      &live,
      &mut state,
      &mock_user_config(),
    )
    .unwrap();

    let children = workspace.tiling_children().collect::<Vec<_>>();
    assert_eq!(children.len(), 2);
    assert_eq!(children[0].id(), windows[2].id());
    assert_size(&children[0], 0.7);

    let TilingContainer::Split(stack) = &children[1] else {
      panic!("second child is not a split");
    };
    assert_eq!(stack.stack_style(), Some(StackStyle::Stacked));
    assert_size(stack, 0.3);
    assert_eq!(
      stack.tiling_children().map(|c| c.id()).collect::<Vec<_>>(),
      [windows[0].id(), windows[1].id()],
    );
    // The stack shows the most recently focused of its windows.
    assert_eq!(
      stack.active_child().map(|c| c.id()),
      Some(windows[1].id())
    );
  }

  #[test]
  fn missing_window_unwraps_its_split() {
    let windows = mock_windows(2);
    let (mut state, workspace) = setup(&windows);
    // Saved window 1 is gone; saved windows 0 and 2 are `windows`.
    let live =
      HashMap::from([(0, windows[0].clone()), (2, windows[1].clone())]);

    let saved = saved_workspace(vec![
      SavedTiling::Window {
        window: 2,
        size: 0.4,
      },
      SavedTiling::Split {
        direction: TilingDirection::Vertical,
        stack_style: None,
        size: 0.6,
        children: vec![
          SavedTiling::Window {
            window: 0,
            size: 0.5,
          },
          SavedTiling::Window {
            window: 1,
            size: 0.5,
          },
        ],
      },
    ]);

    restore_tiling(
      &workspace,
      &saved,
      &live,
      &mut state,
      &mock_user_config(),
    )
    .unwrap();

    let children = workspace.tiling_children().collect::<Vec<_>>();
    assert_eq!(
      children.iter().map(CommonGetters::id).collect::<Vec<_>>(),
      [windows[1].id(), windows[0].id()],
    );
    assert_size(&children[0], 0.4);
    assert_size(&children[1], 0.6);
    assert_eq!(workspace.tiling_direction(), TilingDirection::Horizontal);
  }

  #[test]
  fn unknown_window_keeps_an_equal_share() {
    let windows = mock_windows(3);
    let (mut state, workspace) = setup(&windows);
    // The session knew only the first two windows.
    let live =
      HashMap::from([(0, windows[0].clone()), (1, windows[1].clone())]);

    let saved = saved_workspace(vec![
      SavedTiling::Window {
        window: 1,
        size: 0.25,
      },
      SavedTiling::Window {
        window: 0,
        size: 0.75,
      },
    ]);

    restore_tiling(
      &workspace,
      &saved,
      &live,
      &mut state,
      &mock_user_config(),
    )
    .unwrap();

    let children = workspace.tiling_children().collect::<Vec<_>>();
    assert_eq!(
      children.iter().map(CommonGetters::id).collect::<Vec<_>>(),
      [windows[1].id(), windows[0].id(), windows[2].id()],
    );
    assert_size(&children[0], 0.25 * 2.0 / 3.0);
    assert_size(&children[1], 0.75 * 2.0 / 3.0);
    assert_size(&children[2], 1.0 / 3.0);
  }
}
