//! The exec contract: the context handed to a tool (one chain, one
//! endpoint, optionally one signer and explorer), its environment table,
//! and `@token` expansion of arguments.
//!
//! The variables exported, and what each holds, are
//! [`crate::contract`]'s; users read them in the README and `exec --help`.
//! A variable is exported only when its value exists; every other contract
//! variable is removed from the child's environment, so a value never
//! leaks in from an enclosing `exec` subshell.

use crate::address::Address;
use crate::contract::{
    CHAIN_ID, CHAIN_NAME, CHAINZ_CHAIN, CONTRACT_VARS, ETH_FROM, ETH_KEYSTORE, ETH_RPC_HEADERS,
    ETH_RPC_URL, ETHERSCAN_API_KEY, RAW_PRIVATE_KEY, VERIFIER_API_KEY, VERIFIER_URL,
    WALLET_ADDRESS,
};
use crate::grammar::{self, Piece};
use crate::labels::{LabelError, LabelIndex};
use crate::model::{Backend, Chain, Config, Signer};
use crate::names::{self, ContextToken, Token};
use crate::redact;
use crate::resolve::{self, ChainRef};
use crate::route::{Route, RouteOpts};
use crate::runtime::{ForkRecord, Runtime};
use crate::signer::{KeyBackend, Prompter};
use crate::store::Chainz;
use anyhow::{Context as _, Result, anyhow, bail};
use std::cell::{OnceCell, RefCell};
use std::collections::HashMap;
use std::fmt;
use std::path::PathBuf;
use std::rc::Rc;
use zeroize::Zeroizing;

/// Per-invocation options.
#[derive(Debug, Clone, Default)]
pub struct ExecOptions {
    /// `--signer`: override the chain's signer.
    pub signer: Option<String>,
    /// `--rpc NAME|URL`: use this endpoint instead of the active one, or a
    /// URL for this run only ([`RouteOpts::endpoint`]).
    pub rpc: Option<String>,
    /// `--direct`: bypass a running gateway.
    pub direct: bool,
    /// `--expose-key`: export the signer's key as `RAW_PRIVATE_KEY`
    /// (refused on a fork; the key is read by [`Context::prepare`]).
    pub expose_key: bool,
}

/// The signer for a context.
#[derive(Debug, Clone)]
struct SignerContext {
    name: String,
    record: Signer,
    /// The keystore file, `~` expanded (keystore backend).
    keystore: Option<PathBuf>,
}

/// The explorer for a context.
#[derive(Clone)]
struct ExplorerContext {
    name: String,
    /// API URL, expanded.
    api: String,
    /// API key, expanded.
    key: Option<String>,
    /// Why the configured key could not be expanded (an unset variable,
    /// say). The key is then not exported, and only `@explorer_key` fails.
    key_error: Option<String>,
    /// Etherscan family (forge handles it natively).
    etherscan: bool,
}

impl fmt::Debug for ExplorerContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExplorerContext")
            .field("name", &self.name)
            .field("api", &redact::url(&self.api))
            .field("key", &self.key.as_ref().map(|_| redact::REDACTED))
            .field("key_error", &self.key_error)
            .field("etherscan", &self.etherscan)
            .finish()
    }
}

/// What a chain reference is, worked out once: where an exec context and a
/// `:chain` qualifier both start.
#[derive(Debug, Clone)]
struct ChainFacts {
    /// `CHAINZ_CHAIN`: short name, or fork name.
    name: String,
    /// The configured chain's name (a fork's parent).
    configured: String,
    /// The chain ID it runs as ([`ChainRef::chain_id`]).
    chain_id: u64,
    /// The chain ID `@label`s resolve on: the configured chain's, also for
    /// a fork (see [`ChainRef::label_chain`]).
    labels_on: u64,
    /// For a configured fork ([`Chain::parent`]) with its own ID: the
    /// parent's ID, where `@label`s not found on `labels_on` resolve.
    labels_fallback: Option<u64>,
    /// A configured fork running with its parent's ID: its signatures
    /// replay on the parent, as a live fork's do.
    replays_on: Option<String>,
    /// The fork, when the chain is a live fork.
    fork: Option<ForkRecord>,
}

