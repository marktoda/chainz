//! The chain verbs: `ls`, `use`, `add`, `update` and `rm`.

mod update;

pub use update::update;

use crate::cli::{AddArgs, ListArgs, RmArgs, UseArgs};
use crate::load::{health_store, open};
use crate::probe::{check, probe_urls, ranked_urls};
use crate::prompt::{self, Ask, Esc, Removal, UrlPick, pick_or_url};
use crate::{net, ui, view};
use anyhow::{Context, Result, anyhow, bail};
use chainz_core::Chainz;
use chainz_core::model::{Chain, Endpoint, Explorer};
use chainz_core::resolve::{self, Policy};
use chainz_core::tx::{ChainEdit, EndpointRole};
use chainz_core::{chains, names, redact};
use chainz_rpc::ProbeResult;
use chainz_rpc::chainlist::{self, ChainlistEntry, ChainlistError, Registry};

/// `ls [CHAIN]`: config only (hot path, no network). The table reads no
/// more than the config; one chain in full and `--json` add the recorded
/// endpoint health.
pub fn ls(args: &ListArgs) -> Result<i32> {
    let chainz = open()?;
    if let Some(query) = &args.chain {
        return show(&chainz, query, args);
    }
    if args.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&view::chains(
                chainz.config(),
                args.reveal,
                &health_store()
            ))?
        );
    } else {
        // The health column is for a person: a pipe gets the config-only
        // table, and the hot path stays one file read.
        let store = ui::rich().then(health_store);
        let health = store.as_ref().map(|s| (s, chainz_os::now_ms()));
        print!("{}", view::compact(chainz.config(), args.reveal, health));
    }
    Ok(0)
}

/// `use [CHAIN]`: with no chain, show the default (never a picker).
pub fn use_default(args: &UseArgs) -> Result<i32> {
    let mut chainz = open()?;
    if args.clear {
        chainz.transact(|tx| {
            tx.set_default(None);
            Ok(())
        })?;
        println!("Default chain cleared");
        return Ok(0);
    }
    let Some(query) = &args.chain else {
        print!(
            "{}",
            view::default_chain(chainz.config().default.as_deref())
        );
        return Ok(0);
    };
    let name = resolve::configured(chainz.config(), query, Policy::Prefix)?
        .0
        .to_string();
    if chainz.config().default.as_deref() == Some(name.as_str()) {
        println!("No changes ('{name}' is already the default chain)");
        return Ok(0);
    }
    set_default(&mut chainz, &name)?;
    Ok(0)
}

/// Make `name` the default chain, and say so.
pub fn set_default(chainz: &mut Chainz, name: &str) -> Result<()> {
    chainz.transact(|tx| {
        tx.set_default(Some(name));
        Ok(())
    })?;
    println!("Default chain set to '{name}'");
    Ok(())
}

/// `ls CHAIN`: one chain in full.
fn show(chainz: &Chainz, query: &str, args: &ListArgs) -> Result<i32> {
    let config = chainz.config();
    let (name, chain) = resolve::configured(config, query, Policy::Prefix)?;
    let labels = chainz_core::labels::LabelIndex::new(config);
    let v = view::ChainView::new(config, &labels, name, chain, args.reveal, &health_store());
    if args.json {
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(0);
    }
    print!("{}", view::show(&v, chainz_os::now_ms(), ui::rich()));
    Ok(0)
}

/// The chainlist entry `query` names: a built-in short name (`arb`) first,
/// then [`Registry::lookup`].
fn find_in_chainlist<'a>(registry: &'a Registry, query: &str) -> Result<&'a ChainlistEntry> {
    if let Some(entry) = chains::by_name(query).and_then(|c| registry.find(c.id).ok()) {
        return Ok(entry);
    }
    registry.lookup(query).map_err(|e| {
        let hint = match e {
            ChainlistError::NotFound(_) => "pass --name and --url to add it by hand",
            _ => "pass a chain ID",
        };
        anyhow!("{e}; {hint}")
    })
}

/// Where `add` gets the chain from, decided from the arguments
/// alone (before any network access).
enum ChainSource {
    /// `--url`s with a chain ID or a built-in short name (`arb`): no
    /// chainlist needed (its cached entry, if any, only names the chain).
    /// With `--url`, `add` never goes online for the chain.
    Offline { id: u64 },
    /// Look the chain up on chainlist (a picker when no chain is given).
    Chainlist,
}

