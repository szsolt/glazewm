//! Parsing and window-distribution for `columns` specs.
//!
//! Pure layout math with no dependency on the window tree, so the
//! assignment can be unit-tested with plain indices in place of live
//! windows.

use wm_common::{ColumnBias, StackStyle};
use wm_platform::{LengthUnit, LengthValue};

/// How wide a non-center column is.
#[derive(Debug, PartialEq)]
pub(super) enum ColumnWidth {
  /// A share of the width left over once the center and the `%`/`px`
  /// columns take theirs, relative to the other weighted columns.
  Weight(f32),
  /// A set width, as a percentage of the workspace or in pixels.
  Length(LengthValue),
}

/// One column in a `columns` spec.
#[derive(Debug, PartialEq)]
pub(super) enum ColumnKind {
  /// The wide center column holding the focused window. `width` is set
  /// by a `C:<length>` token; without one the layout's `center` applies.
  Center { width: Option<LengthValue> },
  /// A stack of exactly `count` windows.
  Fixed {
    count: usize,
    width: ColumnWidth,
    style: Option<StackStyle>,
  },
  /// A stack claiming an even share of the windows left over after the
  /// fixed columns take theirs.
  Star {
    width: ColumnWidth,
    style: Option<StackStyle>,
  },
}

impl ColumnKind {
  /// The stack style set by the token's `/t`, `/s` or `/h` suffix.
  pub fn style(&self) -> Option<StackStyle> {
    match self {
      Self::Center { .. } => None,
      Self::Fixed { style, .. } | Self::Star { style, .. } => *style,
    }
  }
}

/// The workspace width and monitor scale factor that `%` and `px` column
/// widths resolve against.
#[derive(Clone, Copy, Debug)]
pub(super) struct WidthBasis {
  pub width_px: i32,
  pub scale_factor: f32,
}

impl WidthBasis {
  /// The fraction of the workspace that `length` covers. Pixel lengths
  /// are scaled by the monitor's DPI.
  #[allow(clippy::cast_precision_loss)]
  fn fraction(self, length: &LengthValue) -> f32 {
    match length.unit {
      LengthUnit::Percentage => length.amount,
      LengthUnit::Pixel => {
        length.amount * self.scale_factor / self.width_px.max(1) as f32
      }
    }
  }
}

/// Splits a `;`-separated list of column specs, e.g.
/// `*,C:70%,*;1:3,C:45%,*`, into its specs. A spec without `;` is a list
/// of one.
///
/// Errors when the list holds no spec.
pub(super) fn split_spec_list(spec: &str) -> anyhow::Result<Vec<&str>> {
  let specs = spec
    .split(';')
    .map(str::trim)
    .filter(|spec| !spec.is_empty())
    .collect::<Vec<_>>();

  if specs.is_empty() {
    anyhow::bail!("Column spec `{spec}` is empty.");
  }

  Ok(specs)
}

/// Parses a comma-separated column `spec` into an ordered list of column
/// kinds, left-to-right. A number token is that many stacked windows, `*`
/// is a leftover-sharing stack, and `C` is the wide center.
///
/// Any token may take a `:<width>` suffix. On a number or `*` it is a
/// weight (`1:3`), a percentage (`*:30%`) or pixels (`1:400px`). On `C`
/// it must be a percentage between 10% and 99% or pixels (`C:45%`).
///
/// A number or `*` may end with `/t`, `/s` or `/h` (`*/t`, `1:3/s`),
/// which stacks the column's windows tabbed, stacked or hidden. Once any
/// column is stacked, the other columns keep to their minimum (their
/// count, or one window for `*`) and the stacked columns take the rest.
///
/// Errors on an unrecognised token or stack style, a style on `C`, a zero
/// fixed count, a width that is not a positive number, a bare weight on
/// `C`, a spec with more than one `C`, or a `;` spec list. A `C` is
/// optional: a spec without one lays the windows out as plain columns with
/// no wide center.
pub(super) fn parse_columns_spec(
  spec: &str,
) -> anyhow::Result<Vec<ColumnKind>> {
  if spec.contains(';') {
    anyhow::bail!(
      "Column spec `{spec}` is a `;` list, which only the `columns` and \
       `assign-columns` commands accept."
    );
  }

  let mut kinds = Vec::new();
  for token in spec_tokens(spec) {
    let (token_body, style) = match token.split_once('/') {
      Some((body, style)) => (body, Some(parse_stack_style(style)?)),
      None => (token, None),
    };

    let (base, width) = match token_body.split_once(':') {
      Some((base, width)) => (base, Some(parse_width(width)?)),
      None => (token_body, None),
    };

    if base.eq_ignore_ascii_case("c") {
      if style.is_some() {
        anyhow::bail!("The center column `{token}` can't be stacked.");
      }

      kinds.push(ColumnKind::Center {
        width: width.map(center_length).transpose()?,
      });
      continue;
    }

    let width = width.unwrap_or(ColumnWidth::Weight(1.0));
    if base == "*" {
      kinds.push(ColumnKind::Star { width, style });
    } else {
      let count = base.parse::<usize>().map_err(|_| {
        anyhow::anyhow!("Column `{token}` must be a number, `*`, or `C`.")
      })?;
      if count == 0 {
        anyhow::bail!("Column count must be at least 1.");
      }
      kinds.push(ColumnKind::Fixed {
        count,
        width,
        style,
      });
    }
  }

  if kinds
    .iter()
    .filter(|k| matches!(k, ColumnKind::Center { .. }))
    .count()
    > 1
  {
    anyhow::bail!("Column spec must contain at most one `C`.");
  }

  Ok(kinds)
}

