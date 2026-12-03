use std::{
  cell::{Cell, RefCell},
  collections::HashMap,
};

use tokio::sync::mpsc;
use tracing::warn;
use windows::{
  core::{w, PCWSTR},
  Win32::{
    Foundation::{
      COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
    },
    Graphics::Gdi::{
      BeginPaint, CreateFontIndirectW, CreateSolidBrush, DeleteObject,
      DrawTextW, EndPaint, FillRect, InvalidateRect, SelectObject,
      SetBkMode, SetTextColor, DRAW_TEXT_FORMAT, DT_CENTER,
      DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
      PAINTSTRUCT, TRANSPARENT,
    },
    UI::{
      Input::KeyboardAndMouse::{
        GetKeyState, ReleaseCapture, SetCapture, VK_MENU,
      },
      WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect,
        GetCursorPos, GetSystemMetrics, GetWindow, GetWindowRect,
        LoadCursorW, RegisterClassW, SetCursor, SetWindowPos, ShowWindow,
        SystemParametersInfoW, GW_HWNDPREV, HWND_TOP, IDC_ARROW,
        IDC_SIZEALL, MA_NOACTIVATE, NONCLIENTMETRICSW,
        SET_WINDOW_POS_FLAGS, SM_CXDRAG, SM_CYDRAG,
        SPI_GETNONCLIENTMETRICS, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
        SWP_SHOWWINDOW, SW_HIDE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
        WM_CAPTURECHANGED, WM_ERASEBKGND, WM_LBUTTONDOWN, WM_LBUTTONUP,
        WM_MOUSEACTIVATE, WM_MOUSEMOVE, WM_PAINT, WNDCLASSW,
        WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
      },
    },
  },
};

use crate::{
  stack_bar::tab_bounds, Color, Dispatcher, Point, Rect, StackBarContent,
  StackBarEvent, StackBarId, StackBarLayout, WindowId,
};

/// Window class of every strip.
const CLASS_NAME: PCWSTR = w!("GlazeWM:StackBar");

/// Space between a title and the edges of its tab, in pixels.
const TEXT_PADDING: i32 = 8;

thread_local! {
  /// What each strip draws, keyed by its window handle. Only touched on
  /// the event loop thread, where the strips' window procedure runs.
  static CONTENTS: RefCell<HashMap<isize, StackBarContent>> =
    RefCell::new(HashMap::new());

  /// Where clicks and drags on the strips go: the last
  /// `StackBarListener` created for this event loop.
  static EVENT_TX: RefCell<Option<mpsc::UnboundedSender<StackBarEvent>>> =
    const { RefCell::new(None) };

  /// The left button press on a strip being followed, until release.
  static PRESS: Cell<Option<Press>> = const { Cell::new(None) };

  /// Whether `CLASS_NAME` has been registered on this thread.
  static IS_CLASS_REGISTERED: Cell<bool> = const { Cell::new(false) };
}

/// A left button press on a title of a strip.
#[derive(Clone, Copy)]
struct Press {
  /// Index of the pressed title.
  index: usize,

  /// Where the press happened, in the strip's client coordinates.
  x: i32,
  y: i32,

  /// Whether Alt was held, which drags the whole stack.
  is_alt: bool,

  /// Whether an Alt drag has passed the system drag threshold.
  is_dragging: bool,

  /// Where the strip sat on screen when pressed, and the window just
  /// above it in z-order (0 when it was on top), to put it back after an
  /// Alt drag.
  origin: (i32, i32),
  prev_hwnd: isize,
}

/// Sends clicks and drags on the strips of the dispatcher's event loop to
/// `event_tx`. Implements [`StackBarListener::new`].
pub(crate) fn listen_for_stack_bar_events(
  event_tx: mpsc::UnboundedSender<StackBarEvent>,
  dispatcher: &Dispatcher,
) -> crate::Result<()> {
  dispatcher.dispatch_sync(move || {
    EVENT_TX.with(|tx| *tx.borrow_mut() = Some(event_tx));
  })
}