impl ChainSource {
    /// `parent`: the `--parent` chain's ID, which a fork shares when no
    /// chain is named.
    fn of(args: &AddArgs, parent: Option<u64>, ask: &dyn Ask) -> Result<Self> {
        if let (None, Some(id)) = (&args.chain, parent) {
            return Ok(ChainSource::Offline { id });
        }
        match &args.chain {
            Some(query) if !args.urls.is_empty() => resolve::parse_chain_id(query)
                .or_else(|| chains::by_name(query).map(|c| c.id))
                .map(|id| ChainSource::Offline { id })
                .ok_or_else(|| {
                    crate::cli::usage_error(
                        &["add"],
                        &format!(
                            "'{query}' is not a chain ID or a built-in chain name; with --url, pass the chain ID (and --name {query} to name it)"
                        ),
                    )
                }),
            Some(_) => Ok(ChainSource::Chainlist),
            None if ask.is_interactive() => Ok(ChainSource::Chainlist),
            None => Err(crate::cli::usage_error(
                &["add"],
                "off a terminal, name the chain to add (its ID or name)",
            )),
        }
    }
}

/// `add` needed chainlist and could not get it (an error's context:
/// `init` then offers the offline path, a chain ID and an RPC URL).
#[derive(Debug)]
pub struct ChainlistUnavailable;

impl std::fmt::Display for ChainlistUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("chainlist is unavailable")
    }
}

/// The chain `add` found.
enum Found {
    /// By ID, with its chainlist entry when the cache has one.
    Offline {
        id: u64,
        cached: Option<ChainlistEntry>,
    },
    /// On chainlist.
    Listed(ChainlistEntry),
    /// The picker's custom entry: an RPC URL, with the ID it answered.
    Custom(Custom),
}

/// A chain described in the picker's custom entry.
struct Custom {
    id: u64,
    /// The RPC URL the ID was read from (`--url`'s first, when given).
    url: String,
    /// The chain it forks, when its ID is already configured.
    parent: Option<String>,
    name: String,
}

impl Found {
    fn id(&self) -> u64 {
        match self {
            Found::Offline { id, .. } => *id,
            Found::Listed(entry) => entry.chain_id,
            Found::Custom(custom) => custom.id,
        }
    }

    fn entry(&self) -> Option<&ChainlistEntry> {
        match self {
            Found::Offline { cached, .. } => cached.as_ref(),
            Found::Listed(entry) => Some(entry),
            Found::Custom(_) => None,
        }
    }
}

/// The picker's first entry, ahead of chainlist's chains.
const CUSTOM_ENTRY: &str = "Custom chain (your own RPC URL: a fork, a devnet)";

/// Look the chain up as `source` says.
fn find_chain(
    chainz: &Chainz,
    args: &AddArgs,
    source: ChainSource,
    ask: &mut dyn Ask,
) -> Result<Found> {
    if let ChainSource::Offline { id } = source {
        let cached = chainlist::read_cache(&chainz_core::paths::cache_dir()?)
            .and_then(|all| all.into_iter().find(|e| e.chain_id == id));
        return Ok(Found::Offline { id, cached });
    }
    let registry = net::chainlist(args.refresh).context(ChainlistUnavailable)?;
    let entry = match &args.chain {
        Some(q) => find_in_chainlist(&registry, q)?.clone(),
        None => {
            let items: Vec<String> = std::iter::once(CUSTOM_ENTRY.to_string())
                .chain(
                    registry
                        .entries
                        .iter()
                        .map(|e| format!("{} ({})", e.name, e.chain_id)),
                )
                .collect();
            match ask.select("Chain to add", &items, 0)? {
                0 => return Ok(Found::Custom(ask_custom(chainz, args, &registry, ask)?)),
                pick => registry.entries[pick - 1].clone(),
            }
        }
    };
    Ok(Found::Listed(entry))
}

