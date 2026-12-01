//! What chainz knows about well-known chains, by chain ID: one table for
//! the short name `add` and migration give a chain, the long names that
//! find it, its colour, its native token, whether Etherscan's v2 API
//! covers it and whether anvil can fork it.
//!
//! Update it by hand. Etherscan coverage comes from
//! <https://api.etherscan.io/v2/chainlist> (copied 2026-11-12, 55 chains;
//! local chains and other explorer families such as Blockscout's Ink, Mode,
//! Soneium and Zora are not on it). Colours are close to each chain's own
//! brand, lightened where that is too dark to read on a dark terminal; a
//! testnet listed with a colour takes its mainnet's.

use crate::brand::Rgb;

/// One well-known chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KnownChain {
    /// Its chain ID.
    pub id: u64,
    /// Its name as Etherscan or chainlist gives it.
    pub name: &'static str,
    /// The short name a configured chain gets (`arb`).
    pub short: Option<&'static str>,
    /// Long names that find the configured chain with this ID as implicit
    /// aliases (`arbitrum`), tried after every configured name and alias.
    /// None is a short name, so they add no ambiguity.
    pub long: &'static [&'static str],
    /// Without one, the chain's colour comes from its ID.
    pub colour: Option<Rgb>,
    /// The native token's symbol, when it isn't ETH.
    pub native: Option<&'static str>,
    /// Whether Etherscan's v2 API serves it.
    pub etherscan: bool,
    /// Anvil can't fork a chain that isn't EVM-equivalent (zkSync).
    pub forkable: bool,
}

const fn chain(id: u64, name: &'static str) -> KnownChain {
    KnownChain {
        id,
        name,
        short: None,
        long: &[],
        colour: None,
        native: None,
        etherscan: false,
        forkable: true,
    }
}

impl KnownChain {
    const fn short(mut self, short: &'static str) -> Self {
        self.short = Some(short);
        self
    }
    const fn long(mut self, long: &'static [&'static str]) -> Self {
        self.long = long;
        self
    }
    const fn colour(mut self, r: u8, g: u8, b: u8) -> Self {
        self.colour = Some((r, g, b));
        self
    }
    const fn native(mut self, symbol: &'static str) -> Self {
        self.native = Some(symbol);
        self
    }
    const fn etherscan(mut self) -> Self {
        self.etherscan = true;
        self
    }
    const fn unforkable(mut self) -> Self {
        self.forkable = false;
        self
    }
}