impl ChainFacts {
    /// Whether a signature made here is valid on another chain: a live
    /// fork, or a configured fork sharing its parent's ID. Every signing
    /// path (`--expose-key`, `ETH_KEYSTORE`) goes by it.
    fn signatures_replay(&self) -> bool {
        self.fork.is_some() || self.replays_on.is_some()
    }

    fn of<'c>(config: &'c Config, target: &ChainRef) -> Result<(Self, &'c Chain)> {
        let (configured, chain) = target.configured(config)?;
        let parent = config.parent_of(configured);
        let facts = ChainFacts {
            name: target.name().to_string(),
            configured: configured.to_string(),
            chain_id: target.chain_id(chain),
            labels_on: chain.id,
            labels_fallback: parent.map(|(_, p)| p.id).filter(|&id| id != chain.id),
            replays_on: parent
                .filter(|_| config.shares_parent_id(configured))
                .map(|(name, _)| name.to_string()),
            fork: match target {
                ChainRef::Fork(fork) => Some(fork.clone()),
                ChainRef::Configured(_) => None,
            },
        };
        Ok((facts, chain))
    }

    /// Its explorer: the configured chain's, never a fork's (a fork's
    /// contracts aren't on it).
    fn explorer(&self, chainz: &Chainz, chain: &Chain) -> Result<Option<ExplorerContext>> {
        match self.fork {
            Some(_) => Ok(None),
            None => explorer_context(chainz, &self.configured, chain),
        }
    }

    /// Its RPC: a fork's anvil, the gateway, or the endpoint expanded. A
    /// fork's route names no endpoint.
    fn rpc(&self, chainz: &Chainz, runtime: &Runtime, opts: &ExecOptions) -> Result<Route> {
        if let Some(fork) = &self.fork {
            if opts.rpc.is_some() {
                bail!("--rpc does not apply to a fork; it always uses its local anvil");
            }
            return Ok(Route::fork(fork));
        }
        chainz.route(
            &self.configured,
            &RouteOpts {
                endpoint: opts.rpc.clone(),
                direct: opts.direct,
            },
            runtime,
        )
    }
}

/// Everything `exec` hands a tool.
#[derive(Debug, Clone)]
pub struct Context {
    facts: ChainFacts,
    /// Where the RPC requests go (a fork's anvil, the gateway or the
    /// endpoint).
    rpc: Route,
    signer: Option<SignerContext>,
    explorer: Option<ExplorerContext>,
    /// `--expose-key` was asked for (and allowed: not a fork, a signer).
    expose_key: bool,
    /// `--direct`: other chains' `@rpc:x` bypass the gateway too.
    direct: bool,
    /// The unlocked key, once [`Context::prepare`] ran.
    key: Option<Zeroizing<String>>,
}

/// How `--explain` shows a variable's value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shown {
    /// As is.
    Plain,
    /// A URL, redacted.
    Url,
    /// `name: value` pairs, names only.
    Headers,
    /// Not at all.
    Secret,
}

/// One exported variable. It carries its own secrecy: how `--explain`
/// shows it is decided where the value is produced.
#[derive(Clone)]
pub struct EnvVar {
    name: &'static str,
    value: String,
    shown: Shown,
}

impl fmt::Debug for EnvVar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}={}", self.name, self.display())
    }
}

impl EnvVar {
    pub fn name(&self) -> &'static str {
        self.name
    }

    /// The value the tool receives.
    pub fn value(&self) -> &str {
        &self.value
    }

    /// The value as `--explain` prints it.
    pub fn display(&self) -> String {
        match self.shown {
            Shown::Plain => self.value.clone(),
            Shown::Url => redact::url(&self.value),
            Shown::Headers => crate::contract::headers::redacted(&self.value),
            Shown::Secret => redact::REDACTED.to_string(),
        }
    }
}

