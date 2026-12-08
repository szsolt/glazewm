use std::collections::{hash_map::Entry, HashSet};

use anyhow::Context;
use uuid::Uuid;
#[cfg(target_os = "windows")]
use wm_common::WindowEffectConfig;
use wm_common::{
  CursorJumpTrigger, DisplayState, HideCorner, HideMethod, StackStyle,
  UniqueExt, WindowState, WmEvent,
};
#[cfg(target_os = "windows")]
use wm_platform::NativeWindowWindowsExt;
use wm_platform::{
  Color, Rect, StackBar, StackBarContent, StackBarLayout, StackBarTab,
  WindowZOrder,
};
#[cfg(target_os = "windows")]
use wm_platform::{CornerStyle, OpacityValue};

#[cfg(target_os = "windows")]
use crate::commands::container::enclosing_stack;
use crate::{
  commands::container::{focused_window_in, is_hidden_stack_member},
  models::{Container, SplitContainer, WindowContainer},
  traits::{CommonGetters, PositionGetters, WindowGetters},
  user_config::UserConfig,
  wm_state::{StackBarEntry, StackBarState, WmState},
};

pub fn platform_sync(
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let focused_container =
    state.focused_container().context("No focused container.")?;

  if state.pending_sync.needs_focus_update() {
    sync_focus(&focused_container, state)?;
  }

  // A focus change can switch the active tab of the stacks around the
  // focused container, so their windows are shown or hidden again.
  if state.pending_sync.needs_focus_update() {
    let stacks = focused_container
      .self_and_ancestors()
      .filter_map(|container| container.as_split().cloned())
      .filter(SplitContainer::is_stack)
      .collect::<Vec<_>>();

    state.pending_sync.queue_containers_to_redraw(stacks);
  }

  if !state.pending_sync.containers_to_redraw().is_empty()
    || !state.pending_sync.workspaces_to_reorder().is_empty()
  {
    redraw_containers(&focused_container, state, config)?;
  }

  if state.pending_sync.needs_stack_bars_update() {
    sync_stack_bars(&focused_container, state, config);
  }

  if state.pending_sync.needs_cursor_jump()
    && config.value.general.cursor_jump.enabled
  {
    jump_cursor(focused_container.clone(), state, config)?;
  }

  if state.pending_sync.needs_focused_effect_update()
    || state.pending_sync.needs_all_effects_update()
  {
    // Keep reference to the previous window that had focus effects
    // applied.
    let prev_effects_window = state.prev_effects_window.clone();
    let hidden_border_window = state.hidden_border_window.take();

    if let Ok(window) = focused_container.as_window_container() {
      let had_override = hidden_border_window == Some(window.id());

      if apply_window_effects(&window, true, had_override, config) {
        state.hidden_border_window = Some(window.id());
      }

      state.prev_effects_window = Some(window.clone());
    } else {
      state.prev_effects_window = None;
    }

    // Get windows that should have the unfocused border applied to them.
    // For the sake of performance, we only update the border of the
    // previously focused window. If the `reset_window_effects` flag is
    // passed, the unfocused border is applied to all unfocused windows.
    let unfocused_windows =
      if state.pending_sync.needs_all_effects_update() {
        state.windows()
      } else {
        prev_effects_window.into_iter().collect()
      }
      .into_iter()
      .filter(|window| window.id() != focused_container.id());

    for window in unfocused_windows {
      let had_override = hidden_border_window == Some(window.id());
      apply_window_effects(&window, false, had_override, config);
    }
  }

  state.pending_sync.clear();

  Ok(())
}

