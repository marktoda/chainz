//! `doctor [CHAIN] [--fix]`: files, invariants, literal credentials,
//! signers and endpoint health: the active endpoint of every chain, or,
//! for one chain, every endpoint ranked (with `--discover`, public ones
//! from chainlist first). Messages never echo URLs, header values or
//! secrets. `doctor --tokens` checks the built-in token registry instead.

mod discover;
mod endpoints;
mod probes;
mod tokens;

use crate::cli::DoctorArgs;
use crate::load::open_lenient;
use crate::ui;
use anyhow::Result;
use chainz_core::extract::{self, Location};
use chainz_core::fmt::count;
use chainz_core::labels::LabelIndex;
use chainz_core::model::{Backend, Config, Record};
use chainz_core::resolve::{self, Policy};
use chainz_core::{Chainz, paths, validate};
use indexmap::IndexMap;

#[derive(Default)]
struct Report {
    problems: usize,
    fixed: usize,
    /// `-v`: list each finding of a group.
    verbose: bool,
    /// What `--fix` would repair, when not fixing: file modes, literal
    /// credentials, active endpoints.
    would_chmod: usize,
    would_move: usize,
    would_switch: usize,
}

/// One finding on one record: the chain (or explorer) it is about, and
/// the line it prints alone.
struct Finding {
    on: String,
    alone: String,
}

/// Findings keyed by cause (what, and what is wrong with it), in
/// first-seen order: one cause across many chains prints as one line.
type Groups<T = Finding> = IndexMap<(String, String), Vec<T>>;

/// Where a group's findings are: the names when there are a few, else a
/// count (`eth, base`, `17 chains`).
fn places(findings: &[Finding], noun: &str) -> String {
    let on: Vec<&str> = findings.iter().map(|f| f.on.as_str()).collect();
    chainz_core::fmt::names_or_count(&on, noun)
}

impl Report {
    /// Report a group of problems with one cause: a single finding as its
    /// own line, more as `line(places)` (each finding under it with `-v`).
    fn problems(&mut self, findings: &[Finding], line: impl FnOnce(&str) -> String) {
        match findings {
            [] => {}
            [one] => self.problem(&one.alone),
            _ => {
                self.problems += findings.len();
                println!("{}", ui::fail(&line(&places(findings, "chain"))));
                if self.verbose {
                    for f in findings {
                        println!("    {}", ui::dim(&f.alone));
                    }
                }
            }
        }
    }

    fn ok(&self, msg: &str) {
        println!("{}", ui::success(msg));
    }
    fn problem(&mut self, msg: &str) {
        self.problems += 1;
        println!("{}", ui::fail(msg));
    }
    fn note(&self, msg: &str) {
        println!("{}", ui::warn(msg));
    }
    fn fixed(&mut self, msg: &str) {
        self.fixed += 1;
        println!("{}", ui::success(&format!("fixed: {msg}")));
    }
}

pub fn run(args: &DoctorArgs, ask: &mut dyn crate::prompt::Ask) -> Result<i32> {
    let fix = args.fix;
    if args.tokens {
        return tokens::run();
    }
    let mut chainz = open_lenient()?;
    let chain = match &args.chain {
        Some(query) => Some(
            resolve::configured(chainz.config(), query, Policy::Prefix)?
                .0
                .to_string(),
        ),
        None => None,
    };
    if args.discover
        && let Some(chain) = &chain
    {
        discover::run(&mut chainz, chain, args.refresh, args.yes, ask)?;
        println!();
    }
    let mut report = Report {
        verbose: args.verbose,
        ..Report::default()
    };

    println!("{}", ui::section("files"));
    files(&chainz, fix, &mut report);

    println!("{}", ui::section("config"));
    let secrets = match chainz.secrets() {
        Ok(secrets) => Some(secrets.clone()),
        Err(e) => {
            report.problem(&format!("{e:#}"));
            None
        }
    };
    let issues = validate::issues(chainz.config(), secrets.as_ref());
    if issues.is_empty() {
        report.ok(&format!(
            "{}, {}, {}: valid",
            count(chainz.config().chains.len(), "chain"),
            count(chainz.config().signers.len(), "signer"),
            count(secrets.as_ref().map_or(0, |s| s.vars.len()), "variable")
        ));
    }
    for issue in &issues {
        report.problem(issue);
    }
    if !issues.is_empty() {
        // Nothing below is meaningful on an invalid config, and --fix
        // could not write through validation anyway.
        println!("{}", ui::dim("fix these with `chainz edit`"));
        return Ok(1);
    }
    shadowed_tokens(chainz.config(), &report);

    println!("{}", ui::section("credentials"));
    credentials(&mut chainz, fix, &mut report)?;
    overridden_vars(&chainz, &report);

    println!("{}", ui::section("signers"));
    signers(chainz.config(), &mut report);

    match &chain {
        None => {
            println!("{}", ui::section("rpc"));
            endpoints::rpc_health(&mut chainz, fix, &mut report)?;
        }
        Some(chain) => endpoints::endpoints(&mut chainz, chain, fix, args.yes, &mut report, ask)?,
    }

    println!();
    println!("{}", report.summary(fix, chain.as_deref()));
    Ok(if report.problems > report.fixed { 1 } else { 0 })
}

