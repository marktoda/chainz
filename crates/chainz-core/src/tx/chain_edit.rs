//! One patch to one chain: what `update` flags (or its menu) fill in,
//! applied by [`Tx::edit_chain`] inside one transaction; and the defaults a
//! new chain or a first signer attach.

use super::{EndpointRole, Tx};
use crate::extract::{Moved, VarTable};
use crate::model::{
    BuiltinFit, Chain, Endpoint, Explorer, Record, RpcChoice, has_alias, is_header_name,
};
use crate::names;
use crate::secrets::is_overridden;
use anyhow::{Context as _, Result, anyhow, bail};
use zeroize::Zeroizing;

/// A patch to one chain. `None` (or empty) leaves a field alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChainEdit {
    /// `--signer NAME` (`Some(Some)`) or `--no-signer` (`Some(None)`).
    pub signer: Option<Option<String>>,
    /// `--rpc NAME|URL`: an endpoint name, or a URL. An existing name, or a
    /// URL an endpoint already has, activates that endpoint; a new URL is
    /// added as an endpoint (its literal secrets moved into variables) and
    /// activated. Checking a new URL's chain ID is the caller's job.
    pub rpc: Option<String>,
    /// `--add-rpc [NAME=]URL`…: endpoints to add without activating them
    /// (name, URL; see [`ChainEdit::parse_add_rpc`]). Their literal
    /// secrets move into variables; checking their chain ID is the
    /// caller's job ([`ChainEdit::added_endpoints`]).
    pub add_rpcs: Vec<(Option<String>, String)>,
    /// `--rm-rpc NAME`…: endpoints to remove (after `--rpc` applies, so
    /// the active one can be replaced and removed in one edit).
    pub remove_rpcs: Vec<String>,
    /// `--header 'name: value'`…: set on the `--rpc` endpoint, else the one
    /// `--add-rpc` endpoint, else the active one.
    pub headers: Vec<(String, String)>,
    /// `--clear-headers`: drop that endpoint's headers first.
    pub clear_headers: bool,
    /// `--failover a,b` (`Some(names)`) or `--no-failover` (`Some(vec![])`).
    pub failover: Option<Vec<String>>,
    /// `--explorer NAME` or `--no-explorer`. `etherscan` creates the
    /// built-in [`Explorer::etherscan`] when it is not configured.
    pub explorer: Option<Option<String>>,
    /// `--explorer-api URL`: the verifier API of the chain's explorer
    /// (after `explorer` applies). Defines the explorer when it is not
    /// configured, else replaces its `api`.
    pub explorer_api: Option<String>,
    /// `--explorer-url URL`: the explorer's browser URL, for links. Like
    /// `explorer_api`, it needs an explorer to go on.
    pub explorer_url: Option<String>,
    /// `--parent NAME` (`Some(Some)`) or `--no-parent` (`Some(None)`): the
    /// chain this one is a fork of.
    pub parent: Option<Option<String>>,
    /// `--api-key`: the key for the chain's explorer (after `explorer`
    /// applies), stored (trimmed) in `secrets.toml` and shared by every
    /// chain using that explorer.
    pub api_key: Option<Zeroizing<String>>,
    /// `--name NEW`: rename the chain (applied last).
    pub name: Option<String>,
    /// `--alias A`…: aliases to add.
    pub add_aliases: Vec<String>,
    /// `--rm-alias A`…: aliases to remove.
    pub remove_aliases: Vec<String>,
}

impl ChainEdit {
    pub fn is_empty(&self) -> bool {
        *self == ChainEdit::default()
    }

    /// Chain `name`'s aliases after this edit, `None` if it touches none:
    /// the removals, then the additions (trimmed), all compared without
    /// case; an addition equal to the name or to an alias held is skipped.
    /// [`Tx::edit_chain`] applies it (after checking each alias), and the
    /// `update` menu previews it.
    pub fn aliases_after(&self, name: &str, chain: &Chain) -> Option<Vec<String>> {
        if self.add_aliases.is_empty() && self.remove_aliases.is_empty() {
            return None;
        }
        let mut aliases: Vec<String> = chain
            .aliases
            .iter()
            .filter(|a| !has_alias(&self.remove_aliases, a))
            .cloned()
            .collect();
        for alias in &self.add_aliases {
            let alias = alias.trim();
            if !alias.eq_ignore_ascii_case(name) && !has_alias(&aliases, alias) {
                aliases.push(alias.to_string());
            }
        }
        Some(aliases)
    }