/// Shows, moves or hides the title strip of every stack, and drops the
/// strips of stacks that are gone. Strips that would not change are left
/// alone.
fn sync_stack_bars(
  focused_container: &Container,
  state: &mut WmState,
  config: &UserConfig,
) {
  let stacks = state
    .root_container
    .descendants()
    .filter_map(|container| container.as_split().cloned())
    .filter(SplitContainer::is_stack)
    .collect::<Vec<_>>();

  state
    .stack_bars
    .retain(|id, _| stacks.iter().any(|stack| stack.id() == *id));

  for stack in stacks {
    let target = stack_bar_target(
      &stack,
      focused_container,
      &state.attention_windows,
      config,
    );

    let entry = match state.stack_bars.entry(stack.id()) {
      Entry::Occupied(entry) => entry.into_mut(),
      Entry::Vacant(_) if target.is_none() => continue,
      Entry::Vacant(entry) => match StackBar::new(&state.dispatcher) {
        Ok(bar) => entry.insert(StackBarEntry { bar, shown: None }),
        Err(err) => {
          tracing::warn!("Failed to create stack bar: {}", err);
          continue;
        }
      },
    };

    if entry.shown == target {
      continue;
    }

    let result = match &target {
      Some(target) => {
        entry
          .bar
          .show(&target.rect, target.content.clone(), target.above)
      }
      None => entry.bar.hide(),
    };

    if let Err(err) = result {
      tracing::warn!("Failed to update stack bar: {}", err);
    }

    entry.shown = target;
  }
}

/// Where and what the title strip of `stack` shows, and the window it
/// sits above. `None` when the strip is hidden: its workspace is not
/// displayed, its style has no strip, or an outer stack hides it.
///
/// A tab holding any of `attention_windows` is marked as needing
/// attention.
fn stack_bar_target(
  stack: &SplitContainer,
  focused_container: &Container,
  attention_windows: &HashSet<Uuid>,
  config: &UserConfig,
) -> Option<StackBarState> {
  if stack.strip_rows() == 0
    || !stack.workspace()?.is_displayed()
    || is_hidden_stack_member(&stack.clone().into())
  {
    return None;
  }

  let stack_rect = stack.to_rect().ok()?;
  let rect = Rect::from_xy(
    stack_rect.x(),
    stack_rect.y(),
    stack_rect.width(),
    stack.strip_height().min(stack_rect.height()),
  );

  let active_id = stack.active_child().map(|child| child.id());
  let tabs = stack
    .tiling_children()
    .map(|child| StackBarTab {
      title: tab_title(&child.clone().into()),
      is_active: Some(child.id()) == active_id,
      needs_attention: child
        .self_and_descendants()
        .any(|container| attention_windows.contains(&container.id())),
    })
    .collect();

  let has_focus = focused_container
    .self_and_ancestors()
    .any(|container| container.id() == stack.id());

  let border_color =
    &config.value.window_effects.focused_window.border.color;
  let inactive_color = config.value.stacking.inactive_color.clone();
  let active_color = if has_focus {
    border_color.clone()
  } else {
    blend(border_color, &inactive_color)
  };

  let layout = match stack.stack_style() {
    Some(StackStyle::Stacked) => StackBarLayout::Rows,
    _ => StackBarLayout::Tabs,
  };

  let above = stack
    .active_child()
    .and_then(|child| focused_window_in(&child.into()))
    .map(|window| window.native().id());

  Some(StackBarState {
    rect,
    content: StackBarContent {
      layout,
      tabs,
      active_color,
      inactive_color,
      attention_color: config.value.stacking.attention_color.clone(),
    },
    above,
  })
}

/// Title of a stack's tab: its window's title, or for a sub-split the
/// title of its focused window followed by `(+n)` for the others.
fn tab_title(child: &Container) -> String {
  let title = focused_window_in(child)
    .map_or_else(String::new, |window| window.native_properties().title);

  let others = child
    .descendants()
    .filter(|container| container.as_window_container().is_ok())
    .count()
    .saturating_sub(1);

  if others == 0 {
    title
  } else {
    format!("{title} (+{others})")
  }
}

/// The color halfway between `a` and `b`.
#[allow(clippy::cast_possible_truncation)]
fn blend(a: &Color, b: &Color) -> Color {
  let mix = |x: u8, y: u8| u16::midpoint(u16::from(x), u16::from(y)) as u8;

  Color {
    r: mix(a.r, b.r),
    g: mix(a.g, b.g),
    b: mix(a.b, b.b),
    a: mix(a.a, b.a),
  }
}

