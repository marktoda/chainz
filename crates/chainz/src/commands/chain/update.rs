//! `update [CHAIN]`: one patch to one chain, from flags or, with none on a
//! TTY, from a menu. Either way it is one `ChainEdit` applied in one
//! transaction.

use crate::cli::{UpdateArgs, usage_error};
use crate::load::open;
use crate::prompt::{Ask, Esc, SecretInput, StdinTrim, UrlPick, pick_or_url};
use crate::select::pick_chain;
use crate::{ui, view};
use anyhow::Result;
use chainz_core::model::{Config, RpcChoice};
use chainz_core::resolve::{self, Policy};
use chainz_core::secrets::Vars;
use chainz_core::tx::{ChainEdit, EditReport};
use zeroize::Zeroizing;

pub fn update(args: &UpdateArgs, ask: &mut dyn Ask) -> Result<i32> {
    let command: &[&str] = &["update"];
    let mut chainz = open()?;
    // Usage and the chain first: stdin is read only for a valid command.
    let headers = args
        .headers
        .iter()
        .map(|h| ChainEdit::parse_header(h))
        .collect::<Result<_>>()?;
    let mut flags = build_edit(args, headers);
    let menu_wanted = flags.is_empty() && !args.api_key_stdin && args.api_key.is_none();
    if !ask.is_interactive() && (args.chain.is_none() || menu_wanted) {
        return Err(usage_error(
            command,
            "off a terminal, name a chain and at least one change (on a terminal, no flags open a menu)",
        ));
    }
    let name = match &args.chain {
        Some(query) => resolve::configured(chainz.config(), query, Policy::Prefix)?
            .0
            .to_string(),
        None => pick_chain(&chainz, ask, "Chain to change")?,
    };
    // A parent named by alias or prefix is stored by its name.
    if let Some(Some(parent)) = &flags.parent {
        let parent = resolve::configured(chainz.config(), parent, Policy::Prefix)?.0;
        flags.parent = Some(Some(parent.to_string()));
    }
    flags.api_key = api_key(args)?;
    let edit = if menu_wanted {
        menu(ask, chainz.config(), &chainz.secrets()?.vars, &name)?
    } else {
        flags
    };
    if edit.is_empty() {
        println!("No changes");
        return Ok(0);
    }
    if !args.no_check {
        super::check_added(&chainz, &name, chainz.config().chain(&name)?, &edit, None)?;
    }
    let report = chainz.transact(|tx| tx.edit_chain(&name, &edit))?;
    print_report(&report);
    Ok(0)
}

/// The API key the flags give: read from stdin for `--api-key-stdin`.
fn api_key(args: &UpdateArgs) -> Result<Option<Zeroizing<String>>> {
    SecretInput {
        what: "an API key",
        instead: "--api-key-stdin",
        stdin_label: "API key",
        trim: StdinTrim::Whitespace,
    }
    .given(args.api_key.as_deref(), args.api_key_stdin)
}

/// The patch the flags ask for (empty when there are none), once the
/// header and key values are read.
fn build_edit(args: &UpdateArgs, headers: Vec<(String, String)>) -> ChainEdit {
    let either = |set: &Option<String>, clear: bool| match (set, clear) {
        (Some(value), _) => Some(Some(value.clone())),
        (None, true) => Some(None),
        (None, false) => None,
    };
    ChainEdit {
        signer: either(&args.signer, args.no_signer),
        rpc: args.rpc.clone(),
        add_rpcs: args
            .add_rpcs
            .iter()
            .map(|arg| ChainEdit::parse_add_rpc(arg))
            .collect(),
        remove_rpcs: args.rm_rpcs.clone(),
        headers,
        clear_headers: args.clear_headers,
        failover: match (args.failover.is_empty(), args.no_failover) {
            (false, _) => Some(args.failover.clone()),
            (true, true) => Some(Vec::new()),
            (true, false) => None,
        },
        explorer: either(&args.explorer, args.no_explorer),
        explorer_api: args.explorer_api.clone(),
        explorer_url: args.explorer_url.clone(),
        parent: either(&args.parent, args.no_parent),
        api_key: None,
        name: args.name.clone(),
        add_aliases: args.aliases.clone(),
        remove_aliases: args.rm_aliases.clone(),
    }
}

