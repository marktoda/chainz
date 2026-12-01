//! `signer …`: key references with cached addresses. Key material is only
//! read here (add, migrate) and by `exec --expose-key`.

use crate::cli::{
    JsonArgs, SignerAddArgs, SignerCommand, SignerMigrateArgs, SignerRmArgs, usage_error,
};
use crate::load::open;
use crate::prompt::{self, StdinTrim, Terminal, read_stdin_secret};
use crate::{ui, view};
use anyhow::{Context, Result, bail};
use chainz_core::model::{Backend, Signer};
use chainz_core::signer::{self, KeyBackend, Moved, NewSigner, Prompter, SystemKeyBackend};
use chainz_core::tx::Users;
use chainz_core::{Address, Chainz};
use serde::Serialize;
use zeroize::Zeroizing;

pub fn run(cmd: SignerCommand) -> Result<i32> {
    let backend = SystemKeyBackend;
    match cmd {
        SignerCommand::Add(args) => add(&mut open()?, &backend, &Terminal, &args),
        SignerCommand::Ls(args) => ls(&args),
        SignerCommand::Rm(args) => rm(&backend, &args),
        SignerCommand::Migrate(args) => migrate(&backend, &args),
    }
}

fn read_key(
    terminal: &dyn Prompter,
    name: &str,
    stdin: bool,
    key: Option<String>,
) -> Result<Zeroizing<String>> {
    if let Some(key) = key {
        prompt::warn_secret_argument("a private key", "--stdin or the prompt");
        return Ok(Zeroizing::new(key));
    }
    if stdin {
        return read_stdin_secret("private key", StdinTrim::Whitespace);
    }
    if !terminal.is_interactive() {
        return Err(usage_error(
            &["signer", "add"],
            "no key given: pipe it with --stdin",
        ));
    }
    terminal.secret(&format!("Private key for {name}: "))
}

/// `signer add`: store the key (or reference), then attach a first
/// signer to every chain that has none (unless `--no-attach`). A key or
/// password not given on the command line is asked through `prompter`.
pub fn add(
    chainz: &mut Chainz,
    backend: &dyn KeyBackend,
    prompter: &dyn Prompter,
    args: &SignerAddArgs,
) -> Result<i32> {
    let name = args.name.as_str();
    // Refuse before asking for a key; core checks again under the lock.
    chainz.config().check_new_signer(name)?;
    let kind = args.backend.map(Backend::from).unwrap_or_else(|| {
        if args.path.is_some() {
            Backend::Keystore
        } else if args.vault.is_some() || args.item.is_some() {
            Backend::OnePassword
        } else {
            signer::safe_default(backend)
        }
    });
    let address = args
        .address
        .as_deref()
        .map(|a| {
            a.parse::<Address>()
                .with_context(|| format!("--address '{a}' is not an address"))
        })
        .transpose()?;
    let key;
    let new =
        match kind {
            Backend::Keystore => NewSigner::Keystore(args.path.clone().ok_or_else(|| {
                usage_error(&["signer", "add"], "a keystore signer needs --path")
            })?),
            Backend::OnePassword => match (args.vault.clone(), args.item.clone()) {
                (Some(vault), Some(item)) => NewSigner::OnePassword { vault, item },
                _ => {
                    return Err(usage_error(
                        &["signer", "add"],
                        "a 1password signer needs --vault and --item",
                    ));
                }
            },
            Backend::Keyring | Backend::Encrypted | Backend::Plaintext => {
                key = read_key(prompter, name, args.stdin, args.key.clone())?;
                Address::from_private_key(&key)?;
                NewSigner::Key {
                    key: &key,
                    backend: kind,
                }
            }
        };
    let added = chainz.add_signer(backend, prompter, name, new, address, !args.no_attach)?;
    report_added(name, &added.signer);
    if kind == Backend::Plaintext {
        eprintln!(
            "{}",
            ui::warn(&format!("'{name}' is stored in plaintext in secrets.toml"))
        );
    }
    if !added.attached.is_empty() {
        println!(
            "Attached '{name}' to {} (chains without a signer; --no-attach to skip)",
            added.attached.join(", ")
        );
    }
    Ok(0)
}

fn report_added(name: &str, signer: &Signer) {
    println!(
        "Added signer '{name}' ({}) {}",
        signer.backend,
        view::cached_address(signer.address)
    );
}

