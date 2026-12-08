use std::{
  cell::{Ref, RefCell, RefMut},
  collections::VecDeque,
  rc::Rc,
};

use anyhow::Context;
use uuid::Uuid;
use wm_common::{
  ContainerDto, DefaultColumns, DefaultLayout, GapsConfig, NamedLayout,
  TilingDirection, WorkspaceConfig, WorkspaceDto, WorkspaceLayout,
};
use wm_platform::{Rect, RectDelta};

use crate::{
  impl_common_getters, impl_container_debug,
  impl_tiling_direction_getters,
  models::{
    Container, DirectionContainer, TilingContainer, WindowContainer,
  },
  traits::{CommonGetters, PositionGetters, TilingDirectionGetters},
};

#[derive(Clone)]
pub struct Workspace(Rc<RefCell<WorkspaceInner>>);

#[derive(Debug)]
struct WorkspaceInner {
  id: Uuid,
  parent: Option<Container>,
  children: VecDeque<Container>,
  child_focus_order: VecDeque<Uuid>,
  config: WorkspaceConfig,
  gaps_config: GapsConfig,
  /// Copy of `general.default_columns`, kept in sync on config reload.
  default_columns: Option<DefaultColumns>,
  /// Copy of `general.default_layout`, kept in sync on config reload.
  default_layout: DefaultLayout,
  tiling_direction: TilingDirection,
  /// Window in the `C` column of the workspace's columns layout, if any.
  center_window_id: Option<Uuid>,
  /// Window most recently pushed out of the `C` column, which `center`
  /// swaps back in when the center window is focused.
  last_centered_out: Option<Uuid>,
  /// Layout picked at runtime with `assign-columns` or `assign-dwindle`.
  /// Wins over the workspace config until unassigned or the config
  /// reloads.
  assigned_layout: Option<WorkspaceLayout>,
}

impl Workspace {
  pub fn new(
    config: WorkspaceConfig,
    gaps_config: GapsConfig,
    default_columns: Option<DefaultColumns>,
    default_layout: DefaultLayout,
    tiling_direction: TilingDirection,
  ) -> Self {
    let workspace = WorkspaceInner {
      id: Uuid::new_v4(),
      parent: None,
      children: VecDeque::new(),
      child_focus_order: VecDeque::new(),
      config,
      gaps_config,
      default_columns,
      default_layout,
      tiling_direction,
      center_window_id: None,
      last_centered_out: None,
      assigned_layout: None,
    };

    Self(Rc::new(RefCell::new(workspace)))
  }

  /// Underlying config for the workspace.
  pub fn config(&self) -> WorkspaceConfig {
    self.0.borrow().config.clone()
  }

  /// Update the underlying config for the workspace.
  pub fn set_config(&self, config: WorkspaceConfig) {
    self.0.borrow_mut().config = config;
  }

  /// Id of the window in the `C` column of the workspace's columns
  /// layout, as recorded by the last layout render.
  ///
  /// May name a window that has since left the workspace; callers resolve
  /// it against the current tree.
  pub fn center_window_id(&self) -> Option<Uuid> {
    self.0.borrow().center_window_id
  }

  /// Records which window occupies the `C` column, or `None` for a layout
  /// without a center.
  pub fn set_center_window_id(&self, id: Option<Uuid>) {
    self.0.borrow_mut().center_window_id = id;
  }

  /// Window most recently pushed out of the `C` column, whether by the
  /// `center` command or by another window taking the center.
  pub fn last_centered_out(&self) -> Option<Uuid> {
    self.0.borrow().last_centered_out
  }

  /// Records the window just pushed out of the `C` column.
  pub fn set_last_centered_out(&self, id: Option<Uuid>) {
    self.0.borrow_mut().last_centered_out = id;
  }

  /// Layout picked at runtime, if any (see `assign_columns` and
  /// `assign_dwindle`).
  pub fn assigned_layout(&self) -> Option<WorkspaceLayout> {
    self.0.borrow().assigned_layout.clone()
  }

