# Stacked windows

## Why

The user wants i3's stacked and tabbed containers: several windows share one slot.
Only one of them is visible, and a strip of titles shows that the others are there
and which ones they are. They also want a third style, **hidden**, which has no
strip at all. They switch between the three styles with a key, like i3's
`layout toggle`.

## Goals

- **Three styles.** Any tiling slot can become a stack: a column in the columns
  layout, or a split in dwindle or plain tiling. A stack shows one window at a time,
  in one of these styles:
  - **tabbed:** a one-row strip of titles side by side above the window. This is
    i3's `layout tabbed`.
  - **stacked:** a strip with one full-width row per window above the window. This
    is i3's `layout stacking`.
  - **hidden:** no strip. The active window's border uses its own color, so the
    user can see there are windows behind it.
- **Strip contents.** The active window's title is highlighted. Clicking a title
  focuses that window.
- **Changing style.** One key cycles the focused stack through split, tabbed,
  stacked, hidden and back to split. Another command sets a style directly. Split
  means "not a stack", so the cycle is also how a stack is turned on and off.
- **Columns and stacks.** In the columns layout, a stacked column survives every
  window open and close, because columns rebuild the whole window tree each time.

## Non-goals

- macOS. The strip is drawn with the Windows API. On macOS a stack works in the
  hidden style only: every style behaves as hidden there.
- Window icons in the strip, drag-to-reorder tabs, and middle-click to close.
- Nested stacks, meaning a stack inside a stack. Turning on stacking inside a stack
  changes the outer stack's style instead.

## Anti-goals

- The strip must never steal focus or keyboard input. It must never show in the
  taskbar or in alt+tab, and GlazeWM must never manage it as a window.
- The strip must not flicker or lag behind when the window under it moves, or when
  the user switches workspace.
- No new dependencies. GDI and window creation are already enabled in
  `packages/wm-platform/Cargo.toml`.

## Approaches considered

- **A. Border color only.** No strip, so it can't show which windows are there.
  It survives as the hidden style.
- **B. A zebar widget.** Shows the stack's titles in the bar, away from the stack.
  Rejected as the main approach. Exposing stack state to the bar is a cheap extra
  that's left to the builder.
- **C. GlazeWM draws its own strip (chosen)**, with all three styles.

## Design

### Model

- **The stack flag lives on the split.** `SplitContainer` (`packages/wm/src/models/split_container.rs`)
  gets a `stack_style: Option<StackStyle>` field, where
  `StackStyle = Tabbed | Stacked | Hidden`. `None` means a normal split.
- **Why a flag and not a new container type.** Every split helper keeps working:
  wrapping, flattening, moving and focus all stay the same.
- **Navigation direction.** A stacked split's `tiling_direction` is always vertical,
  so focus up and down move through its windows. Left and right leave the stack, as
  they leave a column today.
- **Child sizes.** Every child gets the split's whole rect, minus the strip height
  at the top. `tiling_size` is ignored while stacked and kept, so returning to split
  restores the old sizes.
  - The rect logic lives in `impl_position_getters_as_resizable`
    (`packages/wm/src/traits/position_getters.rs`). It needs a branch for "parent is
    a stack".
- **Visibility.** Only the split's focused child (the first entry in its
  `child_focus_order`) is shown. The others are hidden the same way windows on
  hidden workspaces are.
  - `platform_sync` decides showing and hiding from `workspace.is_displayed()`
    (`packages/wm/src/commands/general/platform_sync.rs`, around line 270). That
    check becomes "workspace is displayed and the window is not a hidden stack
    member".
  - Focus events for hidden stack members are already ignored through
    `DisplayState::Hiding`.

### Commands

- **`stack-style <split|tabbed|stacked|hidden>`** sets the style of the focused
  window's slot.
  - If the focused window's parent is a split, the style goes on that split. On a
    columns workspace that split is the window's column.
  - If the window sits directly under the workspace, the command first wraps it in
    a new vertical split with `wrap_in_split_container`. A stack of one window is
    allowed and shows a strip with one title.
- **`stack-style --cycle`** moves to the next style in the order split, tabbed,
  stacked, hidden, split.
- **New windows.** A window opened while a stack member has focus joins that stack,
  right after the focused window, and becomes the active one. This holds in every
  layout:
  - in dwindle, this takes priority over splitting;
  - in columns, the new window is placed into the stacked column.
- **Moving.** `move --direction up/down` reorders windows inside a stack.
  `move left/right` takes the window out of the stack, as it does from a column
  today.

### Columns integration

Columns rebuild the tree on every window open and close (`ColumnGrid::render` in
`packages/wm/src/commands/workspace/columns/grid.rs`), so the stack style has to be
part of the spec:

- **Spec syntax.** A column token takes an optional style suffix: `/t` for tabbed,
  `/s` for stacked, `/h` for hidden. For example `C,*/t` or `1:3,C:45%,*/s`.
  - The parser in `columns/spec.rs` gets a style field on `ColumnKind::Fixed` and
    `ColumnKind::Star`.
  - `C` cannot be stacked. That's a parse error with a clear message.
- **Rendering.** `ColumnGrid::render` creates the column's split with that style.
  A column holding one window is still wrapped in a split when it has a style, so
  the strip shows.
- **Running `stack-style` on a columns workspace** rewrites that column's token in
  the workspace's stored layout and reapplies it. If the workspace has no stored
  layout yet, the command stores the effective one first, as `assign-columns` would.
  So the change survives the next rebuild.