/// The custom entry's questions: the RPC URL (unless `--url` gave it),
/// whose `eth_chainId` gives the ID; when that ID is configured, whether
/// the chain forks that one; and its name (unless `--name` gave it).
fn ask_custom(
    chainz: &Chainz,
    args: &AddArgs,
    registry: &Registry,
    ask: &mut dyn Ask,
) -> Result<Custom> {
    let url = match args.urls.first() {
        Some(url) => url.clone(),
        None => prompt::enter_url(ask)?,
    };
    if url.is_empty() {
        return Err(ui::cancelled());
    }
    Endpoint::check_url(&url)?;
    let id = read_chain_id(chainz, &url)?;
    let config = chainz.config();
    let forks = match config.chain_by_id(id) {
        Some((name, chain)) if !chain.is_fork() => ask
            .confirm(
                &format!("Chain ID {id} is '{name}'. Is this a fork of '{name}'?"),
                true,
            )?
            .then_some(name),
        _ => None,
    };
    let parent = forks.map(str::to_string);
    config.check_chain_id("", id, parent.as_deref())?;
    let name = match &args.name {
        Some(name) => name.clone(),
        None => {
            // A fork gets no built-in name: that is its parent's.
            let default = match parent {
                Some(_) => None,
                None => {
                    names::default_chain_name(id, registry.find(id).ok().map(|e| e.name.as_str()))
                }
            };
            let name = ask.text("Name", default.as_deref())?.trim().to_string();
            if name.is_empty() {
                return Err(ui::cancelled());
            }
            name
        }
    };
    Ok(Custom {
        id,
        url,
        parent,
        name,
    })
}

/// The chain ID `url` answers `eth_chainId` with. A URL that needs the
/// chain's name or ID can't be asked: neither is known yet.
fn read_chain_id(chainz: &Chainz, url: &str) -> Result<u64> {
    if let Some(name) = chainz_core::secrets::builtin_reference(url) {
        bail!(
            "the chain ID is read from this URL, so it can't hold ${{{name}}}; type it out, or add the chain by ID with `chainz add ID --name NAME --url URL`"
        );
    }
    let endpoint = names::endpoint_name_for_url(url);
    let target = net::target(chainz, "new", 0, &endpoint, &Endpoint::new(url))?;
    eprintln!("{}", ui::ERR.dim("reading the chain ID…"));
    net::block_on(chainz_rpc::RpcClient::new().chain_id(&target))
        .map_err(|e| anyhow!("could not read the chain ID from {}: {e}", redact::url(url)))
}

/// The custom entry's explorer, asked for: a verifier API URL, its
/// browser URL and key, each optional. Defined as an explorer named after
/// the chain.
struct CustomExplorer {
    api: String,
    url: Option<String>,
    key: Option<zeroize::Zeroizing<String>>,
}

fn ask_explorer(chainz: &Chainz, name: &str, ask: &mut dyn Ask) -> Result<Option<CustomExplorer>> {
    if chainz.config().explorers.contains_key(name) {
        eprintln!(
            "{}",
            ui::ERR.dim(&format!(
                "explorer '{name}' exists; attach it after with `chainz update {name} --explorer {name}`"
            ))
        );
        return Ok(None);
    }
    let api = ask
        .text("Explorer API URL, for verifying (empty: none)", None)?
        .trim()
        .to_string();
    if api.is_empty() {
        return Ok(None);
    }
    Explorer::check_api(&api)?;
    let url = ask
        .text("Explorer browser URL (empty: none)", None)?
        .trim()
        .to_string();
    if !url.is_empty() {
        Explorer::check_browser_url(&url)?;
    }
    let key = prompt::optional_secret(ask, "Explorer API key (empty: none)")?;
    Ok(Some(CustomExplorer {
        api,
        url: (!url.is_empty()).then_some(url),
        key,
    }))
}

/// `add`: find the chain, pick its endpoints, and insert it with the
/// default signer and explorer attached (unless `--no-signer`).
pub fn add(args: &AddArgs, ask: &mut dyn Ask) -> Result<i32> {
    add_to(&mut open()?, args, ask).map_err(|e| match e.downcast_ref::<ChainlistUnavailable>() {
        Some(_) => anyhow!("{e:#}; to add the chain by hand, run `{}`", by_hand(args)),
        None => e,
    })
}

