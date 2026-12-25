//! The typed view of `config.toml` (version 2).
//!
//! These types are deserialized from the TOML document for reading and
//! validation, and serialized back by [`crate::tx::Tx`], which merges each
//! record into the `toml_edit` document so comments and ordering survive.
//! Every `Debug` impl redacts URLs and secret-bearing values.

use crate::address::Address;
use crate::redact;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize, Serializer};
use std::fmt;

/// The only config version this build reads and writes.
pub(crate) const CONFIG_VERSION: u32 = 2;

#[derive(Clone, Debug, Default, Deserialize)]
pub struct Config {
    /// Must be `CONFIG_VERSION` (2).
    #[serde(default)]
    pub version: u32,
    /// Default chain name, set by `chainz use`.
    #[serde(default)]
    pub default: Option<String>,
    /// Named block explorers, attached to chains by name.
    #[serde(default)]
    pub explorers: IndexMap<String, Explorer>,
    /// Chains keyed by short name.
    #[serde(default)]
    pub chains: IndexMap<String, Chain>,
    #[serde(default)]
    pub signers: IndexMap<String, Signer>,
    /// User labels: label name → chain name (or `"*"`) → address.
    #[serde(default)]
    pub addresses: IndexMap<String, IndexMap<String, String>>,
    /// How chainz presents itself on a terminal.
    #[serde(default)]
    pub ui: Ui,
}

/// The `[ui]` table: presentation choices. None changes what a command
/// does, or anything a pipe or a script reads.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Ui {
    /// `exec` prints one line naming the chain, endpoint and wallet
    /// before the command runs, when stderr is a terminal.
    #[serde(default)]
    pub banner: bool,
}

/// One chain, keyed by its short name in [`Config::chains`].
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Chain {
    pub id: u64,
    /// Extra names this chain answers to (case-insensitive).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    /// The chain this one is a fork of (a Tenderly virtual testnet, a
    /// remote anvil): it may share that chain's ID, and its `@label`s fall
    /// back to that chain's. See [`Config::shares_parent_id`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    /// Signer used for `@wallet`, `ETH_FROM` and `--expose-key`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signer: Option<String>,
    /// Explorer name from [`Config::explorers`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub explorer: Option<String>,
    /// The active endpoint, by name.
    pub rpc: String,
    /// Endpoints the gateway may retry reads on, in order. Nothing else.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub failover: Vec<String>,
    #[serde(default)]
    pub rpcs: IndexMap<String, Endpoint>,
}

/// Whether `name` is a legal HTTP header name (RFC 9110 token characters).
pub(crate) fn is_header_name(name: &str) -> bool {
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b))
}

/// A named RPC endpoint: a URL plus optional headers scoped to that URL.
/// Written as a plain string when it has no headers, else an inline table.
#[derive(Clone, PartialEq, Eq, Deserialize)]
#[serde(from = "EndpointWire")]
pub struct Endpoint {
    /// Raw URL; may contain `${NAME}` templates.
    pub url: String,
    /// Raw header values; may contain `${NAME}` templates.
    pub headers: IndexMap<String, String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum EndpointWire {
    Url(String),
    Detailed {
        url: String,
        #[serde(default)]
        headers: IndexMap<String, String>,
    },
}

impl Serialize for Endpoint {
    /// The plain URL string when there are no headers, else `{ url, headers }`.
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        #[derive(Serialize)]
        struct Detailed<'a> {
            url: &'a str,
            headers: &'a IndexMap<String, String>,
        }
        if self.headers.is_empty() {
            serializer.serialize_str(&self.url)
        } else {
            Detailed {
                url: &self.url,
                headers: &self.headers,
            }
            .serialize(serializer)
        }
    }
}

impl From<EndpointWire> for Endpoint {
    fn from(wire: EndpointWire) -> Self {
        match wire {
            EndpointWire::Url(url) => Endpoint::new(url),
            EndpointWire::Detailed { url, headers } => Endpoint { url, headers },
        }
    }
}

impl Endpoint {
    /// A header-free endpoint.
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            headers: IndexMap::new(),
        }
    }

    /// `ws://` or `wss://`: usable with `exec --direct`, never routed by the
    /// gateway.
    pub fn is_websocket(&self) -> bool {
        crate::urls::is_websocket(&self.url)
    }

    /// `http://` or `https://`: the only endpoints chainz can probe.
    pub fn is_http(&self) -> bool {
        crate::urls::is_http(&self.url)
    }

    /// The URL as it may be shown: its secrets redacted, or as configured
    /// (`${NAME}`s unexpanded) with `reveal`.
    pub fn shown_url(&self, reveal: bool) -> String {
        match reveal {
            true => self.url.clone(),
            false => redact::url(&self.url),
        }
    }

    /// Why `url` cannot be an endpoint URL, if it cannot: it must be
    /// non-empty, free of whitespace, well-formed `${NAME}` templates, and
    /// (with templates blanked) an `http(s)://` or `ws(s)://` URL with a
    /// host. Never echoes the URL.
    pub fn check_url(url: &str) -> anyhow::Result<()> {
        check_new_url(
            url,
            "the endpoint URL",
            &["http", "https", "ws", "wss"],
            "an http(s):// or ws(s)://",
        )
    }
}

impl Endpoint {
    /// Whether two endpoint URLs are the same endpoint: equal up to a
    /// trailing `/`, once every `${NAME}` that `vars` (`secrets.toml`'s
    /// `[vars]`) holds is expanded on both sides. So a pasted URL whose key
    /// an earlier write moved into `${ALCHEMY_KEY}` is the endpoint holding
    /// that template, and re-adding it adds nothing. A reference `vars`
    /// doesn't hold compares as written. The one URL-identity rule:
    /// [`Chain::endpoint_at`] and every write go by it.
    pub fn same_url(a: &str, b: &str, vars: &crate::secrets::Vars) -> bool {
        let expanded = |url: &str| {
            crate::template::expand_known(url, |name| vars.get(name).map(|v| v.as_str().into()))
        };
        let (a, b) = (expanded(a), expanded(b));
        a.trim_end_matches('/') == b.trim_end_matches('/')
    }

