use tracing::info;
use wm_platform::NativeWindow;

use crate::{
  commands::container::enclosing_stack, traits::CommonGetters,
  wm_state::WmState,
};

/// Marks a window that asked for attention, so its stack title is
/// highlighted until the window is focused.
///
/// The focused window is never marked.
pub fn handle_window_flashed(
  native_window: &NativeWindow,
  state: &mut WmState,
) {
  let Some(window) = state.window_from_native(native_window) else {
    return;
  };

  let is_focused = state
    .focused_container()
    .is_some_and(|focused| focused.id() == window.id());

  if !is_focused && state.attention_windows.insert(window.id()) {
    info!("Window asked for attention: {window}");

    if enclosing_stack(&window.clone().into()).is_some() {
      state.pending_sync.queue_stack_bars_update();
    }
  }
}
