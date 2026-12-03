use std::sync::atomic::{AtomicIsize, Ordering};

use tokio::sync::mpsc;

use crate::{
  Dispatcher, Rect, StackBarContent, StackBarEvent, StackBarId, WindowId,
};

/// Source of unique ids for strips.
static NEXT_ID: AtomicIsize = AtomicIsize::new(1);

/// Implements [`StackBarListener::new`]. Strips draw nothing on macOS, so
/// no event ever arrives.
#[allow(clippy::unnecessary_wraps)]
pub(crate) fn listen_for_stack_bar_events(
  _event_tx: mpsc::UnboundedSender<StackBarEvent>,
  _dispatcher: &Dispatcher,
) -> crate::Result<()> {
  Ok(())
}

/// Platform-specific implementation of [`StackBar`]. Draws nothing.
pub(crate) struct StackBar {
  id: isize,
}

impl StackBar {
  /// Implements [`StackBar::new`].
  #[allow(clippy::unnecessary_wraps)]
  pub(crate) fn new(_dispatcher: &Dispatcher) -> crate::Result<Self> {
    Ok(Self {
      id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
    })
  }

  /// Implements [`StackBar::id`].
  pub(crate) fn id(&self) -> StackBarId {
    StackBarId(self.id)
  }

  /// Implements [`StackBar::show`].
  #[allow(clippy::unused_self, clippy::unnecessary_wraps)]
  pub(crate) fn show(
    &self,
    _rect: &Rect,
    _content: StackBarContent,
    _above: Option<WindowId>,
  ) -> crate::Result<()> {
    Ok(())
  }

  /// Implements [`StackBar::hide`].
  #[allow(clippy::unused_self, clippy::unnecessary_wraps)]
  pub(crate) fn hide(&self) -> crate::Result<()> {
    Ok(())
  }
}