    /// Set the alias changes so that `chain`'s aliases become `wanted`
    /// (compared without case): the `update` menu's alias field.
    pub fn want_aliases(&mut self, chain: &Chain, wanted: &[String]) {
        self.add_aliases = wanted
            .iter()
            .filter(|a| !has_alias(&chain.aliases, a))
            .cloned()
            .collect();
        self.remove_aliases = chain
            .aliases
            .iter()
            .filter(|a| !has_alias(wanted, a))
            .cloned()
            .collect();
    }

    /// What `--rpc` means for `chain` (named `name`): `None` when unset,
    /// else [`Chain::rpc_choice`] (URLs compared with `vars`,
    /// `secrets.toml`'s `[vars]`), a new endpoint carrying the edit's
    /// headers. The edit, the caller's chain-ID probe and the `update`
    /// menu all go by it.
    pub fn rpc_choice(
        &self,
        name: &str,
        chain: &Chain,
        vars: &crate::secrets::Vars,
    ) -> Result<Option<RpcChoice>> {
        let Some(rpc) = self.rpc.as_deref() else {
            return Ok(None);
        };
        let (ep_name, mut endpoint) = match chain.rpc_choice(name, rpc, vars)? {
            RpcChoice::New(ep_name, endpoint) => (ep_name, endpoint),
            existing => return Ok(Some(existing)),
        };
        self.put_headers(&mut endpoint)?;
        Ok(Some(RpcChoice::New(ep_name, endpoint)))
    }

    /// One `--header 'name: value'` argument: the name lowercased, both
    /// trimmed. (The name's characters are checked when the edit applies.)
    pub fn parse_header(arg: &str) -> Result<(String, String)> {
        let (name, value) = arg
            .split_once(':')
            .ok_or_else(|| anyhow!("header must be 'name: value' (got a value without ':')"))?;
        let name = name.trim().to_ascii_lowercase();
        if name.is_empty() {
            bail!("header name cannot be empty");
        }
        Ok((name, value.trim().to_string()))
    }

    /// `--add-rpc`'s argument: `NAME=URL`, or a bare URL (named from its
    /// host). Only text before the first `=` that holds no `:` or `/` is a
    /// name, so a URL with `=` in its query stays whole.
    pub fn parse_add_rpc(arg: &str) -> (Option<String>, String) {
        match arg.split_once('=') {
            Some((name, url)) if !name.is_empty() && !name.contains([':', '/']) => {
                (Some(name.trim().to_string()), url.trim().to_string())
            }
            _ => (None, arg.trim().to_string()),
        }
    }

    /// Whether the header flags go to an endpoint this edit adds by
    /// `--add-rpc` (there is no `--rpc` and exactly one `--add-rpc`). An
    /// error when they could mean several.
    fn headers_on_added(&self) -> Result<bool> {
        if self.rpc.is_some() || (self.headers.is_empty() && !self.clear_headers) {
            return Ok(false);
        }
        match self.add_rpcs.len() {
            0 => Ok(false),
            1 => Ok(true),
            _ => bail!(
                "--header with several --add-rpc is ambiguous; add the endpoint that needs headers on its own"
            ),
        }
    }

    /// Set the header flags on `endpoint`. Header names have no case: one
    /// it already holds is replaced, however it is spelled there.
    fn put_headers(&self, endpoint: &mut Endpoint) -> Result<()> {
        for (header, value) in &self.headers {
            let header = header.trim();
            if !is_header_name(header) {
                bail!("invalid header name '{header}'");
            }
            let mut held = endpoint
                .headers
                .keys()
                .filter(|name| name.eq_ignore_ascii_case(header))
                .cloned()
                .collect::<Vec<_>>()
                .into_iter();
            let name = held.next().unwrap_or_else(|| header.to_string());
            for duplicate in held {
                endpoint.headers.shift_remove(&duplicate);
            }
            endpoint.headers.insert(name, value.trim().to_string());
        }
        Ok(())
    }

    /// The endpoints this edit adds to `chain` (named `name`), named, with
    /// their role: a new `--rpc` URL (active), then each `--add-rpc`
    /// (spare), the header flags on the one they apply to. URLs are
    /// checked as `Chain::new_endpoint` does, against the chain and each
    /// other (compared with `vars`). [`Tx::edit_chain`] adds exactly these;
    /// the caller probes them first.
    pub fn added_endpoints(
        &self,
        name: &str,
        chain: &Chain,
        vars: &crate::secrets::Vars,
    ) -> Result<Vec<(String, Endpoint, EndpointRole)>> {
        let choice = self.rpc_choice(name, chain, vars)?;
        self.added_with(name, chain, choice.as_ref(), vars)
    }