/// The non-empty, trimmed tokens of a single column spec, left to
/// right.
pub(super) fn spec_tokens(spec: &str) -> impl Iterator<Item = &str> {
  spec
    .split(',')
    .map(str::trim)
    .filter(|token| !token.is_empty())
}

/// Spec suffix letter for each stack style, as in `C/t`.
const STYLE_SUFFIXES: [(StackStyle, &str); 3] = [
  (StackStyle::Tabbed, "t"),
  (StackStyle::Stacked, "s"),
  (StackStyle::Hidden, "h"),
];

/// Parses the stack style after a token's `/`: `t` (tabbed), `s`
/// (stacked) or `h` (hidden).
fn parse_stack_style(style: &str) -> anyhow::Result<StackStyle> {
  let suffix = style.trim().to_ascii_lowercase();

  match STYLE_SUFFIXES.iter().find(|(_, s)| *s == suffix) {
    Some((style, _)) => Ok(*style),
    None => anyhow::bail!(
      "Stack style `/{style}` must be `/t` (tabbed), `/s` (stacked) or \
       `/h` (hidden)."
    ),
  }
}

/// Rewrites the stack style of the token at `index` in `spec`, dropping
/// any old `/t`, `/s` or `/h` suffix. `None` leaves the column unstacked.
pub(super) fn with_token_style(
  spec: &str,
  index: usize,
  style: Option<StackStyle>,
) -> String {
  spec_tokens(spec)
    .enumerate()
    .map(|(i, token)| {
      if i != index {
        return token.to_string();
      }

      let body = token.split_once('/').map_or(token, |(body, _)| body);
      let suffix = style.and_then(|style| {
        STYLE_SUFFIXES.iter().find(|(s, _)| *s == style)
      });

      match suffix {
        Some((_, suffix)) => format!("{body}/{suffix}"),
        None => body.to_string(),
      }
    })
    .collect::<Vec<_>>()
    .join(",")
}

/// `spec` with the window counts and stack styles of tokens `a` and `b`
/// swapped. Each token keeps its width, so widths stay with their slots.
pub(super) fn with_swapped_tokens(
  spec: &str,
  a: usize,
  b: usize,
) -> String {
  // A token's parts: its count, its `:<width>` and its `/<style>`.
  let parts = |token: &str| {
    let (body, style) = token
      .find('/')
      .map_or((token, ""), |index| token.split_at(index));
    let (count, width) = body
      .find(':')
      .map_or((body, ""), |index| body.split_at(index));
    (count.to_string(), width.to_string(), style.to_string())
  };

  let tokens = spec_tokens(spec).map(parts).collect::<Vec<_>>();

  tokens
    .iter()
    .enumerate()
    .map(|(index, (count, width, style))| {
      let other = match index {
        _ if index == a => tokens.get(b),
        _ if index == b => tokens.get(a),
        _ => None,
      };

      match other {
        Some((other_count, _, other_style)) => {
          format!("{other_count}{width}{other_style}")
        }
        None => format!("{count}{width}{style}"),
      }
    })
    .collect::<Vec<_>>()
    .join(",")
}

/// Parses a column width: a bare number is a weight, a `%` suffix is a
/// percentage of the workspace (at most 100%) and a `px` suffix is
/// pixels. The number must be finite and above zero.
fn parse_width(width: &str) -> anyhow::Result<ColumnWidth> {
  let (number, unit) = if let Some(number) = width.strip_suffix('%') {
    (number, Some(LengthUnit::Percentage))
  } else if let Some(number) = width.strip_suffix("px") {
    (number, Some(LengthUnit::Pixel))
  } else {
    (width, None)
  };

  let amount = number
    .trim()
    .parse::<f32>()
    .ok()
    .filter(|amount| amount.is_finite() && *amount > 0.0)
    .ok_or_else(|| {
      anyhow::anyhow!("Column width `{width}` must be a positive number.")
    })?;

  Ok(match unit {
    None => ColumnWidth::Weight(amount),
    Some(LengthUnit::Percentage) => {
      if amount > 100.0 {
        anyhow::bail!("Column width `{width}` must be at most 100%.");
      }
      ColumnWidth::Length(LengthValue {
        amount: amount / 100.0,
        unit: LengthUnit::Percentage,
      })
    }
    Some(unit @ LengthUnit::Pixel) => {
      ColumnWidth::Length(LengthValue { amount, unit })
    }
  })
}