    /// `urls` without repeats and without the URLs `chain` already has
    /// ([`Endpoint::same_url`] with `vars`), first occurrence kept: the
    /// URLs a list of candidates (chainlist's, a user's) adds.
    pub fn new_urls<'a>(
        urls: impl IntoIterator<Item = &'a str>,
        chain: Option<&Chain>,
        vars: &crate::secrets::Vars,
    ) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for url in urls {
            let known = chain.is_some_and(|c| c.endpoint_at(url, vars).is_some());
            if !known && !out.iter().any(|u| Endpoint::same_url(u, url, vars)) {
                out.push(url.to_string());
            }
        }
        out
    }

    /// The part of [`Endpoint::check_url`] every stored URL must pass
    /// (validation applies it to the config): see [`check_stored_url`].
    pub(crate) fn check_url_text(url: &str) -> anyhow::Result<()> {
        check_stored_url(url, "the endpoint URL")
    }
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("url", &redact::url(&self.url))
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .finish()
    }
}

/// A block explorer API, shared by every chain that names it.
#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Explorer {
    /// API URL; `${CHAIN_ID}` lets one definition serve many chains.
    pub api: String,
    /// API key, normally `${VAR}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Optional browser URL (for links).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
}

impl Explorer {
    /// An explorer with this API URL and nothing else.
    pub(crate) fn new(api: impl Into<String>) -> Self {
        Self {
            api: api.into(),
            key: None,
            url: None,
        }
    }

    /// Etherscan-family explorers are left to forge's built-in Etherscan v2
    /// handling: exec exports only `ETHERSCAN_API_KEY` for them.
    pub(crate) fn is_etherscan(&self) -> bool {
        crate::urls::host_has_label(&crate::template::blanked(&self.api), "etherscan")
    }

    /// The built-in explorer's name: `--explorer etherscan` creates
    /// [`Explorer::etherscan`] when it is not configured.
    pub const ETHERSCAN: &'static str = "etherscan";

    /// The built-in `[explorers.etherscan]`: Etherscan's v2 multichain API
    /// with the key in `${ETHERSCAN_API_KEY}`, the variable forge reads.
    pub fn etherscan() -> Self {
        let mut explorer = Self::new(format!(
            "https://api.etherscan.io/v2/api?chainid={}",
            crate::template::reference(crate::secrets::CHAIN_ID_VAR)
        ));
        explorer.key = Some(crate::template::reference(
            &explorer.key_var(Self::ETHERSCAN),
        ));
        explorer
    }

    /// The variable explorer `name`'s key is stored in:
    /// [`ETHERSCAN_API_KEY`](crate::contract::ETHERSCAN_API_KEY) for an
    /// Etherscan explorer (forge reads the same name), else
    /// `<NAME>_API_KEY`.
    pub(crate) fn key_var(&self, name: &str) -> String {
        if self.is_etherscan() {
            crate::contract::ETHERSCAN_API_KEY.to_string()
        } else {
            crate::template::var_base(&[name, "API_KEY"])
        }
    }

    /// Why Etherscan's v2 API does not serve `chain_id`
    /// ([`crate::chains`]), if it does not: `etherscan doesn't cover chain
    /// ID 31337`.
    pub(crate) fn etherscan_gap(chain_id: u64) -> Option<String> {
        let covered = crate::chains::known(chain_id).is_some_and(|c| c.etherscan);
        (!covered).then(|| format!("{} doesn't cover chain ID {chain_id}", Self::ETHERSCAN))
    }

    /// Whether the built-in explorer is `chain`'s by default: the one rule
    /// for `add` and `init`, which attach it only where it is.
    pub(crate) fn builtin_fit(chain: &Chain) -> BuiltinFit {
        match Self::etherscan_gap(chain.id) {
            _ if chain.is_fork() => BuiltinFit::Fork,
            Some(gap) => BuiltinFit::Gap(gap),
            None => BuiltinFit::Covered,
        }
    }
}

/// How the built-in explorer fits a chain ([`Explorer::builtin_fit`]).
pub(crate) enum BuiltinFit {
    Covered,
    /// Etherscan doesn't cover the chain: why ([`Explorer::etherscan_gap`]).
    Gap(String),
    /// It shows the parent's contracts, not the fork's.
    Fork,
}

impl Explorer {
    /// The rule every stored explorer `api` URL must pass (validation
    /// applies it to the config, v1 migration to what it imports): see
    /// [`check_stored_url`].
    pub(crate) fn check_api_text(api: &str) -> anyhow::Result<()> {
        check_stored_url(api, "the api URL")
    }

    /// Why `url` cannot be a new explorer's API URL, if it cannot: it must
    /// be an `http(s)://` URL with a host (`${NAME}` templates allowed).
    /// Never echoes the URL.
    pub fn check_api(url: &str) -> anyhow::Result<()> {
        check_new_url(url, "the API URL", &["http", "https"], "an http(s)://")
    }

    /// Why `url` cannot be an explorer's browser URL, if it cannot: as for
    /// the API URL, and the only templates are `${CHAIN_ID}` and
    /// `${CHAIN}`, since links ([`Config::address_url`]) hold no secrets.
    pub fn check_browser_url(url: &str) -> anyhow::Result<()> {
        check_new_url(url, "the browser URL", &["http", "https"], "an http(s)://")?;
        match crate::template::references(url)?
            .into_iter()
            .find(|name| !crate::secrets::is_builtin(name))
        {
            Some(name) => anyhow::bail!(
                "the browser URL can't hold ${{{name}}}: links fill in only ${{CHAIN_ID}} and ${{CHAIN}}"
            ),
            None => Ok(()),
        }
    }
}

/// The rule for a URL about to be stored (`what`): [`check_stored_url`],
/// and with templates blanked an absolute URL with a host and one of
/// `schemes` (worded `scheme_words`).
fn check_new_url(
    url: &str,
    what: &str,
    schemes: &[&str],
    scheme_words: &str,
) -> anyhow::Result<()> {
    check_stored_url(url, what)?;
    let parsed = url::Url::parse(&crate::template::blanked(url))
        .map_err(|e| anyhow::anyhow!("{what} is not a valid URL ({e})"))?;
    if !schemes.contains(&parsed.scheme()) || parsed.host().is_none() {
        anyhow::bail!("{what} must be {scheme_words} URL with a host");
    }
    Ok(())
}