fn sync_focus(
  focused_container: &Container,
  state: &mut WmState,
) -> anyhow::Result<()> {
  let native_window = focused_container.as_window_container().ok();

  // Sets focus to the appropriate target:
  // - If the container is a window, focuses that window.
  // - If the container is a workspace, "resets" focus by focusing the
  //   desktop window.
  //
  // In either case, a `PlatformEvent::WindowFocused` event is subsequently
  // triggered.
  let result = if let Some(window) = native_window {
    tracing::info!("Setting focus to window: {window}");
    window.native().focus()
  } else {
    tracing::info!("Setting focus to the desktop window.");
    state.dispatcher.reset_focus()
  };

  if let Err(err) = result {
    tracing::warn!("Failed to set focus: {}", err);
  }

  state.emit_event(WmEvent::FocusChanged {
    focused_container: focused_container.to_dto()?,
  });

  Ok(())
}

/// Finds windows that should be brought to the top of their workspace's
/// z-order.
///
/// Windows are brought to front if they match the focused window's state
/// (floating/tiling) and any of these conditions are met:
///  * Focus has changed to a different window.
///  * Focused window's state has changed (e.g. tiling -> floating).
///  * Focused window has moved to a different workspace.
fn windows_to_bring_to_front(
  focused_container: &Container,
  state: &WmState,
) -> anyhow::Result<Vec<WindowContainer>> {
  let focused_workspace =
    focused_container.workspace().context("No workspace.")?;

  // Add focused workspace if there's been a focus change.
  let workspaces_to_reorder = state
    .pending_sync
    .workspaces_to_reorder()
    .iter()
    .chain(
      state
        .pending_sync
        .needs_focus_update()
        .then_some(&focused_workspace),
    )
    .unique_by(|workspace| workspace.id());

  // Bring forward windows that match the focused state. Only do this for
  // tiling/floating windows.
  let windows_to_bring_to_front = workspaces_to_reorder
    .flat_map(|workspace| {
      let focused_descendant = workspace
        .descendant_focus_order()
        .next()
        .and_then(|container| container.as_window_container().ok());

      match focused_descendant {
        Some(focused_descendant) => workspace
          .descendants()
          .filter_map(|descendant| descendant.as_window_container().ok())
          .filter(|window| {
            let is_floating_or_tiling = matches!(
              window.state(),
              WindowState::Floating(_) | WindowState::Tiling
            );

            is_floating_or_tiling
              && window.state().is_same_state(&focused_descendant.state())
          })
          .collect(),
        None => vec![],
      }
    })
    .collect::<Vec<_>>();

  Ok(windows_to_bring_to_front)
}