impl Report {
    /// The closing line: no problems, how many were fixed, or what
    /// `--fix` would do.
    fn summary(&self, fix: bool, chain: Option<&str>) -> String {
        if self.problems == 0 {
            return ui::success("no problems found");
        }
        let problems = chainz_core::fmt::count(self.problems, "problem");
        if fix {
            return ui::fail(&format!("{problems}, {} fixed", self.fixed));
        }
        let would: Vec<String> = [
            (self.would_chmod, "fix", "file mode"),
            (self.would_move, "move", "credential"),
            (self.would_switch, "switch", "active endpoint"),
        ]
        .into_iter()
        .filter(|(n, ..)| *n > 0)
        .map(|(n, verb, noun)| format!("{verb} {}", chainz_core::fmt::count(n, noun)))
        .collect();
        if would.is_empty() {
            ui::fail(&format!("{problems}; `--fix` can't repair these"))
        } else {
            let command = match chain {
                Some(chain) => format!("chainz doctor {chain} --fix"),
                None => "chainz doctor --fix".to_string(),
            };
            ui::fail(&format!(
                "{problems}; `{command}` would {}",
                would.join(", ")
            ))
        }
    }
}

fn mode(path: &std::path::Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .ok()
        .map(|m| m.permissions().mode() & 0o777)
}

fn files(chainz: &Chainz, fix: bool, report: &mut Report) {
    let p = chainz.paths();
    if chainz.exists() {
        report.ok(&format!("config {}", p.config().display()));
    } else {
        report.note("no config.toml yet (add a chain with `chainz add`)");
    }
    for (what, path) in locations(chainz) {
        println!("  {}", ui::dim(&format!("{what:<8} {}", path.display())));
    }
    let dir = p.dir();
    if let Some(m) = mode(dir).filter(|m| !chainz_os::is_private_mode(*m)) {
        let msg = format!(
            "{} is mode {m:o}, expected {:o}",
            dir.display(),
            chainz_os::PRIVATE_DIR_MODE
        );
        report.problem(&msg);
        if !fix {
            report.would_chmod += 1;
        } else {
            match chainz_os::create_private_dir(dir) {
                Ok(()) => report.fixed(&msg),
                Err(e) => report.note(&format!("could not chmod {}: {e}", dir.display())),
            }
        }
    }
    // A loose file the user owns is tightened, as every read of it does: a
    // mode still loose after that is one chainz cannot change.
    for path in [p.secrets(), p.config()] {
        let tightened = match chainz_os::tighten_private(path) {
            Ok(Some(tightened)) => tightened,
            Ok(None) => continue,
            Err(e) => {
                report.problem(&format!("could not check {}: {e}", path.display()));
                continue;
            }
        };
        if !chainz_os::is_private_mode(tightened.mode) {
            let why = match &tightened.warning {
                Some(warning) => format!(": {}", warning.error),
                None => " (another user owns it)".to_string(),
            };
            report.problem(&format!(
                "{} is mode {:o}, expected {:o}, and could not be tightened{why}",
                path.display(),
                tightened.mode,
                chainz_os::PRIVATE_FILE_MODE
            ));
        }
    }
    if chainz.exists()
        && let Some(v1) = p.v1_source()
    {
        report.note(&format!(
            "{} is left over from v1 and ignored",
            v1.display()
        ));
    }
}

/// Every other place chainz keeps files, for the `files` section: where
/// to look, not a check (a directory that can't be resolved is left out).
fn locations(chainz: &Chainz) -> Vec<(&'static str, std::path::PathBuf)> {
    let mut out = vec![("secrets", chainz.paths().secrets().to_path_buf())];
    out.extend(paths::state_dir().ok().map(|d| ("state", d)));
    out.extend(paths::cache_dir().ok().map(|d| ("cache", d)));
    out.extend(
        chainz_core::runtime::Runtime::resolve()
            .ok()
            .map(|r| ("runtime", r.dir().to_path_buf())),
    );
    out.extend(paths::serve_log().ok().map(|f| ("serve", f)));
    out.extend(paths::fork_log("NAME").ok().map(|f| ("fork", f)));
    out
}

/// Your own labels that hide a built-in token on a configured chain: a
/// note, since shadowing is allowed but easy to forget.
fn shadowed_tokens(config: &Config, report: &Report) {
    let index = LabelIndex::new(config);
    for (token, label) in index.shadowed_tokens() {
        if let Some((chain, _)) = config.chain_by_id(token.chain_id) {
            report.note(&format!(
                "{chain}: your @{} ({}) shadows the built-in token",
                token.name, label.address
            ));
        }
    }
}

