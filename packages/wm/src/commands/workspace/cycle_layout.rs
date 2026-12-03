//! The `cycle-layout` command: one binding that steps a workspace through
//! a list of layouts, re-tiling its windows at each step.

use wm_common::{ColumnBias, InvokeColumnsCommand, WorkspaceLayout};

use super::{
  assign_columns, assign_dwindle, check_columns_spec, configured_layout,
  matching_columns_spec, reapply_assigned_columns, retile_dwindle,
  retile_in_row, tiling_windows_on_screen, unassign_columns, CenterChoice,
};
use crate::{
  models::Workspace, user_config::UserConfig, wm_state::WmState,
};

/// One entry of a `cycle-layout` list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LayoutStep<'a> {
  /// A column spec, assigned like `assign-columns`.
  Columns(&'a str),
  /// Dwindle, assigned like `assign-dwindle`.
  Dwindle,
  /// No picked layout: the workspace falls back to its config, like
  /// `unassign-columns`.
  Default,
  /// Plain tiling: every window side by side in one row.
  Plain,
}

/// Moves the workspace to the layout after its current one in `list`, a
/// `;`-separated list of column specs, `dwindle`, `plain` and `default`
/// (or `none`), e.g. `*,C:70%,*;default;dwindle`. The windows are
/// re-tiled into the new layout right away; dwindle and plain tiling
/// remove every split and stack.
///
/// Without a list it cycles `default`, `dwindle` and `plain`, leaving out
/// whichever of the last two is already the workspace's default.
///
/// The current layout is the one picked at runtime: `default` when none
/// is, and for columns the step with the same spec or, failing that, the
/// same shape. When no step matches, the cycle starts at the first one.
pub fn cycle_layout(
  workspace: &Workspace,
  list: Option<&str>,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let steps = match list {
    Some(list) => parse_steps(list)?,
    None => default_steps(&configured_layout(workspace, config)?),
  };
  let next = current_step(workspace, &steps)?
    .map_or(0, |index| (index + 1) % steps.len());

  match steps[next] {
    LayoutStep::Columns(spec) => assign_columns(
      workspace,
      spec,
      InvokeColumnsCommand::DEFAULT_CENTER,
      &ColumnBias::default(),
      state,
      config,
    ),
    LayoutStep::Dwindle => {
      assign_dwindle(workspace);
      retile_dwindle(workspace, state, config)
    }
    LayoutStep::Plain => {
      workspace.set_assigned_layout(Some(WorkspaceLayout::Plain));
      retile_plain(workspace, state, config)
    }
    LayoutStep::Default => {
      unassign_columns(workspace);

      match configured_layout(workspace, config)? {
        WorkspaceLayout::Columns(_) => reapply_assigned_columns(
          workspace,
          CenterChoice::Focused,
          state,
          config,
        )
        .map(|_| ()),
        WorkspaceLayout::Dwindle => {
          retile_dwindle(workspace, state, config)
        }
        WorkspaceLayout::Plain => retile_plain(workspace, state, config),
      }
    }
  }
}

/// Lays every tiling window side by side in on-screen order.
fn retile_plain(
  workspace: &Workspace,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  retile_in_row(
    workspace,
    tiling_windows_on_screen(workspace),
    state,
    config,
  )
}

/// Steps of a bare `cycle-layout`: `default`, then `dwindle` and `plain`
/// unless `configured`, the workspace's default, is already that layout.
fn default_steps(
  configured: &WorkspaceLayout,
) -> Vec<LayoutStep<'static>> {
  let mut steps = vec![LayoutStep::Default];

  if *configured != WorkspaceLayout::Dwindle {
    steps.push(LayoutStep::Dwindle);
  }

  if *configured != WorkspaceLayout::Plain {
    steps.push(LayoutStep::Plain);
  }

  steps
}

/// Parses a `;`-separated `cycle-layout` list.
///
/// Errors on an empty list or an invalid column spec.
fn parse_steps(list: &str) -> anyhow::Result<Vec<LayoutStep<'_>>> {
  let steps = list
    .split(';')
    .map(str::trim)
    .filter(|step| !step.is_empty())
    .map(|step| match step.to_lowercase().as_str() {
      "dwindle" => Ok(LayoutStep::Dwindle),
      "plain" => Ok(LayoutStep::Plain),
      "default" | "none" => Ok(LayoutStep::Default),
      _ => check_columns_spec(step).map(|()| LayoutStep::Columns(step)),
    })
    .collect::<anyhow::Result<Vec<_>>>()?;

  if steps.is_empty() {
    anyhow::bail!("Layout list `{list}` is empty.");
  }

  Ok(steps)
}