/// Sends `event` to the listener, if there is one.
fn send_event(event: StackBarEvent) {
  EVENT_TX.with(|tx| {
    if let Some(tx) = tx.borrow().as_ref() {
      // The listener is gone only while the WM shuts down.
      let _ = tx.send(event);
    }
  });
}

/// Platform-specific implementation of [`StackBar`].
pub(crate) struct StackBar {
  hwnd: isize,
  dispatcher: Dispatcher,
}

impl StackBar {
  /// Implements [`StackBar::new`].
  pub(crate) fn new(dispatcher: &Dispatcher) -> crate::Result<Self> {
    let hwnd = dispatcher.dispatch_sync(create_window)??;

    Ok(Self {
      hwnd,
      dispatcher: dispatcher.clone(),
    })
  }

  /// Implements [`StackBar::id`].
  pub(crate) fn id(&self) -> StackBarId {
    StackBarId(self.hwnd)
  }

  /// Implements [`StackBar::show`].
  pub(crate) fn show(
    &self,
    rect: &Rect,
    content: StackBarContent,
    above: Option<WindowId>,
  ) -> crate::Result<()> {
    let hwnd = self.hwnd;
    let rect = rect.clone();

    self.dispatcher.dispatch_async(move || {
      let is_changed = CONTENTS.with(|contents| {
        contents.borrow_mut().insert(hwnd, content.clone())
          != Some(content)
      });

      // Sit directly above `above` by going below the window that is
      // above it. Already being that window means the order is right.
      let prev = above
        .map(|above| unsafe { GetWindow(HWND(above.0), GW_HWNDPREV) });

      let (insert_after, z_flag) = match prev {
        Some(prev) if prev.0 == hwnd => (HWND_TOP, SWP_NOZORDER),
        Some(prev) if prev.0 != 0 => {
          (prev, SET_WINDOW_POS_FLAGS::default())
        }
        _ => (HWND_TOP, SET_WINDOW_POS_FLAGS::default()),
      };

      // SAFETY: `hwnd` is a strip window owned by this thread.
      let result = unsafe {
        SetWindowPos(
          HWND(hwnd),
          insert_after,
          rect.x(),
          rect.y(),
          rect.width(),
          rect.height(),
          SWP_NOACTIVATE | SWP_SHOWWINDOW | z_flag,
        )
      };

      if let Err(err) = result {
        warn!("Failed to show stack bar: {}", err);
      }

      if is_changed {
        // SAFETY: `hwnd` is a strip window owned by this thread.
        unsafe { InvalidateRect(HWND(hwnd), None, false) };
      }
    })
  }

  /// Implements [`StackBar::hide`].
  pub(crate) fn hide(&self) -> crate::Result<()> {
    let hwnd = self.hwnd;

    self.dispatcher.dispatch_async(move || {
      // SAFETY: `hwnd` is a strip window owned by this thread.
      unsafe { ShowWindow(HWND(hwnd), SW_HIDE) };
    })
  }
}

impl Drop for StackBar {
  fn drop(&mut self) {
    let hwnd = self.hwnd;

    let result = self.dispatcher.dispatch_async(move || {
      CONTENTS.with(|contents| contents.borrow_mut().remove(&hwnd));

      // SAFETY: `hwnd` is a strip window owned by this thread.
      if let Err(err) = unsafe { DestroyWindow(HWND(hwnd)) } {
        warn!("Failed to destroy stack bar: {}", err);
      }
    });

    if let Err(err) = result {
      warn!("Failed to destroy stack bar: {}", err);
    }
  }
}