  /// Sets or clears the layout picked at runtime.
  pub fn set_assigned_layout(&self, layout: Option<WorkspaceLayout>) {
    self.0.borrow_mut().assigned_layout = layout;
  }

  /// Updates the copies of `general.default_columns` and
  /// `general.default_layout` used by [`Workspace::layout`].
  pub fn set_layout_defaults(
    &self,
    default_columns: Option<DefaultColumns>,
    default_layout: DefaultLayout,
  ) {
    let mut inner = self.0.borrow_mut();
    inner.default_columns = default_columns;
    inner.default_layout = default_layout;
  }

  /// Layout the workspace currently uses: the one picked at runtime,
  /// otherwise [`Workspace::configured_layout`] with the stored general
  /// defaults.
  pub fn layout(&self) -> anyhow::Result<WorkspaceLayout> {
    if let Some(layout) = self.assigned_layout() {
      return Ok(layout);
    }

    let (default_columns, default_layout) = {
      let inner = self.0.borrow();
      (inner.default_columns.clone(), inner.default_layout)
    };

    self.configured_layout(default_columns.as_ref(), default_layout)
  }

  /// Layout the workspace falls back to when none is picked at runtime.
  ///
  /// In order: the workspace's own `columns` or `layout` config, the first
  /// `default_columns` rule matching the monitor's aspect ratio, then
  /// `default_layout` (where `columns` means plain tiling).
  pub fn configured_layout(
    &self,
    default_columns: Option<&DefaultColumns>,
    default_layout: DefaultLayout,
  ) -> anyhow::Result<WorkspaceLayout> {
    let workspace_config = self.config();
    if let Some(columns) = workspace_config.columns {
      return Ok(WorkspaceLayout::Columns(columns));
    }

    if let Some(NamedLayout::Dwindle) = workspace_config.layout {
      return Ok(WorkspaceLayout::Dwindle);
    }

    if let Some(default_columns) = default_columns {
      let monitor_rect =
        self.monitor().context("No monitor.")?.to_rect()?;
      #[allow(clippy::cast_precision_loss)]
      let aspect_ratio =
        monitor_rect.width() as f32 / monitor_rect.height() as f32;

      if let Some(layout) = default_columns.layout_for(aspect_ratio) {
        return Ok(layout);
      }
    }

    Ok(match default_layout {
      DefaultLayout::Columns => WorkspaceLayout::Plain,
      DefaultLayout::Dwindle => WorkspaceLayout::Dwindle,
    })
  }

  /// Whether the workspace is currently displayed by the parent monitor.
  pub fn is_displayed(&self) -> bool {
    self
      .monitor()
      .and_then(|monitor| monitor.displayed_workspace())
      .is_some_and(|workspace| workspace.id() == self.id())
  }

  pub fn set_gaps_config(&self, gaps_config: GapsConfig) {
    self.0.borrow_mut().gaps_config = gaps_config;
  }

  /// Effective outer gaps for this workspace.
  ///
  /// Uses `single_window_outer_gap` when the workspace has a single tiling
  /// window, otherwise falls back to `outer_gap`.
  pub fn outer_gaps(&self) -> RectDelta {
    let is_single_window = self.tiling_children().nth(1).is_none();

    let gaps_config = &self.0.borrow().gaps_config;
    let gaps = if is_single_window {
      gaps_config
        .single_window_outer_gap
        .as_ref()
        .unwrap_or(&gaps_config.outer_gap)
    } else {
      &gaps_config.outer_gap
    };

    // TODO: Should this be scaled by the monitor's DPI?
    gaps.clone()
  }