/// The one rule for every URL stored in the config (endpoint and explorer):
/// non-empty, no whitespace, well-formed `${NAME}` templates. `what` names
/// the field in the error.
fn check_stored_url(url: &str, what: &str) -> anyhow::Result<()> {
    if url.trim().is_empty() || url.chars().any(char::is_whitespace) {
        anyhow::bail!("{what} is empty or malformed");
    }
    crate::template::references(url)?;
    Ok(())
}

impl fmt::Debug for Explorer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Explorer")
            .field("api", &redact::url(&self.api))
            .field("key", &self.key.as_ref().map(|_| redact::REDACTED))
            .field("url", &self.url.as_deref().map(redact::url))
            .finish()
    }
}

/// Where a signer's key material lives.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Deserialize, Serialize)]
pub enum Backend {
    /// OS keyring (Secret Service, macOS Keychain).
    #[serde(rename = "keyring")]
    Keyring,
    /// AES-256-GCM + Argon2id envelope in `secrets.toml`.
    #[serde(rename = "encrypted")]
    Encrypted,
    /// A Foundry keystore file, unlocked by Foundry via `ETH_KEYSTORE`.
    #[serde(rename = "keystore")]
    Keystore,
    /// A 1Password item read through `op read`.
    #[serde(rename = "1password")]
    OnePassword,
    /// Raw key in `secrets.toml`; explicit opt-in only.
    #[serde(rename = "plaintext")]
    Plaintext,
}

impl Backend {
    /// Whether the signer only references key material chainz does not
    /// hold (a keystore file, a 1Password item): chainz never writes,
    /// moves or deletes it.
    pub fn is_reference(self) -> bool {
        self.key_material().is_none()
    }

    /// Where the key material that chainz deletes along with a signer of
    /// this backend lives, if anywhere (keystore files and 1Password items
    /// are only [referenced](Self::is_reference), and stay).
    pub fn key_material(self) -> Option<&'static str> {
        match self {
            Backend::Keyring => Some("its OS keyring entry"),
            Backend::Encrypted => Some("its encrypted key in secrets.toml"),
            Backend::Plaintext => Some("its key in secrets.toml"),
            Backend::Keystore | Backend::OnePassword => None,
        }
    }

    /// The config spelling.
    pub fn as_str(self) -> &'static str {
        match self {
            Backend::Keyring => "keyring",
            Backend::Encrypted => "encrypted",
            Backend::Keystore => "keystore",
            Backend::OnePassword => "1password",
            Backend::Plaintext => "plaintext",
        }
    }
}

impl fmt::Display for Backend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Keyring service used for new keyring signers (and by v1).
pub(crate) const KEYRING_SERVICE: &str = "chainz";

/// The one wording for a signer that has no cached address, which
/// `@wallet`, `@<signer>`, `ETH_FROM` and `fork --fund` need.
///
/// The fix depends on the backend: removing a signer whose key chainz holds
/// deletes that key, so for those the hint is `signer migrate`, which
/// unlocks the key once and caches its address. Only a reference (keystore
/// file, 1Password item) survives `signer rm`.
pub fn no_cached_address(name: &str, backend: Backend) -> String {
    let fix = match backend {
        Backend::Keyring | Backend::Encrypted => format!(
            "run `chainz signer migrate {name} --to {backend}` to unlock it once and cache its address"
        ),
        Backend::Plaintext => format!(
            "run `chainz signer migrate {name}`, which moves it into safe storage and caches its address"
        ),
        Backend::Keystore | Backend::OnePassword => format!(
            "re-add it with `chainz signer rm {name}` and `chainz signer add {name}` (the {backend} item itself stays)"
        ),
    };
    format!("signer '{name}' has no cached address; {fix}")
}

/// A key reference plus its cached public address. Holds no key material.
///
/// A flat record rather than an enum tagged by backend: which optional
/// fields a backend takes is the one table `SIGNER_FIELDS`, checked by
/// validation, so a mistake gets a message naming the signer and field
/// (and `doctor` can still load the file to list every problem).
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Signer {
    pub backend: Backend,
    /// Cached address: `@wallet`, `ETH_FROM` and balances never unlock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<Address>,
    /// Keyring service (default `chainz`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// Keyring username (default: the signer name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Keystore file path (`~/` allowed).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vault: Option<String>,
    /// 1Password item reference.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item: Option<String>,
}

/// One optional [`Signer`] field: its config name, the one backend that
/// takes it, whether that backend needs it, and how to read it.
pub(crate) struct SignerField {
    /// The config (and serde) name.
    pub name: &'static str,
    /// The backend that takes it; every other backend must leave it out.
    pub backend: Backend,
    /// Whether that backend needs a non-empty value.
    pub need: Need,
    /// The field's value in a signer.
    pub get: fn(&Signer) -> Option<&str>,
}

/// Every optional [`Signer`] field (`backend` and `address` apply to all):
/// the one table validation checks signers against.
pub(crate) const SIGNER_FIELDS: [SignerField; 5] = [
    SignerField {
        name: "service",
        backend: Backend::Keyring,
        need: Need::Optional,
        get: |s| s.service.as_deref(),
    },
    SignerField {
        name: "username",
        backend: Backend::Keyring,
        need: Need::Optional,
        get: |s| s.username.as_deref(),
    },
    SignerField {
        name: "path",
        backend: Backend::Keystore,
        need: Need::Required,
        get: |s| s.path.as_deref(),
    },
    SignerField {
        name: "vault",
        backend: Backend::OnePassword,
        need: Need::Required,
        get: |s| s.vault.as_deref(),
    },
    SignerField {
        name: "item",
        backend: Backend::OnePassword,
        need: Need::Required,
        get: |s| s.item.as_deref(),
    },
];