/// Checks a `C:<width>` suffix: the center takes a percentage between
/// 10% and 99%, or pixels, but not a weight.
fn center_length(width: ColumnWidth) -> anyhow::Result<LengthValue> {
  match width {
    ColumnWidth::Weight(_) => anyhow::bail!(
      "The center width needs a unit, e.g. `C:45%` or `C:900px`."
    ),
    ColumnWidth::Length(length)
      if length.unit == LengthUnit::Percentage
        && !(0.1..=0.99).contains(&length.amount) =>
    {
      anyhow::bail!("The center width must be between 10% and 99%.")
    }
    ColumnWidth::Length(length) => Ok(length),
  }
}

/// Distributes `center` and the `rest` of the windows into columns per the
/// parsed `kinds`, in on-screen order.
///
/// `center` (present iff `kinds` has a `C`) fills the `C` column; each
/// fixed column takes its exact count; `*` columns share the leftover
/// windows evenly, with `bias` deciding which end claims the odd window(s)
/// when they don't divide evenly. A column's stack style doesn't change
/// its share, so stacking a column never moves windows between columns.
/// Columns fill left to right, so with too few windows
/// the right-hand ones come up short. Any windows still unplaced (fixed
/// counts under-specify the total and nothing shares) are appended to
/// the last non-center column, so nothing is dropped.
///
/// Generic over the item so the assignment can be unit-tested with plain
/// indices in place of live windows.
pub(super) fn distribute_columns<T>(
  kinds: &[ColumnKind],
  mut center: Option<T>,
  rest: Vec<T>,
  bias: &ColumnBias,
) -> Vec<Vec<T>> {
  let minimum = |kind: &ColumnKind| match kind {
    ColumnKind::Fixed { count, .. } => *count,
    ColumnKind::Star { .. } | ColumnKind::Center { .. } => 0,
  };
  let shares = |kind: &ColumnKind| matches!(kind, ColumnKind::Star { .. });

  let minimum_total = kinds.iter().map(minimum).sum::<usize>();
  let share_count = kinds.iter().filter(|k| shares(k)).count();
  let leftover = rest.len().saturating_sub(minimum_total);
  let share_base = leftover.checked_div(share_count).unwrap_or(0);
  let share_extra = leftover.checked_rem(share_count).unwrap_or(0);

  let mut rest_iter = rest.into_iter();
  let mut sharers_seen = 0;
  let mut columns = Vec::with_capacity(kinds.len());
  for kind in kinds {
    if let ColumnKind::Center { .. } = kind {
      columns.push(vec![center
        .take()
        .expect("a `C` column requires a center window")]);
      continue;
    }

    let mut take = minimum(kind);
    if shares(kind) {
      // The odd leftover windows go to the first `share_extra` sharing
      // columns for a left bias, or the last ones for a right bias.
      let gets_extra = match bias {
        ColumnBias::Left => sharers_seen < share_extra,
        ColumnBias::Right => sharers_seen >= share_count - share_extra,
      };
      take += share_base + usize::from(gets_extra);
      sharers_seen += 1;
    }

    columns.push(rest_iter.by_ref().take(take).collect());
  }

  let remaining = rest_iter.collect::<Vec<_>>();
  if !remaining.is_empty() {
    let target = kinds
      .iter()
      .rposition(|k| !matches!(k, ColumnKind::Center { .. }))
      .unwrap_or(0);
    columns[target].extend(remaining);
  }

  columns
}

/// The center width a layout uses: the spec's own `C:<width>` when it
/// has one, otherwise `fallback` (the layout's `center`), clamped to the
/// range the layout supports.
pub(super) fn center_fraction(
  kinds: &[ColumnKind],
  fallback: f32,
  basis: WidthBasis,
) -> f32 {
  let inline = kinds.iter().find_map(|kind| match kind {
    ColumnKind::Center { width } => width.as_ref(),
    _ => None,
  });

  clamp_center(inline.map_or(fallback, |width| basis.fraction(width)))
}

