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
      COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, RECT, WPARAM,
    },
    Graphics::Gdi::{
      BeginPaint, CreateFontIndirectW, CreateSolidBrush, DeleteObject,
      DrawTextW, EndPaint, FillRect, InvalidateRect, SelectObject,
      SetBkMode, SetTextColor, DRAW_TEXT_FORMAT, DT_CENTER,
      DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
      PAINTSTRUCT, TRANSPARENT,
    },
    UI::WindowsAndMessaging::{
      CreateWindowExW, DefWindowProcW, DestroyWindow, GetClientRect,
      GetWindow, LoadCursorW, RegisterClassW, SetWindowPos, ShowWindow,
      SystemParametersInfoW, GW_HWNDPREV, HWND_TOP, IDC_ARROW,
      MA_NOACTIVATE, NONCLIENTMETRICSW, SET_WINDOW_POS_FLAGS,
      SPI_GETNONCLIENTMETRICS, SWP_NOACTIVATE, SWP_NOZORDER,
      SWP_SHOWWINDOW, SW_HIDE, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
      WM_ERASEBKGND, WM_LBUTTONDOWN, WM_MOUSEACTIVATE, WM_PAINT,
      WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
    },
  },
};

use crate::{
  stack_bar::tab_bounds, Color, Dispatcher, Rect, StackBarClick,
  StackBarContent, StackBarId, StackBarLayout, WindowId,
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

  /// Where clicks on the strips go: the last `StackBarListener` created
  /// for this event loop.
  static CLICK_TX: RefCell<Option<mpsc::UnboundedSender<StackBarClick>>> =
    const { RefCell::new(None) };

  /// Whether `CLASS_NAME` has been registered on this thread.
  static IS_CLASS_REGISTERED: Cell<bool> = const { Cell::new(false) };
}

/// Sends clicks on the strips of the dispatcher's event loop to
/// `event_tx`. Implements [`StackBarListener::new`].
pub(crate) fn listen_for_stack_bar_clicks(
  event_tx: mpsc::UnboundedSender<StackBarClick>,
  dispatcher: &Dispatcher,
) -> crate::Result<()> {
  dispatcher.dispatch_sync(move || {
    CLICK_TX.with(|click_tx| *click_tx.borrow_mut() = Some(event_tx));
  })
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
#[allow(clippy::cast_possible_wrap)]
unsafe extern "system" fn window_proc(
  hwnd: HWND,
  msg: u32,
  wparam: WPARAM,
  lparam: LPARAM,
) -> LRESULT {
  match msg {
    // Clicking must never take focus from the windows.
    WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
    WM_LBUTTONDOWN => {
      #[allow(clippy::cast_possible_truncation)]
      let (x, y) = (
        i32::from((lparam.0 & 0xffff) as i16),
        i32::from(((lparam.0 >> 16) & 0xffff) as i16),
      );

      if let Some(index) = clicked_index(hwnd, x, y) {
        let click = StackBarClick {
          bar_id: StackBarId(hwnd.0),
          index,
        };

        CLICK_TX.with(|click_tx| {
          if let Some(click_tx) = click_tx.borrow().as_ref() {
            // The listener is gone only while the WM shuts down.
            let _ = click_tx.send(click);
          }
        });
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
