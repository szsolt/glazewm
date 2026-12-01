use clap::ValueEnum;
use serde::{Deserialize, Serialize};

/// How a stacked split shows its windows. Only one window of a stack is
/// visible at a time.
#[derive(
  Clone,
  Copy,
  Debug,
  Default,
  Deserialize,
  PartialEq,
  Eq,
  Serialize,
  ValueEnum,
)]
#[clap(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum StackStyle {
  /// One row of titles side by side above the window.
  #[default]
  Tabbed,
  /// One full-width title row per window above the window.
  Stacked,
  /// No title strip.
  Hidden,
}

impl StackStyle {
  /// The style that follows `current` in the cycle split, tabbed,
  /// stacked, hidden, split. `None` means a plain split.
  ///
  /// Leaving split goes to `first` (the configured default style), and
  /// the cycle continues in the fixed order from there.
  #[must_use]
  pub fn cycle(current: Option<Self>, first: Self) -> Option<Self> {
    match current {
      None => Some(first),
      Some(Self::Tabbed) => Some(Self::Stacked),
      Some(Self::Stacked) => Some(Self::Hidden),
      Some(Self::Hidden) => None,
    }
  }
}

/// Argument of the `stack-style` command: a stack style, or `split` to
/// turn stacking off.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, ValueEnum)]
#[clap(rename_all = "snake_case")]
#[serde(rename_all = "snake_case")]
pub enum StackStyleArg {
  Split,
  Tabbed,
  Stacked,
  Hidden,
}

impl StackStyleArg {
  /// The stack style this argument stands for, or `None` for `split`.
  #[must_use]
  pub fn to_style(self) -> Option<StackStyle> {
    match self {
      Self::Split => None,
      Self::Tabbed => Some(StackStyle::Tabbed),
      Self::Stacked => Some(StackStyle::Stacked),
      Self::Hidden => Some(StackStyle::Hidden),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn cycle_goes_split_tabbed_stacked_hidden_split() {
    let mut style = None;
    let mut seen = vec![];

    for _ in 0..4 {
      style = StackStyle::cycle(style, StackStyle::Tabbed);
      seen.push(style);
    }

    assert_eq!(
      seen,
      vec![
        Some(StackStyle::Tabbed),
        Some(StackStyle::Stacked),
        Some(StackStyle::Hidden),
        None,
      ]
    );
  }

  #[test]
  fn cycle_starts_at_configured_default() {
    assert_eq!(
      StackStyle::cycle(None, StackStyle::Hidden),
      Some(StackStyle::Hidden)
    );
  }
}