/// The width fraction of each column.
///
/// The center takes `center` and each `%`/`px` column takes its set
/// width; the weighted columns then split what is left in proportion to
/// their weights. When the set widths add up to more than the workspace,
/// they shrink proportionally to fit and the weighted columns get
/// nothing.
pub(super) fn column_widths(
  kinds: &[ColumnKind],
  center: f32,
  basis: WidthBasis,
) -> Vec<f32> {
  let set_width = |kind: &ColumnKind| match kind {
    ColumnKind::Center { .. } => Some(center),
    ColumnKind::Fixed {
      width: ColumnWidth::Length(length),
      ..
    }
    | ColumnKind::Star {
      width: ColumnWidth::Length(length),
      ..
    } => Some(basis.fraction(length)),
    _ => None,
  };
  let weight = |kind: &ColumnKind| match kind {
    ColumnKind::Fixed {
      width: ColumnWidth::Weight(weight),
      ..
    }
    | ColumnKind::Star {
      width: ColumnWidth::Weight(weight),
      ..
    } => *weight,
    _ => 0.0,
  };

  let set_total = kinds.iter().filter_map(set_width).sum::<f32>();
  let shrink = if set_total > 1.0 {
    tracing::warn!(
      "Column widths add up to {:.0}% of the workspace, so they shrink \
       to fit and weighted columns get no width.",
      set_total * 100.0
    );
    1.0 / set_total
  } else {
    1.0
  };

  let remainder = (1.0 - set_total).max(0.0);
  let total_weight = kinds.iter().map(weight).sum::<f32>();

  kinds
    .iter()
    .map(|kind| match set_width(kind) {
      Some(width) => width * shrink,
      None if total_weight > 0.0 => {
        remainder * weight(kind) / total_weight
      }
      None => 0.0,
    })
    .collect()
}

/// Clamps a center width to the range the layout supports.
pub(super) fn clamp_center(center: f32) -> f32 {
  center.clamp(0.1, 0.99)
}

/// Laid-out widths closer than this count as the same width.
const WIDTH_TOLERANCE: f32 = 1e-3;

/// The shape of a laid-out workspace: how many windows each column holds,
/// each column's width, and which column is the center. Empty columns
/// are left out and the widths renormalised, as `ColumnGrid::render` lays
/// them out.
#[derive(Clone, Debug)]
pub(super) struct ColumnShape {
  counts: Vec<usize>,
  widths: Vec<f32>,
  center: Option<usize>,
}

impl ColumnShape {
  /// Builds the shape from per-column window `counts` and `widths`, with
  /// `center` indexing into them. Empty columns are dropped.
  pub fn new(
    counts: &[usize],
    widths: &[f32],
    center: Option<usize>,
  ) -> Self {
    let kept = counts
      .iter()
      .zip(widths)
      .enumerate()
      .filter(|(_, (&count, _))| count > 0)
      .collect::<Vec<_>>();

    let total = kept
      .iter()
      .map(|(_, (_, &width))| width)
      .sum::<f32>()
      .max(f32::EPSILON);

    Self {
      counts: kept.iter().map(|(_, (&count, _))| count).collect(),
      widths: kept.iter().map(|(_, (_, &width))| width / total).collect(),
      center: center
        .and_then(|center| kept.iter().position(|(i, _)| *i == center)),
    }
  }

  /// Whether `other` lays out the same columns, window counts and center,
  /// with widths within `WIDTH_TOLERANCE`.
  pub fn matches(&self, other: &Self) -> bool {
    self.counts == other.counts
      && self.center == other.center
      && self
        .widths
        .iter()
        .zip(&other.widths)
        .all(|(a, b)| (a - b).abs() < WIDTH_TOLERANCE)
  }
}

/// How many windows each of the spec's columns takes for `window_count`
/// windows, in spec order.
pub(super) fn token_window_counts(
  kinds: &[ColumnKind],
  window_count: usize,
  bias: &ColumnBias,
) -> Vec<usize> {
  let has_center =
    kinds.iter().any(|k| matches!(k, ColumnKind::Center { .. }));
  let rest = window_count.saturating_sub(usize::from(has_center));

  distribute_columns(kinds, has_center.then_some(()), vec![(); rest], bias)
    .iter()
    .map(Vec::len)
    .collect()
}

/// The shape `kinds` lays out for `window_count` windows with the center
/// at `center` width.
///
/// Returns `None` for fewer than two windows, which are never laid out.
pub(super) fn laid_out_shape(
  kinds: &[ColumnKind],
  window_count: usize,
  center: f32,
  bias: &ColumnBias,
  basis: WidthBasis,
) -> Option<ColumnShape> {
  if window_count < 2 {
    return None;
  }

  let center_index = kinds
    .iter()
    .position(|k| matches!(k, ColumnKind::Center { .. }));
  let counts = token_window_counts(kinds, window_count, bias);

  Some(ColumnShape::new(
    &counts,
    &column_widths(kinds, center, basis),
    center_index,
  ))
}

