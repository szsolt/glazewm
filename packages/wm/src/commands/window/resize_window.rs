use wm_platform::LengthValue;

use super::set_window_size;
use crate::{
  models::WindowContainer,
  traits::{CommonGetters, PositionGetters, TilingSizeGetters},
  wm_state::WmState,
};

pub fn resize_window(
  window: &WindowContainer,
  width_delta: Option<LengthValue>,
  height_delta: Option<LengthValue>,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let target_width = width_delta
    .map(|delta| target_length(window, &delta, true))
    .transpose()?
    .flatten();

  let target_height = height_delta
    .map(|delta| target_length(window, &delta, false))
    .transpose()?
    .flatten();

  set_window_size(
    window.clone(),
    target_width.map(LengthValue::from_px),
    target_height.map(LengthValue::from_px),
    state,
  )?;

  Ok(())
}

/// Length in pixels that the window should have after growing by `delta`.
///
/// For a tiling window, the delta is relative to the parent of the
/// container that gets resized (less its inner gaps), which can be an
/// ancestor such as a stack.
///
/// Returns `None` if the window cannot be resized in that dimension.
fn target_length(
  window: &WindowContainer,
  delta: &LengthValue,
  is_width_resize: bool,
) -> anyhow::Result<Option<i32>> {
  let length = |rect: wm_platform::Rect| {
    if is_width_resize {
      rect.width()
    } else {
      rect.height()
    }
  };

  let Ok(tiling_window) = window.as_tiling_container() else {
    let window_length = length(window.to_rect()?);
    return Ok(window.parent().and_then(|parent| {
      let parent_length = length(parent.to_rect().ok()?);
      Some(window_length + delta.to_px(parent_length, None))
    }));
  };

  let Some(container) =
    tiling_window.container_to_resize(is_width_resize)?
  else {
    return Ok(None);
  };

  let Some(parent) = container.parent() else {
    return Ok(None);
  };

  let (horizontal_gap, vertical_gap) = container.inner_gaps()?;
  let gap = if is_width_resize {
    horizontal_gap
  } else {
    vertical_gap
  };

  #[allow(clippy::cast_possible_wrap, clippy::cast_possible_truncation)]
  let parent_length = length(parent.to_rect()?)
    - gap * container.tiling_siblings().count() as i32;

  Ok(Some(
    length(window.to_rect()?) + delta.to_px(parent_length, None),
  ))
}