/// Every well-known chain, sorted by ID.
#[rustfmt::skip]
pub const KNOWN: &[KnownChain] = &[
    chain(1, "Ethereum Mainnet").short("eth").long(&["ethereum", "mainnet"]).colour(98, 126, 234).etherscan(),
    chain(10, "OP Mainnet").short("op").long(&["optimism"]).colour(255, 59, 78).etherscan(),
    chain(50, "XDC Mainnet").etherscan(),
    chain(51, "XDC Apothem Testnet").etherscan(),
    chain(56, "BNB Smart Chain Mainnet").short("bsc").long(&["bnb"]).colour(240, 185, 11).native("BNB").etherscan(),
    chain(97, "BNB Smart Chain Testnet").native("BNB").etherscan(),
    chain(100, "Gnosis").short("gnosis").colour(62, 180, 137).native("xDAI").etherscan(),
    chain(130, "Unichain Mainnet").short("uni").long(&["unichain"]).colour(245, 80, 190).etherscan(),
    chain(137, "Polygon Mainnet").short("polygon").colour(148, 96, 240).native("POL").etherscan(),
    chain(143, "Monad Mainnet").etherscan(),
    chain(146, "Sonic Mainnet").etherscan(),
    chain(196, "X Layer").short("xlayer").colour(170, 180, 190).native("OKB"),
    chain(199, "BitTorrent Chain Mainnet").etherscan(),
    chain(250, "Fantom").short("fantom").colour(60, 130, 255).native("FTM"),
    chain(252, "Fraxtal Mainnet").etherscan(),
    chain(300, "zkSync Sepolia").unforkable(),
    chain(324, "zkSync Era").short("zksync").colour(140, 141, 252).unforkable(),
    chain(480, "World Mainnet").short("world").long(&["worldchain"]).colour(215, 215, 215).etherscan(),
    chain(988, "Stable Mainnet").etherscan(),
    chain(999, "HyperEVM Mainnet").etherscan(),
    chain(1029, "BitTorrent Chain Testnet").etherscan(),
    chain(1101, "Polygon zkEVM").short("polygon-zkevm"),
    chain(1301, "Unichain Sepolia Testnet").short("uni-sepolia").etherscan(),
    chain(1328, "Sei Testnet").etherscan(),
    chain(1329, "Sei Mainnet").etherscan(),
    chain(1868, "Soneium").short("soneium"),
    chain(2201, "Stable Testnet").etherscan(),
    chain(2523, "Fraxtal Hoodi Testnet").etherscan(),
    chain(2741, "Abstract Mainnet").etherscan(),
    chain(4326, "MegaETH Mainnet").short("megaeth").etherscan(),
    chain(4352, "Memecore Mainnet").etherscan(),
    chain(4663, "Robinhood Chain").short("robinhood").colour(0, 200, 5).etherscan(),
    chain(4801, "World Sepolia Testnet").etherscan(),
    chain(5000, "Mantle Mainnet").short("mantle").colour(101, 179, 174).native("MNT").etherscan(),
    chain(5003, "Mantle Sepolia Testnet").etherscan(),
    chain(5042, "Arc Mainnet").short("arc").colour(90, 170, 255).native("USDC").etherscan(),
    chain(6343, "MegaETH Testnet").etherscan(),
    chain(8453, "Base Mainnet").short("base").colour(61, 125, 255).etherscan(),
    chain(9745, "Plasma Mainnet").etherscan(),
    chain(9746, "Plasma Testnet").etherscan(),
    chain(10143, "Monad Testnet").etherscan(),
    chain(14601, "Sonic Testnet").etherscan(),
    chain(17000, "Holesky").short("holesky"),
    chain(34443, "Mode").short("mode"),
    chain(42161, "Arbitrum One Mainnet").short("arb").long(&["arbitrum"]).colour(40, 160, 240).etherscan(),
    chain(42220, "Celo Mainnet").short("celo").colour(251, 204, 92).native("CELO").etherscan(),
    chain(43113, "Avalanche Fuji").native("AVAX"),
    chain(43114, "Avalanche C-Chain").short("avax").long(&["avalanche"]).colour(232, 65, 66).native("AVAX").etherscan(),
    chain(43522, "Memecore Insectarium Testnet").etherscan(),
    chain(57073, "Ink").short("ink"),
    chain(59141, "Linea Sepolia Testnet").etherscan(),
    chain(59144, "Linea Mainnet").short("linea").colour(97, 223, 255).etherscan(),
    chain(80002, "Polygon Amoy Testnet").native("POL").etherscan(),
    chain(80069, "Berachain Bepolia Testnet").etherscan(),
    chain(80094, "Berachain Mainnet").etherscan(),
    chain(81457, "Blast").short("blast").colour(252, 252, 3),
    chain(84532, "Base Sepolia Testnet").short("base-sepolia").colour(61, 125, 255).etherscan(),
    chain(167000, "Taiko Mainnet").etherscan(),
    chain(167013, "Taiko Hoodi").etherscan(),
    chain(421614, "Arbitrum Sepolia Testnet").short("arb-sepolia").colour(40, 160, 240).etherscan(),
    chain(534352, "Scroll").short("scroll").colour(235, 190, 140),
    chain(560048, "Hoodi Testnet").short("hoodi").etherscan(),
    chain(737373, "Katana Bokuto").etherscan(),
    chain(747474, "Katana Mainnet").etherscan(),
    chain(7777777, "Zora").short("zora").colour(166, 130, 255),
    chain(11142220, "Celo Sepolia Testnet").etherscan(),
    chain(11155111, "Sepolia Testnet").short("sepolia").colour(98, 126, 234).etherscan(),
    chain(11155420, "OP Sepolia Testnet").short("op-sepolia").colour(255, 59, 78).etherscan(),
];

/// The well-known chain with this ID.
pub fn known(id: u64) -> Option<&'static KnownChain> {
    KNOWN
        .binary_search_by_key(&id, |c| c.id)
        .ok()
        .map(|i| &KNOWN[i])
}

/// The well-known chain a short or long name stands for (any case).
pub fn by_name(name: &str) -> Option<&'static KnownChain> {
    KNOWN
        .iter()
        .find(|c| c.short.is_some_and(|s| s.eq_ignore_ascii_case(name)))
        .or_else(|| by_long_name(name))
}

/// The well-known chain a long name stands for (any case).
pub(crate) fn by_long_name(name: &str) -> Option<&'static KnownChain> {
    KNOWN
        .iter()
        .find(|c| c.long.iter().any(|l| l.eq_ignore_ascii_case(name)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::is_valid_chain_name;

    #[test]
    fn the_table_is_sorted_and_its_names_never_clash() {
        assert!(
            KNOWN.windows(2).all(|w| w[0].id < w[1].id),
            "sorted, no repeats"
        );
        let mut seen = std::collections::HashSet::new();
        for c in KNOWN {
            for name in c.short.iter().chain(c.long) {
                assert!(is_valid_chain_name(name), "{}: {name}", c.id);
                assert!(seen.insert(*name), "{name} names two chains");
            }
            assert!(
                c.long.is_empty() || c.short.is_some(),
                "{}: long names need a short name",
                c.id
            );
        }
    }

    #[test]
    fn names_find_their_chain_in_any_case() {
        assert_eq!(by_name("ARB").map(|c| c.id), Some(42161));
        assert_eq!(by_name("Arbitrum").map(|c| c.id), Some(42161));
        assert_eq!(by_long_name("arb"), None);
        assert_eq!(known(31337), None);
    }
}