/// Index of the candidate layout to apply next, so repeated calls cycle
/// through every distinct layout in list order.
///
/// The cycle continues after the candidate matching `current`, skipping
/// candidates that lay out the same as it. Starts at the first candidate
/// when `current` is `None` or matches none of them (e.g. another layout
/// or a manual resize). A candidate that lays out nothing (`None`)
/// matches nothing.
pub(super) fn next_layout_index(
  candidates: &[Option<ColumnShape>],
  current: Option<&ColumnShape>,
) -> usize {
  let Some(current) = current else {
    return 0;
  };

  let same = |index: usize| {
    candidates[index]
      .as_ref()
      .is_some_and(|shape| shape.matches(current))
  };

  let Some(matched) = (0..candidates.len()).find(|&index| same(index))
  else {
    return 0;
  };

  (1..=candidates.len())
    .map(|step| (matched + step) % candidates.len())
    .find(|&index| !same(index))
    .unwrap_or(matched)
}

#[cfg(test)]
mod tests {
  use wm_common::{ColumnBias, StackStyle};
  use wm_platform::{LengthUnit, LengthValue};

  use super::{
    center_fraction, column_widths, distribute_columns, laid_out_shape,
    next_layout_index, parse_columns_spec, split_spec_list,
    with_swapped_tokens, with_token_style, ColumnKind, ColumnShape,
    ColumnWidth, WidthBasis,
  };

  /// A 1000 px wide workspace at 100% scale.
  const BASIS: WidthBasis = WidthBasis {
    width_px: 1000,
    scale_factor: 1.0,
  };

  fn star(weight: f32) -> ColumnKind {
    ColumnKind::Star {
      width: ColumnWidth::Weight(weight),
      style: None,
    }
  }

  fn fixed(count: usize, weight: f32) -> ColumnKind {
    ColumnKind::Fixed {
      count,
      width: ColumnWidth::Weight(weight),
      style: None,
    }
  }

  fn center() -> ColumnKind {
    ColumnKind::Center { width: None }
  }

  fn widths(spec: &str, center: f32, basis: WidthBasis) -> Vec<f32> {
    let kinds = parse_columns_spec(spec).unwrap();
    column_widths(&kinds, center_fraction(&kinds, center, basis), basis)
  }

  fn assert_widths(actual: &[f32], expected: &[f32]) {
    assert_eq!(actual.len(), expected.len(), "{actual:?}");
    for (a, e) in actual.iter().zip(expected) {
      assert!((a - e).abs() < 1e-5, "{actual:?} != {expected:?}");
    }
  }

  /// Laid-out shape of each `(spec, center)` candidate.
  fn shapes(
    candidates: &[(&str, f32)],
    window_count: usize,
    bias: &ColumnBias,
  ) -> Vec<Option<ColumnShape>> {
    candidates
      .iter()
      .map(|&(spec, center)| {
        let kinds = parse_columns_spec(spec).unwrap();
        let center = center_fraction(&kinds, center, BASIS);
        laid_out_shape(&kinds, window_count, center, bias, BASIS)
      })
      .collect()
  }

  /// Presses a cycling binding `presses` times from no laid-out columns,
  /// returning the candidate index applied by each press.
  fn press(
    candidates: &[Option<ColumnShape>],
    presses: usize,
  ) -> Vec<usize> {
    let mut current = None;
    (0..presses)
      .map(|_| {
        let index = next_layout_index(candidates, current.as_ref());
        current.clone_from(&candidates[index]);
        index
      })
      .collect()
  }

  #[test]
  fn shape_renormalises_empty_columns() {
    let left = ColumnBias::Left;

    // The right column is empty, so the center gets 0.6 of 0.8.
    let shape = shapes(&[("*,C,*", 0.6)], 2, &left)[0].clone().unwrap();
    assert_widths(&shape.widths, &[0.25, 0.75]);
    assert_eq!(shape.counts, [1, 1]);
    assert_eq!(shape.center, Some(1));

    assert!(shapes(&[("*,C,*", 0.6)], 1, &left)[0].is_none());
  }

  /// Regression: `0.6` lays out as `0.75` here, which a raw-value
  /// comparison takes for `0.7`, so the binding never leaves `0.6`.
  #[test]
  fn cycles_renormalised_widths() {
    let candidates =
      shapes(&[("*,C,*", 0.6), ("*,C,*", 0.7)], 2, &ColumnBias::Left);
    assert_eq!(press(&candidates, 4), [0, 1, 0, 1]);
  }

  /// Regression: `1.5` clamps to `0.99`, which a raw-value comparison
  /// takes for `0.7`, so the binding stays on `0.99`.
  #[test]
  fn cycles_clamped_widths() {
    let candidates =
      shapes(&[("C,*", 0.7), ("C,*", 1.5)], 2, &ColumnBias::Left);
    assert_eq!(press(&candidates, 3), [0, 1, 0]);
  }

  #[test]
  fn cycles_spec_list() {
    let candidates = shapes(
      &[("*,C:70%,*", 0.6), ("1:3,C:45%,*", 0.6)],
      5,
      &ColumnBias::Left,
    );
    assert_eq!(press(&candidates, 4), [0, 1, 0, 1]);
  }