/// A context's environment, computed once: what to set, which contract
/// variables to remove, and warnings for the user.
#[derive(Debug)]
pub struct Exports {
    /// Variables to set, in contract order.
    pub set: Vec<EnvVar>,
    /// Contract variables this context does not set: removed from the
    /// child's environment so no value leaks in from an enclosing context.
    pub unset: Vec<&'static str>,
    /// Things the user should know (a key that is not exported, say).
    pub warnings: Vec<String>,
}

impl Exports {
    /// What `chainz env` unsets in the user's own shell: [`Self::unset`]
    /// but `RAW_PRIVATE_KEY`, since a key the user exported there is
    /// theirs. A child `exec` starts never inherits one.
    pub fn shell_unset(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.unset
            .iter()
            .copied()
            .filter(|name| *name != RAW_PRIVATE_KEY)
    }

    /// Remove every contract variable from `command`, then set these.
    fn apply(&self, command: &mut std::process::Command) {
        for name in CONTRACT_VARS {
            command.env_remove(name);
        }
        for var in &self.set {
            command.env(var.name, &var.value);
        }
    }
}

/// Arguments with their `@tokens` expanded, and the deprecation warnings
/// the expansion gave (each once).
#[derive(Debug)]
pub struct Expanded {
    /// Each argument's value and its safe-to-print form.
    pub argv: Vec<ExpandedArg>,
    /// Deprecated tokens used, each once, in the order first seen.
    pub warnings: Vec<String>,
}