fn print_report(report: &EditReport) {
    if report.is_empty() {
        println!("No changes ('{}' already has these settings)", report.chain);
        return;
    }
    let created = report
        .created_explorer
        .iter()
        .map(|explorer| format!("created [explorers.{explorer}]"));
    let changes: Vec<String> = created.chain(report.changes.iter().cloned()).collect();
    println!("{}", ui::updated_chain(&report.chain, &changes));
    ui::report_moved(&report.moved);
    for warning in &report.warnings {
        eprintln!("{}", ui::ERR.warn(warning));
    }
}

// ----------------------------------------------------------------- menu

/// The menu's entries.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Rpc,
    Signer,
    Explorer,
    Name,
    Aliases,
    Done,
}

impl Field {
    const ALL: [Field; 6] = [
        Field::Rpc,
        Field::Signer,
        Field::Explorer,
        Field::Name,
        Field::Aliases,
        Field::Done,
    ];

    fn label(self) -> &'static str {
        match self {
            Field::Rpc => "RPC",
            Field::Signer => "Signer",
            Field::Explorer => "Explorer",
            Field::Name => "Name",
            Field::Aliases => "Aliases",
            Field::Done => "Done",
        }
    }

    /// Whether `edit` changes this field, and what "discard N pending
    /// changes (…)?" then calls it.
    fn pending(self, edit: &ChainEdit) -> Option<&'static str> {
        let (word, pending) = match self {
            Field::Rpc => ("RPC", edit.rpc.is_some()),
            Field::Signer => ("signer", edit.signer.is_some()),
            Field::Explorer => (
                "explorer",
                edit.explorer.is_some() || edit.api_key.is_some(),
            ),
            Field::Name => ("name", edit.name.is_some()),
            Field::Aliases => (
                "aliases",
                !edit.add_aliases.is_empty() || !edit.remove_aliases.is_empty(),
            ),
            Field::Done => return None,
        };
        pending.then_some(word)
    }
}

