//! How chainz looks on a terminal, for every front end: whether the
//! terminal takes colour and 24-bit colour, each chain's colour at that
//! depth, and the glyphs and greys `ls`, `doctor`, `exec` and the dashboard
//! share. Plain data: each front end paints with its own library.
//!
//! Two "slow" rules are kept on purpose: a listing (`ls`, `doctor`) judges a
//! latency on its own (`chainz`'s `ui::Speed`), the dashboard against the
//! chain's other endpoints (`chainz-tui`'s `SLOW_FACTOR`).

use crate::brand::{self, Rgb};

/// What the terminal can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// Colour at all: not when `NO_COLOR` is set to something.
    pub color: bool,
    /// 24-bit colour: `COLORTERM` is `truecolor` or `24bit`.
    pub truecolor: bool,
}

impl Caps {
    /// The capabilities the environment declares.
    pub fn from_env() -> Self {
        Caps::from_vars(
            std::env::var("NO_COLOR").ok().as_deref(),
            std::env::var("COLORTERM").ok().as_deref(),
        )
    }

    fn from_vars(no_color: Option<&str>, colorterm: Option<&str>) -> Self {
        Caps {
            color: no_color.is_none_or(str::is_empty),
            truecolor: matches!(colorterm, Some("truecolor" | "24bit")),
        }
    }
}

/// A colour a terminal can draw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Colour {
    /// 24-bit.
    Rgb(Rgb),
    /// An entry of the xterm 256-colour palette.
    Indexed(u8),
}

/// Chain `id`'s colour ([`brand::chain_rgb`]): 24-bit where the terminal
/// takes it, else the nearest of the 256.
pub fn chain_colour(id: u64, truecolor: bool) -> Colour {
    rgb(brand::chain_rgb(id), truecolor)
}

/// `rgb` at the terminal's depth.
pub fn rgb(rgb: Rgb, truecolor: bool) -> Colour {
    if truecolor {
        Colour::Rgb(rgb)
    } else {
        Colour::Indexed(brand::nearest_256(rgb))
    }
}

/// A chain's mark, drawn in its colour before its name.
pub const MARK: &str = "◆";

/// A failed sample in a sparkline.
pub const FAILED: &str = "×";

/// The grey of structure that should recede: rules, bar tracks, empty
/// cells (xterm 256).
pub const FAINT: u8 = 240;

/// How many samples a chain's sparkline shows (`ls`, the dashboard).
pub const SPARK_WIDTH: usize = 8;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_color_needs_a_value_and_truecolor_a_known_word() {
        assert!(Caps::from_vars(None, None).color);
        assert!(Caps::from_vars(Some(""), None).color);
        assert!(!Caps::from_vars(Some("1"), None).color);
        assert!(Caps::from_vars(None, Some("24bit")).truecolor);
        assert!(!Caps::from_vars(None, Some("yes")).truecolor);
    }

    #[test]
    fn chain_colours_fall_back_to_the_256_palette() {
        let (r, g, b) = brand::chain_rgb(8453);
        assert_eq!(chain_colour(8453, true), Colour::Rgb((r, g, b)));
        assert_eq!(
            chain_colour(8453, false),
            Colour::Indexed(brand::nearest_256((r, g, b)))
        );
    }
}