    /// [`Self::added_endpoints`] given the `--rpc` choice already made.
    fn added_with(
        &self,
        name: &str,
        chain: &Chain,
        choice: Option<&RpcChoice>,
        vars: &crate::secrets::Vars,
    ) -> Result<Vec<(String, Endpoint, EndpointRole)>> {
        let mut out = Vec::new();
        let mut chain = chain.clone();
        if let Some(RpcChoice::New(ep_name, endpoint)) = choice {
            chain.rpcs.insert(ep_name.clone(), endpoint.clone());
            out.push((ep_name.clone(), endpoint.clone(), EndpointRole::Active));
        }
        let headers_here = self.headers_on_added()?;
        for (ep_name, url) in &self.add_rpcs {
            let ep_name = chain.new_endpoint(name, url, ep_name.as_deref(), vars)?;
            let mut endpoint = Endpoint::new(url.as_str());
            if headers_here {
                self.put_headers(&mut endpoint)?;
            }
            chain.rpcs.insert(ep_name.clone(), endpoint.clone());
            out.push((ep_name, endpoint, EndpointRole::Spare));
        }
        Ok(out)
    }
}

/// What [`Tx::edit_chain`] did, for the caller to report.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EditReport {
    /// One line per change ([`Chain::changes`], then the explorer key and
    /// the rename): `signer: deployer → ops`.
    pub changes: Vec<String>,
    /// The endpoints `--rpc URL` and `--add-rpc` added, in that order.
    pub added_endpoints: Vec<String>,
    /// The explorer `--explorer` defined, if it was new.
    pub created_explorer: Option<String>,
    /// The variable `--api-key` stored the key in.
    pub api_key_var: Option<String>,
    /// Literal secrets moved into variables.
    pub moved: Vec<Moved>,
    /// What the caller should warn about: the edit applied, but may not do
    /// what was meant (`etherscan doesn't cover chain ID 31337`).
    pub warnings: Vec<String>,
    /// The chain's name after the edit.
    pub chain: String,
}

impl EditReport {
    /// Whether the edit changed nothing (a no-op: every value was already
    /// set).
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
            && self.added_endpoints.is_empty()
            && self.created_explorer.is_none()
            && self.moved.is_empty()
    }
}

/// What [`Tx::add_chain`] attached where the edit said nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attached {
    /// The only signer, if there is exactly one.
    pub signer: Option<String>,
    /// `[explorers.etherscan]`, if it is configured and covers the chain.
    pub explorer: Option<String>,
    /// Why `[explorers.etherscan]`, though configured, was not attached to
    /// a chain that isn't a fork.
    pub explorer_skipped: Option<String>,
    /// Why no signer was attached though some exist: `2 signers to choose
    /// from: a, b`.
    pub signer_skipped: Option<String>,
}

/// The chains with no explorer that aren't forks, split by whether the
/// built-in `etherscan` covers them: what
/// [`Tx::attach_explorer_where_missing`] attaches it to, and skips.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MissingExplorers {
    /// Chains `etherscan` covers, in config order.
    pub covered: Vec<String>,
    /// Chains it does not, in config order.
    pub skipped: Vec<String>,
}

impl MissingExplorers {
    /// The chains in `config` with no explorer, forks aside.
    pub fn of(config: &crate::model::Config) -> Self {
        let mut missing = Self::default();
        for (name, chain) in config.chains.iter().filter(|(_, c)| c.explorer.is_none()) {
            match Explorer::builtin_fit(chain) {
                BuiltinFit::Covered => missing.covered.push(name.clone()),
                BuiltinFit::Gap(_) => missing.skipped.push(name.clone()),
                BuiltinFit::Fork => {}
            }
        }
        missing
    }
}

/// What [`Tx::attach_explorer_where_missing`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExplorersAttached {
    /// The chains (and the ones skipped), as before the attach.
    pub chains: MissingExplorers,
    /// The variable holding the key (`secrets.toml`).
    pub api_key_var: Option<String>,
}