  /// Specs with the same widths and window counts but a different center
  /// column are different layouts.
  #[test]
  fn center_position_tells_layouts_apart() {
    let candidates =
      shapes(&[("1,C:50%", 0.6), ("C:50%,1", 0.6)], 2, &ColumnBias::Left);
    assert_eq!(press(&candidates, 3), [0, 1, 0]);
  }

  #[test]
  fn starts_at_first_on_unmatched_layout() {
    let candidates =
      shapes(&[("C,*", 0.7), ("C,*", 0.99)], 3, &ColumnBias::Left);
    let other = shapes(&[("C,*", 0.5)], 3, &ColumnBias::Left);
    assert_eq!(next_layout_index(&candidates, other[0].as_ref()), 0);
    assert_eq!(next_layout_index(&candidates, None), 0);
    assert_eq!(next_layout_index(&[], other[0].as_ref()), 0);
  }

  /// For every spec, window count and candidate list, `n` presses visit
  /// each of the `n` distinct layouts once, in list order, then repeat.
  #[test]
  fn cycle_visits_every_distinct_layout() {
    let specs = ["*,C,*", "C,*", "*,C", "2,C,*", "1,C,2", "*,*,C,*,*"];
    let lists: [&[f32]; 6] = [
      &[0.7, 0.99],
      &[0.6, 0.7],
      &[0.99, 0.5, 0.7],
      &[0.7, 0.7, 0.9],
      &[0.7, 1.5, 0.99],
      &[0.6],
    ];

    for spec in specs {
      for bias in [ColumnBias::Left, ColumnBias::Right] {
        for window_count in 2..=8 {
          for list in lists {
            let candidates = list
              .iter()
              .map(|&center| (spec, center))
              .collect::<Vec<_>>();
            let candidates = shapes(&candidates, window_count, &bias);

            let mut distinct = Vec::<usize>::new();
            for (index, shape) in candidates.iter().enumerate() {
              let shape = shape.as_ref().unwrap();
              if distinct
                .iter()
                .all(|&d| !candidates[d].as_ref().unwrap().matches(shape))
              {
                distinct.push(index);
              }
            }

            let n = distinct.len();
            let pressed = press(&candidates, 2 * n);
            let case = format!("{spec} {bias:?} {window_count} {list:?}");
            assert_eq!(pressed[..n], distinct[..], "{case}");
            assert_eq!(pressed[..n], pressed[n..], "{case}: not periodic");
          }
        }
      }
    }
  }

  #[test]
  fn splits_spec_lists() {
    assert_eq!(
      split_spec_list("*,C:70%,* ; 1:3,C:45%,*;").unwrap(),
      ["*,C:70%,*", "1:3,C:45%,*"]
    );
    assert_eq!(split_spec_list("*,C,*").unwrap(), ["*,C,*"]);
    assert!(split_spec_list(" ; ").is_err());
    // A list is only valid where one spec gets picked from it.
    assert!(parse_columns_spec("*,C;C,*").is_err());
  }

  #[test]
  fn parses_lengths() {
    assert_eq!(
      parse_columns_spec("1:400px,C:45%,*:30%").unwrap(),
      vec![
        ColumnKind::Fixed {
          count: 1,
          width: ColumnWidth::Length(LengthValue {
            amount: 400.0,
            unit: LengthUnit::Pixel,
          }),
          style: None,
        },
        ColumnKind::Center {
          width: Some(LengthValue {
            amount: 0.45,
            unit: LengthUnit::Percentage,
          }),
        },
        ColumnKind::Star {
          width: ColumnWidth::Length(LengthValue {
            amount: 0.3,
            unit: LengthUnit::Percentage,
          }),
          style: None,
        },
      ]
    );
  }

  #[test]
  fn inline_center_width_beats_fallback() {
    assert_widths(&widths("*,C:70%,*", 0.6, BASIS), &[0.15, 0.7, 0.15]);
    assert_widths(&widths("*,C:900px,*", 0.6, BASIS), &[0.05, 0.9, 0.05]);
    // Without one, the fallback (the layout's `center`) applies.
    assert_widths(&widths("*,C,*", 0.6, BASIS), &[0.2, 0.6, 0.2]);
  }

  #[test]
  fn lengths_take_width_before_weights() {
    // 30% and 200 px are set; the weights split the other 50% 1:3.
    assert_widths(
      &widths("*:30%,1:3,1:200px,*", 0.6, BASIS),
      &[0.3, 0.375, 0.2, 0.125],
    );
    // Pixels scale with the monitor's DPI.
    let hidpi = WidthBasis {
      width_px: 1000,
      scale_factor: 2.0,
    };
    assert_widths(
      &widths("1:200px,C:50%,*", 0.6, hidpi),
      &[0.4, 0.5, 0.1],
    );
  }

