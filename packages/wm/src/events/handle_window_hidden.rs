use tracing::info;
use wm_common::{DisplayState, HideMethod};
use wm_platform::NativeWindow;

use crate::{
  commands::{
    container::set_focused_descendant,
    window::unmanage_window,
    workspace::{
      column_focus_after_close, flatten_dwindle_leftovers,
      reapply_assigned_columns, CenterChoice,
    },
  },
  traits::{CommonGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::WmState,
};

pub fn handle_window_hidden(
  native_window: &NativeWindow,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let found_window = state.window_from_native(native_window);

  if let Some(window) = found_window {
    info!("Window hidden: {window}");

    // Update the display state.
    if config.value.general.hide_method != HideMethod::PlaceInCorner
      && window.display_state() == DisplayState::Hiding
    {
      window.set_display_state(DisplayState::Hidden);
      return Ok(());
    }

    // Unmanage the window if it's not in a display state transition. Also,
    // since window events are not 100% guaranteed to be in correct order,
    // we need to ignore events where the window is not actually hidden.
    if (config.value.general.hide_method == HideMethod::PlaceInCorner
      || window.display_state() == DisplayState::Shown)
      && !window.native().is_visible().unwrap_or(false)
    {
      let workspace = window.workspace();

      // Pick the next focus before unmanaging, while the column grid
      // still holds the hidden window.
      let focus_target = column_focus_after_close(&window, state, config)?;

      unmanage_window(window, state)?;

      // Focus before the reapply, so a hidden center is replaced by the
      // newly focused window.
      if let Some(target) = focus_target {
        set_focused_descendant(&target.into(), None);
        state.pending_sync.queue_focus_change();
      }

      // Re-tidy the workspace's columns (if any) now a window's gone.
      if let Some(workspace) = workspace {
        flatten_dwindle_leftovers(&workspace, config)?;
        reapply_assigned_columns(
          &workspace,
          CenterChoice::Keep,
          state,
          config,
        )?;
      }
    }
  }

  Ok(())
}