/// What `--explain` reports about a context, all safe to print.
#[derive(Debug, Clone, Copy)]
pub struct Explain<'a> {
    /// The chain (or fork) name.
    pub chain: &'a str,
    pub chain_id: u64,
    /// For a fork: its parent chain and anvil port.
    pub fork: Option<(&'a str, u16)>,
    /// The endpoint name, when a configured endpoint is used.
    pub endpoint: Option<&'a str>,
    /// The RPC URL, redacted.
    pub rpc: &'a str,
    /// Whether the RPC goes through the gateway.
    pub via_gateway: bool,
    /// The signer: name, cached address, backend.
    pub signer: Option<(&'a str, Option<Address>, Backend)>,
    pub explorer: Option<&'a str>,
}

/// Build the context for a resolved chain reference.
pub fn build(
    chainz: &Chainz,
    runtime: &Runtime,
    target: &ChainRef,
    opts: &ExecOptions,
) -> Result<Context> {
    let (facts, chain) = ChainFacts::of(chainz.config(), target)?;
    let rpc = facts.rpc(chainz, runtime, opts)?;
    let signer = signer_context(
        chainz.config(),
        opts.signer.as_deref().or(chain.signer.as_deref()),
    )?;
    let explorer = facts.explorer(chainz, chain)?;
    if opts.expose_key {
        if facts.fork.is_some() {
            bail!(
                "--expose-key is refused on a fork: a fork shares the real chain ID, so its signatures replay on the real chain. Use `cast send --unlocked` (anvil impersonates ETH_FROM)"
            );
        }
        if let Some(parent) = &facts.replays_on {
            bail!(
                "--expose-key is refused on '{}': it shares chain ID {} with '{parent}', so its signatures replay there. Send with `cast send --unlocked` if the node impersonates ETH_FROM, or give the fork its own chain ID",
                facts.name,
                facts.chain_id
            );
        }
        if signer.is_none() {
            bail!(no_signer(&facts.name));
        }
    }
    Ok(Context {
        facts,
        rpc,
        signer,
        explorer,
        expose_key: opts.expose_key,
        direct: opts.direct,
        key: None,
    })
}

/// The error for a chain without a signer, saying how to attach one.
fn no_signer(chain: &str) -> String {
    format!(
        "chain '{chain}' has no signer: pass --signer NAME, or attach one with `chainz update {chain} --signer NAME`"
    )
}

/// The signer named `name`, if any.
fn signer_context(config: &Config, name: Option<&str>) -> Result<Option<SignerContext>> {
    let Some(name) = name else { return Ok(None) };
    let signer = config.signer(name)?;
    Ok(Some(SignerContext {
        keystore: (signer.backend == Backend::Keystore)
            .then(|| signer.path.as_deref().map(crate::paths::expand_tilde))
            .flatten(),
        name: name.to_string(),
        record: signer.clone(),
    }))
}

/// The chain's explorer, if it names one. A key that does not expand is
/// recorded in [`ExplorerContext::key_error`] rather than failing the
/// whole context: most commands never use it.
fn explorer_context(
    chainz: &Chainz,
    chain_name: &str,
    chain: &Chain,
) -> Result<Option<ExplorerContext>> {
    let Some(name) = &chain.explorer else {
        return Ok(None);
    };
    let explorer = chainz.config().explorer(name)?;
    let vars = chainz.vars_for(chain_name, chain.id);
    let api = vars
        .expand(&explorer.api)
        .with_context(|| format!("explorer '{name}' api"))?
        .into_owned();
    let (key, key_error) = match explorer.key.as_deref().map(|k| vars.expand(k)) {
        None => (None, None),
        Some(Ok(key)) => (Some(key.into_owned()), None),
        Some(Err(e)) => (None, Some(format!("explorer '{name}' key: {e:#}"))),
    };
    Ok(Some(ExplorerContext {
        name: name.clone(),
        api,
        key,
        key_error,
        etherscan: explorer.is_etherscan(),
    }))
}

impl Context {
    /// `CHAINZ_CHAIN`: the chain's short name, or the fork's name.
    pub fn chain(&self) -> &str {
        &self.facts.name
    }

    pub fn chain_id(&self) -> u64 {
        self.facts.chain_id
    }

    /// What `--explain` reports.
    pub fn explain(&self) -> Explain<'_> {
        Explain {
            chain: &self.facts.name,
            chain_id: self.facts.chain_id,
            fork: self
                .facts
                .fork
                .as_ref()
                .map(|f| (f.parent.as_str(), f.port)),
            endpoint: self
                .facts
                .fork
                .is_none()
                .then_some(self.rpc.endpoint.as_str()),
            rpc: &self.rpc.display,
            via_gateway: self.rpc.via_gateway,
            signer: self
                .signer
                .as_ref()
                .map(|s| (s.name.as_str(), s.record.address, s.record.backend)),
            explorer: self.explorer.as_ref().map(|e| e.name.as_str()),
        }
    }

    /// `args` with every `@token` expanded for this context.
    pub fn expand(&self, chainz: &Chainz, runtime: &Runtime, args: &[String]) -> Result<Expanded> {
        let expander = Expander::new(chainz, runtime, self);
        let argv = expander.expand_args(args)?;
        Ok(Expanded {
            argv,
            warnings: expander.warnings(),
        })
    }

    /// Ready `command` to run in this context: with `--expose-key` the
    /// signer's key is read first (keyring, password prompt or `op read`),
    /// then every contract variable is removed from its environment and
    /// this context's are set. Returns the exports' warnings.
    pub fn prepare(
        &mut self,
        chainz: &Chainz,
        keys: &dyn KeyBackend,
        prompter: &dyn Prompter,
        command: &mut std::process::Command,
    ) -> Result<Vec<String>> {
        if self.expose_key && self.key.is_none() {
            let Some(signer) = &self.signer else {
                bail!(no_signer(&self.facts.name));
            };
            self.key = Some(crate::signer::unlock(
                keys,
                prompter,
                &signer.name,
                &signer.record,
                chainz.secrets()?,
            )?);
        }
        let exports = self.exports()?;
        exports.apply(command);
        Ok(exports.warnings)
    }

    /// The environment for this context. With `--expose-key` before
    /// [`prepare`](Self::prepare), `RAW_PRIVATE_KEY` is listed for
    /// `--explain` with no value.
    pub fn exports(&self) -> Result<Exports> {
        let mut set = Vec::with_capacity(12);
        let mut warnings = Vec::new();
        let mut push = |name, value: String, shown| set.push(EnvVar { name, value, shown });
        push(ETH_RPC_URL, self.rpc.url.clone(), Shown::Url);
        if !self.rpc.via_gateway && !self.rpc.headers.is_empty() {
            let encoded = crate::contract::headers::encode(&self.rpc.headers)?;
            push(ETH_RPC_HEADERS, encoded, Shown::Headers);
        }
        push(CHAIN_ID, self.facts.chain_id.to_string(), Shown::Plain);
        push(CHAINZ_CHAIN, self.facts.name.clone(), Shown::Plain);
        push(CHAIN_NAME, self.facts.name.clone(), Shown::Plain);
        if let Some(explorer) = &self.explorer {
            if let Some(error) = &explorer.key_error {
                warnings.push(format!("not exporting the explorer key: {error}"));
            }
            if let Some(key) = &explorer.key {
                push(ETHERSCAN_API_KEY, key.clone(), Shown::Secret);
            }
            if !explorer.etherscan {
                // The API URL may carry a key (`?apikey=`).
                push(VERIFIER_URL, explorer.api.clone(), Shown::Url);
                if let Some(key) = &explorer.key {
                    push(VERIFIER_API_KEY, key.clone(), Shown::Secret);
                }
            }
        }
        if let Some(signer) = &self.signer {
            if let Some(address) = signer.record.address {
                push(ETH_FROM, address.to_string(), Shown::Plain);
                push(WALLET_ADDRESS, address.to_string(), Shown::Plain);
            }
            if !self.facts.signatures_replay()
                && let Some(path) = &signer.keystore
            {
                push(ETH_KEYSTORE, path.display().to_string(), Shown::Plain);
            }
        }
        if self.expose_key {
            let value = self.key.as_ref().map(|k| k.to_string()).unwrap_or_default();
            push(RAW_PRIVATE_KEY, value, Shown::Secret);
        }
        let unset = CONTRACT_VARS
            .iter()
            .copied()
            .filter(|name| !set.iter().any(|v| v.name == *name))
            .collect();
        Ok(Exports {
            set,
            unset,
            warnings,
        })
    }
}