impl Tx {
    /// Add chain `name` with ID `id`, as `edit` describes it (its `rpc` is
    /// the active endpoint). Where the edit says nothing of a signer or an
    /// explorer, the default one is attached, if there is one.
    pub fn add_chain(
        &mut self,
        name: &str,
        id: u64,
        edit: &ChainEdit,
    ) -> Result<(EditReport, Attached)> {
        let config = self.config()?;
        let mut edit = edit.clone();
        let signer = edit.signer.as_ref().and_then(Option::as_deref);
        let mut chain = Chain::new(id);
        chain.parent = edit.parent.clone().flatten();
        config.check_new_chain(name, id, chain.parent.as_deref(), signer)?;

        let mut attached = Attached::default();
        if edit.signer.is_none() {
            let signers: Vec<&str> = config.signers.keys().map(String::as_str).collect();
            match signers[..] {
                [] => {}
                [only] => attached.signer = Some(only.to_string()),
                _ => {
                    attached.signer_skipped = Some(format!(
                        "{} signers to choose from: {}",
                        signers.len(),
                        signers.join(", ")
                    ));
                }
            }
            edit.signer = attached.signer.clone().map(Some);
        }
        if edit.explorer.is_none() && config.explorers.contains_key(Explorer::ETHERSCAN) {
            match Explorer::builtin_fit(&chain) {
                BuiltinFit::Covered => attached.explorer = Some(Explorer::ETHERSCAN.to_string()),
                BuiltinFit::Gap(gap) => attached.explorer_skipped = Some(gap),
                BuiltinFit::Fork => {}
            }
            edit.explorer = attached.explorer.clone().map(Some);
        }
        self.put_chain(name, &chain)?;
        let report = self.edit_chain(name, &edit)?;
        // Written afresh, so its keys are in the record's order rather than
        // the order the edit set them in.
        let chain = self.config()?.chain(&report.chain)?.clone();
        self.put_chain(&report.chain, &chain)?;
        Ok((report, attached))
    }

    /// Attach signer `signer` to every chain that has none (a first
    /// signer). Returns those chains, in config order.
    pub fn attach_signer_where_missing(&mut self, signer: &str) -> Result<Vec<String>> {
        let config = self.config()?;
        config.signer(signer)?;
        let bare: Vec<String> = config
            .chains
            .iter()
            .filter(|(_, c)| c.signer.is_none())
            .map(|(n, _)| n.clone())
            .collect();
        for name in &bare {
            self.update_chain(name, |c| {
                c.signer = Some(signer.to_string());
                Ok(())
            })?;
        }
        Ok(bare)
    }

    /// Attach the built-in `etherscan` explorer (created if missing) to
    /// every chain with none that it covers, storing `key` once, in a
    /// variable. Chains it does not cover are skipped.
    pub fn attach_explorer_where_missing(
        &mut self,
        key: Zeroizing<String>,
    ) -> Result<ExplorersAttached> {
        let chains = MissingExplorers::of(&self.config()?);
        let mut key = Some(key);
        let mut api_key_var = None;
        for name in &chains.covered {
            let edit = ChainEdit {
                explorer: Some(Some(Explorer::ETHERSCAN.to_string())),
                api_key: key.take(),
                ..ChainEdit::default()
            };
            let report = self.edit_chain(name, &edit)?;
            api_key_var = api_key_var.or(report.api_key_var);
        }
        Ok(ExplorersAttached {
            chains,
            api_key_var,
        })
    }

