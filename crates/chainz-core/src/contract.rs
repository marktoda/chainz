//! The exec contract's names and the environment seam: which variables
//! chainz exports to a tool (and removes when it does not set them), and
//! where the process environment is read. A leaf: template resolution,
//! chain selection and the context all build on it.

/// `CHAINZ_CHAIN`: the chain (or fork) a context runs. Its presence also
/// marks "inside a chainz context" (see `secrets::VarResolver`)
/// and selects the chain when no argument does.
pub const CHAINZ_CHAIN: &str = "CHAINZ_CHAIN";

/// The variable forge and chainz both read an Etherscan key from: chainz
/// exports the chain's explorer key under this name, and an Etherscan
/// explorer's key is stored in a variable of the same name. The two
/// coincide on purpose, so `${ETHERSCAN_API_KEY}` from the environment and
/// from `secrets.toml` mean the same key.
pub const ETHERSCAN_API_KEY: &str = "ETHERSCAN_API_KEY";

/// `RAW_PRIVATE_KEY`: the signer's key, only with `--expose-key`.
pub const RAW_PRIVATE_KEY: &str = "RAW_PRIVATE_KEY";

/// `ETH_RPC_URL`: the chain's RPC (the gateway's, or the endpoint's).
pub const ETH_RPC_URL: &str = "ETH_RPC_URL";
/// `ETH_RPC_HEADERS`: the endpoint's headers (direct only).
pub const ETH_RPC_HEADERS: &str = "ETH_RPC_HEADERS";
/// `CHAIN_ID`: the chain ID (also the built-in `${CHAIN_ID}` variable).
pub const CHAIN_ID: &str = "CHAIN_ID";
/// `CHAIN_NAME`: same as `CHAINZ_CHAIN`, deprecated (the v1 name).
pub const CHAIN_NAME: &str = "CHAIN_NAME";
/// `VERIFIER_URL`: a non-Etherscan explorer's API.
pub const VERIFIER_URL: &str = "VERIFIER_URL";
/// `VERIFIER_API_KEY`: a non-Etherscan explorer's key.
pub const VERIFIER_API_KEY: &str = "VERIFIER_API_KEY";
/// `ETH_FROM`: the signer's address.
pub const ETH_FROM: &str = "ETH_FROM";
/// `WALLET_ADDRESS`: the signer's address.
pub const WALLET_ADDRESS: &str = "WALLET_ADDRESS";
/// `ETH_KEYSTORE`: a keystore signer's file.
pub const ETH_KEYSTORE: &str = "ETH_KEYSTORE";

/// Every variable the exec contract may set. Variables not set for a
/// context are removed from the child environment, so a value never
/// leaks in from an enclosing `exec` subshell.
pub const CONTRACT_VARS: [&str; 12] = [
    ETH_RPC_URL,
    ETH_RPC_HEADERS,
    CHAIN_ID,
    CHAINZ_CHAIN,
    CHAIN_NAME,
    ETHERSCAN_API_KEY,
    VERIFIER_URL,
    VERIFIER_API_KEY,
    ETH_FROM,
    WALLET_ADDRESS,
    ETH_KEYSTORE,
    RAW_PRIVATE_KEY,
];

/// The `ETH_RPC_HEADERS` format: one line of comma-separated
/// `name: value` pairs, which is what Foundry reads. The gateway sends any
/// header value; this format can't carry a comma or line break.
pub(crate) mod headers {
    use std::fmt;

    /// Why a header value cannot be carried by `ETH_RPC_HEADERS`.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Problem {
        /// `\r` or `\n` (never a valid header value at all).
        LineBreak,
        /// `,`.
        Comma,
    }

    impl fmt::Display for Problem {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(match self {
                Problem::LineBreak => "a line break",
                Problem::Comma => "a comma",
            })
        }
    }

    /// Why `value` cannot be carried, if it cannot.
    pub(crate) fn problem(value: &str) -> Option<Problem> {
        if value.contains(['\r', '\n']) {
            Some(Problem::LineBreak)
        } else if value.contains(',') {
            Some(Problem::Comma)
        } else {
            None
        }
    }

    /// What follows "contains {problem}" in every message about a value
    /// the format can't carry.
    pub(crate) const UNEXPORTABLE: &str = "which cannot be exported via ETH_RPC_HEADERS";

    /// The variable's value for expanded `headers`.
    pub(crate) fn encode(headers: &[(String, String)]) -> anyhow::Result<String> {
        let mut pairs = Vec::with_capacity(headers.len());
        for (name, value) in headers {
            if let Some(problem) = problem(value) {
                anyhow::bail!(
                    "RPC header '{name}' expands to a value with {problem}, {UNEXPORTABLE}"
                );
            }
            pairs.push(format!("{name}: {value}"));
        }
        Ok(pairs.join(","))
    }

    /// An encoded value with every header value masked.
    pub(crate) fn redacted(encoded: &str) -> String {
        encoded
            .split(',')
            .map(|pair| match pair.split_once(':') {
                Some((name, _)) => format!("{name}: {}", crate::redact::REDACTED),
                None => crate::redact::REDACTED.to_string(),
            })
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// Where environment variables are read: the process environment, or a
/// fixed lookup in tests. Reading is lazy: one `getenv` per lookup.
#[derive(Clone, Copy)]
pub struct Env {
    get: fn(&str) -> Option<String>,
}

impl Env {
    /// The process environment.
    pub fn process() -> Self {
        Self {
            get: |name| std::env::var(name).ok(),
        }
    }

    /// An environment answered by `get` (tests).
    #[cfg(any(test, feature = "testing"))]
    pub(crate) const fn from_fn(get: fn(&str) -> Option<String>) -> Self {
        Self { get }
    }

    /// The value of `name`, if set (and valid UTF-8).
    pub fn var(&self, name: &str) -> Option<String> {
        (self.get)(name)
    }

    /// The chain `CHAINZ_CHAIN` names, if set and non-empty.
    pub(crate) fn chainz_chain(&self) -> Option<String> {
        self.var(CHAINZ_CHAIN).filter(|v| !v.is_empty())
    }
}

impl Default for Env {
    fn default() -> Self {
        Self::process()
    }
}

impl std::fmt::Debug for Env {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Env")
    }
}