/// An expanded argument (or one token's value).
#[derive(Clone)]
pub struct ExpandedArg {
    /// What the tool receives.
    pub value: String,
    /// Safe-to-print form (`--explain`).
    pub display: String,
}

impl fmt::Debug for ExpandedArg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display)
    }
}

impl ExpandedArg {
    /// A value that is safe to print as is.
    fn public(value: String) -> Self {
        Self {
            display: value.clone(),
            value,
        }
    }
}

/// Expands `@tokens` in argv for one context. Label and other-chain
/// lookups are built lazily, only when a token needs them.
struct Expander<'a> {
    chainz: &'a Chainz,
    runtime: &'a Runtime,
    ctx: &'a Context,
    labels: OnceCell<LabelIndex>,
    others: RefCell<HashMap<String, Rc<Other>>>,
    warnings: RefCell<Vec<String>>,
}

/// Another chain, named by a `:chain` qualifier. Only what its tokens need
/// is built: ID, name and signer up front; the RPC and explorer on first
/// use by `@rpc:x`, `@explorer:x` or `@explorer_key:x`, so `@myrouter:x`
/// never expands (or fails on) that chain's endpoint secrets.
struct Other {
    facts: ChainFacts,
    signer: Option<SignerContext>,
    rpc: OnceCell<Route>,
    explorer: OnceCell<Option<ExplorerContext>>,
}

/// What a token resolves against.
#[derive(Clone, Copy)]
enum Scope<'s> {
    /// The exec context itself.
    Own(&'s Context),
    /// A qualified chain.
    Other(&'s Other),
}

impl<'s> Scope<'s> {
    fn facts(self) -> &'s ChainFacts {
        match self {
            Scope::Own(ctx) => &ctx.facts,
            Scope::Other(other) => &other.facts,
        }
    }

    fn chain(self) -> &'s str {
        &self.facts().name
    }

    fn chain_id(self) -> u64 {
        self.facts().chain_id
    }

    fn labels_on(self) -> u64 {
        self.facts().labels_on
    }

    fn labels_fallback(self) -> Option<u64> {
        self.facts().labels_fallback
    }

    fn signer(self) -> Option<&'s SignerContext> {
        match self {
            Scope::Own(ctx) => ctx.signer.as_ref(),
            Scope::Other(other) => other.signer.as_ref(),
        }
    }
}

