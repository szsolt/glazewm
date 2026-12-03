#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
use wm_platform::{StackBarEvent, StackBarId};

#[cfg(target_os = "windows")]
use crate::traits::WindowGetters;
use crate::{
  commands::{
    container::{focus_container_by_id, focused_window_in},
    workspace::drop_stacked_column,
  },
  events::drop_stack,
  models::{Container, WindowContainer},
  traits::CommonGetters,
  user_config::UserConfig,
  wm_state::WmState,
};

/// Handles a click or drag on a stack's title strip.
///
/// - A click focuses the window behind the title. A sub-split tab focuses
///   its most recently focused window.
/// - Dragging a title starts moving its window, which then drags out of
///   the stack like any dragged window.
/// - Dragging with Alt held moves the whole stack to where it is dropped.
///   On a columns workspace, a stacked column swaps with the column it is
///   dropped on. Otherwise the stack lands as a dropped window would.
pub fn handle_stack_bar_event(
  event: &StackBarEvent,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  match event {
    StackBarEvent::Clicked { bar_id, index } => {
      if let Some(target) = tab_window(*bar_id, *index, state) {
        tracing::info!("Stack bar title clicked: {target}");
        focus_container_by_id(&target.id(), state)?;
      }
    }
    StackBarEvent::TitleDragged { bar_id, index } => {
      // The press already focused the window, so its move loop can take
      // the mouse.
      if let Some(target) = tab_window(*bar_id, *index, state) {
        tracing::info!("Stack bar title dragged: {target}");

        #[cfg(target_os = "windows")]
        target.native().begin_drag_move()?;
      }
    }
    StackBarEvent::Dropped { bar_id, position } => {
      let Some(stack) = stack_of(*bar_id, state)
        .and_then(|stack| stack.as_split().cloned())
      else {
        return Ok(());
      };

      if let Some(WindowContainer::TilingWindow(window)) =
        focused_window_in(&stack.clone().into())
      {
        if drop_stacked_column(&window, position, state, config)? {
          return Ok(());
        }
      }

      drop_stack(&stack, position, state, config)?;
    }
  }

  Ok(())
}

/// The stack whose strip is `bar_id`.
fn stack_of(bar_id: StackBarId, state: &WmState) -> Option<Container> {
  let stack_id = state
    .stack_bars
    .iter()
    .find(|(_, entry)| entry.bar.id() == bar_id)
    .map(|(id, _)| *id)?;

  state.container_by_id(stack_id)
}

/// The window behind the title at `index` of the strip `bar_id`: the tab
/// itself, or a sub-split tab's most recently focused window.
fn tab_window(
  bar_id: StackBarId,
  index: usize,
  state: &WmState,
) -> Option<WindowContainer> {
  stack_of(bar_id, state)
    .and_then(|stack| stack.tiling_children().nth(index))
    .and_then(|tab| focused_window_in(&tab.into()))
}
