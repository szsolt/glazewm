# Dwindle layout

## Why

The user came to GlazeWM from i3 with the `autotiling` script. They want each new
window to split the focused window in half, along its longer side: a big window
first, then the next one splits it, then the next splits the right half, and so on.
Today GlazeWM opens a new window as a sibling of the focused window. All the
siblings in that parent then share its space equally, so the layout never spirals.

The fork already has a columns layout (`columns`, `assign-columns`,
`default_columns`). Dwindle has to sit next to it, not replace it. The user wants to
choose which one is the default and which one each monitor shape uses.

## Goals

- A per-workspace layout choice: `columns` or `dwindle`.
- `general.default_layout` picks the layout used wherever nothing else decides.
- `default_columns` rules can pick dwindle for a monitor shape.
- `workspaces[].layout` can pick dwindle for one workspace.
- A key command switches the focused workspace to dwindle at runtime, next to
  `assign-columns`.

## Non-goals

- Matching a specific monitor by index or hardware name. The user confirmed that
  matching on aspect ratio is enough.
- Running dwindle inside columns, for example a spiral inside one column.
- Re-laying out the existing windows when a workspace switches to dwindle. Only new
  windows follow the rule.

## Anti-goals

- Columns workspaces must behave exactly as they do today.
- A dwindle workspace must never be rebuilt by the columns code when a window opens
  or closes, on focus, or on a reapply. The columns code rebuilds the whole window
  tree each time (`apply_layout` in `packages/wm/src/commands/workspace/columns/mod.rs`
  and `ColumnGrid::render` in `grid.rs`), so a rebuild would destroy the spiral.

## Approaches considered

- **A. A per-workspace layout choice (chosen).** Each workspace runs either columns
  or dwindle, never both. Easy to understand, and the two layouts never compete for
  the same windows.
- **B. Dwindle wherever columns aren't set.** No new settings. Rejected: with the
  user's current config no workspace would ever be dwindle, and the user asked for
  an explicit default.
- **C. Dwindle inside columns.** Rejected: every columns rebuild would wipe it, and
  `rotate` and `center` assume each column is a simple top-to-bottom stack.

## Design

### Which layout a workspace gets

The first entry in this list that applies wins:

1. A runtime choice made with a key: `assign-columns <spec>` or the new
   `assign-dwindle`. `unassign-columns` clears either one; the user's existing
   alt+lwin+shift+z binding relies on that.
2. The workspace's own config: `workspaces[].columns` (existing) or
   `workspaces[].layout: dwindle` (new). Setting both on one workspace is a config
   error.
3. The first `default_columns` rule that matches the monitor's aspect ratio. A rule
   has either `spec` (columns, as today) or `layout: dwindle`, never both.
4. `general.default_layout`, which is `columns` (the default) or `dwindle`. With
   `columns` and no spec from steps 1 to 3, windows tile the plain GlazeWM way, as
   they do today.

```yaml
general:
  default_layout: columns
  default_columns:
    - min_aspect_ratio: 2.0
      spec: "*,C,*"
      center: 0.55
    - min_aspect_ratio: 1.4
      layout: dwindle
workspaces:
  - name: "7"
    layout: dwindle
```

`effective_columns` (`columns/mod.rs:190`) becomes a resolver that returns the
workspace's layout, either columns with its spec or dwindle. Every caller that
reapplies columns (`reapply_assigned_columns`, `reapply_columns_after_move`, the
switch-in reapply in `focus_workspace`) must do nothing on a dwindle workspace.

### Where a new window goes on a dwindle workspace

This changes `insertion_target` in `packages/wm/src/commands/window/manage_window.rs`.
It only applies to tiling windows; floating and fullscreen windows are unchanged.

- If no tiling window is focused, fall back to today's rule: the first tiling window
  in focus order. If the workspace is empty, the new window fills it.
- Split direction: the focused window's longer side. If its width is greater than or
  equal to its height, split side by side (horizontal); otherwise split top to
  bottom (vertical). Use the window's tiling rect (`to_rect`), not the OS rect.
- If the focused window's parent already tiles in that direction, insert the new
  window right after it. The new window takes half of the focused window's
  `tiling_size`, and the focused window keeps the other half. Its other siblings
  keep their sizes.