/// Whether a backend needs an optional [`Signer`] field.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Need {
    /// The backend works without it.
    Optional,
    /// The backend needs a non-empty value.
    Required,
}

impl Signer {
    /// A signer with no optional fields: an encrypted or plaintext key in
    /// secrets.toml, or a keyring entry under the default service and the
    /// signer's own name.
    pub fn new(backend: Backend, address: Option<Address>) -> Self {
        Self {
            backend,
            address,
            service: None,
            username: None,
            path: None,
            vault: None,
            item: None,
        }
    }

    /// A keyring signer named `name`; `service` and `username` are kept
    /// only where they differ from the defaults.
    pub(crate) fn keyring(
        name: &str,
        service: Option<&str>,
        username: Option<&str>,
        address: Option<Address>,
    ) -> Self {
        Self {
            service: service
                .filter(|s| *s != KEYRING_SERVICE)
                .map(str::to_string),
            username: username.filter(|u| *u != name).map(str::to_string),
            ..Self::new(Backend::Keyring, address)
        }
    }

    /// A Foundry keystore file reference.
    pub fn keystore(path: String, address: Option<Address>) -> Self {
        Self {
            path: Some(path),
            ..Self::new(Backend::Keystore, address)
        }
    }

    /// A 1Password item reference.
    pub fn one_password(vault: String, item: String, address: Option<Address>) -> Self {
        Self {
            vault: Some(vault),
            item: Some(item),
            ..Self::new(Backend::OnePassword, address)
        }
    }

    /// Keyring service and username for a keyring signer named `name`.
    pub(crate) fn keyring_entry<'a>(&'a self, name: &'a str) -> (&'a str, &'a str) {
        (
            self.service.as_deref().unwrap_or(KEYRING_SERVICE),
            self.username.as_deref().unwrap_or(name),
        )
    }
}

/// A config record that holds `${VAR}` templates. `Display` is its path in
/// `config.toml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Record<'a> {
    /// `chains.<chain>.rpcs.<endpoint>`
    Endpoint { chain: &'a str, endpoint: &'a str },
    /// `explorers.<explorer>`
    Explorer(&'a str),
}

impl fmt::Display for Record<'_> {
    /// The record's path in `config.toml`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Record::Endpoint { chain, endpoint } => write!(f, "chains.{chain}.rpcs.{endpoint}"),
            Record::Explorer(name) => write!(f, "explorers.{name}"),
        }
    }
}

impl Config {
    /// Parse `config.toml` text. Errors quote the source line; show them
    /// through the store, which redacts them.
    pub fn parse(text: &str) -> Result<Self, toml::de::Error> {
        toml::from_str(text)
    }

    /// An empty v2 config.
    pub(crate) fn empty() -> Self {
        Self {
            version: CONFIG_VERSION,
            ..Self::default()
        }
    }

    /// Every value that may hold `${NAME}` templates, with the record it
    /// belongs to, in file order: endpoint URLs and header values, then
    /// explorer API URLs and keys.
    pub(crate) fn templated_fields(&self) -> impl Iterator<Item = (Record<'_>, &str)> {
        let endpoints = self.chains.iter().flat_map(|(chain, c)| {
            c.rpcs.iter().flat_map(move |(ep, e)| {
                std::iter::once(e.url.as_str())
                    .chain(e.headers.values().map(String::as_str))
                    .map(move |value| {
                        (
                            Record::Endpoint {
                                chain,
                                endpoint: ep,
                            },
                            value,
                        )
                    })
            })
        });
        let explorers = self.explorers.iter().flat_map(|(name, e)| {
            std::iter::once(e.api.as_str())
                .chain(e.key.as_deref())
                .map(move |value| (Record::Explorer(name), value))
        });
        endpoints.chain(explorers)
    }