#[allow(clippy::too_many_lines)]
fn redraw_containers(
  focused_container: &Container,
  state: &mut WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let windows_to_redraw = state.windows_to_redraw();
  let windows_to_bring_to_front =
    windows_to_bring_to_front(focused_container, state)?;

  let windows_to_update = {
    let mut windows = windows_to_redraw
      .iter()
      .chain(&windows_to_bring_to_front)
      .unique_by(|window| window.id())
      .collect::<Vec<_>>();

    let descendant_focus_order = state
      .root_container
      .descendant_focus_order()
      .collect::<Vec<_>>();

    // Sort the windows to update by their focus order. The most recently
    // focused window will be updated first.
    // TODO: To reduce flicker, redraw windows that will be shown first,
    // then redraw the ones to be hidden last.
    windows.sort_by_key(|window| {
      descendant_focus_order
        .iter()
        .position(|order| order.id() == window.id())
    });

    windows
  };

  // Get monitors by their optimal hide corner.
  let monitors_by_hide_corner = state.monitors_by_hide_corner();

  for window in windows_to_update.iter().rev() {
    let should_bring_to_front = windows_to_bring_to_front.contains(window);

    let workspace =
      window.workspace().context("Window has no workspace.")?;

    let monitor = window.monitor().context("No monitor.")?;
    let hide_corner = monitors_by_hide_corner
      .iter()
      .find(|(m, _)| m.id() == monitor.id())
      .map(|(_, hide_corner)| hide_corner)
      .context("Monitor not found in hide corner map.")?;

    // Whether the window should be shown above all other windows.
    let z_order = match window.state() {
      WindowState::Floating(config) if config.shown_on_top => {
        WindowZOrder::TopMost
      }
      WindowState::Fullscreen(config) if config.shown_on_top => {
        WindowZOrder::TopMost
      }
      _ if should_bring_to_front => {
        let focused_descendant = workspace
          .descendant_focus_order()
          .next()
          .and_then(|container| container.as_window_container().ok());

        if let Some(focused_descendant) = focused_descendant {
          if window.id() == focused_descendant.id() {
            WindowZOrder::Normal
          } else {
            WindowZOrder::AfterWindow(focused_descendant.native().id())
          }
        } else {
          WindowZOrder::Normal
        }
      }
      _ => WindowZOrder::Normal,
    };

    // Set the z-order of the window.
    //
    // NOTE: macOS doesn't have a robust public API for setting the z-order
    // of a window. See `NativeWindow::raise` for more details.
    #[cfg(target_os = "windows")]
    if should_bring_to_front && !windows_to_redraw.contains(window) {
      tracing::info!("Updating window z-order: {window}");

      if let Err(err) = window.native().set_z_order(&z_order) {
        tracing::warn!("Failed to set window z-order: {}", err);
      }
    }

    // Skip updating the window's position if it only required a z-order
    // change.
    if !windows_to_redraw.contains(window) {
      continue;
    }

    // Transition display state depending on whether window will be
    // shown or hidden.
    window.set_display_state(
      match (
        window.display_state(),
        workspace.is_displayed()
          && !is_hidden_stack_member(&(*window).clone().into()),
      ) {
        (DisplayState::Hidden | DisplayState::Hiding, true) => {
          DisplayState::Showing
        }
        (DisplayState::Shown | DisplayState::Showing, false) => {
          DisplayState::Hiding
        }
        _ => window.display_state(),
      },
    );

    let is_visible = matches!(
      window.display_state(),
      DisplayState::Showing | DisplayState::Shown
    );

    if let Err(err) =
      reposition_window(window, *hide_corner, &z_order, is_visible, config)
    {
      tracing::warn!("Failed to set window position: {}", err);
    }

    // Whether the window is either transitioning to or from fullscreen.
    // TODO: This check can be improved since `prev_state` can be
    // fullscreen without it needing to be marked as not fullscreen.
    #[cfg(target_os = "windows")]
    {
      let is_transitioning_fullscreen =
        match (window.prev_state(), window.state()) {
          (Some(_), WindowState::Fullscreen(s)) if !s.maximized => true,
          (Some(WindowState::Fullscreen(_)), _) => true,
          _ => false,
        };

      if is_transitioning_fullscreen {
        if let Err(err) = window.native().mark_fullscreen(matches!(
          window.state(),
          WindowState::Fullscreen(_)
        )) {
          tracing::warn!("Failed to mark window as fullscreen: {}", err);
        }
      }
    }

    // Skip setting taskbar visibility if the window is hidden (has no
    // effect). Since cloaked windows are normally always visible in the
    // taskbar, we only need to set visibility if `show_all_in_taskbar` is
    // `false`.
    #[cfg(target_os = "windows")]
    if config.value.general.hide_method == HideMethod::Cloak
      && !config.value.general.show_all_in_taskbar
      && matches!(
        window.display_state(),
        DisplayState::Showing | DisplayState::Hiding
      )
    {
      if let Err(err) = window.native().set_taskbar_visibility(is_visible)
      {
        tracing::warn!("Failed to set taskbar visibility: {}", err);
      }
    }
  }

  Ok(())
}