/// The `add` command that needs no chainlist for the chain `args` asks
/// for: with `--url`, a chain is its ID or a built-in name, and needs
/// `--name` when it has no built-in short name. Capitals stand for what
/// the user has to fill in.
fn by_hand(args: &AddArgs) -> String {
    let query = args.chain.as_deref();
    let id = query.and_then(|q| {
        resolve::parse_chain_id(q).or_else(|| chains::by_name(q).map(|known| known.id))
    });
    let (chain, wanted) = match (query, id) {
        (Some(q), Some(_)) => (q, None),
        // A name only chainlist knows: it can still name the chain.
        (q, _) => ("ID", q),
    };
    let named = id.is_some_and(|id| names::default_chain_name(id, None).is_some());
    let name = args
        .name
        .as_deref()
        .or(wanted)
        .filter(|name| names::is_valid_chain_name(name))
        .or((!named).then_some("NAME"))
        .map(|name| format!(" --name {name}"))
        .unwrap_or_default();
    format!("chainz add {chain}{name} --url URL")
}

/// [`add`] to an open store, asking through `ask` (`init`'s chain step).
pub fn add_to(chainz: &mut Chainz, args: &AddArgs, ask: &mut dyn Ask) -> Result<i32> {
    // `--parent` by its configured name and ID.
    let parent = match &args.parent {
        Some(query) => {
            let (name, chain) = resolve::configured(chainz.config(), query, Policy::Prefix)?;
            Some((name.to_string(), chain.id))
        }
        None => None,
    };
    let source = ChainSource::of(args, parent.as_ref().map(|(_, id)| *id), ask)?;
    let found = find_chain(chainz, args, source, ask)?;
    let id = found.id();
    let (parent, short) = match &found {
        Found::Custom(custom) => (custom.parent.clone(), Some(custom.name.clone())),
        _ => (parent.map(|(name, _)| name), args.name.clone()),
    };
    let short = short
        .or_else(|| names::default_chain_name(id, found.entry().map(|e| e.name.as_str())))
        .ok_or_else(|| anyhow!("chain {id} has no built-in short name; pass --name"))?;
    chainz
        .config()
        .check_new_chain(&short, id, parent.as_deref(), args.signer.as_deref())?;
    let explorer = match &found {
        Found::Custom(_) => ask_explorer(chainz, &short, ask)?,
        _ => None,
    };

    let mut urls: Vec<String> = Vec::new();
    let check_active = match &found {
        Found::Listed(entry) if args.urls.is_empty() => {
            // Websockets are added too, but not probed.
            let http = chainlist::public_http_rpcs(entry);
            let probed = if http.is_empty() {
                Vec::new()
            } else {
                eprintln!(
                    "{}",
                    ui::ERR.dim(&format!(
                        "probing {}…",
                        chainz_core::fmt::count(http.len(), "public RPC")
                    ))
                );
                probe_urls(id, &http)?
            };
            let entered = match choose_active(&probed, &entry.name, ask)? {
                Active::Listed(url) => {
                    urls.push(url.to_string());
                    false
                }
                Active::Entered(url) => {
                    Endpoint::check_url(&url)?;
                    urls.push(url);
                    true
                }
            };
            urls.extend(chainlist::public_rpcs(entry));
            entered
        }
        // Its ID came from this URL.
        Found::Custom(custom) if args.urls.is_empty() => {
            urls.push(custom.url.clone());
            false
        }
        _ => {
            for url in &args.urls {
                Endpoint::check_url(url)?;
                urls.push(url.clone());
            }
            true
        }
    };
    let urls = Endpoint::new_urls(
        urls.iter().map(String::as_str),
        None,
        &chainz.secrets()?.vars,
    );
    let listed = found.entry().filter(|_| parent.is_none());
    let mut edit = ChainEdit {
        rpc: Some(urls[0].clone()),
        add_rpcs: urls[1..].iter().map(|url| (None, url.clone())).collect(),
        parent: parent.clone().map(Some),
        signer: match args.no_signer {
            true => Some(None),
            false => args.signer.clone().map(Some),
        },
        add_aliases: listed
            .map(|e| e.name.clone())
            // Only a name no configured chain has (as its name or an alias,
            // in any case): the collision validation would refuse.
            .filter(|alias| matches!(resolve::exact(chainz.config(), alias), Ok(None)))
            .into_iter()
            .collect(),
        ..ChainEdit::default()
    };
    if let Some(explorer) = explorer {
        edit.explorer = Some(Some(short.clone()));
        edit.explorer_api = Some(explorer.api);
        edit.explorer_url = explorer.url;
        edit.api_key = explorer.key;
    }
    if check_active && !args.no_check {
        let role = Some(EndpointRole::Active);
        check_added(chainz, &short, &Chain::new(id), &edit, role)?;
    }
    let (report, attached) = chainz.transact(|tx| tx.add_chain(&short, id, &edit))?;
    println!(
        "Added chain '{short}' ({id}) with {}; active: {}",
        chainz_core::fmt::count(report.added_endpoints.len(), "endpoint"),
        report.added_endpoints[0]
    );
    if let Some(parent) = &parent {
        let config = chainz.config();
        match config.shares_parent_id(&short) {
            true => {
                println!("  parent: {parent} (shares chain ID {id}, which still names '{parent}')")
            }
            false => println!("  parent: {parent} (its labels apply here too)"),
        }
    }
    if let Some(signer) = &attached.signer {
        println!("  signer: {signer} (the only signer; --no-signer to skip)");
    }
    if let Some(explorer) = &attached.explorer {
        println!("  explorer: {explorer}");
    }
    if let Some(gap) = &attached.explorer_skipped {
        println!("  explorer: none ({gap})");
    }
    if let Some(explorer) = &report.created_explorer {
        println!("  explorer: {explorer} (defined)");
    }
    if let Some(var) = &report.api_key_var {
        println!("  explorer key: in ${var}");
    }
    ui::report_asides(&report);
    if let Some(why) = &attached.signer_skipped {
        ui::warn_signerless(std::slice::from_ref(&short), why);
    }
    Ok(0)
}