    /// Apply `edit` to chain `name`: the endpoints first, the rename last.
    /// Validation runs on commit, as for every transaction. The report's
    /// changes are [`Chain::changes`] from before to after (so a no-op
    /// edit reports none), then the explorer's own and the rename.
    pub fn edit_chain(&mut self, name: &str, edit: &ChainEdit) -> Result<EditReport> {
        // Every field by name, so a new one can't be left unapplied.
        let ChainEdit {
            rpc: _,
            add_rpcs: _,
            headers: _,
            clear_headers: _,
            remove_rpcs: _, // these: edit_endpoint
            failover,
            explorer: _,
            explorer_api: _,
            explorer_url: _,
            api_key: _, // these: edit_explorer
            parent,
            signer,
            add_aliases,
            remove_aliases,
            name: new_name,
        } = edit;
        let config = self.config()?;
        let chain = config.chain(name)?.clone();
        let mut report = EditReport {
            chain: name.to_string(),
            ..EditReport::default()
        };
        self.edit_endpoint(name, &chain, edit, &mut report)?;

        if let Some(failover) = failover {
            let chain = &self.config()?.chains[name];
            for f in failover {
                chain.check_failover(name, f)?;
            }
            self.set_failover(name, failover)?;
        }

        let explorer_changes = self.edit_explorer(name, edit, &mut report)?;

        if let Some(parent) = parent {
            if let Some(parent) = parent {
                config.check_parent(name, parent)?;
            }
            self.update_chain(name, |c| {
                c.parent = parent.clone();
                Ok(())
            })?;
        }

        if let Some(signer) = signer {
            if let Some(signer) = signer {
                config.check_signer(signer)?;
            }
            self.update_chain(name, |c| {
                c.signer = signer.clone();
                Ok(())
            })?;
        }

        if let Some(aliases) = edit.aliases_after(name, &chain) {
            for alias in remove_aliases {
                if !chain.matches_alias(alias) {
                    bail!("chain '{name}' has no alias '{alias}'");
                }
            }
            for alias in add_aliases {
                names::check_alias(alias.trim())?;
            }
            self.set_aliases(name, &aliases)?;
        }

        let after = self.config()?.chains[name].clone();
        report.changes = Chain::changes(&chain, &after);
        report.changes.extend(explorer_changes);
        if let Some(new) = new_name
            && new != name
        {
            self.rename_chain(name, new)?;
            report.changes.push(format!("renamed: {name} → {new}"));
            report.chain = new.clone();
        }
        Ok(report)
    }

    /// `--rpc`, `--add-rpc`, the header flags and `--rm-rpc`.
    fn edit_endpoint(
        &mut self,
        name: &str,
        chain: &Chain,
        edit: &ChainEdit,
        report: &mut EditReport,
    ) -> Result<()> {
        let secrets = self.secrets()?;
        let choice = edit.rpc_choice(name, chain, &secrets.vars)?;
        for (ep_name, endpoint, role) in
            edit.added_with(name, chain, choice.as_ref(), &secrets.vars)?
        {
            let mut endpoint = endpoint;
            report
                .moved
                .extend(self.extract_secrets(name, &ep_name, &mut endpoint)?);
            self.add_endpoint(name, &ep_name, &endpoint, role)?;
            report.added_endpoints.push(ep_name);
        }
        match choice {
            Some(RpcChoice::New(..)) => {}
            Some(RpcChoice::Existing(ep_name)) => {
                self.edit_headers(name, chain, &ep_name, edit, report)?;
                if chain.rpc != ep_name {
                    self.set_active(name, &ep_name)?;
                }
            }
            None if edit.headers_on_added()? => {}
            None => self.edit_headers(name, chain, &chain.rpc, edit, report)?,
        }
        for ep_name in &edit.remove_rpcs {
            if self.config()?.chains[name].rpc == *ep_name {
                bail!(
                    "'{ep_name}' is the active endpoint of '{name}'; activate another in the same command with --rpc NAME"
                );
            }
            self.remove_endpoint(name, ep_name)?;
        }
        Ok(())
    }

    /// The header flags on existing endpoint `ep_name`.
    fn edit_headers(
        &mut self,
        name: &str,
        chain: &Chain,
        ep_name: &str,
        edit: &ChainEdit,
        report: &mut EditReport,
    ) -> Result<()> {
        let mut endpoint = chain.endpoint(name, ep_name)?.clone();
        let mut changed = false;
        if edit.clear_headers && !endpoint.headers.is_empty() {
            endpoint.headers.clear();
            changed = true;
        }
        if !edit.headers.is_empty() {
            edit.put_headers(&mut endpoint)?;
            changed = true;
        }
        if changed {
            report
                .moved
                .extend(self.extract_secrets(name, ep_name, &mut endpoint)?);
            self.set_endpoint(name, ep_name, &endpoint)?;
        }
        Ok(())
    }