fn reposition_window(
  window: &WindowContainer,
  hide_corner: HideCorner,
  // LINT: `z_order` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  z_order: &WindowZOrder,
  is_visible: bool,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let rect = window
    .to_rect()?
    .apply_delta(&window.total_border_delta()?, None);

  // For `HideMethod::PlaceInCorner`, we need to reposition hidden windows
  // to the corner of the monitor.
  if config.value.general.hide_method == HideMethod::PlaceInCorner
    && !is_visible
  {
    const VISIBLE_SLIVER: i32 = 1;

    let monitor_rect = window
      .monitor()
      .context("No monitor.")?
      .native_properties()
      .working_area;

    let frame = window.native_properties().frame;

    let position_y = monitor_rect.bottom - VISIBLE_SLIVER;
    let position_x = match hide_corner {
      HideCorner::BottomLeft => {
        monitor_rect.left + VISIBLE_SLIVER - frame.width()
      }
      HideCorner::BottomRight => monitor_rect.right - VISIBLE_SLIVER,
    };

    // Even though the window size is unchanged, `NativeWindow::set_frame`
    // is used instead of `NativeWindow::reposition` because the latter
    // resulted in occasional incorrect positionings on macOS.
    window.native().set_frame(&Rect::from_xy(
      position_x,
      position_y,
      frame.width(),
      frame.height(),
    ))?;

    return Ok(());
  }

  if window.active_drag().is_some() {
    window.native().resize(rect.width(), rect.height())?;
  } else {
    #[cfg(target_os = "macos")]
    window.native().set_frame(&rect)?;

    #[cfg(target_os = "windows")]
    {
      use wm_platform::{
        SWP_ASYNCWINDOWPOS, SWP_FRAMECHANGED, SWP_NOACTIVATE,
        SWP_NOCOPYBITS, SWP_NOSENDCHANGING, WS_MAXIMIZEBOX,
      };

      // Keep the invisible shadow border off neighbouring monitors.
      // Windows maps each corner of a rect for a window that isn't
      // per-monitor DPI aware using the scale of the monitor that corner
      // lands on, so a corner on a monitor with another scale moves.
      let rect = match window.monitor() {
        Some(monitor) => clamp_shadow_to_monitor(
          &rect,
          &window.to_rect()?.apply_delta(&window.border_delta(), None),
          &monitor.native_properties().bounds,
        ),
        None => rect,
      };

      // Restore window if it's minimized/maximized and shouldn't be. This
      // is needed to be able to move and resize it.
      let should_restore = match &window.state() {
        // Need to restore window if transitioning from maximized
        // fullscreen to non-maximized fullscreen.
        WindowState::Fullscreen(fullscreen) => {
          !fullscreen.maximized && window.native().is_maximized()?
        }
        // No need to restore window if it'll be minimized. Transitioning
        // from maximized to minimized works without having to
        // restore.
        WindowState::Minimized => false,
        _ => {
          window.native().is_minimized()?
            || window.native().is_maximized()?
        }
      };

      if should_restore {
        // Restoring to position has the same effect as `ShowWindow` with
        // `SW_RESTORE`, but doesn't cause a flicker.
        window.native().restore(Some(&rect))?;
      }

      let mut swp_flags = SWP_NOACTIVATE
        | SWP_NOCOPYBITS
        | SWP_NOSENDCHANGING
        | SWP_ASYNCWINDOWPOS;

      match &window.state() {
        WindowState::Minimized => {
          if !window.native().is_minimized()? {
            window.native().minimize()?;
          }
        }
        WindowState::Fullscreen(fullscreen)
          if fullscreen.maximized
            && window.native().has_window_style(WS_MAXIMIZEBOX) =>
        {
          if !window.native().is_maximized()? {
            window.native().maximize()?;
          }

          window.native().set_window_pos(z_order, &rect, swp_flags)?;
        }
        _ => {
          swp_flags |= SWP_FRAMECHANGED;

          // Capture whether a scale correction is needed *before* the
          // move, while the window's DPI context still reflects its old
          // monitor.
          let needs_dpi_correction = needs_dpi_scale_correction(window);

          window.native().set_window_pos(z_order, &rect, swp_flags)?;

          // A second `SetWindowPos`, issued after Windows has updated the
          // window's DPI in response to the first, re-sizes it under the
          // now-correct scale.
          if needs_dpi_correction {
            window.native().set_window_pos(z_order, &rect, swp_flags)?;
          }
        }
      }

      // Set visibility based on the hide method.
      if config.value.general.hide_method == HideMethod::Cloak {
        window.native().set_cloaked(!is_visible)?;
      } else if is_visible {
        window.native().show()?;
      } else {
        window.native().hide()?;
      }
    }
  }

  Ok(())
}