/// Creates a hidden strip window, registering its class on first use.
///
/// Must run on the event loop thread.
fn create_window() -> crate::Result<isize> {
  if !IS_CLASS_REGISTERED.get() {
    let wnd_class = WNDCLASSW {
      lpszClassName: CLASS_NAME,
      lpfnWndProc: Some(window_proc),
      // SAFETY: Loads a stock system cursor.
      hCursor: unsafe { LoadCursorW(None, IDC_ARROW) }.unwrap_or_default(),
      ..Default::default()
    };

    // SAFETY: `wnd_class` is fully initialized and outlives the call.
    unsafe { RegisterClassW(&raw const wnd_class) };
    IS_CLASS_REGISTERED.set(true);
  }

  // SAFETY: The class was registered above.
  let handle = unsafe {
    CreateWindowExW(
      WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
      CLASS_NAME,
      w!("GlazeWM stack bar"),
      WS_POPUP,
      0,
      0,
      0,
      0,
      None,
      None,
      HINSTANCE::default(),
      None,
    )
  };

  if handle.0 == 0 {
    return Err(crate::Error::Platform(
      "Creation of stack bar window failed.".to_string(),
    ));
  }

  Ok(handle.0)
}

/// Window procedure of the strips.
///
/// Pressing a title shows its window. Dragging the title past the system
/// drag threshold pulls the window out of the stack, and dragging with Alt
/// held moves the whole stack to where the button is released.
///
/// SAFETY: Called by Windows on the event loop thread with a valid `hwnd`
/// of a strip, which the calls below act on.
#[allow(clippy::cast_possible_wrap)]
unsafe extern "system" fn window_proc(
  hwnd: HWND,
  msg: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  let bar_id = StackBarId(hwnd.0);

  match msg {
    // Clicking must never take focus from the windows.
    WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
    WM_LBUTTONDOWN => {
      let (x, y) = client_point(lparam);

      if let Some(index) = clicked_index(hwnd, x, y) {
        let is_alt = GetKeyState(VK_MENU.0.into()) < 0;

        // An Alt press only grabs the stack, so the shown tab stays.
        if !is_alt {
          send_event(StackBarEvent::Clicked { bar_id, index });
        }

        let mut rect = RECT::default();
        let _ = GetWindowRect(hwnd, &raw mut rect);

        PRESS.set(Some(Press {
          index,
          x,
          y,
          is_alt,
          is_dragging: false,
          origin: (rect.left, rect.top),
          prev_hwnd: GetWindow(hwnd, GW_HWNDPREV).0,
        }));

        // Keep receiving mouse moves once the cursor leaves the strip.
        SetCapture(hwnd);
      }

      LRESULT(0)
    }
    WM_MOUSEMOVE => {
      let Some(mut press) = PRESS.get() else {
        return LRESULT(0);
      };

      // The strip follows the cursor during an Alt drag, held where it
      // was grabbed, to show what is being dragged.
      if press.is_dragging {
        follow_cursor(hwnd, &press);
        return LRESULT(0);
      }

      let (x, y) = client_point(lparam);
      let is_past_threshold = (x - press.x).abs()
        > GetSystemMetrics(SM_CXDRAG)
        || (y - press.y).abs() > GetSystemMetrics(SM_CYDRAG);

      if !is_past_threshold {
        return LRESULT(0);
      }

      if press.is_alt {
        press.is_dragging = true;
        PRESS.set(Some(press));
        SetCursor(LoadCursorW(None, IDC_SIZEALL).unwrap_or_default());
        follow_cursor(hwnd, &press);
      } else {
        // The window's own move loop takes over the held button.
        PRESS.set(None);
        let _ = ReleaseCapture();
        send_event(StackBarEvent::TitleDragged {
          bar_id,
          index: press.index,
        });
      }

      LRESULT(0)
    }
    WM_LBUTTONUP => {
      if let Some(press) = PRESS.take() {
        let _ = ReleaseCapture();

        if press.is_dragging {
          // Wherever the stack lands, its strip is moved there with it.
          return_to_origin(hwnd, &press);
        }

        let mut point = POINT::default();
        if press.is_dragging && GetCursorPos(&raw mut point).is_ok() {
          send_event(StackBarEvent::Dropped {
            bar_id,
            position: Point {
              x: point.x,
              y: point.y,
            },
          });
        }
      }

      LRESULT(0)
    }
    // Losing the capture to another window cancels the drag.
    WM_CAPTURECHANGED => {
      if let Some(press) = PRESS.take().filter(|press| press.is_dragging) {
        return_to_origin(hwnd, &press);
      }

      LRESULT(0)
    }
    // Painting covers the whole strip.
    WM_ERASEBKGND => LRESULT(1),
    WM_PAINT => {
      paint(hwnd);
      LRESULT(0)
    }
    _ => DefWindowProcW(hwnd, msg, wparam, lparam),
  }
}

