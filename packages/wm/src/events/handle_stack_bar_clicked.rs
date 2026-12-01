use wm_platform::StackBarClick;

use crate::{
  commands::container::focus_container_by_id, models::Container,
  traits::CommonGetters, wm_state::WmState,
};

/// Focuses the window behind the clicked title of a stack's strip. A
/// sub-split tab focuses its most recently focused window.
pub fn handle_stack_bar_clicked(
  click: &StackBarClick,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let Some(stack_id) = state
    .stack_bars
    .iter()
    .find(|(_, entry)| entry.bar.id() == click.bar_id)
    .map(|(id, _)| *id)
  else {
    return Ok(());
  };

  let target = state
    .container_by_id(stack_id)
    .and_then(|stack| stack.tiling_children().nth(click.index))
    .map(Container::from)
    .and_then(|tab| {
      std::iter::once(tab.clone())
        .chain(tab.descendant_focus_order())
        .find_map(|container| container.as_window_container().ok())
    });

  if let Some(target) = target {
    tracing::info!("Stack bar title clicked: {target}");
    focus_container_by_id(&target.id(), state)?;
  }

  Ok(())
}