/// Check that each endpoint `edit` adds to chain `name` (`chain`, which
/// need not be configured yet) answers with the chain's ID: every one, or
/// only those in `role`. A websocket is not checked. The endpoints are
/// [`ChainEdit::added_endpoints`], the ones the edit then writes.
fn check_added(
    chainz: &Chainz,
    name: &str,
    chain: &Chain,
    edit: &ChainEdit,
    role: Option<EndpointRole>,
) -> Result<()> {
    let added = edit.added_endpoints(name, chain, &chainz.secrets()?.vars)?;
    for (ep, endpoint, _) in added
        .iter()
        .filter(|(_, e, r)| role.is_none_or(|role| *r == role) && !e.is_websocket())
    {
        check(chainz, name, chain.id, ep, endpoint)?;
    }
    Ok(())
}

/// The new chain's active RPC: one of the probed public URLs, or one the
/// user typed.
#[derive(Debug, PartialEq)]
enum Active<'a> {
    Listed(&'a str),
    Entered(String),
}

/// The probed URL to make active: the fastest healthy one, or on a TTY the
/// user's pick from the ranked list or a URL of their own. On a TTY, when
/// no public RPC is listed or none answered, the user is asked for a URL.
fn choose_active<'a>(
    probed: &'a [(String, ProbeResult)],
    chain: &str,
    ask: &mut dyn Ask,
) -> Result<Active<'a>> {
    let (ranking, items) = ranked_urls(probed);
    let best = ranking.best().filter(|&i| probed[i].1.is_ok());
    let none = if probed.is_empty() {
        format!("chainlist lists no public HTTP RPC for {chain}")
    } else {
        format!("no public RPC for {chain} answered")
    };
    if !ask.is_interactive() {
        let Some(best) = best else {
            bail!("{none}; pass --url URL");
        };
        return Ok(Active::Listed(&probed[best].0));
    }
    let url = if best.is_none() {
        eprintln!("{}", ui::ERR.warn(&none));
        prompt::enter_url(ask)?
    } else {
        match pick_or_url(ask, "Active RPC", &items, 0, Esc::Exit)? {
            None => return Err(ui::cancelled()),
            Some(UrlPick::Item(pick)) => return Ok(Active::Listed(&probed[ranking.order[pick]].0)),
            Some(UrlPick::Url(url)) => url,
        }
    };
    // An empty answer cancels.
    match url.as_str() {
        "" => Err(ui::cancelled()),
        _ => Ok(Active::Entered(url)),
    }
}