  #[test]
  fn overflowing_lengths_shrink_to_fit() {
    // 60% + 60% + 30% = 150%: each shrinks by 1/1.5 and `*` gets nothing.
    assert_widths(
      &widths("1:60%,C:60%,1:30%,*", 0.6, BASIS),
      &[0.4, 0.4, 0.2, 0.0],
    );
  }

  #[test]
  fn parses_star_center_star() {
    assert_eq!(
      parse_columns_spec("*,C,*").unwrap(),
      vec![star(1.0), center(), star(1.0)]
    );
  }

  #[test]
  fn parses_explicit_and_lowercase_center() {
    assert_eq!(
      parse_columns_spec("2,1,c,3").unwrap(),
      vec![fixed(2, 1.0), fixed(1, 1.0), center(), fixed(3, 1.0),]
    );
  }

  #[test]
  fn rejects_bad_specs() {
    // More than one center.
    assert!(parse_columns_spec("C,C").is_err());
    // Zero fixed count.
    assert!(parse_columns_spec("0,C").is_err());
    // Unparseable token.
    assert!(parse_columns_spec("x,C").is_err());
    // A bare weight on the center, or a center outside 10%..=99%.
    assert!(parse_columns_spec("*,C:2").is_err());
    assert!(parse_columns_spec("*,C:5%").is_err());
    assert!(parse_columns_spec("*,C:100%").is_err());
    // A width that isn't a positive number, or over 100%.
    assert!(parse_columns_spec("1:0px,C").is_err());
    assert!(parse_columns_spec("1:101%,C").is_err());
    assert!(parse_columns_spec("1:-5%,C").is_err());
    assert!(parse_columns_spec("1:%,C").is_err());
    assert!(parse_columns_spec("1:0,C").is_err());
    assert!(parse_columns_spec("1:-1,C").is_err());
    assert!(parse_columns_spec("1:x,C").is_err());
    assert!(parse_columns_spec("1:inf,C").is_err());
    assert!(parse_columns_spec("1:,C").is_err());
    // A stacked center, or an unknown stack style.
    assert!(parse_columns_spec("*,C/t").is_err());
    assert!(parse_columns_spec("*/x,C").is_err());
  }

  #[test]
  fn parses_stack_styles() {
    let kinds = parse_columns_spec("1:3/s,C,*/t,2/H").unwrap();
    let styles = kinds.iter().map(ColumnKind::style).collect::<Vec<_>>();

    assert_eq!(
      styles,
      vec![
        Some(StackStyle::Stacked),
        None,
        Some(StackStyle::Tabbed),
        Some(StackStyle::Hidden),
      ]
    );
    assert!(matches!(
      kinds[0],
      ColumnKind::Fixed {
        count: 1,
        width: ColumnWidth::Weight(weight),
        ..
      } if (weight - 3.0).abs() < f32::EPSILON
    ));
  }

  #[test]
  fn rewrites_one_token_style() {
    assert_eq!(
      with_token_style("1:3, C:45%, */t", 0, Some(StackStyle::Hidden)),
      "1:3/h,C:45%,*/t"
    );
    assert_eq!(with_token_style("*,C,*/t", 2, None), "*,C,*");
  }

  #[test]
  fn stacking_a_column_does_not_change_its_share() {
    // `*,C,*/t` spreads windows exactly like `*,C,*`.
    for spec in ["*,C,*", "*,C,*/t"] {
      let kinds = parse_columns_spec(spec).unwrap();
      let columns = distribute_columns(
        &kinds,
        Some(0),
        vec![1, 2, 3, 4, 5],
        &ColumnBias::Left,
      );
      assert_eq!(columns, vec![vec![1, 2, 3], vec![0], vec![4, 5]]);
    }
  }

  #[test]
  fn stacked_columns_share_the_leftover_by_bias() {
    // Two stacked columns beside a fixed one split seven windows: the
    // fixed column keeps two, the stacked columns share the other five,
    // and the odd window follows the bias.
    let kinds = parse_columns_spec("*/t,2,*/s").unwrap();
    let left = distribute_columns(
      &kinds,
      None,
      (1..=7).collect(),
      &ColumnBias::Left,
    );
    let right = distribute_columns(
      &kinds,
      None,
      (1..=7).collect(),
      &ColumnBias::Right,
    );

    assert_eq!(left, vec![vec![1, 2, 3], vec![4, 5], vec![6, 7]]);
    assert_eq!(right, vec![vec![1, 2], vec![3, 4], vec![5, 6, 7]]);
  }

  #[test]
  fn stacked_layout_fills_left_to_right_when_short() {
    let kinds = parse_columns_spec("2,*,*/t").unwrap();
    let columns =
      distribute_columns(&kinds, None, vec![1, 2], &ColumnBias::Left);
    assert_eq!(columns, vec![vec![1, 2], vec![], vec![]]);
  }

