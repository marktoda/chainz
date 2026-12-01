//! How chainz looks on a terminal, for every front end: whether the
//! terminal takes colour and 24-bit colour, each chain's colour at that
//! depth, and the glyphs and greys `ls`, `doctor`, `exec` and the dashboard
//! share. Plain data: each front end paints with its own library.
//!
//! Two "slow" rules are kept on purpose: a listing (`ls`, `doctor`) judges a
//! latency on its own (`chainz`'s `ui::Speed`), the dashboard against the
//! chain's other endpoints (`chainz-tui`'s `SLOW_FACTOR`).

/// An RGB colour.
pub type Rgb = (u8, u8, u8);

/// What a stream can show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caps {
    /// Colour at all.
    pub color: bool,
    /// 24-bit colour.
    pub truecolor: bool,
}

impl Caps {
    /// What a stream that is a `terminal` (or not) can show, by the
    /// environment. Colour on a terminal unless `NO_COLOR` has a value
    /// (no-color.org: an empty one is unset), `TERM` is unset or `dumb`, or
    /// `CLICOLOR` is `0`; colour anywhere when `CLICOLOR_FORCE` is set and
    /// not `0`. 24-bit on a colour terminal whose `COLORTERM` is
    /// `truecolor` or `24bit`.
    pub fn for_stream(terminal: bool) -> Self {
        ColourVars::read().caps(terminal)
    }
}

#[derive(Default)]
struct ColourVars {
    no_color: Option<String>,
    term: Option<String>,
    colorterm: Option<String>,
    clicolor: Option<String>,
    clicolor_force: Option<String>,
}

impl ColourVars {
    fn read() -> Self {
        let var = |name| std::env::var(name).ok();
        ColourVars {
            no_color: var("NO_COLOR"),
            term: var("TERM"),
            colorterm: var("COLORTERM"),
            clicolor: var("CLICOLOR"),
            clicolor_force: var("CLICOLOR_FORCE"),
        }
    }

    fn caps(&self, terminal: bool) -> Caps {
        let colour_terminal = terminal
            && self.no_color.as_deref().is_none_or(str::is_empty)
            && !matches!(self.term.as_deref(), None | Some("dumb"));
        let forced = self.clicolor_force.as_deref().is_some_and(|v| v != "0");
        Caps {
            color: (colour_terminal && self.clicolor.as_deref() != Some("0")) || forced,
            truecolor: colour_terminal
                && matches!(self.colorterm.as_deref(), Some("truecolor" | "24bit")),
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

/// Chain `id`'s colour, so a chain looks the same in `ls`, `doctor` and the
/// dashboard: a [well-known](crate::chains) chain's own, every other chain
/// a stable one from its ID. 24-bit where the terminal takes it, else the
/// nearest of the 256.
pub fn chain_colour(id: u64, truecolor: bool) -> Colour {
    rgb(chain_rgb(id), truecolor)
}

/// `rgb` at the terminal's depth.
pub fn rgb(rgb: Rgb, truecolor: bool) -> Colour {
    if truecolor {
        Colour::Rgb(rgb)
    } else {
        Colour::Indexed(nearest_256(rgb))
    }
}

fn chain_rgb(id: u64) -> Rgb {
    crate::chains::colour(id).unwrap_or_else(|| from_id(id))
}

/// A colour for an unknown chain: its hue from the ID (the golden angle
/// spreads neighbouring IDs apart), at a saturation and lightness that
/// read on dark and light backgrounds.
fn from_id(id: u64) -> Rgb {
    let hue = (id.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 40) as f64 / f64::from(1u32 << 24);
    hsl(hue * 360.0, 0.62, 0.64)
}

fn hsl(h: f64, s: f64, l: f64) -> Rgb {
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h / 60.0) % 2.0 - 1.0).abs());
    let (r, g, b) = match h as u32 / 60 {
        0 => (c, x, 0.0),
        1 => (x, c, 0.0),
        2 => (0.0, c, x),
        3 => (0.0, x, c),
        4 => (x, 0.0, c),
        _ => (c, 0.0, x),
    };
    let m = l - c / 2.0;
    let byte = |v: f64| ((v + m) * 255.0).round() as u8;
    (byte(r), byte(g), byte(b))
}