/// The menu over chain `name`: each pick edits one field of the
/// patch, and `Done` returns it (nothing is written until then).
///
/// Every picker starts on the field's value (pending, else current), so
/// Enter keeps it. Esc in a picker goes back to the menu with that field
/// unchanged; Esc in the menu leaves it, after asking when edits are
/// pending. After an edit the cursor is on `Done`.
/// `vars` (`secrets.toml`'s `[vars]`) match a typed URL to an endpoint.
pub(super) fn menu(
    ask: &mut dyn Ask,
    config: &Config,
    vars: &Vars,
    name: &str,
) -> Result<ChainEdit> {
    let chain = &config.chains[name];
    let mut edit = ChainEdit::default();
    let mut cursor = 0;
    loop {
        let shown = Shown::of(config, vars, name, &edit);
        let items: Vec<String> = Field::ALL
            .iter()
            .map(|field| {
                let value = match field {
                    Field::Rpc => &shown.rpc,
                    Field::Signer => &shown.signer,
                    Field::Explorer => &shown.explorer,
                    Field::Name => &shown.name,
                    Field::Aliases => &shown.aliases,
                    Field::Done => return field.label().to_string(),
                };
                format!("{:<9} {value}", field.label())
            })
            .collect();
        let Some(pick) = ask.choose(&format!("Change {name}"), &items, cursor, Esc::Exit)? else {
            let pending: Vec<&str> = Field::ALL.iter().filter_map(|f| f.pending(&edit)).collect();
            if pending.is_empty()
                || ask.confirm(
                    &format!(
                        "Discard {} ({})?",
                        chainz_core::fmt::count(pending.len(), "pending change"),
                        pending.join(", ")
                    ),
                    false,
                )?
            {
                return Err(ui::cancelled());
            }
            continue;
        };
        let before = edit.clone();
        match Field::ALL[pick] {
            Field::Done => return Ok(edit),
            Field::Rpc => {
                let options: Vec<String> = chain
                    .rpcs
                    .iter()
                    .map(|(ep, e)| {
                        format!(
                            "{} {ep}  {}",
                            view::marker(ep == &chain.rpc, chain.failover.contains(ep)),
                            chainz_core::redact::url(&e.url)
                        )
                    })
                    .collect();
                let current = match edit.rpc_choice(name, chain, vars) {
                    Ok(Some(RpcChoice::Existing(ep))) => chain.rpcs.get_index_of(&ep),
                    Ok(Some(RpcChoice::New(..))) => Some(chain.rpcs.len()),
                    _ => chain.rpcs.get_index_of(&chain.rpc),
                };
                let Some(picked) =
                    pick_or_url(ask, "Active RPC", &options, current.unwrap_or(0), Esc::Back)?
                else {
                    cursor = pick;
                    continue;
                };
                edit.rpc = match picked {
                    UrlPick::Item(i) => {
                        let ep = chain.rpcs.get_index(i).expect("picked from the list").0;
                        (*ep != chain.rpc).then(|| ep.clone())
                    }
                    // Nothing typed keeps what was pending.
                    UrlPick::Url(url) if url.is_empty() => edit.rpc.take(),
                    UrlPick::Url(url) => Some(url),
                };
            }
            Field::Signer => {
                let mut options: Vec<String> = config
                    .signers
                    .iter()
                    .map(|(n, s)| match s.address {
                        Some(address) => format!("{n}  {address}"),
                        None => n.clone(),
                    })
                    .collect();
                options.push("No signer".to_string());
                let current = edit.signer.as_ref().unwrap_or(&chain.signer);
                let current = current
                    .as_ref()
                    .and_then(|s| config.signers.get_index_of(s))
                    .unwrap_or(config.signers.len());
                let Some(pick) = ask.choose("Signer", &options, current, Esc::Back)? else {
                    cursor = pick;
                    continue;
                };
                let signer = config.signers.get_index(pick).map(|(n, _)| n.clone());
                edit.signer = (signer != chain.signer).then_some(signer);
            }
            Field::Explorer => {
                let names: Vec<String> = config
                    .explorer_choices()
                    .into_iter()
                    .map(|(name, _)| name.to_string())
                    .collect();
                let mut options = names.clone();
                options.push("No explorer".to_string());
                let current = edit.explorer.as_ref().unwrap_or(&chain.explorer);
                let current = current
                    .as_ref()
                    .and_then(|e| names.iter().position(|n| n == e))
                    .unwrap_or(names.len());
                let Some(pick) = ask.choose("Explorer", &options, current, Esc::Back)? else {
                    cursor = pick;
                    continue;
                };
                let explorer = names.get(pick).cloned();
                edit.api_key = None;
                if explorer.is_some()
                    && ask.confirm("Set its API key (stored in secrets.toml)?", false)?
                {
                    edit.api_key = crate::prompt::optional_secret(ask, "API key")?;
                }
                edit.explorer =
                    (explorer != chain.explorer || edit.api_key.is_some()).then_some(explorer);
            }
            Field::Name => {
                let new = ask.text("Chain name", Some(&shown.name))?;
                let new = new.trim();
                edit.name = (!new.is_empty() && new != name).then(|| new.to_string());
            }
            Field::Aliases => {
                let current = shown.aliases_list(chain);
                let answer = ask.text("Aliases (comma-separated)", Some(&current.join(", ")))?;
                let wanted: Vec<String> = answer
                    .split(',')
                    .map(str::trim)
                    .filter(|a| !a.is_empty())
                    .map(str::to_string)
                    .collect();
                edit.want_aliases(chain, &wanted);
            }
        }
        cursor = match edit == before {
            true => pick,
            false => Field::ALL.len() - 1,
        };
    }
}

/// What the menu shows for each field: the chain's value, or the pending
/// one.
struct Shown {
    rpc: String,
    signer: String,
    explorer: String,
    name: String,
    aliases: String,
    pending_aliases: Option<Vec<String>>,
}

impl Shown {
    fn of(config: &Config, vars: &Vars, name: &str, edit: &ChainEdit) -> Self {
        let chain = &config.chains[name];
        let or_dash = |v: Option<&str>| view::or_dash(v.unwrap_or_default());
        let pending_aliases = edit.aliases_after(name, chain);
        let aliases = pending_aliases.as_ref().unwrap_or(&chain.aliases);
        Shown {
            rpc: match edit.rpc_choice(name, chain, vars) {
                Ok(None) => chain.rpc.clone(),
                Ok(Some(RpcChoice::Existing(endpoint))) => endpoint,
                Ok(Some(RpcChoice::New(_, endpoint))) => chainz_core::redact::url(&endpoint.url),
                // Neither an endpoint nor a usable URL (`Done` reports
                // why): shown redacted, as it may hold a key.
                Err(_) => chainz_core::redact::url(edit.rpc.as_deref().unwrap_or_default()),
            },
            signer: or_dash(edit.signer.as_ref().unwrap_or(&chain.signer).as_deref()),
            explorer: or_dash(edit.explorer.as_ref().unwrap_or(&chain.explorer).as_deref()),
            name: edit.name.clone().unwrap_or_else(|| name.to_string()),
            aliases: view::or_dash(&aliases.join(", ")),
            pending_aliases,
        }
    }