    /// The explorer flags: which explorer the chain names, its URLs (which
    /// define it when it is new) and its key. Returns a line per change to
    /// the explorer itself.
    fn edit_explorer(
        &mut self,
        name: &str,
        edit: &ChainEdit,
        report: &mut EditReport,
    ) -> Result<Vec<String>> {
        let defines = edit.explorer_api.is_some() || edit.explorer_url.is_some();
        if edit.explorer.is_none() && !defines && edit.api_key.is_none() {
            return Ok(Vec::new());
        }
        let config = self.config()?;
        let chain = &config.chains[name];
        let explorer = match &edit.explorer {
            Some(explorer) => explorer,
            None => &chain.explorer,
        };
        let Some(explorer) = explorer else {
            if defines {
                bail!("chain '{name}' has no explorer to define; pass --explorer NAME");
            }
            if edit.api_key.is_some() {
                bail!("chain '{name}' has no explorer to set a key for; pass --explorer");
            }
            self.update_chain(name, |c| {
                c.explorer = None;
                Ok(())
            })?;
            return Ok(Vec::new());
        };

        let configured = config.explorers.get(explorer);
        let mut record = match (configured, &edit.explorer_api) {
            (Some(record), _) => record.clone(),
            (None, Some(api)) => Explorer::new(api.trim()),
            (None, None) if explorer == Explorer::ETHERSCAN => Explorer::etherscan(),
            (None, None) => bail!(
                "explorer '{explorer}' not found; define it with --explorer-api URL (`{}` is built in)",
                Explorer::ETHERSCAN
            ),
        };
        if let Some(api) = &edit.explorer_api {
            record.api = api.trim().to_string();
            Explorer::check_api(&record.api).context("--explorer-api")?;
        }
        if let Some(url) = &edit.explorer_url {
            let url = url.trim();
            Explorer::check_browser_url(url).context("--explorer-url")?;
            record.url = Some(url.to_string());
        }
        let mut changes = Vec::new();
        match configured {
            None => report.created_explorer = Some(explorer.clone()),
            Some(old) => {
                if old.api != record.api {
                    changes.push(format!("explorer '{explorer}': API URL changed"));
                }
                if old.url != record.url {
                    changes.push(format!("explorer '{explorer}': browser URL changed"));
                }
            }
        }
        if edit.explorer.is_some()
            && record.is_etherscan()
            && let Some(gap) = Explorer::etherscan_gap(chain.id)
        {
            report
                .warnings
                .push(format!("{gap}; its API will reject this chain"));
        }
        self.update_chain(name, |c| {
            c.explorer = Some(explorer.clone());
            Ok(())
        })?;
        if let Some(key) = &edit.api_key {
            let (var, change) = self.store_explorer_key(explorer, &mut record, key)?;
            changes.extend(change);
            report.api_key_var = Some(var);
        }
        if configured != Some(&record) {
            self.set_explorer(explorer, &record)?;
        }
        Ok(changes)
    }

    /// Store `key` for explorer `name` (`record`, which then references
    /// it): in the variable its key names already, else in a new one. One
    /// the environment overrides would not give `key`, so it gets a new
    /// one too.
    /// Returns the variable, and the line saying what changed, if anything
    /// did.
    fn store_explorer_key(
        &mut self,
        name: &str,
        record: &mut Explorer,
        key: &str,
    ) -> Result<(String, Option<String>)> {
        let key = key.trim();
        if key.is_empty() {
            bail!("the API key is empty");
        }
        let vars = self.secrets()?.vars.clone();
        let referenced = record
            .key
            .as_deref()
            .and_then(crate::template::sole_reference);
        // Every Etherscan explorer shares forge's variable.
        let own = referenced.is_some() || record.is_etherscan();
        let base = referenced.map_or_else(|| record.key_var(name), str::to_string);
        let var = if own && !is_overridden(&self.env, &base, key) {
            base
        } else {
            VarTable::with_vars(self.env, &vars).intern(&base, key)
        };
        let held = vars.get(&var).map(|v| v == key);
        self.set_var(&var, key)?;
        let change = match held {
            Some(true) if referenced == Some(var.as_str()) => None,
            Some(false) => {
                let config = self.config()?;
                let chains = config
                    .chains
                    .iter()
                    .filter(|(_, c)| c.explorer.as_deref() == Some(name))
                    .map(|(chain, _)| chain.clone());
                let others = config
                    .var_uses(&var)
                    .into_iter()
                    .filter(|record| *record != Record::Explorer(name))
                    .map(|record| record.to_string());
                Some(format!(
                    "explorer key: replaced the value of ${{{var}}} (used by {})",
                    chains.chain(others).collect::<Vec<_>>().join(", ")
                ))
            }
            _ => Some(format!(
                "explorer key: stored in ${{{var}}} (used by every chain on {name})"
            )),
        };
        record.key = Some(crate::template::reference(&var));
        Ok((var, change))
    }
}