    /// The records that reference `${name}`, each once, in file order.
    pub fn var_uses(&self, name: &str) -> Vec<Record<'_>> {
        let mut out: Vec<Record<'_>> = Vec::new();
        for (record, value) in self.templated_fields() {
            if out.last() != Some(&record)
                && crate::template::references(value).is_ok_and(|r| r.contains(&name))
            {
                out.push(record);
            }
        }
        out
    }

    /// Chain `name`, or the error that it is not configured.
    pub fn chain(&self, name: &str) -> anyhow::Result<&Chain> {
        self.chains
            .get(name)
            .ok_or_else(|| not_found("chain", name))
    }

    /// Signer `name`, or the error that it is not configured.
    pub fn signer(&self, name: &str) -> anyhow::Result<&Signer> {
        self.signers
            .get(name)
            .ok_or_else(|| not_found("signer", name))
    }

    /// Explorer `name`, or the error that it is not configured.
    pub fn explorer(&self, name: &str) -> anyhow::Result<&Explorer> {
        self.explorers
            .get(name)
            .ok_or_else(|| not_found("explorer", name))
    }

    /// The signer that keeps the keyring entry of `signer` (named `name`)
    /// when `signer` goes: another one that reads it, if there is one.
    pub fn keyring_entry_kept_for(&self, name: &str, signer: &Signer) -> Option<&str> {
        if signer.backend != Backend::Keyring {
            return None;
        }
        let entry = signer.keyring_entry(name);
        self.signers
            .iter()
            .find(|(n, s)| {
                *n != name && s.backend == Backend::Keyring && s.keyring_entry(n) == entry
            })
            .map(|(n, _)| n.as_str())
    }

    /// The chain an ID names: never a fork that shares its parent's ID
    /// (so `1` is always the real chain, as for a live anvil fork).
    pub fn chain_by_id(&self, id: u64) -> Option<(&str, &Chain)> {
        self.chains
            .iter()
            .find(|(name, chain)| chain.id == id && !self.shares_parent_id(name))
            .map(|(name, chain)| (name.as_str(), chain))
    }

    /// Chain `name`'s parent ([`Chain::parent`]), when it has one that is
    /// configured.
    pub fn parent_of(&self, name: &str) -> Option<(&str, &Chain)> {
        let parent = self.chains.get(name)?.parent.as_deref()?;
        self.chains
            .get_key_value(parent)
            .map(|(name, chain)| (name.as_str(), chain))
    }

    /// The chain ID of the network `chain` is, or forks: its parent's when
    /// it has one (even under its own ID), else its own. What is known by
    /// ID about a network (its tokens, its native token, whether anvil can
    /// fork it) holds for its forks too.
    pub fn network_id(&self, chain: &Chain) -> u64 {
        chain
            .parent
            .as_deref()
            .and_then(|parent| self.chains.get(parent))
            .map_or(chain.id, |parent| parent.id)
    }

    /// Whether chain `name` is a fork running with its parent's chain ID:
    /// its signatures replay on the parent, an ID never names it, and a
    /// label scoped to it would apply on the parent too.
    pub fn shares_parent_id(&self, name: &str) -> bool {
        match (self.chains.get(name), self.parent_of(name)) {
            (Some(chain), Some((_, parent))) => chain.id == parent.id,
            _ => false,
        }
    }

    /// The forks of chain `name` (the chains naming it as their parent), in
    /// config order.
    pub fn forks_of(&self, name: &str) -> Vec<&str> {
        self.chains
            .iter()
            .filter(|(_, c)| c.parent.as_deref() == Some(name))
            .map(|(n, _)| n.as_str())
            .collect()
    }

    /// What to call chain `id` in output: its configured name, else its
    /// well-known short name, else `chain <id>`.
    pub fn chain_display(&self, id: u64) -> String {
        match self.chain_by_id(id) {
            Some((name, _)) => name.to_string(),
            None => crate::chains::known(id)
                .and_then(|c| c.short)
                .map_or_else(|| format!("chain {id}"), str::to_string),
        }
    }

    /// Where `address` is shown on chain `chain`'s explorer: the explorer's
    /// browser `url` (its built-in `${CHAIN_ID}` and `${CHAIN}` filled in;
    /// a browser URL holds no secrets) plus `/address/<address>`, when the
    /// chain has an explorer with one.
    pub fn address_url(&self, chain: &str, address: &str) -> Option<String> {
        let c = self.chains.get(chain)?;
        let base = self.explorers.get(c.explorer.as_deref()?)?.url.as_deref()?;
        let builtins = crate::secrets::Builtins {
            chain_id: Some(c.id),
            chain: Some(chain),
        };
        let base = crate::template::expand_known(base, |name| builtins.value(name));
        Some(format!("{}/address/{address}", base.trim_end_matches('/')))
    }

    /// Why chain `name` with ID `id` (a fork of `parent`, signing with
    /// `signer`) cannot be added, if it cannot: an invalid or taken name, a
    /// parent it can't have, a configured ID, or a missing signer.
    pub fn check_new_chain(
        &self,
        name: &str,
        id: u64,
        parent: Option<&str>,
        signer: Option<&str>,
    ) -> anyhow::Result<()> {
        crate::names::check_chain_name(name)?;
        if self.chains.contains_key(name) {
            anyhow::bail!("chain '{name}' already exists");
        }
        if let Some(parent) = parent {
            self.check_parent(name, parent)?;
        }
        self.check_chain_id(name, id, parent)?;
        match signer {
            Some(signer) => self.check_signer(signer),
            None => Ok(()),
        }
    }

    /// Why chain `name` (a fork of `parent`, if given) cannot have ID
    /// `id`, if it cannot: another chain already has that ID, and it is not
    /// `parent`. Only a fork may share its parent's ID.
    pub fn check_chain_id(&self, name: &str, id: u64, parent: Option<&str>) -> anyhow::Result<()> {
        match self.chain_by_id(id) {
            Some((existing, _)) if existing == name || Some(existing) == parent => Ok(()),
            Some((existing, chain)) if chain.is_fork() => {
                anyhow::bail!("chain ID {id} is already configured as '{existing}'")
            }
            Some((existing, _)) => anyhow::bail!(
                "chain ID {id} is already configured as '{existing}'; only a fork of it may share the ID (--parent {existing})"
            ),
            None => Ok(()),
        }
    }

    /// Why chain `name` cannot be a fork of `parent`, if it cannot: the
    /// parent is missing, is `name` itself, or is a fork too; or `name`
    /// has forks of its own (forks are one level deep).
    pub(crate) fn check_parent(&self, name: &str, parent: &str) -> anyhow::Result<()> {
        if parent == name {
            anyhow::bail!("chain '{name}' cannot be its own parent");
        }
        let forks = self.forks_of(name);
        if !forks.is_empty() {
            anyhow::bail!(
                "chain '{name}' is the parent of {}, so it cannot be a fork itself",
                forks.join(", ")
            );
        }
        let chain = self.chain(parent)?;
        if chain.parent.is_some() {
            anyhow::bail!("chain '{parent}' is a fork itself; name the chain it forks");
        }
        Ok(())
    }

    /// Why a chain cannot use signer `signer`, if it cannot: it is not
    /// configured.
    pub(crate) fn check_signer(&self, signer: &str) -> anyhow::Result<()> {
        if !self.signers.contains_key(signer) {
            anyhow::bail!("signer '{signer}' not found; add it with `chainz signer add {signer}`");
        }
        Ok(())
    }

    /// The explorers a chain can name: the configured ones, then the
    /// built-in [`Explorer::ETHERSCAN`] unless configured. Each comes with
    /// its configured record, `None` for the built-in.
    pub fn explorer_choices(&self) -> Vec<(&str, Option<&Explorer>)> {
        let mut choices: Vec<(&str, Option<&Explorer>)> = self
            .explorers
            .iter()
            .map(|(name, explorer)| (name.as_str(), Some(explorer)))
            .collect();
        if !self.explorers.contains_key(Explorer::ETHERSCAN) {
            choices.push((Explorer::ETHERSCAN, None));
        }
        choices
    }

    /// Why `name` cannot be a new signer, if it cannot: an invalid or
    /// reserved name, or one already taken.
    pub fn check_new_signer(&self, name: &str) -> anyhow::Result<()> {
        crate::names::check_signer_name(name)?;
        if self.signers.contains_key(name) {
            anyhow::bail!(
                "signer '{name}' already exists; remove it first with `chainz signer rm {name}`"
            );
        }
        Ok(())
    }

    /// Chain names that use signer `name`.
    pub fn chains_using_signer(&self, name: &str) -> Vec<&str> {
        self.chains
            .iter()
            .filter(|(_, c)| c.signer.as_deref() == Some(name))
            .map(|(n, _)| n.as_str())
            .collect()
    }
}

