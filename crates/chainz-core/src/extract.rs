//! Moving literal credentials out of `config.toml` into `secrets.toml`
//! variables. One set of rules serves v1 migration, `doctor --fix` and
//! endpoints added by `add` and `update`.
//!
//! What moves:
//!
//! - a literal Infura `/v3/<key>` or Alchemy `/v2/<key>` key in an
//!   endpoint URL;
//! - a literal header value that looks like a credential (long enough,
//!   see `urls::CREDENTIAL_MIN_LEN`), or that `ETH_RPC_HEADERS` cannot
//!   carry (a comma or line break), see `header_needs_extraction`;
//! - a literal explorer key.
//!
//! What cannot move automatically, [`manual_credential`] finds: user info,
//! a key-like query value, or a long mixed alphanumeric path segment.
//! Display masks more than these ([`crate::redact`] shows only what looks
//! public), so everything found here is masked too.
//!
//! Variable names: `INFURA_KEY` and `ALCHEMY_KEY` for URL keys,
//! `<ENDPOINT>_<HEADER>` for headers, `ETHERSCAN_API_KEY` for an
//! Etherscan explorer's key and `<EXPLORER>_API_KEY` for any other; `_2`,
//! `_3`… on collision, which is a variable or an environment variable (it
//! would win over `secrets.toml`) with another value. A value some variable
//! already holds reuses that variable, unless the environment overrides it.

use crate::contract::Env;
use crate::model::{Config, Endpoint, Explorer, Record};
use crate::secrets::is_overridden;
use crate::template;
use indexmap::IndexMap;
use std::collections::HashMap;
use std::fmt;
use zeroize::Zeroize;

/// Variable names and values: the existing ones plus those created for
/// extracted secrets. `Debug` shows names only.
pub(crate) struct VarTable {
    env: Env,
    by_value: HashMap<String, String>,
    vars: IndexMap<String, String>,
    created: Vec<String>,
}

impl VarTable {
    /// An empty table, for variables resolved against `env`.
    pub(crate) fn new(env: Env) -> Self {
        Self {
            env,
            by_value: HashMap::new(),
            vars: IndexMap::new(),
            created: Vec::new(),
        }
    }

    /// A table over existing variables (`secrets.toml`'s `[vars]`).
    pub(crate) fn with_vars<'a>(
        env: Env,
        vars: impl IntoIterator<Item = (&'a String, &'a String)>,
    ) -> Self {
        let mut table = Self::new(env);
        for (name, value) in vars {
            table.insert(name, value);
        }
        table
    }

    /// Record an existing variable. The first variable holding a value is
    /// the one [`intern`](Self::intern) reuses for it, unless `${name}`
    /// resolves to something else (the environment overrides it).
    pub(crate) fn insert(&mut self, name: &str, value: &str) {
        if !is_overridden(&self.env, name, value) {
            self.by_value
                .entry(value.to_string())
                .or_insert_with(|| name.to_string());
        }
        self.vars.insert(name.to_string(), value.to_string());
    }

    /// The variable holding `secret`: an existing one, else a new one named
    /// after `base` (see [`new_var_name`](crate::secrets::new_var_name)).
    /// Its name is one the environment gives no other value, so `${NAME}`
    /// is `secret`.
    pub(crate) fn intern(&mut self, base: &str, secret: &str) -> String {
        if let Some(name) = self.by_value.get(secret) {
            return name.clone();
        }
        let name = crate::secrets::new_var_name(base, |n| {
            self.vars.contains_key(n) || is_overridden(&self.env, n, secret)
        });
        self.insert(&name, secret);
        self.created.push(name.clone());
        name
    }

    /// Every variable, existing and created, in insertion order.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.vars.iter().map(|(n, v)| (n.as_str(), v.as_str()))
    }

    /// Names of the variables [`intern`](Self::intern) created.
    pub(crate) fn created(&self) -> &[String] {
        &self.created
    }

    /// The variables [`intern`](Self::intern) created, with their values.
    pub(crate) fn created_vars(&self) -> impl Iterator<Item = (&str, &str)> {
        self.created
            .iter()
            .map(|n| (n.as_str(), self.vars[n].as_str()))
    }
}

impl Drop for VarTable {
    fn drop(&mut self) {
        for value in self.vars.values_mut() {
            value.zeroize();
        }
        for (mut value, _) in self.by_value.drain() {
            value.zeroize();
        }
    }
}

impl fmt::Debug for VarTable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("VarTable")
            .field("vars", &self.vars.keys().collect::<Vec<_>>())
            .field("created", &self.created)
            .finish()
    }
}