/// Whether a window needs a corrective second `SetWindowPos` to be sized
/// at the right scale for the monitor it's being placed on.
///
/// The first `SetWindowPos` sizes a window under the DPI of the monitor it
/// was on, so it can spill onto the next monitor. A second call, made once
/// Windows has updated the window's DPI, corrects that.
///
/// The window's DPI is compared with its target monitor's, which also
/// catches a new window that opened straight onto a monitor with another
/// DPI. The `has_pending_dpi_adjustment` hint, set when a window opens on
/// one monitor and is placed on another, still counts as a fallback.
#[cfg(target_os = "windows")]
fn needs_dpi_scale_correction(window: &WindowContainer) -> bool {
  let window_dpi = window.native().dpi().ok().flatten();
  let monitor_dpi = window.monitor().map(|m| m.native_properties().dpi);
  let has_dpi_mismatch =
    matches!((window_dpi, monitor_dpi), (Some(w), Some(m)) if w != m);

  has_dpi_mismatch || window.has_pending_dpi_adjustment()
}

/// Pulls each edge of a window's outer rect (frame plus invisible
/// shadow) back inside the monitor's bounds, if only the shadow sticks
/// out on that edge.
///
/// Edges whose visible frame already lies off the monitor (e.g. a
/// floating window spanning two monitors) are left untouched.
#[cfg(any(target_os = "windows", test))]
fn clamp_shadow_to_monitor(
  outer: &Rect,
  frame: &Rect,
  monitor: &Rect,
) -> Rect {
  let left = if frame.left >= monitor.left {
    outer.left.max(monitor.left)
  } else {
    outer.left
  };
  let top = if frame.top >= monitor.top {
    outer.top.max(monitor.top)
  } else {
    outer.top
  };
  let right = if frame.right <= monitor.right {
    outer.right.min(monitor.right)
  } else {
    outer.right
  };
  let bottom = if frame.bottom <= monitor.bottom {
    outer.bottom.min(monitor.bottom)
  } else {
    outer.bottom
  };

  Rect::from_ltrb(left, top, right, bottom)
}

fn jump_cursor(
  focused_container: Container,
  state: &WmState,
  config: &UserConfig,
) -> anyhow::Result<()> {
  let cursor_jump = &config.value.general.cursor_jump;

  let jump_target = match cursor_jump.trigger {
    CursorJumpTrigger::WindowFocus => Some(focused_container),
    CursorJumpTrigger::MonitorFocus => {
      let target_monitor =
        focused_container.monitor().context("No monitor.")?;

      let cursor_monitor = state
        .dispatcher
        .cursor_position()
        .ok()
        .and_then(|pos| state.monitor_at_point(&pos));

      // Jump to the target monitor if the cursor is not already on it.
      cursor_monitor
        .filter(|monitor| monitor.id() != target_monitor.id())
        .map(|_| target_monitor.into())
    }
  };

  if let Some(jump_target) = jump_target {
    let center = jump_target.to_rect()?.center_point();

    if let Err(err) = state.dispatcher.set_cursor_position(&center) {
      tracing::warn!("Failed to set cursor position: {}", err);
    }
  }

  Ok(())
}

