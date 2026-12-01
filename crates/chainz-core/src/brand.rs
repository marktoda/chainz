//! A colour for every chain, so a chain looks the same in `ls`, `doctor`
//! and the dashboard: a well-known chain's own (see [`crate::chains`]),
//! every other chain a stable colour from its ID.

/// An RGB colour.
pub type Rgb = (u8, u8, u8);

/// The colour of chain `id`: its [well-known](crate::chains) colour, else
/// one from its ID.
pub fn chain_rgb(id: u64) -> Rgb {
    crate::chains::known(id)
        .and_then(|c| c.colour)
        .unwrap_or_else(|| from_id(id))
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

/// The xterm 256-colour palette entry nearest `rgb` (its 6×6×6 cube), for
/// a terminal without 24-bit colour.
pub fn nearest_256((r, g, b): Rgb) -> u8 {
    let level = |v: u8| match v {
        0..=47 => 0,
        48..=114 => 1,
        _ => (v - 35) / 40,
    };
    16 + 36 * level(r) + 6 * level(g) + level(b)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_chains_get_a_stable_readable_colour() {
        assert_eq!(chain_rgb(4326), chain_rgb(4326));
        assert_ne!(chain_rgb(4326), chain_rgb(4327));
        for id in [0, 2, 4326, 5042, 1868, u64::MAX] {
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