- **A stacked column collects the overflow.** This is the user's choice.
  - Every other column takes exactly its count: fixed columns their number, `C`
    one window, and plain `*` columns an even share of what's left after the
    stacked columns are counted at their minimum.
  - A stacked column takes every window left over after that. With several stacked
    columns, the leftovers are shared evenly among them.
  - `*/t` therefore holds all extra windows, and `2/t` holds at least two.
  - A new window on a columns workspace lands in a stacked column whenever the spec
    has one, wherever focus was. The center window stays where it is.
  - The rule lives in the column distribution, `distribute_columns` in
    `columns/grid.rs`. The new-window rule from the Commands section ("joins the
    focused stack") does not apply on columns workspaces.

### The strip (Windows only)

- **Where the code goes.**
  - A new type in `wm-platform`, for example `StackBar`, under
    `platform_impl/windows/`, with a no-op macOS version.
  - It is created on the event-loop thread. `event_loop.rs` already registers a
    window class and creates a message window there, and the strip follows the same
    pattern.
- **Window styles.**
  - `WS_POPUP` with `WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE`, so it never takes focus
    and never shows in the taskbar or alt+tab.
  - `manage_window` must also skip it, either by class name or by checking that it
    belongs to GlazeWM's own process.
- **Placement.** The strip sits at the top of the stack's rect.
  - Height: one row for tabbed, or one row per window for stacked.
  - Row height: the caption font height plus padding, scaled for the monitor's DPI.
  - Z-order: directly above the stack's active window.
  - It is moved and hidden in the same `platform_sync` pass that moves the windows,
    so they move together. Hidden workspaces hide their strips.
- **Drawing.**
  - GDI on `WM_PAINT`, using the system caption font from
    `SystemParametersInfoW(SPI_GETNONCLIENTMETRICS)`.
  - The active title uses `window_effects.focused_window.border.color` as its
    background when the stack has focus. Otherwise it uses a dimmed version of that
    color.
  - Inactive titles use the new `stacking.inactive_color`.
  - Titles that don't fit are cut short with an ellipsis (`DT_END_ELLIPSIS`).
- **Clicks.** `WM_LBUTTONDOWN` works out which title was clicked and sends a new
  `PlatformEvent` variant, for example `StackBarClicked { bar_id, index }`. The WM
  focuses that window.
- **Titles.** They are refreshed from `handle_window_title_changed`, and when a
  stack's members or focus change.

### Config

```yaml
stacking:
  default_style: tabbed        # style that `stack-style` with no argument, and the first --cycle step, use
  inactive_color: "#303030"
  hidden_border_color: "#ff8800"  # border of the active window in a hidden-style stack
```

The fields are parsed in `packages/wm-common/src/parsed_config.rs`. Reloading the
config redraws the strips.

### State shared with zebar

`SplitContainerDto` gets the stack style, so zebar can show stacks later. This
costs one field.

### Tests

- **Unit tests in `wm`:**
  - child rects inside a stack, for each style and strip height;
  - only the focused child is visible;
  - the style cycle order;
  - new windows join the focused stack;
  - `move up/down` reorders, `move left/right` takes a window out;
  - the columns spec suffixes parse, and `C/t` is a parse error;
  - a stacked column survives a window open and a window close;
  - `stack-style` on a columns workspace rewrites the stored spec.
- **Manual on Windows:**
  - the strip never takes focus;
  - it doesn't show in alt+tab;
  - clicking a title focuses that window;
  - switching workspace hides and shows the strip with its windows;
  - mixed-DPI monitors.

### Decisions made after review

These are the designer's calls, not the user's:

- **Stacks are never flattened automatically.** A stack is removed only when it
  becomes empty. Every automatic flatten path skips splits whose `stack_style` is
  set:
  - `detach_container`;
  - `flatten_child_split_containers`;
  - the flatten in `move_tiling_window`;
  - the dwindle close cleanup.

  A one-window stack stays a stack.
- **A stack may hold sub-splits.** For example, stacking `[A, H[B,C]]` in dwindle
  gives two tabs:
  - **Title:** a sub-split tab shows the title of its focused window, followed by
    `(+n)` for the other windows inside it.
  - **Visibility:** the whole subtree is hidden or shown together.
  - **New windows:** a new window joins the stack at the stack's own level, right
    after the active tab.
- **Going back to split restores the old direction.** A stack remembers the
  `tiling_direction` it had before stacking.
- **`stack-style` on a columns workspace:**
  - **Which spec changes:** it rewrites the token in the spec that is currently
    applied, and leaves the other specs in a `;` cycle list alone.
  - **Finding the token:** `ColumnGrid::render` records which token built each
    column, so the token is found by column rather than by guessing from the
    layout's shape.
  - **On `C`:** it logs a warning and does nothing.
  - **Default rules:** if the layout came from a `default_columns` rule, the command
    turns it into a stored choice, as `assign-columns` does. From then on it no
    longer follows monitor shape.

## Left to the builder

- Type and module names, and how `StackBar` handles are kept per split (a map from
  split id to bar in `WmState` is fine).
- Padding, how the color is dimmed, and the exact font.
- How the hidden windows of a stack are hidden: reuse whatever `hide_method` is
  configured.

## Order

Build after the dwindle layout (`2026-12-01-dwindle-layout-design.md`), because
"new windows join the focused stack" changes dwindle's insertion code.