  #[test]
  fn parses_weights() {
    assert_eq!(
      parse_columns_spec("*:0.5,C,1:3").unwrap(),
      vec![star(0.5), center(), fixed(1, 3.0)]
    );
  }

  #[test]
  fn widths_follow_weights_beside_center() {
    // The center keeps 0.6; the other 0.4 splits 1:3 between the sides.
    assert_widths(&widths("*,C,1:3", 0.6, BASIS), &[0.1, 0.6, 0.3]);
  }

  #[test]
  fn widths_follow_weights_without_center() {
    // Two big middle columns with small stacks either side.
    assert_widths(
      &widths("*,1:3,1:3,*", 0.6, BASIS),
      &[0.125, 0.375, 0.375, 0.125],
    );
  }

  #[test]
  fn accepts_spec_without_center() {
    // A center is optional: no `C` yields plain equal-width columns.
    assert_eq!(
      parse_columns_spec("*,*").unwrap(),
      vec![star(1.0), star(1.0)]
    );
    assert_eq!(
      parse_columns_spec("2,2").unwrap(),
      vec![fixed(2, 1.0), fixed(2, 1.0)]
    );
  }

  #[test]
  fn widths_are_equal_without_center() {
    // Without a `C`, every column takes an equal share and `center` is
    // ignored — the widths sum to 1 across `n` columns.
    let third = 1.0 / 3.0;
    assert_widths(&widths("*,*,*", 0.6, BASIS), &[third, third, third]);
  }

  #[test]
  fn distributes_even_stars() {
    // `*,C,*` with 4 side windows → two even stacks flanking the center.
    let kinds = parse_columns_spec("*,C,*").unwrap();
    let columns = distribute_columns(
      &kinds,
      Some(0),
      vec![1, 2, 3, 4],
      &ColumnBias::Left,
    );
    assert_eq!(columns, vec![vec![1, 2], vec![0], vec![3, 4]]);
  }

  #[test]
  fn bias_breaks_uneven_star_split() {
    let kinds = parse_columns_spec("*,C,*").unwrap();

    // Odd leftover: left bias gives the extra window to the first stack.
    let left = distribute_columns(
      &kinds,
      Some(0),
      vec![1, 2, 3],
      &ColumnBias::Left,
    );
    assert_eq!(left, vec![vec![1, 2], vec![0], vec![3]]);

    // Right bias gives it to the last stack.
    let right = distribute_columns(
      &kinds,
      Some(0),
      vec![1, 2, 3],
      &ColumnBias::Right,
    );
    assert_eq!(right, vec![vec![1], vec![0], vec![2, 3]]);
  }

  #[test]
  fn appends_unplaced_windows_to_last_non_center_column() {
    // `1,C` places one window in the fixed column and no `*` to absorb the
    // rest, so the leftovers land in the last non-center column.
    let kinds = parse_columns_spec("1,C").unwrap();
    let columns = distribute_columns(
      &kinds,
      Some(0),
      vec![1, 2, 3],
      &ColumnBias::Left,
    );
    assert_eq!(columns, vec![vec![1, 2, 3], vec![0]]);
  }

  #[test]
  fn fixed_column_takes_exact_count_and_star_takes_rest() {
    // `2,C,*`: the fixed column takes exactly two windows and the `*`
    // column absorbs the remaining three.
    let kinds = parse_columns_spec("2,C,*").unwrap();
    let columns = distribute_columns(
      &kinds,
      Some(0),
      vec![1, 2, 3, 4, 5],
      &ColumnBias::Left,
    );
    assert_eq!(columns, vec![vec![1, 2], vec![0], vec![3, 4, 5]]);
  }

  #[test]
  fn distributes_without_center() {
    // No `C`: every window flows into the columns and none is pulled out
    // as a privileged center (`center` is `None`).
    let kinds = parse_columns_spec("*,*").unwrap();
    let columns = distribute_columns(
      &kinds,
      None,
      vec![1, 2, 3, 4],
      &ColumnBias::Left,
    );
    assert_eq!(columns, vec![vec![1, 2], vec![3, 4]]);
  }

  #[test]
  fn widths_split_remainder_evenly() {
    assert_widths(&widths("*,C,*", 0.6, BASIS), &[0.2, 0.6, 0.2]);
  }

  #[test]
  fn swapped_tokens_keep_their_widths() {
    assert_eq!(with_swapped_tokens("2:30%/t,C,*", 0, 2), "*:30%,C,2/t");
    assert_eq!(with_swapped_tokens("*/s, 1:3 ,C", 1, 0), "1,*:3/s,C");
    assert_eq!(with_swapped_tokens("1,C,*", 0, 0), "1,C,*");
  }
}