fn credentials(chainz: &mut Chainz, fix: bool, report: &mut Report) -> Result<()> {
    let config = chainz.config().clone();
    // Planning against a secrets.toml that does not parse would propose
    // variables that may already exist: report it (above) and stop here.
    let Ok(secrets) = chainz.secrets() else {
        report.note("credentials not checked: secrets.toml does not parse");
        return Ok(());
    };
    let vars = secrets.vars.clone();
    let plan = extract::plan_secret_extraction(&config, &vars, chainz.env());
    let mut found = 0;
    // Credentials in a URL that only a person can move (user info, a key
    // in the query or an unknown provider's path), one line per endpoint
    // name and kind.
    let mut manual = Groups::new();
    for (chain, c) in &config.chains {
        for (ep, e) in &c.rpcs {
            if let Some(kind) = extract::manual_credential(&e.url) {
                let problem = format!(
                    "literal credential in the URL ({kind}); move it into a variable by hand"
                );
                manual
                    .entry((format!("'{ep}'"), problem.clone()))
                    .or_default()
                    .push(Finding {
                        on: chain.clone(),
                        alone: format!(
                            "{}: {problem}",
                            Record::Endpoint {
                                chain,
                                endpoint: ep
                            }
                        ),
                    });
            }
        }
    }
    for (name, explorer) in &config.explorers {
        // Not the browser URL: an ID in a link is for whoever has the link.
        let Some(kind) = extract::manual_credential(&explorer.api) else {
            continue;
        };
        let problem =
            format!("literal credential in the URL ({kind}); move it into a variable by hand");
        let at = format!("{}.api", Record::Explorer(name));
        manual
            .entry((at.clone(), problem.clone()))
            .or_default()
            .push(Finding {
                on: name.clone(),
                alone: format!("{at}: {problem}"),
            });
    }
    // Credentials `--fix` moves, one line per record name and kind.
    let mut movable = Groups::new();
    for moved in &plan.moved {
        let (on, subject, problem) = match &moved.location {
            Location::Url { chain, endpoint } => (
                chain,
                format!("'{endpoint}'"),
                "literal API key in the URL".to_string(),
            ),
            Location::Header {
                chain,
                endpoint,
                header,
            } => (
                chain,
                format!("'{endpoint}'"),
                format!("header '{header}' holds a literal value"),
            ),
            Location::ExplorerKey { explorer } => (
                explorer,
                format!("explorers.{explorer}.key"),
                "literal API key".to_string(),
            ),
        };
        movable
            .entry((subject, problem.clone()))
            .or_default()
            .push(Finding {
                on: on.clone(),
                alone: match &moved.location {
                    Location::Header { .. } => format!("{} holds a literal value", moved.location),
                    _ => format!("{}: {problem}", moved.location),
                },
            });
    }
    for ((subject, problem), findings) in manual.iter().chain(&movable) {
        found += findings.len();
        report.problems(findings, |places| {
            format!("{subject} on {places}: {problem}")
        });
    }
    if !fix {
        report.would_move += plan.moved.len();
    }
    if found == 0 {
        report.ok("no literal credentials in config.toml");
    }
    if !fix || plan.is_empty() {
        return Ok(());
    }
    // Re-plan under the lock, against the files as they are now.
    let moved = chainz.transact(|tx| tx.extract_all_secrets())?;
    for m in moved {
        report.fixed(&m.to_string());
    }
    Ok(())
}

/// Variables the config uses whose stored value the environment overrides:
/// a note, since the environment winning is the rule but easy to forget.
fn overridden_vars(chainz: &Chainz, report: &Report) {
    // Secrets that don't parse are reported already.
    for name in chainz.overridden_vars().unwrap_or_default() {
        if !chainz.config().var_uses(name).is_empty() {
            report.note(&ui::overridden_var(name));
        }
    }
}

fn signers(config: &Config, report: &mut Report) {
    if config.signers.is_empty() {
        report.ok("no signers");
        return;
    }
    for (name, s) in &config.signers {
        match s.backend {
            Backend::Plaintext => report.problem(&format!(
                "signer '{name}' is stored in plaintext; run `chainz signer migrate {name}`"
            )),
            Backend::Keystore => {
                let path = paths::expand_tilde(s.path.as_deref().unwrap_or_default());
                if !path.exists() {
                    report.problem(&format!(
                        "signer '{name}': keystore {} does not exist",
                        path.display()
                    ));
                } else {
                    report.ok(&format!("signer '{name}' (keystore)"));
                }
            }
            b => report.ok(&format!("signer '{name}' ({b})")),
        }
        if s.address.is_none() {
            report.note(&chainz_core::model::no_cached_address(name, s.backend));
        }
    }
}