/// The one wording for a configured name that isn't there:
/// `chain 'x' not found`.
pub(crate) fn not_found(kind: &str, name: &str) -> anyhow::Error {
    anyhow::anyhow!("{kind} '{name}' not found")
}

/// Whether `aliases` hold `alias`, ignoring ASCII case.
pub(crate) fn has_alias(aliases: &[String], alias: &str) -> bool {
    aliases.iter().any(|a| a.eq_ignore_ascii_case(alias))
}

impl Chain {
    /// A chain with an ID and nothing else yet.
    pub fn new(id: u64) -> Self {
        Self {
            id,
            aliases: Vec::new(),
            parent: None,
            signer: None,
            explorer: None,
            rpc: String::new(),
            failover: Vec::new(),
            rpcs: IndexMap::new(),
        }
    }

    /// Whether it is a fork of another chain ([`Chain::parent`]). The
    /// public network's own things (Etherscan, chainlist's RPCs and its
    /// name there) are never a fork's, not even one sharing its ID.
    pub fn is_fork(&self) -> bool {
        self.parent.is_some()
    }

    /// Endpoint `name` of this chain (named `chain`), or the error that
    /// lists the endpoints it has.
    pub fn endpoint(&self, chain: &str, name: &str) -> anyhow::Result<&Endpoint> {
        self.rpcs
            .get(name)
            .ok_or_else(|| self.no_endpoint(chain, name))
    }

    /// The error for a missing endpoint `name` (this chain is `chain`).
    pub(crate) fn no_endpoint(&self, chain: &str, name: &str) -> anyhow::Error {
        anyhow::anyhow!(
            "chain '{chain}' has no endpoint '{name}' (endpoints: {})",
            self.rpcs
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>()
                .join(", ")
        )
    }

    /// What changed from `old` to `new` (one chain, before and after a
    /// write), one line per change. Empty when nothing did. The one way
    /// writes describe a chain change (`update`, `edit CHAIN`). Never shows
    /// a URL or header value.
    pub fn changes(old: &Chain, new: &Chain) -> Vec<String> {
        // Spelled out so that a new field has to be reported here.
        let Chain {
            id,
            aliases,
            parent,
            signer,
            explorer,
            rpc,
            failover,
            rpcs,
        } = new;
        let mut out = Vec::new();
        if old.id != *id {
            out.push(format!(
                "chain ID: {} → {id} (its endpoints were not re-checked)",
                old.id
            ));
        }
        for alias in old.aliases.iter().filter(|a| !has_alias(aliases, a)) {
            out.push(format!("alias removed: {alias}"));
        }
        for alias in aliases.iter().filter(|a| !old.matches_alias(a)) {
            out.push(format!("alias added: {alias}"));
        }
        for name in old.rpcs.keys().filter(|n| !rpcs.contains_key(*n)) {
            out.push(format!("removed endpoint '{name}'"));
        }
        for (name, endpoint) in rpcs {
            let Some(before) = old.rpcs.get(name) else {
                out.push(format!("added endpoint '{name}'"));
                continue;
            };
            if before.url != endpoint.url {
                out.push(format!("endpoint '{name}': URL changed"));
            }
            for header in before.headers.keys() {
                if !endpoint.headers.contains_key(header) {
                    out.push(format!("header {header} removed from {name}"));
                }
            }
            for (header, value) in &endpoint.headers {
                if before.headers.get(header) != Some(value) {
                    out.push(format!("header {header} set on {name}"));
                }
            }
        }
        let mut moved = |what: &str, old: Vec<&String>, new: Vec<&String>| {
            let text = |names: &[&String]| match names {
                [] => "none".to_string(),
                names => names
                    .iter()
                    .map(|n| n.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            };
            if old != new {
                out.push(format!("{what}: {} → {}", text(&old), text(&new)));
            }
        };
        fn one(value: &Option<String>) -> Vec<&String> {
            value.iter().collect()
        }
        moved("active endpoint", vec![&old.rpc], vec![rpc]);
        moved(
            "failover",
            old.failover.iter().collect(),
            failover.iter().collect(),
        );
        moved("signer", one(&old.signer), one(signer));
        moved("explorer", one(&old.explorer), one(explorer));
        moved("parent", one(&old.parent), one(parent));
        out
    }

    /// The active endpoint record, if the config is consistent.
    pub fn active(&self) -> Option<&Endpoint> {
        self.rpcs.get(&self.rpc)
    }

    /// Whether `query` equals one of this chain's aliases, ignoring ASCII
    /// case. The chain's own name (its key) is not checked.
    pub(crate) fn matches_alias(&self, query: &str) -> bool {
        has_alias(&self.aliases, query)
    }

    /// Why endpoint `endpoint` cannot be in the failover list of this chain
    /// (named `name`), if it cannot: it is not one of the chain's
    /// endpoints, it is a websocket (the gateway routes HTTP only), or it
    /// is the active endpoint.
    pub(crate) fn check_failover(&self, name: &str, endpoint: &str) -> anyhow::Result<()> {
        match self.rpcs.get(endpoint) {
            None => {
                anyhow::bail!("chain '{name}' failover endpoint '{endpoint}' is not in its rpcs")
            }
            Some(e) if e.is_websocket() => anyhow::bail!(
                "chain '{name}' failover endpoint '{endpoint}' is a websocket; the gateway routes HTTP only"
            ),
            Some(_) if *endpoint == self.rpc => {
                anyhow::bail!("chain '{name}' lists its active endpoint '{endpoint}' as failover")
            }
            Some(_) => Ok(()),
        }
    }

    /// The endpoint at `url`, if this chain has one
    /// ([`Endpoint::same_url`] with `vars`, `secrets.toml`'s `[vars]`).
    pub fn endpoint_at(&self, url: &str, vars: &crate::secrets::Vars) -> Option<&str> {
        self.rpcs
            .iter()
            .find(|(_, e)| Endpoint::same_url(&e.url, url, vars))
            .map(|(name, _)| name.as_str())
    }

    /// Check a new endpoint at `url` for this chain (`chain` is its name,
    /// for messages) and return its name: `name`, or the URL's
    /// [endpoint name](crate::names::endpoint_name_for_url) made unique
    /// among the chain's endpoints. The URL must pass
    /// [`Endpoint::check_url`] and be new to the chain (by
    /// [`endpoint_at`](Self::endpoint_at) with `vars`); a given name must
    /// be free.
    pub(crate) fn new_endpoint(
        &self,
        chain: &str,
        url: &str,
        name: Option<&str>,
        vars: &crate::secrets::Vars,
    ) -> anyhow::Result<String> {
        Endpoint::check_url(url)?;
        if let Some(existing) = self.endpoint_at(url, vars) {
            anyhow::bail!(
                "chain '{chain}' already has this URL as endpoint '{existing}'; activate it with `chainz update {chain} --rpc {existing}`"
            );
        }
        match name {
            Some(name) if self.rpcs.contains_key(name) => {
                anyhow::bail!("chain '{chain}' already has an endpoint named '{name}'")
            }
            Some(name) => Ok(name.to_string()),
            None => Ok(crate::names::unique_name(
                &crate::names::endpoint_name_for_url(url),
                |n| self.rpcs.contains_key(n),
            )),
        }
    }

    /// What `--rpc NAME|URL` means for this chain (named `name`): an
    /// endpoint it has, by name or by URL (compared with `vars`, [`Endpoint::same_url`]), or a
    /// URL that is new to it. An
    /// error when it is neither an endpoint nor a URL [`Endpoint::check_url`]
    /// accepts. The one owner of that rule: `update --rpc` (which adds
    /// a new URL) and `exec --rpc` and `fork --rpc` (which use it for one
    /// run) all go by it.
    pub fn rpc_choice(
        &self,
        name: &str,
        rpc: &str,
        vars: &crate::secrets::Vars,
    ) -> anyhow::Result<RpcChoice> {
        if self.rpcs.contains_key(rpc) {
            return Ok(RpcChoice::Existing(rpc.to_string()));
        }
        if let Some(existing) = self.endpoint_at(rpc, vars) {
            return Ok(RpcChoice::Existing(existing.to_string()));
        }
        if !rpc.contains("://") {
            return Err(self.no_endpoint(name, rpc));
        }
        let ep_name = self.new_endpoint(name, rpc, None, vars)?;
        Ok(RpcChoice::New(ep_name, Endpoint::new(rpc)))
    }
}

/// What `--rpc` means for a chain ([`Chain::rpc_choice`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RpcChoice {
    /// An endpoint the chain has, named by its name or its URL
    /// ([`Endpoint::same_url`]): that endpoint's name.
    Existing(String),
    /// A URL new to the chain: the name it would get, and the endpoint (with
    /// the edit's headers, for `ChainEdit::rpc_choice`).
    New(String, Endpoint),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Chains `(name, id, parent)` on one endpoint each.
    fn config_of(chains: &[(&str, u64, Option<&str>)]) -> Config {
        let mut toml = String::from("version = 2\n");
        for (name, id, parent) in chains {
            toml.push_str(&format!("[chains.{name}]\nid = {id}\nrpc = \"a\"\n"));
            if let Some(parent) = parent {
                toml.push_str(&format!("parent = \"{parent}\"\n"));
            }
            toml.push_str(&format!(
                "[chains.{name}.rpcs]\na = \"https://a.example\"\n"
            ));
        }
        toml::from_str(&toml).unwrap()
    }