/// The xterm 256-colour palette entry nearest `rgb` (its 6×6×6 cube).
fn nearest_256((r, g, b): Rgb) -> u8 {
    let level = |v: u8| match v {
        0..=47 => 0,
        48..=114 => 1,
        _ => (v - 35) / 40,
    };
    16 + 36 * level(r) + 6 * level(g) + level(b)
}

/// A chain's mark, drawn in its colour before its name.
pub const MARK: &str = "◆";

/// A failed sample in a sparkline.
pub const FAILED: char = '×';

/// A sparkline cell with no sample yet.
pub const UNSEEN: char = '·';

/// The grey of structure that should recede: rules, bar tracks, empty
/// cells (xterm 256).
pub const FAINT: u8 = 240;

/// How many samples a chain's sparkline shows (`ls`, the dashboard).
pub const SPARK_WIDTH: usize = 8;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn colour_follows_the_terminal_and_the_colour_variables() {
        let set = |v: &str| Some(v.to_string());
        fn vars(f: impl FnOnce(&mut ColourVars)) -> ColourVars {
            let set = |v: &str| Some(v.to_string());
            let mut vars = ColourVars {
                term: set("xterm-256color"),
                colorterm: set("truecolor"),
                ..ColourVars::default()
            };
            f(&mut vars);
            vars
        }
        let caps = |color, truecolor| Caps { color, truecolor };
        assert_eq!(vars(|_| {}).caps(true), caps(true, true));
        assert_eq!(vars(|_| {}).caps(false), caps(false, false));
        // An empty NO_COLOR is unset (no-color.org).
        assert_eq!(vars(|v| v.no_color = set("")).caps(true), caps(true, true));
        assert_eq!(
            vars(|v| v.no_color = set("1")).caps(true),
            caps(false, false)
        );
        assert_eq!(vars(|v| v.term = None).caps(true), caps(false, false));
        assert_eq!(
            vars(|v| v.term = set("dumb")).caps(true),
            caps(false, false)
        );
        assert_eq!(
            vars(|v| v.colorterm = set("yes")).caps(true),
            caps(true, false)
        );
        assert_eq!(
            vars(|v| v.clicolor = set("0")).caps(true),
            caps(false, true)
        );
        let forced = vars(|v| {
            v.no_color = set("1");
            v.clicolor_force = set("1");
        });
        assert_eq!(forced.caps(false), caps(true, false));
    }

    #[test]
    fn chain_colours_fall_back_to_the_256_palette() {
        assert_eq!(chain_colour(8453, true), Colour::Rgb((61, 125, 255)));
        assert_eq!(
            chain_colour(8453, false),
            Colour::Indexed(16 + 36 + 6 * 2 + 5)
        );
    }

    #[test]
    fn unknown_chains_get_a_stable_readable_colour() {
        assert_eq!(chain_rgb(4326), chain_rgb(4326));
        assert_ne!(chain_rgb(31337), chain_rgb(31338));
        for id in [0, 2, 31337, 1868, u64::MAX] {
            let (r, g, b) = chain_rgb(id);
            let brightest = r.max(g).max(b);
            assert!(brightest >= 160, "{id}: {r},{g},{b} is too dark");
        }
    }

    #[test]
    fn the_256_colour_cube_covers_the_corners() {
        assert_eq!(nearest_256((0, 0, 0)), 16);
        assert_eq!(nearest_256((255, 255, 255)), 231);
        assert_eq!(nearest_256((255, 0, 0)), 196);
        assert_eq!(nearest_256((95, 135, 175)), 16 + 36 + 12 + 3);
    }
}