/// Applies the configured window effects to `window`.
///
/// `had_override` says whether the window last got the hidden-stack border
/// color, so that color is cleared even when borders are disabled.
///
/// Returns whether the window now has the hidden-stack border color.
#[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
fn apply_window_effects(
  window: &WindowContainer,
  is_focused: bool,
  had_override: bool,
  config: &UserConfig,
) -> bool {
  let window_effects = &config.value.window_effects;

  // LINT: `effect_config` is only used on Windows.
  #[cfg_attr(not(target_os = "windows"), allow(unused_variables))]
  let effect_config = if is_focused {
    &window_effects.focused_window
  } else {
    &window_effects.other_windows
  };

  // While focused, the visible window of a hidden-style stack gets its
  // own border color to show that more windows are behind it.
  #[cfg(target_os = "windows")]
  let hidden_stack_color = enclosing_stack(&window.clone().into())
    .filter(|(stack, _)| {
      is_focused && stack.stack_style() == Some(StackStyle::Hidden)
    })
    .map(|_| &config.value.stacking.hidden_border_color);

  #[cfg(not(target_os = "windows"))]
  let hidden_stack_color: Option<&Color> = None;

  // Skip if both focused + non-focused window effects are disabled and
  // there is no stack color to set or clear.
  #[cfg(target_os = "windows")]
  if window_effects.focused_window.border.enabled
    || window_effects.other_windows.border.enabled
    || hidden_stack_color.is_some()
    || had_override
  {
    apply_border_effect(window, effect_config, hidden_stack_color);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.hide_title_bar.enabled
    || window_effects.other_windows.hide_title_bar.enabled
  {
    apply_hide_title_bar_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.corner_style.enabled
    || window_effects.other_windows.corner_style.enabled
  {
    apply_corner_effect(window, effect_config);
  }

  #[cfg(target_os = "windows")]
  if window_effects.focused_window.transparency.enabled
    || window_effects.other_windows.transparency.enabled
  {
    apply_transparency_effect(window, effect_config);
  }

  hidden_stack_color.is_some()
}

#[cfg(target_os = "windows")]
fn apply_border_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
  override_color: Option<&Color>,
) {
  let border_color = if override_color.is_some() {
    override_color
  } else if effect_config.border.enabled {
    Some(&effect_config.border.color)
  } else {
    None
  };

  _ = window.native().set_border_color(border_color);

  let native = window.native().clone();
  let border_color = border_color.cloned();

  // Re-apply border color after a short delay to better handle
  // windows that change it themselves.
  tokio::task::spawn(async move {
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    _ = native.set_border_color(border_color.as_ref());
  });
}

#[cfg(target_os = "windows")]
fn apply_hide_title_bar_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  _ = window
    .native()
    .set_title_bar_visibility(!effect_config.hide_title_bar.enabled);
}

#[cfg(target_os = "windows")]
fn apply_corner_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let corner_style = if effect_config.corner_style.enabled {
    &effect_config.corner_style.style
  } else {
    &CornerStyle::Default
  };

  _ = window.native().set_corner_style(corner_style);
}

#[cfg(target_os = "windows")]
fn apply_transparency_effect(
  window: &WindowContainer,
  effect_config: &WindowEffectConfig,
) {
  let transparency = if effect_config.transparency.enabled {
    &effect_config.transparency.opacity
  } else {
    // Reset the transparency to default.
    &OpacityValue::from_alpha(u8::MAX)
  };

  _ = window.native().set_transparency(transparency);
}

#[cfg(test)]
mod tests {
  use std::collections::HashSet;

  use wm_common::StackStyle;
  use wm_platform::{Rect, StackBarLayout};

  use super::{clamp_shadow_to_monitor, stack_bar_target, tab_title};
  use crate::{
    commands::container::set_focused_descendant,
    models::{Monitor, SplitContainer, TilingWindow, Workspace},
    test_utils::mock_user_config,
    traits::CommonGetters,
  };