impl<'a> Expander<'a> {
    fn new(chainz: &'a Chainz, runtime: &'a Runtime, ctx: &'a Context) -> Self {
        Self {
            chainz,
            runtime,
            ctx,
            labels: OnceCell::new(),
            others: RefCell::new(HashMap::new()),
            warnings: RefCell::new(Vec::new()),
        }
    }

    fn warnings(&self) -> Vec<String> {
        self.warnings.borrow().clone()
    }

    fn warn(&self, warning: String) {
        let mut warnings = self.warnings.borrow_mut();
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }

    fn expand_args(&self, args: &[String]) -> Result<Vec<ExpandedArg>> {
        args.iter().map(|arg| self.expand_arg(arg)).collect()
    }

    /// Expand one argument.
    fn expand_arg(&self, arg: &str) -> Result<ExpandedArg> {
        if !arg.contains('@') {
            return Ok(ExpandedArg::public(arg.to_string()));
        }
        let pieces = grammar::tokenize(arg);
        let whole = grammar::sole_token(&pieces, arg).is_some();
        let mut value = String::with_capacity(arg.len());
        let mut display = String::with_capacity(arg.len());
        for piece in &pieces {
            match piece {
                Piece::Text(text) => {
                    value.push_str(text);
                    display.push_str(text);
                }
                Piece::Token(token) => match self.token(&token.name, token.chain)? {
                    Some(v) => {
                        value.push_str(&v.value);
                        display.push_str(&v.display);
                    }
                    None if whole => {
                        let suggestion = names::suggest(&token.name, self.known_names())
                            .map(|s| format!(" (did you mean @{s}?)"))
                            .unwrap_or_default();
                        bail!(
                            "unknown token {}{suggestion}; write @@ for a literal @",
                            token.raw
                        );
                    }
                    None => {
                        value.push_str(token.raw);
                        display.push_str(token.raw);
                    }
                },
            }
        }
        Ok(ExpandedArg { value, display })
    }