/// Whether `value` holds no variable reference (a malformed `${` counts as
/// literal text).
pub(crate) fn is_literal(value: &str) -> bool {
    template::references(value).map_or(true, |names| names.is_empty())
}

/// A literal credential in `url` that extraction cannot move (only a
/// person can): user info, a key-like query value, or a long mixed
/// alphanumeric path segment. A known Infura/Alchemy key is not one
/// (`extract_endpoint` moves it). The kind found, if any.
pub fn manual_credential(url: &str) -> Option<&'static str> {
    if crate::urls::known_key(url).is_some() {
        return None;
    }
    let parsed = url::Url::parse(url).ok()?;
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Some("user info");
    }
    for (name, value) in parsed.query_pairs() {
        if !template::has_templates(&value)
            && !value.is_empty()
            && crate::urls::is_credential_param(&name)
        {
            return Some("query parameter");
        }
    }
    let decoded = crate::urls::unescape_braces(parsed.path());
    if decoded.split('/').any(crate::urls::is_credential_shaped) {
        return Some("path segment");
    }
    None
}

/// Whether a header value should move into a variable: it is literal and
/// either long enough to be a credential (`CREDENTIAL_MIN_LEN`) or holds a comma
/// or line break, which `config.toml` may not hold literally.
pub(crate) fn header_needs_extraction(value: &str) -> bool {
    !value.is_empty()
        && is_literal(value)
        && (value.len() >= crate::urls::CREDENTIAL_MIN_LEN
            || crate::contract::headers::problem(value).is_some())
}

/// Where an extracted secret was.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Location {
    /// A key inside an endpoint URL.
    Url { chain: String, endpoint: String },
    /// An endpoint header value.
    Header {
        chain: String,
        endpoint: String,
        header: String,
    },
    /// An explorer's API key.
    ExplorerKey { explorer: String },
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Location::Url { chain, endpoint } => Record::Endpoint { chain, endpoint }.fmt(f),
            Location::Header {
                chain,
                endpoint,
                header,
            } => write!(
                f,
                "{} header '{header}'",
                Record::Endpoint { chain, endpoint }
            ),
            Location::ExplorerKey { explorer } => write!(f, "{}.key", Record::Explorer(explorer)),
        }
    }
}

/// One secret moved into a variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Moved {
    pub location: Location,
    /// The variable that now holds it.
    pub var: String,
}

impl fmt::Display for Moved {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} → ${{{}}}", self.location, self.var)
    }
}

/// Move the literal secrets of one endpoint (a known URL key, credential
/// header values) into variables, rewriting `endpoint` in place to
/// reference them. Returns what moved.
pub(crate) fn extract_endpoint(
    chain: &str,
    endpoint_name: &str,
    endpoint: &mut Endpoint,
    vars: &mut VarTable,
) -> Vec<Moved> {
    let mut moved = Vec::new();
    if let Some((before, after, base, key)) = crate::urls::known_key(&endpoint.url) {
        let var = vars.intern(base, key);
        endpoint.url = format!("{before}{}{after}", crate::template::reference(&var));
        moved.push(Moved {
            location: Location::Url {
                chain: chain.to_string(),
                endpoint: endpoint_name.to_string(),
            },
            var,
        });
    }
    for (header, value) in endpoint.headers.iter_mut() {
        if !header_needs_extraction(value) {
            continue;
        }
        let var = vars.intern(&template::var_base(&[endpoint_name, header]), value);
        value.zeroize();
        *value = crate::template::reference(&var);
        moved.push(Moved {
            location: Location::Header {
                chain: chain.to_string(),
                endpoint: endpoint_name.to_string(),
                header: header.clone(),
            },
            var,
        });
    }
    moved
}

/// Move `explorer`'s literal key into a variable, rewriting the key in
/// place to reference it. Returns the variable's name, or `None` if the key
/// is missing, empty or already a template.
pub(crate) fn extract_explorer_key(
    name: &str,
    explorer: &mut Explorer,
    vars: &mut VarTable,
) -> Option<String> {
    let key = explorer.key.as_mut()?;
    if key.trim().is_empty() || !is_literal(key) {
        return None;
    }
    let var = vars.intern(&explorer.key_var(name), explorer.key.as_deref()?);
    if let Some(key) = explorer.key.as_mut() {
        key.zeroize();
        *key = crate::template::reference(&var);
    }
    Some(var)
}