/// Moves the strip, on top of other windows, so the point `press` grabbed
/// sits under the cursor.
fn follow_cursor(hwnd: HWND, press: &Press) {
  let mut cursor = POINT::default();

  // SAFETY: `cursor` is a valid out pointer, and `hwnd` is a strip window
  // owned by this thread.
  unsafe {
    if GetCursorPos(&raw mut cursor).is_ok() {
      let _ = SetWindowPos(
        hwnd,
        HWND_TOP,
        cursor.x - press.x,
        cursor.y - press.y,
        0,
        0,
        SWP_NOSIZE | SWP_NOACTIVATE,
      );
    }
  }
}

/// Puts the strip back where, and at the z-order, it sat when `press`
/// grabbed it.
fn return_to_origin(hwnd: HWND, press: &Press) {
  let insert_after = match press.prev_hwnd {
    0 => HWND_TOP,
    prev => HWND(prev),
  };

  // SAFETY: `hwnd` is a strip window owned by this thread.
  let _ = unsafe {
    SetWindowPos(
      hwnd,
      insert_after,
      press.origin.0,
      press.origin.1,
      0,
      0,
      SWP_NOSIZE | SWP_NOACTIVATE,
    )
  };
}

/// Point in client coordinates that a mouse message's `lparam` carries.
#[allow(clippy::cast_possible_truncation)]
fn client_point(lparam: LPARAM) -> (i32, i32) {
  (
    i32::from((lparam.0 & 0xffff) as i16),
    i32::from(((lparam.0 >> 16) & 0xffff) as i16),
  )
}

/// Size of the strip's client area.
fn client_size(hwnd: HWND) -> (i32, i32) {
  let mut rect = RECT::default();

  // SAFETY: `rect` is a valid out pointer.
  if unsafe { GetClientRect(hwnd, &raw mut rect) }.is_err() {
    return (0, 0);
  }

  (rect.right - rect.left, rect.bottom - rect.top)
}

/// Index of the title under the point `(x, y)` of the strip.
fn clicked_index(hwnd: HWND, x: i32, y: i32) -> Option<usize> {
  let (width, height) = client_size(hwnd);

  CONTENTS.with(|contents| {
    let contents = contents.borrow();
    let content = contents.get(&hwnd.0)?;

    tab_bounds(content.layout, content.tabs.len(), width, height)
      .iter()
      .position(|&(left, top, right, bottom)| {
        (left..right).contains(&x) && (top..bottom).contains(&y)
      })
  })
}