#[derive(Serialize)]
struct SignerRow<'a> {
    name: &'a str,
    backend: &'static str,
    address: Option<String>,
    chains: Vec<&'a str>,
}

fn ls(args: &JsonArgs) -> Result<i32> {
    let json = args.json;
    let chainz = open()?;
    let config = chainz.config();
    let rows: Vec<SignerRow> = config
        .signers
        .iter()
        .map(|(name, s)| SignerRow {
            name,
            backend: s.backend.as_str(),
            address: s.address.map(|a| a.to_string()),
            chains: config.chains_using_signer(name),
        })
        .collect();
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(0);
    }
    if rows.is_empty() {
        println!("No signers. Add one with `chainz signer add NAME`.");
        return Ok(0);
    }
    let cells: Vec<[String; 4]> = rows
        .into_iter()
        .map(|r| {
            [
                r.name.to_string(),
                r.backend.to_string(),
                view::or_dash(r.address.as_deref().unwrap_or_default()),
                match r.chains.as_slice() {
                    [] => ui::dim("-"),
                    chains => chains
                        .iter()
                        .map(|chain| ui::chain_name(config, chain))
                        .collect::<Vec<_>>()
                        .join(&ui::dim(", ")),
                },
            ]
        })
        .collect();
    print!(
        "{}",
        view::table(&["NAME", "BACKEND", "ADDRESS", "CHAINS"], &cells)
    );
    Ok(0)
}

/// `signer rm`: one confirmation (or one error off a terminal naming
/// every flag it needs). On a terminal, accepting also unassigns the
/// signer from the chains that use it.
fn rm(backend: &dyn KeyBackend, args: &SignerRmArgs) -> Result<i32> {
    let name = args.name.as_str();
    let mut chainz = open()?;
    let Some(record) = chainz.config().signers.get(name).cloned() else {
        bail!("signer '{name}' not found");
    };
    let users = chainz.config().chains_using_signer(name).join(", ");
    let unassign = removal_consent(&mut prompt::Tty, name, &record, &users, args)?;
    let users = if unassign {
        Users::Unassign
    } else {
        Users::Keep
    };
    let removed = chainz.remove_signer(backend, name, users)?;
    if let Err(e) = removed.external {
        let material = record.backend.key_material().unwrap_or("its key material");
        eprintln!(
            "{}",
            ui::warn(&format!(
                "removed '{name}' from config but {material} remains: {e:#}"
            ))
        );
    }
    println!("Removed signer '{name}'");
    if !removed.unassigned.is_empty() {
        ui::warn_signerless(&removed.unassigned, &format!("'{name}' was removed"));
    }
    Ok(0)
}

/// Whether `signer rm` may go ahead, and whether to unassign: `--yes`
/// (with `--unassign` when chains use it) goes ahead; on a terminal one
/// question covers both; off one, one error names every missing flag.
fn removal_consent(
    ask: &mut dyn prompt::Ask,
    name: &str,
    record: &Signer,
    users: &str,
    args: &SignerRmArgs,
) -> Result<bool> {
    let mut does = Vec::new();
    if !users.is_empty() {
        does.push(format!("unassigns it from {users}"));
    }
    does.push(match record.backend.key_material() {
        Some(material) => format!("deletes {material}, which can't be undone"),
        None => format!("removes signer '{name}' ({} kept)", record.backend),
    });
    let question = match (users.is_empty(), record.backend.key_material()) {
        (true, Some(material)) => {
            format!("Remove signer '{name}' and delete {material}? This can't be undone")
        }
        (true, None) => format!("Remove signer '{name}'?"),
        (false, Some(material)) => format!(
            "'{name}' is used by {users}. Unassign it and delete {material}? This can't be undone"
        ),
        (false, None) => format!("'{name}' is used by {users}. Unassign and remove it?"),
    };
    let unassign = [("--unassign", args.unassign)];
    let removal = prompt::Removal {
        path: &["signer", "rm"],
        command: format!("signer rm {name}"),
        does: does.join(" and "),
        question,
        flags: if users.is_empty() { &[] } else { &unassign },
    };
    prompt::confirm_removal(ask, args.yes, &removal)?;
    Ok(!users.is_empty())
}