/// Every literal secret in a config and where it goes, computed without
/// touching anything; [`Tx::extract_all_secrets`](crate::tx::Tx::extract_all_secrets)
/// makes the edits.
pub struct SecretPlan {
    /// Endpoints to rewrite: chain, endpoint name, the new endpoint.
    pub(crate) endpoints: Vec<(String, String, Endpoint)>,
    /// Explorer keys to rewrite: explorer name, the new `${VAR}` key.
    pub(crate) explorer_keys: Vec<(String, String)>,
    /// What moved where, in config order.
    pub moved: Vec<Moved>,
    vars: VarTable,
}

impl fmt::Debug for SecretPlan {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretPlan")
            .field("moved", &self.moved)
            .field("new_vars", &self.vars.created())
            .finish_non_exhaustive()
    }
}

impl SecretPlan {
    pub fn is_empty(&self) -> bool {
        self.moved.is_empty()
    }

    /// The new variables, with their values.
    #[cfg(test)]
    fn new_vars(&self) -> impl Iterator<Item = (&str, &str)> {
        self.vars.created_vars()
    }

    /// The variable table, with the new variables.
    pub(crate) fn vars(&self) -> &VarTable {
        &self.vars
    }
}

/// Plan moving every literal secret in `config` into variables, reusing
/// `existing` variables (`secrets.toml`'s `[vars]`) that hold the same
/// value and avoiding names `env` overrides. Used by `doctor --fix`; `add` and `update` extract only
/// the endpoints they write ([`Tx::edit_chain`](crate::tx::Tx::edit_chain)).
pub fn plan_secret_extraction(
    config: &Config,
    existing: &IndexMap<String, String>,
    env: Env,
) -> SecretPlan {
    let mut vars = VarTable::with_vars(env, existing);
    let mut endpoints = Vec::new();
    let mut explorer_keys = Vec::new();
    let mut moved = Vec::new();
    for (chain_name, chain) in &config.chains {
        for (endpoint_name, endpoint) in &chain.rpcs {
            let mut new = endpoint.clone();
            let found = extract_endpoint(chain_name, endpoint_name, &mut new, &mut vars);
            if !found.is_empty() {
                moved.extend(found);
                endpoints.push((chain_name.clone(), endpoint_name.clone(), new));
            }
        }
    }
    for (name, explorer) in &config.explorers {
        let mut new = explorer.clone();
        if let Some(var) = extract_explorer_key(name, &mut new, &mut vars)
            && let Some(key) = new.key.take()
        {
            moved.push(Moved {
                location: Location::ExplorerKey {
                    explorer: name.clone(),
                },
                var,
            });
            explorer_keys.push((name.clone(), key));
        }
    }
    SecretPlan {
        endpoints,
        explorer_keys,
        moved,
        vars,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::Secrets;

    const CONFIG: &str = r#"
version = 2

[explorers.etherscan]
api = "https://api.etherscan.io/v2/api?chainid=${CHAIN_ID}"
key = "literal-etherscan-key"

[explorers.blockscout]
api = "https://blockscout.example/api"
key = "${ALREADY}"

[chains.eth]
id = 1
explorer = "etherscan"
rpc = "infura"
[chains.eth.rpcs]
infura = "https://mainnet.infura.io/v3/abcdef0123456789"
alchemy = "https://eth-mainnet.g.alchemy.com/v2/alchemykey0001"
gw = { url = "https://gw.example/rpc", headers = { x-api-key = "header-secret-0123456", accept = "json", x-list = "a,b" } }

[chains.base]
id = 8453
rpc = "infura"
[chains.base.rpcs]
infura = "https://base-mainnet.infura.io/v3/abcdef0123456789"
plain = "https://mainnet.base.org"
"#;

    #[test]
    fn plans_every_literal_secret_and_applies_cleanly() {
        let config: Config = crate::model::Config::parse(CONFIG).unwrap();
        let mut existing = IndexMap::new();
        existing.insert("ALREADY".to_string(), "x".to_string());
        existing.insert("MY_ALCHEMY".to_string(), "alchemykey0001".to_string());
        let plan = plan_secret_extraction(&config, &existing, Env::from_fn(|_| None));
        let moved: Vec<String> = plan.moved.iter().map(ToString::to_string).collect();
        assert_eq!(
            moved,
            [
                "chains.eth.rpcs.infura → ${INFURA_KEY}",
                "chains.eth.rpcs.alchemy → ${MY_ALCHEMY}",
                "chains.eth.rpcs.gw header 'x-api-key' → ${GW_X_API_KEY}",
                "chains.eth.rpcs.gw header 'x-list' → ${GW_X_LIST}",
                "chains.base.rpcs.infura → ${INFURA_KEY}",
                "explorers.etherscan.key → ${ETHERSCAN_API_KEY}",
            ]
        );
        assert_eq!(
            plan.new_vars().map(|(n, _)| n).collect::<Vec<_>>(),
            [
                "INFURA_KEY",
                "GW_X_API_KEY",
                "GW_X_LIST",
                "ETHERSCAN_API_KEY"
            ]
        );
        assert!(!format!("{plan:?}").contains("literal-etherscan-key"));

        let mut tx = crate::tx::Tx::parse(
            CONFIG,
            std::path::Path::new("config.toml"),
            "[vars]\nALREADY = \"x\"\nMY_ALCHEMY = \"alchemykey0001\"\n",
            std::path::Path::new("secrets.toml"),
            Env::from_fn(|_| None),
        )
        .unwrap();
        assert_eq!(tx.extract_all_secrets().unwrap(), plan.moved);
        let (text, secrets) = tx.texts();
        for secret in [
            "abcdef0123456789",
            "alchemykey0001",
            "header-secret-0123456",
            "literal-etherscan-key",
            "a,b",
        ] {
            assert!(!text.contains(secret), "{text}");
        }
        assert!(text.contains("accept = \"json\""), "{text}");
        let config: Config = crate::model::Config::parse(&text).unwrap();
        let secrets = Secrets::parse(&secrets).unwrap();
        crate::validate::validate(&config, Some(&secrets)).unwrap();
        assert_eq!(secrets.vars["INFURA_KEY"], "abcdef0123456789");
        assert_eq!(secrets.vars["GW_X_LIST"], "a,b");

        // Nothing left to do.
        assert!(plan_secret_extraction(&config, &secrets.vars, Env::from_fn(|_| None)).is_empty());
    }

    #[test]
    fn an_extracted_variable_never_takes_a_built_in_name() {
        // Endpoint `chain`, header `id`: the plain name would be CHAIN_ID,
        // which always resolves to the chain's ID.
        let config = "version = 2\n[chains.eth]\nid = 1\nrpc = \"chain\"\n[chains.eth.rpcs]\nchain = { url = \"https://gw.example/rpc\", headers = { id = \"header-secret-0123456\" } }\n";
        let mut tx = crate::tx::Tx::parse(
            config,
            std::path::Path::new("config.toml"),
            "",
            std::path::Path::new("secrets.toml"),
            Env::from_fn(|_| None),
        )
        .unwrap();
        let moved = tx.extract_all_secrets().unwrap();
        assert_eq!(
            moved[0].to_string(),
            "chains.eth.rpcs.chain header 'id' → ${CHAIN_ID_VAR}"
        );
        let (text, secrets) = tx.texts();
        let config = Config::parse(&text).unwrap();
        let secrets = Secrets::parse(&secrets).unwrap();
        crate::validate::validate(&config, Some(&secrets)).unwrap();
    }

    #[test]
    fn names_and_literals() {
        assert_eq!(
            crate::template::var_base(&["uni-gw", "x-api-key"]),
            "UNI_GW_X_API_KEY"
        );
        assert_eq!(crate::template::var_base(&["1rpc", "auth"]), "_1RPC_AUTH");
        let etherscan = Explorer::etherscan();
        let mut other = Explorer::etherscan();
        other.api = "https://blockscout.example/api".into();
        assert_eq!(etherscan.key_var("etherscan"), "ETHERSCAN_API_KEY");
        assert_eq!(etherscan.key_var("scan"), "ETHERSCAN_API_KEY");
        assert_eq!(other.key_var("blockscout"), "BLOCKSCOUT_API_KEY");
        assert!(is_literal("abc") && is_literal("a${b") && !is_literal("${A}"));
        assert!(header_needs_extraction("Bearer 0123456789abcdef"));
        assert!(header_needs_extraction("a,b"));
        assert!(!header_needs_extraction("json"));
        assert!(!header_needs_extraction("Bearer ${TOKEN_THAT_IS_LONG}"));
    }

    #[test]
    fn manual_credential_heuristic() {
        assert_eq!(
            manual_credential("https://u:p@x.example/"),
            Some("user info")
        );
        assert_eq!(
            manual_credential("https://x.example/?apikey=abc"),
            Some("query parameter")
        );
        assert_eq!(manual_credential("https://x.example/?apikey=${K}"), None);
        assert_eq!(
            manual_credential("https://x.example/abc123def456ghi789/"),
            Some("path segment")
        );
        assert_eq!(manual_credential("https://x.example/rpc/1"), None);
        assert_eq!(manual_credential("https://x.example/v3/${KEY}"), None);
        // A known provider key is extracted, not left to a person.
        assert_eq!(
            manual_credential("https://mainnet.infura.io/v3/0123456789abcdef0123"),
            None
        );
    }
}
