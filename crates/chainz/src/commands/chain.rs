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
use chainz_core::model::{Chain, Endpoint};
use chainz_core::resolve::{self, Policy};
use chainz_core::tx::{Attach, ChainEdit, EndpointRole};
use chainz_core::{chains, names};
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
}

impl Found {
    fn id(&self) -> u64 {
        match self {
            Found::Offline { id, .. } => *id,
            Found::Listed(entry) => entry.chain_id,
        }
    }

    fn entry(&self) -> Option<&ChainlistEntry> {
        match self {
            Found::Offline { cached, .. } => cached.as_ref(),
            Found::Listed(entry) => Some(entry),
        }
    }
}

/// Look the chain up as `source` says.
fn find_chain(args: &AddArgs, source: ChainSource, ask: &mut dyn Ask) -> Result<Found> {
    if let ChainSource::Offline { id } = source {
        let cached = chainlist::read_cache(&chainz_core::paths::cache_dir()?)
            .and_then(|all| all.into_iter().find(|e| e.chain_id == id));
        return Ok(Found::Offline { id, cached });
    }
    let registry = net::chainlist(args.refresh).context(ChainlistUnavailable)?;
    let entry = match &args.chain {
        Some(q) => find_in_chainlist(&registry, q)?.clone(),
        None => {
            let items: Vec<String> = registry
                .entries
                .iter()
                .map(|e| format!("{} ({})", e.name, e.chain_id))
                .collect();
            registry.entries[ask.select("Chain to add", &items, 0)?].clone()
        }
    };
    Ok(Found::Listed(entry))
}

/// `add`: find the chain, pick its endpoints, and insert it with the
/// default signer and explorer attached (unless `--no-signer`).
pub fn add(args: &AddArgs, ask: &mut dyn Ask) -> Result<i32> {
    add_to(&mut open()?, args, ask)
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
    let found = find_chain(args, source, ask)?;
    let id = found.id();
    let parent = parent.map(|(name, _)| name);
    let short = args
        .name
        .clone()
        .or_else(|| names::default_chain_name(id, found.entry().map(|e| e.name.as_str())))
        .ok_or_else(|| anyhow!("chain {id} has no built-in short name; pass --name"))?;
    chainz
        .config()
        .check_new_chain(&short, id, parent.as_deref(), args.signer.as_deref())?;

    // The URLs, active first. The active one is checked unless it
    // answered the ranking probe.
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
    let endpoints = ChainEdit {
        rpc: Some(urls[0].clone()),
        add_rpcs: urls[1..].iter().map(|url| (None, url.clone())).collect(),
        ..ChainEdit::default()
    };

    let aliases: Vec<String> = found
        .entry()
        .map(|e| e.name.clone())
        .filter(|n| !n.eq_ignore_ascii_case(&short))
        .into_iter()
        // Only a name no configured chain has (as its name or an alias,
        // in any case): the collision validation would refuse.
        .filter(|alias| matches!(resolve::exact(chainz.config(), alias), Ok(None)))
        .collect();
    let attach = if args.no_signer {
        Attach::ExplorerOnly
    } else {
        Attach::Defaults
    };
    let new = Chain {
        id,
        aliases,
        parent: parent.clone(),
        signer: args.signer.clone(),
        explorer: None,
        rpc: String::new(),
        failover: vec![],
        rpcs: Default::default(),
    };
    if check_active && !args.no_check {
        check_added(chainz, &short, &new, &endpoints, Some(EndpointRole::Active))?;
    }
    let (report, attached) = chainz.transact(|tx| {
        let attached = tx.insert_chain(&short, &new, attach)?;
        Ok((tx.edit_chain(&short, &endpoints)?, attached))
    })?;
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
    ui::report_moved(&report.moved);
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