    fn known_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = names::context_tokens().collect();
        names.extend(self.labels().names());
        names
    }

    fn labels(&self) -> &LabelIndex {
        self.labels
            .get_or_init(|| LabelIndex::new(self.chainz.config()))
    }

    /// Resolve `name` (on the qualified chain if given): a context token,
    /// else a label (signers included). `Ok(None)` means unknown name;
    /// errors are known names that cannot be produced.
    fn token(&self, name: &str, chain: Option<&str>) -> Result<Option<ExpandedArg>> {
        let context = match names::token(name) {
            Some(Token::Removed(hint)) => bail!("@{name} was removed in v2: {hint}"),
            Some(Token::Deprecated(token)) => {
                self.warn(format!("@{name} is deprecated; use @{}", token.name()));
                Some(token)
            }
            Some(Token::Context(token)) => Some(token),
            None if self.labels().contains(name) => None,
            None => return Ok(None),
        };
        let other;
        let scope = match chain {
            None => Scope::Own(self.ctx),
            Some(chain) => {
                other = self.other(chain)?;
                Scope::Other(&other)
            }
        };
        match context {
            Some(token) => self.context_value(scope, token),
            None => self.label_value(scope, name),
        }
        .map(Some)
    }

    /// The light context of the chain `query` names, built once.
    fn other(&self, query: &str) -> Result<Rc<Other>> {
        let target = resolve::resolve(self.chainz.config(), Some(self.runtime), query)
            .with_context(|| format!("in qualifier ':{query}'"))?;
        let key = target.name().to_string();
        if let Some(other) = self.others.borrow().get(&key) {
            return Ok(Rc::clone(other));
        }
        let config = self.chainz.config();
        let (facts, chain) = ChainFacts::of(config, &target)?;
        let other = Rc::new(Other {
            facts,
            signer: signer_context(config, chain.signer.as_deref())?,
            rpc: OnceCell::new(),
            explorer: OnceCell::new(),
        });
        self.others.borrow_mut().insert(key, Rc::clone(&other));
        Ok(other)
    }

    fn rpc_of<'s>(&self, scope: Scope<'s>) -> Result<&'s Route> {
        let other = match scope {
            Scope::Own(ctx) => return Ok(&ctx.rpc),
            Scope::Other(other) => other,
        };
        if other.rpc.get().is_none() {
            let opts = ExecOptions {
                direct: self.ctx.direct,
                ..ExecOptions::default()
            };
            let _ = other
                .rpc
                .set(other.facts.rpc(self.chainz, self.runtime, &opts)?);
        }
        Ok(other.rpc.get().expect("set above"))
    }

    fn explorer_of<'s>(&self, scope: Scope<'s>) -> Result<Option<&'s ExplorerContext>> {
        let other = match scope {
            Scope::Own(ctx) => return Ok(ctx.explorer.as_ref()),
            Scope::Other(other) => other,
        };
        if other.explorer.get().is_none() {
            let chain = self.chainz.config().chain(&other.facts.configured)?;
            let _ = other
                .explorer
                .set(other.facts.explorer(self.chainz, chain)?);
        }
        Ok(other.explorer.get().expect("set above").as_ref())
    }

    fn context_value(&self, scope: Scope<'_>, token: ContextToken) -> Result<ExpandedArg> {
        let chain = scope.chain();
        Ok(match token {
            ContextToken::Rpc => {
                let rpc = self.rpc_of(scope)?;
                ExpandedArg {
                    value: rpc.url.clone(),
                    display: rpc.display.clone(),
                }
            }
            ContextToken::ChainId => ExpandedArg::public(scope.chain_id().to_string()),
            ContextToken::Chain => ExpandedArg::public(chain.to_string()),
            ContextToken::Wallet => {
                let signer = scope.signer().ok_or_else(|| anyhow!(no_signer(chain)))?;
                let address = signer.record.address.ok_or_else(|| {
                    anyhow!(crate::signer::no_cached_address(
                        &signer.name,
                        signer.record.backend
                    ))
                })?;
                ExpandedArg::public(address.to_string())
            }
            ContextToken::Explorer => {
                let explorer = self
                    .explorer_of(scope)?
                    .ok_or_else(|| anyhow!("chain '{chain}' has no explorer"))?;
                ExpandedArg {
                    value: explorer.api.clone(),
                    display: redact::url(&explorer.api),
                }
            }
            ContextToken::ExplorerKey => {
                let explorer = self.explorer_of(scope)?;
                let key = match explorer {
                    Some(ExplorerContext { key: Some(key), .. }) => key.clone(),
                    Some(ExplorerContext {
                        key_error: Some(error),
                        ..
                    }) => bail!("{error}"),
                    _ => bail!("chain '{chain}' has no explorer key"),
                };
                ExpandedArg {
                    value: key,
                    display: redact::REDACTED.to_string(),
                }
            }
        })
    }

    fn label_value(&self, scope: Scope<'_>, name: &str) -> Result<ExpandedArg> {
        let (chain, chain_id) = (scope.chain(), scope.labels_on());
        let resolved = match (
            self.labels().resolve(name, chain_id),
            scope.labels_fallback(),
        ) {
            (Err(LabelError::NotOnChain { .. }), Some(parent)) => {
                self.labels().resolve(name, parent)
            }
            (resolved, _) => resolved,
        };
        match resolved {
            Ok(label) => Ok(ExpandedArg::public(label.address.to_string())),
            Err(LabelError::NotOnChain { name, .. }) => {
                bail!("@{name} has no address on chain '{chain}' ({chain_id})")
            }
            Err(e) => Err(e.into()),
        }
    }
}

#[cfg(test)]
mod tests;
