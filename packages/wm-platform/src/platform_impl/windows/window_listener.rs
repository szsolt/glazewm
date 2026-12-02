use std::sync::OnceLock;

use tokio::sync::mpsc;
use windows::{
  core::w,
  Win32::{
    Foundation::HWND,
    UI::{
      Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK},
      WindowsAndMessaging::{
        DeregisterShellHookWindow, RegisterShellHookWindow,
        RegisterWindowMessageW, EVENT_OBJECT_CLOAKED,
        EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE,
        EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE,
        EVENT_OBJECT_SHOW, EVENT_OBJECT_UNCLOAKED,
        EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
        EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND,
        EVENT_SYSTEM_MOVESIZESTART, HSHELL_HIGHBIT, HSHELL_REDRAW,
        OBJID_WINDOW, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS,
      },
    },
  },
};

use super::NativeWindow;
use crate::{Dispatcher, DispatcherExtWindows, WindowEvent, WindowId};

/// Shell hook code for a window flashing its taskbar button. Missing from
/// the `windows` crate.
const HSHELL_FLASH: u32 = HSHELL_REDRAW | HSHELL_HIGHBIT;

thread_local! {
  /// Sender for window events. For use with hook procedure.
  static EVENT_TX: OnceLock<mpsc::UnboundedSender<WindowEvent>> = const { OnceLock::new() };
}

/// Platform-specific implementation of [`WindowEventNotification`].
#[derive(Clone, Debug)]
pub struct WindowEventNotificationInner;

/// Platform-specific implementation of [`WindowListener`].
pub(crate) struct WindowListener {
  hook_handles: Vec<HWINEVENTHOOK>,

  /// Id of the window procedure callback that receives shell hook
  /// messages, until terminated.
  shell_hook_callback_id: Option<usize>,

  dispatcher: Dispatcher,
}

impl WindowListener {
  /// Implements [`WindowListener::new`].
  pub(crate) fn new(
    event_tx: mpsc::UnboundedSender<WindowEvent>,
    dispatcher: &Dispatcher,
  ) -> crate::Result<Self> {
    let shell_hook_callback_id =
      Self::hook_shell_messages(event_tx.clone(), dispatcher)?;

    let hook_handles = dispatcher.dispatch_sync(move || {
      EVENT_TX.with(|lock| lock.set(event_tx)).map_err(|_| {
        crate::Error::Platform(
          "Window event sender already set.".to_string(),
        )
      })?;

      Self::hook_win_events()
    })??;

    Ok(Self {
      hook_handles,
      shell_hook_callback_id: Some(shell_hook_callback_id),
      dispatcher: dispatcher.clone(),
    })
  }

  /// Implements [`WindowListener::terminate`].
  pub(crate) fn terminate(&mut self) {
    for handle in self.hook_handles.drain(..) {
      let _ = unsafe { UnhookWinEvent(handle) };
    }

    if let Some(id) = self.shell_hook_callback_id.take() {
      let handle = HWND(self.dispatcher.message_window_handle());

      // SAFETY: The handle is the event loop's own message window.
      let _ = unsafe { DeregisterShellHookWindow(handle) };

      if let Err(err) = self.dispatcher.deregister_wndproc_callback(id) {
        tracing::warn!("Failed to remove shell hook callback: {err}");
      }
    }
  }

  /// Registers the event loop's message window for shell hook messages
  /// and forwards taskbar flashes as `WindowEvent::Flashed`.
  ///
  /// Returns the id of the registered window procedure callback.
  fn hook_shell_messages(
    event_tx: mpsc::UnboundedSender<WindowEvent>,
    dispatcher: &Dispatcher,
  ) -> crate::Result<usize> {
    // SAFETY: Registers a static, null-terminated message name.
    let shell_hook_message =
      unsafe { RegisterWindowMessageW(w!("SHELLHOOK")) };

    let callback_id = dispatcher.register_wndproc_callback(Box::new(
      move |_hwnd, message, wparam, lparam| {
        if message != shell_hook_message {
          return None;
        }

        #[allow(clippy::cast_possible_truncation)]
        if wparam as u32 == HSHELL_FLASH && lparam != 0 {
          let event = WindowEvent::Flashed {
            window: NativeWindow::new(lparam).into(),
            notification: crate::WindowEventNotification(None),
          };

          if let Err(err) = event_tx.send(event) {
            tracing::warn!("Failed to send window event: {}.", err);
          }
        }

        Some(0)
      },
    ))?;

    let handle = HWND(dispatcher.message_window_handle());

    // SAFETY: The handle is the event loop's own message window, which
    // outlives the listener.
    if !unsafe { RegisterShellHookWindow(handle) }.as_bool() {
      dispatcher.deregister_wndproc_callback(callback_id)?;

      return Err(crate::Error::Platform(
        "Failed to register shell hook window.".to_string(),
      ));
    }

    Ok(callback_id)
  }

