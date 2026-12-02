use tokio::sync::mpsc;

use crate::{platform_impl, Color, Dispatcher, Rect, WindowId};

/// How a `StackBar` lays out its titles.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StackBarLayout {
  /// One row of titles side by side.
  Tabs,
  /// One full-width row per title, top to bottom.
  Rows,
}

/// One title in a `StackBar`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackBarTab {
  pub title: String,
  pub is_active: bool,

  /// Whether a window in the tab asked for attention since it was last
  /// focused.
  pub needs_attention: bool,
}

/// What a `StackBar` draws.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StackBarContent {
  pub layout: StackBarLayout,
  pub tabs: Vec<StackBarTab>,

  /// Background of the active title.
  pub active_color: Color,

  /// Background of the other titles.
  pub inactive_color: Color,

  /// Background of an inactive title that asked for attention.
  pub attention_color: Color,
}

/// Identifies a `StackBar` in click events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StackBarId(pub isize);

/// A click on the title at `index` of the bar with `bar_id`.
#[derive(Clone, Copy, Debug)]
pub struct StackBarClick {
  pub bar_id: StackBarId,
  pub index: usize,
}

/// A strip of window titles drawn above a stack of windows.
///
/// The strip never takes focus and never shows in the taskbar or alt+tab.
/// Dropping it destroys the strip.
///
/// # Platform-specific
///
/// - **macOS**: No-op; nothing is drawn.
pub struct StackBar {
  inner: platform_impl::StackBar,
}

impl StackBar {
  /// Creates a hidden strip.
  pub fn new(dispatcher: &Dispatcher) -> crate::Result<Self> {
    Ok(Self {
      inner: platform_impl::StackBar::new(dispatcher)?,
    })
  }

  /// Id that click events for this strip carry.
  #[must_use]
  pub fn id(&self) -> StackBarId {
    self.inner.id()
  }

  /// Shows the strip at `rect` drawing `content`, placed directly above
  /// the window `above` in z-order (else on top).
  pub fn show(
    &self,
    rect: &Rect,
    content: StackBarContent,
    above: Option<WindowId>,
  ) -> crate::Result<()> {
    self.inner.show(rect, content, above)
  }

  /// Hides the strip.
  pub fn hide(&self) -> crate::Result<()> {
    self.inner.hide()
  }
}

/// Listens for clicks on the titles of every `StackBar` of an event
/// loop.
///
/// An event loop sends its clicks to one listener: the one created last.
pub struct StackBarListener {
  event_rx: mpsc::UnboundedReceiver<StackBarClick>,
}

impl StackBarListener {
  /// Creates a new [`StackBarListener`].
  pub fn new(dispatcher: &Dispatcher) -> crate::Result<Self> {
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    platform_impl::listen_for_stack_bar_clicks(event_tx, dispatcher)?;
    Ok(Self { event_rx })
  }

  /// Returns the next title click.
  ///
  /// Returns `None` if the channel has been closed.
  pub async fn next_event(&mut self) -> Option<StackBarClick> {
    self.event_rx.recv().await
  }
}

/// Bounds `(left, top, right, bottom)` of each of `count` titles in a
/// strip of `width` x `height`, laid out by `layout`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
pub(crate) fn tab_bounds(
  layout: StackBarLayout,
  count: usize,
  width: i32,
  height: i32,
) -> Vec<(i32, i32, i32, i32)> {
  let count_i32 = count.max(1) as i32;

  (0..count as i32)
    .map(|index| match layout {
      StackBarLayout::Tabs => (
        width * index / count_i32,
        0,
        width * (index + 1) / count_i32,
        height,
      ),
      StackBarLayout::Rows => (
        0,
        height * index / count_i32,
        width,
        height * (index + 1) / count_i32,
      ),
    })
    .collect()
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn tabs_split_the_width_and_rows_split_the_height() {
    assert_eq!(
      tab_bounds(StackBarLayout::Tabs, 3, 300, 24),
      vec![(0, 0, 100, 24), (100, 0, 200, 24), (200, 0, 300, 24)]
    );
    assert_eq!(
      tab_bounds(StackBarLayout::Rows, 2, 300, 48),
      vec![(0, 0, 300, 24), (0, 24, 300, 48)]
    );
    assert_eq!(tab_bounds(StackBarLayout::Tabs, 0, 300, 24), vec![]);
  }
}