/// Draws the strip's titles.
fn paint(hwnd: HWND) {
  let mut paint_struct = PAINTSTRUCT::default();

  // SAFETY: `paint_struct` is a valid out pointer, and is passed to
  // `EndPaint` below.
  let hdc = unsafe { BeginPaint(hwnd, &raw mut paint_struct) };
  let (width, height) = client_size(hwnd);

  CONTENTS.with(|contents| {
    let Some(content) = contents.borrow().get(&hwnd.0).cloned() else {
      return;
    };

    let bounds =
      tab_bounds(content.layout, content.tabs.len(), width, height);
    let row_height = bounds.first().map_or(height, |b| b.3 - b.1);

    // Thin separators between titles, in a darker shade.
    fill(
      hdc,
      &RECT {
        left: 0,
        top: 0,
        right: width,
        bottom: height,
      },
      &darken(&content.inactive_color),
    );

    // SAFETY: Selects a font owned by this function into the device
    // context, and restores the previous one before deleting it.
    unsafe {
      let font = caption_font(row_height);
      let prev_font = SelectObject(hdc, font);
      SetBkMode(hdc, TRANSPARENT);

      for (tab, &(left, top, right, bottom)) in
        content.tabs.iter().zip(&bounds)
      {
        let color = if tab.is_active {
          &content.active_color
        } else if tab.needs_attention {
          &content.attention_color
        } else {
          &content.inactive_color
        };

        let mut rect = RECT {
          left,
          top,
          right: if right < width { right - 1 } else { right },
          bottom: if bottom < height { bottom - 1 } else { bottom },
        };
        fill(hdc, &rect, color);

        SetTextColor(hdc, text_color(color));
        rect.left += TEXT_PADDING;
        rect.right -= TEXT_PADDING;

        let align = match content.layout {
          StackBarLayout::Tabs => DT_CENTER,
          StackBarLayout::Rows => DT_LEFT,
        };

        let mut text = tab.title.encode_utf16().collect::<Vec<_>>();
        DrawTextW(
          hdc,
          &mut text,
          &raw mut rect,
          DRAW_TEXT_FORMAT(
            (DT_SINGLELINE | DT_VCENTER | DT_END_ELLIPSIS | DT_NOPREFIX).0
              | align.0,
          ),
        );
      }

      SelectObject(hdc, prev_font);
      _ = DeleteObject(font);
    }
  });

  // SAFETY: Pairs with `BeginPaint` above.
  _ = unsafe { EndPaint(hwnd, &raw const paint_struct) };
}

/// Fills `rect` with `color`.
fn fill(
  hdc: windows::Win32::Graphics::Gdi::HDC,
  rect: &RECT,
  color: &Color,
) {
  // SAFETY: The brush is created and deleted here.
  unsafe {
    let brush = CreateSolidBrush(COLORREF(color.to_bgr()));
    FillRect(hdc, rect, brush);
    _ = DeleteObject(brush);
  }
}

/// The system caption font, sized to fit a row `row_height` tall. The
/// caller deletes it.
fn caption_font(row_height: i32) -> windows::Win32::Graphics::Gdi::HFONT {
  #[allow(clippy::cast_possible_truncation)]
  let mut metrics = NONCLIENTMETRICSW {
    cbSize: std::mem::size_of::<NONCLIENTMETRICSW>() as u32,
    ..Default::default()
  };

  // SAFETY: `metrics` is a valid out pointer of the size given.
  let _ = unsafe {
    SystemParametersInfoW(
      SPI_GETNONCLIENTMETRICS,
      metrics.cbSize,
      Some((&raw mut metrics).cast()),
      SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
    )
  };

  let mut font = metrics.lfCaptionFont;
  font.lfHeight = -(row_height / 2);

  // SAFETY: `font` is a valid font description.
  unsafe { CreateFontIndirectW(&raw const font) }
}

/// Black or white, whichever reads better on `background`.
fn text_color(background: &Color) -> COLORREF {
  let luminance = 299 * u32::from(background.r)
    + 587 * u32::from(background.g)
    + 114 * u32::from(background.b);

  if luminance > 150_000 {
    COLORREF(0)
  } else {
    COLORREF(0x00ff_ffff)
  }
}

/// `color` at two thirds of its brightness.
fn darken(color: &Color) -> Color {
  #[allow(clippy::cast_possible_truncation)]
  let scale = |channel: u8| (u16::from(channel) * 2 / 3) as u8;

  Color {
    r: scale(color.r),
    g: scale(color.g),
    b: scale(color.b),
    a: color.a,
  }
}