/// Index of the step matching the layout picked on the workspace, if any.
fn current_step(
  workspace: &Workspace,
  steps: &[LayoutStep],
) -> anyhow::Result<Option<usize>> {
  let position_of =
    |wanted: LayoutStep| steps.iter().position(|&step| step == wanted);

  Ok(match workspace.assigned_layout() {
    None => position_of(LayoutStep::Default),
    Some(WorkspaceLayout::Plain) => position_of(LayoutStep::Plain),
    Some(WorkspaceLayout::Dwindle) => position_of(LayoutStep::Dwindle),
    Some(WorkspaceLayout::Columns(columns)) => {
      // A stack style change or resize edits the stored layout, so fall
      // back to comparing what the specs lay out to.
      if let Some(index) = position_of(LayoutStep::Columns(&columns.spec))
      {
        Some(index)
      } else {
        let column_steps = steps
          .iter()
          .enumerate()
          .filter_map(|(index, step)| match step {
            LayoutStep::Columns(spec) => Some((index, *spec)),
            _ => None,
          })
          .collect::<Vec<_>>();
        let specs = column_steps
          .iter()
          .map(|(_, spec)| *spec)
          .collect::<Vec<_>>();

        matching_columns_spec(workspace, &specs)?
          .map(|found| column_steps[found].0)
      }
    }
  })
}

#[cfg(test)]
mod tests {
  use wm_common::{ParsedConfig, TilingDirection, WorkspaceLayout};

  use super::{cycle_layout, parse_steps, LayoutStep};
  use crate::{
    commands::container::{attach_container, set_focused_descendant},
    models::{
      Container, Monitor, TilingContainer, TilingWindow, Workspace,
    },
    test_utils::mock_wm_state,
    traits::{CommonGetters, TilingDirectionGetters, TilingSizeGetters},
    user_config::UserConfig,
    wm_state::WmState,
  };

  const STEPS: &str = "*,C,*;default;dwindle";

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

  fn config() -> UserConfig {
    config_from("{}")
  }

  fn config_from(yaml: &str) -> UserConfig {
    let value: ParsedConfig = serde_yaml::from_str(yaml).unwrap();
    UserConfig::mock(value)
  }

  fn assert_size(container: &impl TilingSizeGetters, expected: f32) {
    let size = container.tiling_size();
    assert!((size - expected).abs() < 1e-4, "size {size} != {expected}");
  }

  #[test]
  fn parses_steps() {
    assert_eq!(
      parse_steps(" *,C,* ; None ;dwindle;Plain").unwrap(),
      vec![
        LayoutStep::Columns("*,C,*"),
        LayoutStep::Default,
        LayoutStep::Dwindle,
        LayoutStep::Plain,
      ]
    );
    assert!(parse_steps(";").is_err());
    assert!(parse_steps("*,C,*;bogus").is_err());
  }

  /// No picked layout counts as `default`, so the cycle goes on from
  /// there: dwindle, columns, default, dwindle.
  #[test]
  fn cycles_in_list_order() {
    let (mut state, workspace, _) = setup(3);
    let config = config();

    cycle_layout(&workspace, Some(STEPS), &mut state, &config).unwrap();
    assert_eq!(
      workspace.assigned_layout(),
      Some(WorkspaceLayout::Dwindle)
    );

    cycle_layout(&workspace, Some(STEPS), &mut state, &config).unwrap();
    assert!(matches!(
      workspace.assigned_layout(),
      Some(WorkspaceLayout::Columns(_))
    ));
    assert_eq!(workspace.tiling_children().count(), 3);

    cycle_layout(&workspace, Some(STEPS), &mut state, &config).unwrap();
    assert_eq!(workspace.assigned_layout(), None);

    cycle_layout(&workspace, Some(STEPS), &mut state, &config).unwrap();
    assert_eq!(
      workspace.assigned_layout(),
      Some(WorkspaceLayout::Dwindle)
    );
  }