  /// Creates several window event hooks via `SetWinEventHook`.
  ///
  /// Separate hooks are created per event range, which is more performant
  /// than a single hook covering all events.
  fn hook_win_events() -> crate::Result<Vec<HWINEVENTHOOK>> {
    let event_ranges = [
      (EVENT_OBJECT_DESTROY, EVENT_OBJECT_HIDE),
      (EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MINIMIZEEND),
      (EVENT_SYSTEM_MOVESIZESTART, EVENT_SYSTEM_MOVESIZEEND),
      (EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_FOREGROUND),
      (EVENT_OBJECT_LOCATIONCHANGE, EVENT_OBJECT_NAMECHANGE),
      (EVENT_OBJECT_CLOAKED, EVENT_OBJECT_UNCLOAKED),
    ];

    event_ranges
      .iter()
      .try_fold(Vec::new(), |mut handles, (min, max)| {
        // Create a window hook for the event range.
        let hook_handle = unsafe {
          SetWinEventHook(
            *min,
            *max,
            None,
            Some(Self::window_event_proc),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
          )
        };

        if hook_handle.is_invalid() {
          return Err(crate::Error::Platform(
            "Failed to set window event hook.".to_string(),
          ));
        }

        handles.push(hook_handle);
        Ok(handles)
      })
  }

  /// Callback passed to `SetWinEventHook`.
  ///
  /// This function is called on selected window events, and forwards them
  /// through an MPSC channel.
  extern "system" fn window_event_proc(
    _hook: HWINEVENTHOOK,
    event_type: u32,
    handle: HWND,
    id_object: i32,
    id_child: i32,
    _event_thread: u32,
    _event_time: u32,
  ) {
    // Check whether the event is associated with a window object rather
    // than a UI control.
    let is_window_event =
      id_object == OBJID_WINDOW.0 && id_child == 0 && handle != HWND(0);

    if !is_window_event {
      return;
    }

    let Some(event_tx) = EVENT_TX.with(|lock| lock.get().cloned()) else {
      return;
    };

    let notification = crate::WindowEventNotification(None);

    let event = match event_type {
      EVENT_OBJECT_DESTROY => WindowEvent::Destroyed {
        window_id: WindowId(handle.0),
        notification,
      },
      EVENT_SYSTEM_FOREGROUND => WindowEvent::Focused {
        window: NativeWindow::new(handle.0).into(),
        notification,
      },
      EVENT_OBJECT_HIDE | EVENT_OBJECT_CLOAKED => WindowEvent::Hidden {
        window: NativeWindow::new(handle.0).into(),
        notification,
      },
      EVENT_OBJECT_LOCATIONCHANGE => WindowEvent::MovedOrResized {
        window: NativeWindow::new(handle.0).into(),
        is_interactive_start: false,
        is_interactive_end: false,
        notification,
      },
      EVENT_SYSTEM_MINIMIZESTART => WindowEvent::Minimized {
        window: NativeWindow::new(handle.0).into(),
        notification,
      },
      EVENT_SYSTEM_MINIMIZEEND => WindowEvent::MinimizeEnded {
        window: NativeWindow::new(handle.0).into(),
        notification,
      },
      EVENT_SYSTEM_MOVESIZESTART => WindowEvent::MovedOrResized {
        window: NativeWindow::new(handle.0).into(),
        is_interactive_start: true,
        is_interactive_end: false,
        notification,
      },
      EVENT_SYSTEM_MOVESIZEEND => WindowEvent::MovedOrResized {
        window: NativeWindow::new(handle.0).into(),
        is_interactive_start: false,
        is_interactive_end: true,
        notification,
      },
      EVENT_OBJECT_SHOW | EVENT_OBJECT_UNCLOAKED => WindowEvent::Shown {
        window: NativeWindow::new(handle.0).into(),
        notification,
      },
      EVENT_OBJECT_NAMECHANGE => WindowEvent::TitleChanged {
        window: NativeWindow::new(handle.0).into(),
        notification,
      },
      _ => return,
    };

    if let Err(err) = event_tx.send(event) {
      tracing::warn!("Failed to send window event: {}.", err);
    }
  }
}

impl Drop for WindowListener {
  fn drop(&mut self) {
    self.terminate();
  }
}