pub fn rm(args: &RmArgs, ask: &mut dyn Ask) -> Result<i32> {
    let mut chainz = open()?;
    let name = resolve::configured(chainz.config(), &args.chain, Policy::Exact)?
        .0
        .to_string();
    let going = chainz.preview(|tx| tx.remove_chain(&name))?;
    let mut with = vec![chainz_core::fmt::count(going.endpoints, "endpoint")];
    if !going.labels.is_empty() {
        with.push(format!("labels {}", at_labels(&going.labels)));
    }
    if going.was_default {
        with.push("it is the default chain".to_string());
    }
    crate::prompt::confirm_removal(
        ask,
        args.yes,
        &Removal::of(
            &["rm"],
            &args.chain,
            &format!("chain '{name}' ({})", with.join("; ")),
        ),
    )?;
    let removed = chainz.transact(|tx| tx.remove_chain(&name))?;
    println!("Removed chain '{name}'");
    if !removed.labels.is_empty() {
        println!("  dropped labels: {}", at_labels(&removed.labels));
    }
    if removed.was_default {
        println!("  default cleared; set one with `chainz use CHAIN`");
    }
    Ok(0)
}

/// `@a, @b`.
fn at_labels(labels: &[String]) -> String {
    labels
        .iter()
        .map(|l| format!("@{l}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::script::{Answer, Script};
    use chainz_rpc::RpcError;
    use std::time::Duration;

    mod custom_entry {
        use super::*;
        use crate::prompt::script::Answer::{Text, Yes};
        use chainz_core::testing::TempStore;
        use chainz_testkit::Mock;
        use serde_json::json;

        /// An endpoint whose `eth_chainId` is `id`.
        fn rpc(id: u64) -> (Mock, String) {
            let mock = Mock::start(move |_| json!(format!("{id:#x}")).into());
            let url = format!("http://127.0.0.1:{}", mock.port);
            (mock, url)
        }

        fn store() -> TempStore {
            TempStore::new(
                "version = 2\n\n[chains.eth]\nid = 1\nrpc = \"a\"\n\n[chains.eth.rpcs.a]\nurl = \"https://eth.example\"\n",
                None,
            )
        }

        fn registry() -> Registry {
            Registry {
                entries: vec![],
                cache_warning: None,
            }
        }

        #[test]
        fn a_configured_id_asks_whether_it_is_a_fork() {
            let store = store();
            let (_mock, url) = rpc(1);
            // An answer is a `&'static str`.
            let typed: &'static str = Box::leak(format!(" {url} ").into_boxed_str());
            let mut script = Script::new([Text(typed), Yes(true), Text(" vnet ")]);
            let custom =
                ask_custom(&store.chainz, &AddArgs::default(), &registry(), &mut script).unwrap();
            assert_eq!(
                script.asked,
                [
                    "RPC URL",
                    "Chain ID 1 is 'eth'. Is this a fork of 'eth'?",
                    "Name"
                ]
            );
            assert_eq!(
                (custom.id, custom.parent.as_deref(), custom.name.as_str()),
                (1, Some("eth"), "vnet")
            );
            assert_eq!(custom.url, url);
            let mut script = Script::new([Text(typed), Yes(false)]);
            let err = ask_custom(&store.chainz, &AddArgs::default(), &registry(), &mut script)
                .err()
                .unwrap();
            assert_eq!(
                err.to_string(),
                "chain ID 1 is already configured as 'eth'; only a fork of it may share the ID (--parent eth)"
            );
        }

        #[test]
        fn a_new_id_asks_only_for_the_name_and_url_flags_skip_their_questions() {
            let store = store();
            let (_mock, url) = rpc(4242);
            let args = AddArgs {
                urls: vec![url.clone()],
                ..AddArgs::default()
            };
            let mut script = Script::new([Text("devnet")]);
            let custom = ask_custom(&store.chainz, &args, &registry(), &mut script).unwrap();
            assert_eq!(script.asked, ["Name"]);
            assert_eq!(
                (custom.id, custom.parent, custom.name.as_str()),
                (4242, None, "devnet")
            );
            let args = AddArgs {
                urls: vec![url],
                name: Some("dev".into()),
                ..AddArgs::default()
            };
            let mut script = Script::new([]);
            assert_eq!(
                ask_custom(&store.chainz, &args, &registry(), &mut script)
                    .unwrap()
                    .name,
                "dev"
            );
        }

        #[test]
        fn a_url_that_needs_the_chain_id_cannot_be_asked_for_it() {
            let store = store();
            let args = AddArgs {
                urls: vec!["http://127.0.0.1:1/${CHAIN_ID}".into()],
                ..AddArgs::default()
            };
            let err = ask_custom(&store.chainz, &args, &registry(), &mut Script::new([]))
                .err()
                .unwrap()
                .to_string();
            assert!(err.contains("can't hold ${CHAIN_ID}"), "{err}");
        }

        #[test]
        fn an_unreachable_url_says_so() {
            let store = store();
            let args = AddArgs {
                urls: vec!["http://127.0.0.1:1".into()],
                ..AddArgs::default()
            };
            let err = ask_custom(&store.chainz, &args, &registry(), &mut Script::new([]))
                .err()
                .unwrap()
                .to_string();
            assert!(
                err.starts_with("could not read the chain ID from http://127.0.0.1:1"),
                "{err}"
            );
        }

        #[test]
        fn the_explorer_is_optional() {
            let store = store();
            let mut script = Script::new([Text("")]);
            assert!(
                ask_explorer(&store.chainz, "vnet", &mut script)
                    .unwrap()
                    .is_none()
            );
            let mut script =
                Script::new([Text(" https://api.example/verify "), Text(""), Text("KEY")]);
            let explorer = ask_explorer(&store.chainz, "vnet", &mut script)
                .unwrap()
                .unwrap();
            assert_eq!(explorer.api, "https://api.example/verify");
            assert_eq!(explorer.url, None);
            assert_eq!(explorer.key.as_deref().map(|k| k.as_str()), Some("KEY"));
        }
    }

    fn probed(answered: bool) -> Vec<(String, ProbeResult)> {
        let result = |ms, ok: bool| ProbeResult {
            latency: Duration::from_millis(ms),
            head: ok.then_some(1),
            error: (!ok).then_some(RpcError::Connect),
        };
        vec![
            ("https://slow.example".to_string(), result(90, answered)),
            ("https://fast.example".to_string(), result(10, answered)),
        ]
    }

    #[test]
    fn the_picker_ranks_the_public_rpcs_and_offers_a_url_of_your_own() {
        let probed = probed(true);
        let mut script = Script::new([Answer::Enter]);
        assert_eq!(
            choose_active(&probed, "Ethereum", &mut script).unwrap(),
            Active::Listed("https://fast.example")
        );
        let mut script = Script::new([Answer::Pick(2), Answer::Text(" https://my.rpc/key ")]);
        assert_eq!(
            choose_active(&probed, "Ethereum", &mut script).unwrap(),
            Active::Entered("https://my.rpc/key".to_string())
        );
        assert_eq!(script.asked, ["Active RPC", "RPC URL"]);
    }

    #[test]
    fn with_no_public_rpc_to_pick_a_terminal_asks_for_a_url() {
        for probed in [probed(false), Vec::new()] {
            let mut script = Script::new([Answer::Text("https://my.rpc")]);
            assert_eq!(
                choose_active(&probed, "Ethereum", &mut script).unwrap(),
                Active::Entered("https://my.rpc".to_string())
            );
            assert_eq!(script.asked, ["RPC URL"]);
        }
        let mut script = Script::new([Answer::Text("  ")]);
        let err = choose_active(&probed(false), "Ethereum", &mut script).unwrap_err();
        assert!(ui::is_cancelled(&err));
    }

    #[test]
    fn off_a_terminal_the_fastest_answer_wins_or_it_says_to_pass_url() {
        let probed = probed(true);
        assert_eq!(
            choose_active(&probed, "Ethereum", &mut Script::off_tty()).unwrap(),
            Active::Listed("https://fast.example")
        );
        let err = choose_active(&self::probed(false), "Ethereum", &mut Script::off_tty())
            .unwrap_err()
            .to_string();
        assert_eq!(err, "no public RPC for Ethereum answered; pass --url URL");
        let err = choose_active(&[], "Ethereum", &mut Script::off_tty())
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            "chainlist lists no public HTTP RPC for Ethereum; pass --url URL"
        );
    }
}