    fn aliases_list(&self, chain: &chainz_core::model::Chain) -> Vec<String> {
        self.pending_aliases
            .clone()
            .unwrap_or_else(|| chain.aliases.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::script::{Answer, Script};

    fn config() -> Config {
        Config::parse(
            r#"
version = 2
[chains.eth]
id = 1
aliases = ["mainnet"]
signer = "deployer"
rpc = "llama"
[chains.eth.rpcs]
llama = "https://eth.llamarpc.com"
infura = "https://mainnet.infura.io/v3/${INFURA_KEY}"
[signers.deployer]
backend = "keystore"
path = "/k"
[signers.ops]
backend = "keystore"
path = "/o"
"#,
        )
        .unwrap()
    }

    use Answer::{Pick, Text, Yes};

    #[test]
    fn done_right_away_changes_nothing() {
        let edit = menu(&mut Script::new([Pick(5)]), &config(), &Vars::new(), "eth").unwrap();
        assert!(edit.is_empty());
    }

    #[test]
    fn the_menu_fills_one_patch() {
        let mut script = Script::new([
            Pick(0),          // RPC
            Pick(1),          // infura
            Pick(1),          // Signer
            Pick(1),          // ops
            Pick(2),          // Explorer
            Pick(0),          // etherscan (built in)
            Yes(true),        // set its key
            Text("KEY123"),   // the key
            Pick(3),          // Name
            Text("ethereum"), // new name
            Pick(4),          // Aliases
            Text("main, l1"), // mainnet dropped, two added
            Pick(5),          // Done
        ]);
        let edit = menu(&mut script, &config(), &Vars::new(), "eth").unwrap();
        assert_eq!(edit.rpc.as_deref(), Some("infura"));
        assert_eq!(edit.signer, Some(Some("ops".to_string())));
        assert_eq!(edit.explorer, Some(Some("etherscan".to_string())));
        assert_eq!(edit.api_key.as_deref().map(|k| k.as_str()), Some("KEY123"));
        assert_eq!(edit.name.as_deref(), Some("ethereum"));
        assert_eq!(edit.add_aliases, ["main", "l1"]);
        assert_eq!(edit.remove_aliases, ["mainnet"]);
        assert_eq!(script.asked.len(), 13);
    }

    /// A blank key skips it, as `init` does, rather than failing the
    /// whole edit as an empty key afterwards.
    #[test]
    fn a_blank_api_key_is_skipped() {
        let mut script = Script::new([
            Pick(2),    // Explorer
            Pick(0),    // etherscan (built in)
            Yes(true),  // set its key
            Text("  "), // nothing typed
            Pick(5),    // Done
        ]);
        let edit = menu(&mut script, &config(), &Vars::new(), "eth").unwrap();
        assert!(edit.api_key.is_none());
        assert_eq!(edit.explorer, Some(Some("etherscan".to_string())));
    }

    /// The menu previews the aliases `update` will write: without case,
    /// and never the chain's own name.
    #[test]
    fn the_alias_preview_is_what_the_edit_writes() {
        let edit = ChainEdit {
            remove_aliases: vec!["MAINNET".into()],
            add_aliases: vec![" l1 ".into(), "ETH".into(), "L1".into()],
            ..ChainEdit::default()
        };
        let shown = Shown::of(&config(), &Vars::new(), "eth", &edit);
        assert_eq!(shown.aliases, "l1");
    }

    #[test]
    fn picking_the_current_values_changes_nothing() {
        let mut script = Script::new([
            Pick(0),
            Pick(0), // llama, already active
            Pick(1),
            Pick(0), // deployer, already attached
            Pick(3),
            Text("eth"),
            Pick(4),
            Text("mainnet"),
            Pick(5),
        ]);
        assert!(
            menu(&mut script, &config(), &Vars::new(), "eth")
                .unwrap()
                .is_empty()
        );
    }

    /// The picker defaults are the current values: Enter in each changes
    /// nothing.
    #[test]
    fn enter_in_every_picker_keeps_the_current_value() {
        let config = Config::parse(
            r#"
version = 2
[chains.eth]
id = 1
signer = "ops"
explorer = "blockscout"
rpc = "infura"
[chains.eth.rpcs]
llama = "https://eth.llamarpc.com"
infura = "https://mainnet.infura.io/v3/${INFURA_KEY}"
[explorers.blockscout]
api = "https://blockscout.example/api"
[signers.deployer]
backend = "keystore"
path = "/k"
[signers.ops]
backend = "keystore"
path = "/o"
"#,
        )
        .unwrap();
        let mut script = Script::new([
            Pick(0),
            Answer::Enter, // Active RPC
            Pick(1),
            Answer::Enter, // Signer
            Pick(2),
            Answer::Enter, // Explorer
            Yes(false),    // no API key
            Pick(5),
        ]);
        assert!(
            menu(&mut script, &config, &Vars::new(), "eth")
                .unwrap()
                .is_empty()
        );
        // Menu, RPC (infura), menu, Signer (ops), menu, Explorer
        // (blockscout), menu.
        assert_eq!(script.defaults, [0, 1, 0, 1, 1, 0, 2]);
        // No signer, no explorer: the "No …" entries.
        let mut script = Script::new([Pick(1), Answer::Enter, Pick(2), Answer::Enter, Pick(5)]);
        let mut bare = config.clone();
        let eth = bare.chains.get_mut("eth").unwrap();
        eth.signer = None;
        eth.explorer = None;
        assert!(
            menu(&mut script, &bare, &Vars::new(), "eth")
                .unwrap()
                .is_empty()
        );
        // (etherscan is offered after blockscout.)
        assert_eq!(script.defaults, [0, 2, 1, 2, 2]);
    }

    #[test]
    fn esc_in_a_picker_goes_back_and_keeps_pending_edits() {
        let mut script = Script::new([
            Pick(3),
            Text("ethereum"), // Name
            Pick(1),
            Answer::Esc, // Signer: back
            Pick(0),
            Pick(1),       // infura
            Answer::Enter, // the cursor is on Done
        ]);
        let edit = menu(&mut script, &config(), &Vars::new(), "eth").unwrap();
        assert_eq!(edit.name.as_deref(), Some("ethereum"));
        assert_eq!(edit.rpc.as_deref(), Some("infura"));
        assert_eq!(edit.signer, None);
        // After the rename: Done; after Esc in Signer: Signer; after the
        // RPC pick: Done.
        assert_eq!(script.defaults, [0, 5, 0, 1, 0, 5]);
    }

    #[test]
    fn esc_in_the_menu_asks_before_discarding() {
        // Nothing pending: Esc leaves at once.
        let err = menu(
            &mut Script::new([Answer::Esc]),
            &config(),
            &Vars::new(),
            "eth",
        )
        .unwrap_err();
        assert!(ui::is_cancelled(&err));
        // Pending: asked; declining goes back to the menu.
        let mut script = Script::new([Pick(3), Text("ethereum"), Answer::Esc, Yes(false), Pick(5)]);
        let edit = menu(&mut script, &config(), &Vars::new(), "eth").unwrap();
        assert_eq!(edit.name.as_deref(), Some("ethereum"));
        assert_eq!(script.asked[3], "Discard 1 pending change (name)?");
        // Accepting discards them.
        let mut script = Script::new([Pick(3), Text("ethereum"), Answer::Esc, Yes(true)]);
        let err = menu(&mut script, &config(), &Vars::new(), "eth").unwrap_err();
        assert!(ui::is_cancelled(&err));
    }

    #[test]
    fn a_url_and_no_signer() {
        let mut script = Script::new([
            Pick(0),
            Pick(2), // Enter a URL…
            Text("https://rpc.example.org"),
            Pick(1),
            Pick(2), // No signer
            Pick(5),
        ]);
        let edit = menu(&mut script, &config(), &Vars::new(), "eth").unwrap();
        assert_eq!(edit.rpc.as_deref(), Some("https://rpc.example.org"));
        assert_eq!(edit.signer, Some(None));
    }

    #[test]
    fn a_value_sets_a_no_flag_clears_and_neither_keeps() {
        // Field-by-field wiring is covered end to end; this is the
        // three-way rule for flags that come in set/clear pairs.
        assert!(build_edit(&UpdateArgs::default(), Vec::new()).is_empty());
        let clear = UpdateArgs {
            no_signer: true,
            no_failover: true,
            no_explorer: true,
            ..UpdateArgs::default()
        };
        let edit = build_edit(&clear, Vec::new());
        assert_eq!(edit.signer, Some(None));
        assert_eq!(edit.failover, Some(Vec::new()));
        assert_eq!(edit.explorer, Some(None));
        let set = UpdateArgs {
            signer: Some("ops".into()),
            failover: vec!["llama".into()],
            ..UpdateArgs::default()
        };
        let edit = build_edit(&set, Vec::new());
        assert_eq!(edit.signer, Some(Some("ops".to_string())));
        assert_eq!(edit.failover, Some(vec!["llama".to_string()]));
    }
}