fn migrate(backend: &dyn KeyBackend, args: &SignerMigrateArgs) -> Result<i32> {
    let mut chainz = open()?;
    let target = args
        .to
        .map(Backend::from)
        .unwrap_or_else(|| signer::safe_default(backend));
    let all = args.all;
    let names: Vec<String> = match args.name.clone() {
        Some(n) => {
            if !chainz.config().signers.contains_key(&n) {
                bail!("signer '{n}' not found");
            }
            vec![n]
        }
        None => {
            let plain: Vec<String> = chainz
                .config()
                .signers
                .iter()
                .filter(|(_, s)| s.backend == Backend::Plaintext)
                .map(|(n, _)| n.clone())
                .collect();
            if plain.is_empty() {
                println!("No plaintext signers to migrate");
                return Ok(0);
            }
            if !all && plain.len() > 1 {
                bail!(
                    "{} plaintext signers ({}); pass a name or --all",
                    plain.len(),
                    plain.join(", ")
                );
            }
            plain
        }
    };
    if names.len() == 1 {
        migrate_one(backend, &mut chainz, &names[0], target)?;
        return Ok(0);
    }
    // Several: one failure doesn't stop the rest.
    let mut failed = Vec::new();
    for name in &names {
        if let Err(e) = migrate_one(backend, &mut chainz, name, target) {
            eprintln!("{}", ui::fail(&format!("'{name}': {e:#}")));
            failed.push(name.as_str());
        }
    }
    if !failed.is_empty() {
        bail!(
            "{} of {} signers not moved: {}",
            failed.len(),
            names.len(),
            failed.join(", ")
        );
    }
    Ok(0)
}

fn migrate_one(
    backend: &dyn KeyBackend,
    chainz: &mut Chainz,
    name: &str,
    target: Backend,
) -> Result<()> {
    match chainz.move_signer(backend, &Terminal, name, target)? {
        Moved::Already => println!("'{name}' is already {target}"),
        Moved::CachedAddress(address) => {
            println!("'{name}' is already {target}; cached its address {address}")
        }
        Moved::From(old, warning) => {
            if let Some(warning) = warning {
                eprintln!("{}", ui::warn(&warning));
            }
            println!("Moved '{name}' from {old} to {target}");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::prompt::script::{Answer::Yes, Script};

    fn args(unassign: bool, yes: bool) -> SignerRmArgs {
        SignerRmArgs {
            name: "deployer".into(),
            unassign,
            yes,
        }
    }

    /// Off a terminal one error names every flag; on one, one question
    /// covers unassigning and deleting.
    #[test]
    fn signer_rm_asks_once_or_names_every_flag() {
        let key = Signer::new(Backend::Plaintext, None);
        let err = |args: &SignerRmArgs, users: &str| {
            let err =
                removal_consent(&mut Script::off_tty(), "deployer", &key, users, args).unwrap_err();
            assert_eq!(ui::exit_code(&err), 2, "a usage error");
            err.to_string().lines().next().unwrap().to_string()
        };
        let both = err(&args(false, false), "base, op");
        assert!(
            both.ends_with("; pass --unassign --yes to confirm"),
            "{both}"
        );
        assert!(
            both.contains("unassigns it from base, op and deletes its key in secrets.toml"),
            "{both}"
        );
        assert!(err(&args(true, false), "base").ends_with("; pass --yes to confirm"));
        assert!(err(&args(false, true), "base").ends_with("; pass --unassign to confirm"));
        assert!(err(&args(false, false), "").ends_with("; pass --yes to confirm"));
        let ok = |args: &SignerRmArgs, users: &str| {
            removal_consent(&mut Script::off_tty(), "deployer", &key, users, args).unwrap()
        };
        assert!(ok(&args(true, true), "base"));
        assert!(!ok(&args(false, true), ""));

        let mut script = Script::new([Yes(true)]);
        assert!(
            removal_consent(
                &mut script,
                "deployer",
                &key,
                "base, op",
                &args(false, false)
            )
            .unwrap()
        );
        assert_eq!(
            script.asked,
            [
                "'deployer' is used by base, op. Unassign it and delete its key in secrets.toml? This can't be undone"
            ]
        );
        let mut script = Script::new([Yes(false)]);
        let err =
            removal_consent(&mut script, "deployer", &key, "", &args(false, false)).unwrap_err();
        assert!(ui::is_cancelled(&err));
    }
}