    /// Only a fork may share an ID, and only its parent's; an ID never
    /// names a fork that shares it, wherever the fork is listed.
    #[test]
    fn forks_may_share_their_parents_id() {
        let config = config_of(&[
            ("vnet", 1, Some("eth")),
            ("eth", 1, None),
            ("own", 7, Some("eth")),
        ]);
        assert!(crate::validate::validate(&config, None).is_ok());
        assert_eq!(config.chain_by_id(1).unwrap().0, "eth");
        assert_eq!(config.chain_by_id(7).unwrap().0, "own");
        assert!(config.shares_parent_id("vnet"));
        assert!(!config.shares_parent_id("own"));
        assert_eq!(config.forks_of("eth"), ["vnet", "own"]);

        let twins = config_of(&[("eth", 1, None), ("vnet", 1, None)]);
        let err = crate::validate::validate(&twins, None).unwrap_err();
        assert!(err.to_string().contains("--parent eth"), "{err}");
        // A fork may not take another chain's ID.
        let other = config_of(&[
            ("eth", 1, None),
            ("op", 10, None),
            ("vnet", 10, Some("eth")),
        ]);
        assert!(crate::validate::validate(&other, None).is_err());
        // Nor be its own parent, or a fork's fork.
        let own = config_of(&[("eth", 1, Some("eth"))]);
        assert!(crate::validate::validate(&own, None).is_err());
        let nested = config_of(&[("eth", 1, None), ("a", 2, Some("eth")), ("b", 3, Some("a"))]);
        assert!(crate::validate::validate(&nested, None).is_err());
    }

    #[test]
    fn new_urls_skip_repeats_and_what_the_chain_has() {
        let chain = Chain {
            id: 1,
            aliases: Vec::new(),
            parent: None,
            signer: None,
            explorer: None,
            rpc: "a".into(),
            failover: Vec::new(),
            rpcs: [("a".to_string(), Endpoint::new("https://a.example"))].into(),
        };
        let vars = crate::secrets::Vars::new();
        let listed = [
            "https://b.example",
            "https://a.example/",
            "https://b.example/",
            "https://c.example",
        ];
        assert_eq!(
            Endpoint::new_urls(listed, Some(&chain), &vars),
            ["https://b.example", "https://c.example"]
        );
        assert_eq!(Endpoint::new_urls(listed, None, &vars).len(), 3);
    }

