use std::{
  cell::{Ref, RefCell, RefMut},
  collections::VecDeque,
  rc::Rc,
};

use anyhow::Context;
use uuid::Uuid;
use wm_common::{
  ContainerDto, GapsConfig, SplitContainerDto, StackStyle, TilingDirection,
};
use wm_platform::Rect;

use crate::{
  impl_common_getters, impl_container_debug,
  impl_position_getters_as_resizable, impl_tiling_direction_getters,
  impl_tiling_size_getters,
  models::{
    Container, DirectionContainer, TilingContainer, WindowContainer,
  },
  traits::{
    CommonGetters, PositionGetters, TilingDirectionGetters,
    TilingSizeGetters,
  },
};

#[derive(Clone)]
pub struct SplitContainer(Rc<RefCell<SplitContainerInner>>);

struct SplitContainerInner {
  id: Uuid,
  parent: Option<Container>,
  children: VecDeque<Container>,
  child_focus_order: VecDeque<Uuid>,
  tiling_size: f32,
  tiling_direction: TilingDirection,
  gaps_config: GapsConfig,
  stack_style: Option<StackStyle>,
  /// Direction the split had before it became a stack.
  pre_stack_direction: Option<TilingDirection>,
}

/// Height of one title row in a stack's strip, at 100% scale.
pub const STACK_ROW_HEIGHT: i32 = 24;

impl SplitContainer {
  pub fn new(
    tiling_direction: TilingDirection,
    gaps_config: GapsConfig,
  ) -> Self {
    let split = SplitContainerInner {
      id: Uuid::new_v4(),
      parent: None,
      children: VecDeque::new(),
      child_focus_order: VecDeque::new(),
      tiling_size: 1.0,
      tiling_direction,
      gaps_config,
      stack_style: None,
      pre_stack_direction: None,
    };

    Self(Rc::new(RefCell::new(split)))
  }

  pub fn to_dto(&self) -> anyhow::Result<ContainerDto> {
    let rect = self.to_rect()?;
    let children = self
      .children()
      .iter()
      .map(CommonGetters::to_dto)
      .try_collect()?;

    Ok(ContainerDto::Split(SplitContainerDto {
      id: self.id(),
      parent_id: self.parent().map(|parent| parent.id()),
      children,
      child_focus_order: self.0.borrow().child_focus_order.clone().into(),
      has_focus: self.has_focus(None),
      tiling_size: self.tiling_size(),
      tiling_direction: self.tiling_direction(),
      stack_style: self.stack_style(),
      width: rect.width(),
      height: rect.height(),
      x: rect.x(),
      y: rect.y(),
    }))
  }

  /// Stack style of the split, or `None` for a plain split.
  pub fn stack_style(&self) -> Option<StackStyle> {
    self.0.borrow().stack_style
  }

  /// Direction the split goes back to when it stops being a stack, or
  /// its current direction if it is not a stack.
  pub fn unstacked_direction(&self) -> TilingDirection {
    let inner = self.0.borrow();

    inner
      .pre_stack_direction
      .clone()
      .unwrap_or_else(|| inner.tiling_direction.clone())
  }

  /// Whether the split is a stack.
  pub fn is_stack(&self) -> bool {
    self.stack_style().is_some()
  }

  /// Turns the split into a stack with the given style, or back into a
  /// plain split with `None`.
  ///
  /// The stack's direction follows its titles, as in i3: a tabbed stack
  /// tiles horizontally, so focus left and right walk through its
  /// windows; stacked and hidden stacks tile vertically, so up and down
  /// do. Turning stacking off restores the direction the split had
  /// before.
  pub fn set_stack_style(&self, style: Option<StackStyle>) {
    let mut inner = self.0.borrow_mut();

    if inner.stack_style.is_none() && style.is_some() {
      inner.pre_stack_direction = Some(inner.tiling_direction.clone());
    }

    match style {
      Some(StackStyle::Tabbed) => {
        inner.tiling_direction = TilingDirection::Horizontal;
      }
      Some(StackStyle::Stacked | StackStyle::Hidden) => {
        inner.tiling_direction = TilingDirection::Vertical;
      }
      None => {
        if let Some(direction) = inner.pre_stack_direction.take() {
          inner.tiling_direction = direction;
        }
      }
    }

    inner.stack_style = style;
  }

  /// Number of title rows the stack's strip shows: one for tabbed, one
  /// per child for stacked, and none for hidden or a plain split.
  ///
  /// # Platform-specific
  ///
  /// - macOS: always `0`, since there is no strip and every style behaves
  ///   as hidden.
  pub fn strip_rows(&self) -> usize {
    if cfg!(target_os = "macos") {
      return 0;
    }

    match self.stack_style() {
      Some(StackStyle::Tabbed) => 1,
      Some(StackStyle::Stacked) => self.tiling_children().count(),
      Some(StackStyle::Hidden) | None => 0,
    }
  }

  /// Height in pixels of the stack's title strip, scaled for the
  /// monitor's DPI.
  pub fn strip_height(&self) -> i32 {
    let scale_factor = self
      .monitor()
      .map_or(1.0, |monitor| monitor.native_properties().scale_factor);

    #[allow(
      clippy::cast_precision_loss,
      clippy::cast_possible_truncation,
      clippy::cast_possible_wrap
    )]
    let height =
      (self.strip_rows() as f32 * STACK_ROW_HEIGHT as f32 * scale_factor)
        .round() as i32;

    height
  }

  /// The child currently shown by the stack: the first entry in its
  /// focus order.
  pub fn active_child(&self) -> Option<TilingContainer> {
    self
      .child_focus_order()
      .find_map(|child| child.as_tiling_container().ok())
  }
}

impl_container_debug!(SplitContainer);
impl_common_getters!(SplitContainer);
impl_tiling_size_getters!(SplitContainer);
impl_tiling_direction_getters!(SplitContainer);
impl_position_getters_as_resizable!(SplitContainer);