- Otherwise, wrap the focused window in a new `SplitContainer` in that direction,
  using `wrap_in_split_container`, then add the new window after it. The two
  children split the space 50/50.
- The new window takes focus, as today.

The normal attach path re-spreads the siblings' sizes evenly (`attach_container`).
Dwindle has to set the sizes itself after inserting, so the halves are exact.

### When a window closes

`detach_container` only removes a split once it is empty. The other cleanup step,
`flatten_child_split_containers`, leaves a one-child split behind when its direction
differs from its parent's: closing 3 in `H[1, V[2,3]]` leaves `H[1, V[2]]`.

The space comes back correctly either way, but on a dwindle workspace the close path
also flattens any split that is left with a single child. This keeps the tree shaped
like the spiral, so the next split happens where the user expects. Focus after close
follows today's rule.

### Commands and config

- **New command `assign-dwindle`.** Stores dwindle as the focused workspace's
  runtime choice, the same way `assign-columns` stores a spec. It does not touch the
  existing windows.
- **`unassign-columns` also clears a dwindle choice.** Its README row should say so.
- **Columns-only commands on a dwindle workspace.** `columns`, `rotate` and `center`
  do nothing and log at debug level. `columns` still applies, as a one-shot, if the
  user runs it explicitly with a spec.
- **Commands that keep working.** Moving, resizing, `toggle-tiling-direction` and
  focus work as they do today.
- **New config fields**, parsed in `packages/wm-common/src/parsed_config.rs`:
  - `general.default_layout`
  - `workspaces[].layout`
  - `layout` on a `DefaultColumnsRule`
- **Config validation.** These are errors with a clear message:
  - a rule with both `spec` and `layout: dwindle`
  - a rule with neither
  - a workspace with both `columns` and `layout: dwindle`
- **Documentation.** The README gets the new rows and settings. The `gw` CLI help in
  `~/code/scripts/gw/gw.py` gets `assign-dwindle`.

### Tests

Unit tests use the existing `columns/mod.rs` test setup:

- Layout resolution, covering each of the four steps and which one wins.
- Dwindle insertion: wide focus splits horizontally, tall focus splits vertically,
  and the sizes after a split are exact.
- Repeated opens build the spiral: three windows in a row end up as left half, top
  right, and bottom right.
- Closing a window gives its space back to the window it was split from.
- A dwindle workspace is never rebuilt by the columns reapply code.
- Config parse errors for the invalid combinations above.

### Decisions made after review

These are the designer's calls, not the user's:

- **The runtime choice gets its own field.** `assign-columns` and `assign-dwindle`
  are stored in a field separate from the workspace's config value.
  `unassign-columns` clears only that field, so lookup falls back to step 2, the
  workspace's own config. A config reload drops runtime choices, as it does today.
- **`spec: none`, and the bare `default`, still mean plain tiling**, even when
  `default_layout` is `dwindle`. A matching rule always beats the default, so this
  is how a dwindle-default user gets plain tiling on one monitor shape.
  `layout: columns` is not valid on rules or workspaces; a spec is how columns are
  asked for.
- **The layout is looked up again when a workspace changes monitor**, as columns
  are today. Going from dwindle to columns rebuilds the windows as columns, which is
  expected. Going from columns to dwindle leaves the windows where they are, and
  only new windows dwindle. Staying on dwindle changes nothing. The anti-goal covers
  rebuilds by the columns code while the workspace is dwindle; it does not cover a
  change of layout.
- **Which ways in use dwindle placement.** Every way a tiling window enters a
  dwindle workspace uses it, placed relative to that workspace's focused tiling
  window:
  - a new window;
  - `move --workspace`, including window rules that send a new window to another
    workspace;
  - toggling a floating window back to tiling.

  Drag-and-drop keeps today's behaviour: the window goes where it is dropped.

## Left to the builder

- Internal type names, for example a `WorkspaceLayout` enum, and how the runtime
  choice is stored next to the existing `workspace.config().columns`.
- The exact tie-break for a square window. Width greater than or equal to height
  means a side-by-side split; change this only if it reads oddly in testing.
- Whether `assign-dwindle` takes options. None are needed now.