    #[test]
    fn addresses_link_to_an_explorer_that_has_a_browser_url() {
        let config = Config::parse(
            "version = 2
[explorers.scan]
api = \"https://api.example/api\"
url = \"https://${CHAIN}.example/${CHAIN_ID}/\"
[explorers.bare]
api = \"https://api.example/api\"
[chains.base]
id = 8453
explorer = \"scan\"
rpc = \"a\"
rpcs.a = \"https://a.example\"
[chains.eth]
id = 1
explorer = \"bare\"
rpc = \"a\"
rpcs.a = \"https://a.example\"
",
        )
        .unwrap();
        assert_eq!(
            config.address_url("base", "0xabc").unwrap(),
            "https://base.example/8453/address/0xabc"
        );
        assert_eq!(config.address_url("eth", "0xabc"), None);
        assert_eq!(config.address_url("*", "0xabc"), None);
    }

    const SAMPLE: &str = r#"
version = 2
default = "eth"

[explorers.etherscan]
api = "https://api.etherscan.io/v2/api?chainid=${CHAIN_ID}"
key = "literal-explorer-secret"

[chains.eth]
id = 1
aliases = ["ethereum", "mainnet"]
signer = "default"
explorer = "etherscan"
rpc = "infura"
failover = ["llama"]
[chains.eth.rpcs]
infura = "https://mainnet.infura.io/v3/path-secret"
uni-gw = { url = "https://gw.example.org/rpc/1", headers = { x-secret = "header-secret" } }
llama = "https://eth.llamarpc.com"

[chains.base]
id = 8453
rpc = "infura"
rpcs.infura = "https://base-mainnet.infura.io/v3/${INFURA_KEY}"

[signers.default]
backend = "keyring"
address = "0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf"

[addresses.my-safe]
"*" = "0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf"
"#;

    #[test]
    fn parses_the_design_example() {
        let config: Config = Config::parse(SAMPLE).unwrap();
        assert_eq!(config.version, 2);
        let eth = &config.chains["eth"];
        assert_eq!(eth.rpcs.len(), 3);
        assert_eq!(eth.rpcs["uni-gw"].headers["x-secret"], "header-secret");
        assert_eq!(config.chains["base"].rpcs["infura"].headers.len(), 0);
        assert_eq!(config.signers["default"].backend, Backend::Keyring);
        assert!(config.explorers["etherscan"].is_etherscan());
        assert_eq!(config.chains.keys().collect::<Vec<_>>(), ["eth", "base"]);
    }

    #[test]
    fn debug_never_shows_secrets() {
        let config: Config = Config::parse(SAMPLE).unwrap();
        let debug = format!("{config:?}");
        for secret in ["literal-explorer-secret", "path-secret", "header-secret"] {
            assert!(!debug.contains(secret), "{debug}");
        }
        assert!(debug.contains("x-secret"));
    }

    #[test]
    fn the_ui_table_is_optional_and_strict() {
        assert!(!Config::parse("version = 2\n").unwrap().ui.banner);
        let on = Config::parse("version = 2\n[ui]\nbanner = true\n").unwrap();
        assert!(on.ui.banner);
        let err = Config::parse("version = 2\n[ui]\nbaner = true\n").unwrap_err();
        assert!(err.to_string().contains("baner"), "{err}");
    }

    #[test]
    fn unknown_chain_fields_are_rejected() {
        let err = Config::parse("version = 2\n[chains.eth]\nid = 1\nrcp = \"x\"\nrpc = \"x\"\n")
            .unwrap_err();
        assert!(err.to_string().contains("rcp"), "{err}");
    }

    #[test]
    fn signer_fields_table_matches_the_serde_record() {
        let all = Signer {
            service: Some("s".into()),
            username: Some("u".into()),
            path: Some("p".into()),
            vault: Some("v".into()),
            item: Some("i".into()),
            ..Signer::new(Backend::Keyring, None)
        };
        let value = serde_json::to_value(&all).unwrap();
        let keys: Vec<&str> = value
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let mut want: Vec<&str> = SIGNER_FIELDS.iter().map(|f| f.name).collect();
        want.push("backend");
        let mut keys = keys;
        keys.sort_unstable();
        want.sort_unstable();
        assert_eq!(keys, want);
        for field in &SIGNER_FIELDS {
            assert!((field.get)(&all).is_some(), "{}", field.name);
        }
    }

    #[test]
    fn chain_changes_name_each_field() {
        let config = Config::parse(
            "version = 2\n[chains.a]\nid = 1\naliases = [\"x\"]\nrpc = \"p\"\nfailover = [\"q\"]\n[chains.a.rpcs]\np = \"https://p.example\"\nq = { url = \"https://q.example\", headers = { h = \"1\" } }\n\n[chains.b]\nid = 2\naliases = [\"y\"]\nsigner = \"s\"\nexplorer = \"e\"\nparent = \"a\"\nrpc = \"q\"\n[chains.b.rpcs]\nq = { url = \"https://q2.example\", headers = { h = \"2\", k = \"3\" } }\nr = \"https://r.example\"\n",
        )
        .unwrap();
        let changes = Chain::changes(&config.chains["a"], &config.chains["b"]);
        assert_eq!(
            changes,
            [
                "chain ID: 1 → 2 (its endpoints were not re-checked)",
                "alias removed: x",
                "alias added: y",
                "removed endpoint 'p'",
                "endpoint 'q': URL changed",
                "header h set on q",
                "header k set on q",
                "added endpoint 'r'",
                "active endpoint: p → q",
                "failover: q → none",
                "signer: none → s",
                "explorer: none → e",
                "parent: none → a",
            ]
        );
        assert!(Chain::changes(&config.chains["a"], &config.chains["a"]).is_empty());
    }

    #[test]
    fn chains_display_by_name_else_short_name_else_id() {
        let config = Config::parse(SAMPLE).unwrap();
        assert_eq!(config.chain_display(8453), "base");
        assert_eq!(config.chain_display(10), "op");
        assert_eq!(config.chain_display(424242), "chain 424242");
    }
}