  /// The dwindle step rebuilds columns into the spiral, focused window
  /// first: H[focused, V[second, third]].
  #[test]
  fn dwindle_step_builds_the_spiral() {
    let (mut state, workspace, windows) = setup(3);
    let config = config();
    set_focused_descendant(&windows[1].clone().into(), None);

    cycle_layout(&workspace, Some("dwindle"), &mut state, &config)
      .unwrap();

    let children = workspace.tiling_children().collect::<Vec<_>>();
    assert_eq!(workspace.tiling_direction(), TilingDirection::Horizontal);
    assert_eq!(children.len(), 2);
    assert_eq!(children[0].id(), windows[1].id());
    assert_size(&windows[1], 0.5);

    let split = windows[0].parent().unwrap();
    let split = split.as_split().unwrap();
    assert_eq!(split.tiling_direction(), TilingDirection::Vertical);
    assert_eq!(windows[2].parent(), Some(Container::from(split.clone())));
    assert_eq!(windows[0].index(), 0);
    assert_size(split, 0.5);
    assert_size(&windows[0], 0.5);
    assert_size(&windows[2], 0.5);
  }

  /// The default step on a plain-tiling config lays every window out in
  /// one equal row, undoing the dwindle splits.
  #[test]
  fn default_step_flattens_into_a_row() {
    let (mut state, workspace, windows) = setup(3);
    let config = config();

    cycle_layout(&workspace, Some("dwindle;default"), &mut state, &config)
      .unwrap();
    cycle_layout(&workspace, Some("dwindle;default"), &mut state, &config)
      .unwrap();

    assert_eq!(workspace.assigned_layout(), None);
    assert_eq!(workspace.tiling_direction(), TilingDirection::Horizontal);
    assert_eq!(workspace.tiling_children().count(), 3);
    for window in &windows {
      assert_eq!(window.parent(), Some(workspace.clone().into()));
      assert_size(window, 1.0 / 3.0);
    }
  }

  /// A columns layout whose spec was edited (here by a stack style) is
  /// still recognised by its shape.
  #[test]
  fn edited_columns_match_by_shape() {
    let (mut state, workspace, _) = setup(3);
    let config = config();

    crate::commands::workspace::assign_columns(
      &workspace,
      "*/t,C,*",
      0.6,
      &wm_common::ColumnBias::Left,
      &mut state,
      &config,
    )
    .unwrap();

    cycle_layout(&workspace, Some("*,C,*;dwindle"), &mut state, &config)
      .unwrap();
    assert_eq!(
      workspace.assigned_layout(),
      Some(WorkspaceLayout::Dwindle)
    );
  }

  /// Bare, on a plain-tiling default: dwindle, then back to default, with
  /// no separate plain step.
  #[test]
  fn bare_cycle_on_plain_default() {
    let (mut state, workspace, _) = setup(3);
    let config = config();

    cycle_layout(&workspace, None, &mut state, &config).unwrap();
    assert_eq!(
      workspace.assigned_layout(),
      Some(WorkspaceLayout::Dwindle)
    );

    cycle_layout(&workspace, None, &mut state, &config).unwrap();
    assert_eq!(workspace.assigned_layout(), None);
    assert_eq!(workspace.tiling_children().count(), 3);
  }

  /// Bare, on a columns default: dwindle, plain, then the default columns
  /// laid out again.
  #[test]
  fn bare_cycle_on_columns_default() {
    let (mut state, workspace, windows) = setup(3);
    let config = config_from(
      "general:\n  default_columns:\n    - min_aspect_ratio: 1.5\n      spec: 'C,*'\n",
    );

    cycle_layout(&workspace, None, &mut state, &config).unwrap();
    assert_eq!(
      workspace.assigned_layout(),
      Some(WorkspaceLayout::Dwindle)
    );

    cycle_layout(&workspace, None, &mut state, &config).unwrap();
    assert_eq!(workspace.assigned_layout(), Some(WorkspaceLayout::Plain));
    for window in &windows {
      assert_size(window, 1.0 / 3.0);
    }

    cycle_layout(&workspace, None, &mut state, &config).unwrap();
    assert_eq!(workspace.assigned_layout(), None);
    // `C,*`: the center window, then a column holding the other two.
    assert_eq!(workspace.tiling_children().count(), 2);
  }
}