  /// Builds a displayed workspace holding `stack[a, inner[b, c]]`, both
  /// splits stacked with `style`, with `a` focused.
  fn nested_stack(
    style: StackStyle,
  ) -> (SplitContainer, SplitContainer, TilingWindow, TilingWindow) {
    let a = TilingWindow::mock().title("a".to_string()).call();
    let b = TilingWindow::mock().title("b".to_string()).call();
    let c = TilingWindow::mock().title("c".to_string()).call();
    let inner = SplitContainer::mock()
      .tiling_containers(vec![b.clone().into(), c.into()])
      .call();
    let stack = SplitContainer::mock()
      .tiling_containers(vec![a.clone().into(), inner.clone().into()])
      .call();
    let workspace = Workspace::mock()
      .tiling_containers(vec![stack.clone().into()])
      .call();
    let _monitor = Monitor::mock().workspaces(vec![workspace]).call();

    stack.set_stack_style(Some(style));
    inner.set_stack_style(Some(style));
    set_focused_descendant(&a.clone().into(), None);

    (stack, inner, a, b)
  }

  #[test]
  fn strip_layout_follows_the_stack_style() {
    let config = mock_user_config();

    for (style, layout) in [
      (StackStyle::Tabbed, Some(StackBarLayout::Tabs)),
      (StackStyle::Stacked, Some(StackBarLayout::Rows)),
      (StackStyle::Hidden, None),
    ] {
      let (stack, _, a, _) = nested_stack(style);
      let target =
        stack_bar_target(&stack, &a.into(), &HashSet::new(), &config);

      assert_eq!(target.map(|target| target.content.layout), layout);
    }
  }

  /// A tab is marked when any window in it asked for attention.
  #[test]
  fn tab_holding_an_attention_window_is_marked() {
    let config = mock_user_config();
    let (stack, _, a, b) = nested_stack(StackStyle::Tabbed);
    let attention = HashSet::from([b.id()]);

    let marks = stack_bar_target(&stack, &a.into(), &attention, &config)
      .map(|target| {
        target
          .content
          .tabs
          .iter()
          .map(|tab| tab.needs_attention)
          .collect::<Vec<_>>()
      });

    assert_eq!(marks, Some(vec![false, true]));
  }

  #[test]
  fn strip_of_a_nested_stack_hides_with_its_tab() {
    let config = mock_user_config();
    let (_, inner, a, b) = nested_stack(StackStyle::Tabbed);

    assert!(
      stack_bar_target(&inner, &a.into(), &HashSet::new(), &config)
        .is_none()
    );

    set_focused_descendant(&b.clone().into(), None);
    assert!(
      stack_bar_target(&inner, &b.into(), &HashSet::new(), &config)
        .is_some()
    );
  }

  #[test]
  fn sub_split_tab_counts_the_other_windows() {
    let (_, inner, a, b) = nested_stack(StackStyle::Tabbed);
    set_focused_descendant(&b.into(), None);

    assert_eq!(tab_title(&a.into()), "a");
    assert_eq!(tab_title(&inner.into()), "b (+1)");
  }

  #[test]
  fn clamp_shadow_to_monitor_trims_only_shadow_overhang() {
    let monitor = Rect::from_ltrb(0, 0, 5120, 1440);

    // Left tile with a 4px gap and a 7px shadow pokes 3px off the left.
    let frame = Rect::from_ltrb(4, 92, 1152, 1388);
    let outer = Rect::from_ltrb(-3, 92, 1159, 1395);
    assert_eq!(
      clamp_shadow_to_monitor(&outer, &frame, &monitor),
      Rect::from_ltrb(0, 92, 1159, 1395)
    );

    // A frame already off the monitor (spanning two) is left as is.
    let frame = Rect::from_ltrb(-500, 92, 500, 1388);
    let outer = Rect::from_ltrb(-507, 92, 507, 1395);
    assert_eq!(clamp_shadow_to_monitor(&outer, &frame, &monitor), outer);
  }
}
