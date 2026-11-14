//! A colour for every chain, so a chain looks the same in `ls`, `doctor`
//! and the dashboard. Well-known chains get a colour close to their own
//! brand's (lightened where the brand colour is too dark to read on a dark
//! terminal); every other chain gets a stable colour from its ID.

/// An RGB colour.
pub type Rgb = (u8, u8, u8);

/// Chain ID and colour, sorted by ID. A testnet shares its mainnet's.
const KNOWN: &[(u64, Rgb)] = &[
    (1, (98, 126, 234)),        // Ethereum
    (10, (255, 59, 78)),        // OP Mainnet
    (56, (240, 185, 11)),       // BNB Smart Chain
    (100, (62, 180, 137)),      // Gnosis
    (130, (245, 80, 190)),      // Unichain
    (137, (148, 96, 240)),      // Polygon
    (196, (170, 180, 190)),     // X Layer
    (250, (60, 130, 255)),      // Fantom
    (324, (140, 141, 252)),     // zkSync
    (480, (215, 215, 215)),     // World Chain
    (4663, (0, 200, 5)),        // Robinhood Chain
    (5000, (101, 179, 174)),    // Mantle
    (5042, (90, 170, 255)),     // Arc
    (8453, (61, 125, 255)),     // Base
    (42161, (40, 160, 240)),    // Arbitrum One
    (42220, (251, 204, 92)),    // Celo
    (43114, (232, 65, 66)),     // Avalanche
    (59144, (97, 223, 255)),    // Linea
    (81457, (252, 252, 3)),     // Blast
    (84532, (61, 125, 255)),    // Base Sepolia
    (421614, (40, 160, 240)),   // Arbitrum Sepolia
    (534352, (235, 190, 140)),  // Scroll
    (7777777, (166, 130, 255)), // Zora
    (11155111, (98, 126, 234)), // Sepolia
    (11155420, (255, 59, 78)),  // OP Sepolia
];

/// The colour of chain `id`.
pub fn chain_rgb(id: u64) -> Rgb {
    match KNOWN.binary_search_by_key(&id, |(known, _)| *known) {
        Ok(i) => KNOWN[i].1,
        Err(_) => from_id(id),
    }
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
    fn known_chains_are_sorted_for_the_search() {
        assert!(KNOWN.windows(2).all(|w| w[0].0 < w[1].0));
        assert_eq!(chain_rgb(8453), (61, 125, 255));
        assert_eq!(chain_rgb(84532), chain_rgb(8453));
    }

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