  /// Gets the bounds of a workspace with the given outer gap config.
  fn workspace_rect_with_gap_config(
    &self,
    outer_gaps: &RectDelta,
  ) -> anyhow::Result<Rect> {
    let monitor =
      self.monitor().context("Workspace has no parent monitor.")?;

    let gaps_config = &self.0.borrow().gaps_config;
    let scale_factor = if gaps_config.scale_with_dpi {
      monitor.native_properties().scale_factor
    } else {
      1.
    };

    // Get the delta between the monitor's bounds and its working area.
    let monitor_bounds = monitor.native_properties().bounds;
    let working_area_delta = monitor
      .native_properties()
      .working_area
      .delta(&monitor_bounds);

    Ok(
      monitor_bounds
        // Scale the gaps if `scale_with_dpi` is enabled. Outer gap config
        // values can be a percentage (relative to the monitor bounds), so
        // the outer gap delta needs to be applied prior to the working
        // area delta.
        .apply_delta(&outer_gaps.inverse(), Some(scale_factor))
        .apply_delta(&working_area_delta, None),
    )
  }

  /// Gets the maximum bounds of a workspace considering both `outer_gap`
  /// and `single_window_outer_gap` config values.
  pub fn max_workspace_rect(&self) -> anyhow::Result<Rect> {
    let gaps_config = &self.0.borrow().gaps_config;

    // Get the workspace rect using `outer_gap`.
    let multi_window_rect =
      self.workspace_rect_with_gap_config(&gaps_config.outer_gap)?;

    let Some(single_gap) = &gaps_config.single_window_outer_gap else {
      return Ok(multi_window_rect);
    };

    // Get the workspace rect using `single_window_outer_gap`.
    let single_window_rect =
      self.workspace_rect_with_gap_config(single_gap)?;

    Ok(multi_window_rect.union(&single_window_rect))
  }

  pub fn to_dto(&self) -> anyhow::Result<ContainerDto> {
    let rect = self.to_rect()?;
    let config = self.config();

    let children = self
      .children()
      .iter()
      .map(CommonGetters::to_dto)
      .try_collect()?;

    Ok(ContainerDto::Workspace(WorkspaceDto {
      id: self.id(),
      name: config.name,
      display_name: config.display_name,
      parent_id: self.parent().map(|parent| parent.id()),
      children,
      child_focus_order: self.0.borrow().child_focus_order.clone().into(),
      has_focus: self.has_focus(None),
      is_displayed: self.is_displayed(),
      width: rect.width(),
      height: rect.height(),
      x: rect.x(),
      y: rect.y(),
      tiling_direction: self.tiling_direction(),
      // A workspace without a monitor has no layout to report.
      layout: self.layout().ok(),
    }))
  }
}

impl_container_debug!(Workspace);
impl_common_getters!(Workspace);
impl_tiling_direction_getters!(Workspace);

impl PositionGetters for Workspace {
  fn to_rect(&self) -> anyhow::Result<Rect> {
    self.workspace_rect_with_gap_config(&self.outer_gaps())
  }
}

impl std::fmt::Display for Workspace {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(
      f,
      "Workspace(name={}, tiling_direction={:?})",
      self.config().name,
      self.tiling_direction(),
    )
  }
}

#[cfg(test)]
mod tests {
  use wm_common::{ContainerDto, DefaultLayout, WorkspaceLayout};

  use crate::{
    models::{Monitor, Workspace},
    traits::CommonGetters,
  };

  #[test]
  fn layout_prefers_runtime_pick_over_defaults() {
    let workspace = Workspace::mock().call();
    assert_eq!(workspace.layout().ok(), Some(WorkspaceLayout::Plain));

    workspace.set_layout_defaults(None, DefaultLayout::Dwindle);
    assert_eq!(workspace.layout().ok(), Some(WorkspaceLayout::Dwindle));

    workspace.set_assigned_layout(Some(WorkspaceLayout::Plain));
    assert_eq!(workspace.layout().ok(), Some(WorkspaceLayout::Plain));
  }

  #[test]
  fn dto_reports_layout() {
    let workspace = Workspace::mock().call();
    workspace.set_assigned_layout(Some(WorkspaceLayout::Dwindle));
    let _monitor =
      Monitor::mock().workspaces(vec![workspace.clone()]).call();

    let Ok(ContainerDto::Workspace(dto)) = workspace.to_dto() else {
      panic!("expected a workspace DTO");
    };
    assert_eq!(dto.layout, Some(WorkspaceLayout::Dwindle));
  }
}
