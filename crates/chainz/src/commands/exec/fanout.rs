//! `exec` on several chains at once: `chainz x eth,base,arb -- CMD`, or
//! `--all`. The command runs once per chain, all at the same time, each
//! with its own chain's context and `@token`s.
//!
//! Unlike `exec` on one chain this cannot `execvp`: chainz stays, starts
//! a child per chain with stdin closed, and relays their output a line at
//! a time behind the chain's name. Output keeps the order the chains were
//! given in: the first chain still running is relayed live, the later
//! ones are held until their turn. The exit code is 0 when every chain's
//! command succeeded, else that of the first chain (in order) that
//! failed.

use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

use anyhow::Result;
use chainz_core::Chainz;
use chainz_core::context::Expander;
use chainz_core::runtime::Runtime;
use chainz_core::signer::SystemKeyBackend;

use super::{context_for, explain, exports, shell_quote, spawn_error};
use crate::cli::{ContextArgs, ExecArgs, usage_error};
use crate::ui;

/// The chains to fan out over, when `args` asks for more than one:
/// `--all` is every configured chain, in config order; a chain argument
/// with a comma is a list (unless it is one chain's alias, which may
/// contain one).
pub(super) fn chains(chainz: &Chainz, args: &ExecArgs) -> Result<Option<Vec<String>>> {
    let config = chainz.config();
    if args.all {
        if args.context.chain.is_some() {
            return Err(usage_error(
                &["exec"],
                "--all runs on every chain: pass it without a chain",
            ));
        }
        if config.chains.is_empty() {
            anyhow::bail!("{}", chainz_core::resolve::NO_CHAINS);
        }
        return Ok(Some(config.chains.keys().cloned().collect()));
    }
    let Some(query) = &args.context.chain else {
        return Ok(None);
    };
    // One chain, the hot path, leaves here without looking at the config.
    if !query.contains(',') {
        return Ok(None);
    }
    let is_alias = config
        .chains
        .values()
        .flat_map(|c| &c.aliases)
        .any(|alias| alias.eq_ignore_ascii_case(query));
    if is_alias {
        return Ok(None);
    }
    let names: Vec<String> = query
        .split(',')
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_string)
        .collect();
    Ok((!names.is_empty()).then_some(names))
}

/// One chain's command, ready to start, or why it can't be.
struct Job {
    /// The chain's name (as asked for, when it did not resolve).
    name: String,
    /// Its chain ID, for its colour.
    id: Option<u64>,
    /// The command with the chain's context, and its program name for
    /// errors.
    command: Result<(Command, String)>,
}

/// Which of a child's streams a line came from.
#[derive(Clone, Copy)]
enum Stream {
    Out,
    Err,
}

enum Event {
    /// A line (with its newline, unless the stream ended without one).
    Line(usize, Stream, Vec<u8>),
    /// The chain's command ended with this exit code after this long.
    Done(usize, i32, Duration),
}

/// Run `args.command` on each of `queries`.
pub(super) fn run(
    chainz: &Chainz,
    runtime: &Runtime,
    args: &ExecArgs,
    queries: &[String],
) -> Result<i32> {
    if args.command.is_empty() {
        return Err(usage_error(
            &["exec"],
            "no command: a subshell opens for one chain; pass a command after `--`",
        ));
    }
    if args
        .context
        .rpc
        .as_deref()
        .is_some_and(|r| r.contains("://"))
    {
        return Err(usage_error(
            &["exec"],
            "--rpc URL is one chain's endpoint; with several chains pass an endpoint name",
        ));
    }
    if args.explain {
        return explain_each(chainz, runtime, args, queries);
    }
    let mut jobs: Vec<Job> = Vec::new();
    for query in queries {
        let job = prepare(chainz, runtime, args, query);
        // `eth,1` is one chain.
        if !jobs.iter().any(|j| j.id.is_some() && j.name == job.name) {
            jobs.push(job);
        }
    }
    relay(jobs)
}

/// The context of `query` for this run.
fn context(
    chainz: &Chainz,
    runtime: &Runtime,
    args: &ExecArgs,
    query: &str,
) -> Result<chainz_core::context::Context> {
    let one = ContextArgs {
        chain: Some(query.to_string()),
        ..args.context.clone()
    };
    context_for("exec", chainz, runtime, &one, args.expose_key)
}

fn prepare(chainz: &Chainz, runtime: &Runtime, args: &ExecArgs, query: &str) -> Job {
    let mut ctx = match context(chainz, runtime, args, query) {
        Ok(ctx) => ctx,
        Err(error) => {
            return Job {
                name: query.to_string(),
                id: None,
                command: Err(error),
            };
        }
    };
    let command = (|| {
        let expander = Expander::new(chainz, runtime, &ctx, args.context.direct);
        let argv = expander.expand_args(&args.command)?;
        for warning in expander.warnings() {
            eprintln!("{}", ui::ERR.warn(&warning));
        }
        ctx.unlock_key(chainz, &SystemKeyBackend, &crate::prompt::Terminal)?;
        let mut command = Command::new(&argv[0].value);
        command.args(argv[1..].iter().map(|a| &a.value));
        exports(&ctx)?.apply(&mut command)?;
        Ok((command, argv[0].display.clone()))
    })();
    Job {
        name: ctx.chain().to_string(),
        id: Some(ctx.chain_id()),
        command,
    }
}

/// `--explain` for each chain, under its name.
fn explain_each(
    chainz: &Chainz,
    runtime: &Runtime,
    args: &ExecArgs,
    queries: &[String],
) -> Result<i32> {
    for (i, query) in queries.iter().enumerate() {
        let ctx = context(chainz, runtime, args, query)?;
        let expander = Expander::new(chainz, runtime, &ctx, args.context.direct);
        let argv: Vec<String> = expander
            .expand_args(&args.command)?
            .iter()
            .map(|a| shell_quote(&a.display))
            .collect();
        if i > 0 {
            println!();
        }
        print!("{}", explain(&ctx, &exports(&ctx)?, &argv.join(" ")));
    }
    Ok(0)
}

/// Start every job and relay their output in order; the exit code.
fn relay(jobs: Vec<Job>) -> Result<i32> {
    let started = Instant::now();
    let width = jobs
        .iter()
        .map(|j| console::measure_text_width(&j.name))
        .max()
        .unwrap_or(0);
    let prefixes: Vec<[String; 2]> = jobs
        .iter()
        .map(|j| {
            [
                prefix(&j.name, j.id, width, ui::Stream::Out),
                prefix(&j.name, j.id, width, ui::ERR),
            ]
        })
        .collect();
    let names: Vec<String> = jobs.iter().map(|j| j.name.clone()).collect();
    let n = jobs.len();
    // What each chain has said while it waits its turn, and how it ended.
    let mut held: Vec<Vec<(Stream, Vec<u8>)>> = vec![Vec::new(); n];
    let mut ended: Vec<Option<(i32, Duration)>> = vec![None; n];

    let (tx, rx) = mpsc::channel();
    for (i, job) in jobs.into_iter().enumerate() {
        let spawned = job.command.and_then(|(mut command, program)| {
            command
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .map_err(|error| spawn_error(&program, &error))
        });
        match spawned {
            Ok(child) => watch(i, child, tx.clone()),
            Err(error) => {
                held[i].push((
                    Stream::Err,
                    format!("{}\n", ui::error_text(&error)).into_bytes(),
                ));
                ended[i] = Some((ui::exit_code(&error), Duration::ZERO));
            }
        }
    }
    drop(tx);

    let emit = |i: usize, stream: Stream, line: &[u8]| {
        let newline: &[u8] = if line.ends_with(b"\n") { b"" } else { b"\n" };
        // A reader that went away (`| head`) is not this command's
        // failure: the chains still run to their end.
        let _ = match stream {
            Stream::Out => {
                let mut out = std::io::stdout().lock();
                out.write_all(prefixes[i][0].as_bytes())
                    .and_then(|()| out.write_all(line))
                    .and_then(|()| out.write_all(newline))
            }
            Stream::Err => {
                let mut err = std::io::stderr().lock();
                err.write_all(prefixes[i][1].as_bytes())
                    .and_then(|()| err.write_all(line))
                    .and_then(|()| err.write_all(newline))
            }
        };
    };
    // `current` is the chain being relayed live: everything before it has
    // ended and been printed.
    let mut current = 0;
    let settle = |current: &mut usize,
                  held: &mut Vec<Vec<(Stream, Vec<u8>)>>,
                  ended: &[Option<(i32, Duration)>]| {
        while *current < n {
            for (stream, line) in held[*current].drain(..) {
                emit(*current, stream, &line);
            }
            if ended[*current].is_none() {
                break;
            }
            *current += 1;
        }
    };
    settle(&mut current, &mut held, &ended);
    for event in rx {
        match event {
            Event::Line(i, stream, line) if i == current => emit(i, stream, &line),
            Event::Line(i, stream, line) => held[i].push((stream, line)),
            Event::Done(i, code, took) => {
                ended[i] = Some((code, took));
                settle(&mut current, &mut held, &ended);
            }
        }
    }

    let failed: Vec<(usize, i32)> = ended
        .iter()
        .enumerate()
        .filter_map(|(i, end)| {
            end.filter(|(code, _)| *code != 0)
                .map(|(code, _)| (i, code))
        })
        .collect();
    for (i, code) in &failed {
        ui::err_line(&ui::ERR.fail(&format!("{}: exit {code}", names[*i])));
    }
    if failed.is_empty() && std::io::stderr().is_terminal() {
        ui::err_line(&summary(n, started.elapsed()));
    }
    Ok(failed.first().map_or(0, |(_, code)| *code))
}

/// Relay `child`'s output and its end as [`Event`]s, from threads of its
/// own.
fn watch(i: usize, mut child: std::process::Child, tx: Sender<Event>) {
    let started = Instant::now();
    let out = child
        .stdout
        .take()
        .map(|s| pump(i, Stream::Out, s, tx.clone()));
    let err = child
        .stderr
        .take()
        .map(|s| pump(i, Stream::Err, s, tx.clone()));
    std::thread::spawn(move || {
        for reader in [out, err].into_iter().flatten() {
            let _ = reader.join();
        }
        let code = match child.wait() {
            Ok(status) => crate::sys::exit_code(status),
            Err(_) => 1,
        };
        let _ = tx.send(Event::Done(i, code, started.elapsed()));
    });
}

/// What goes before each line a chain's command prints: on a terminal
/// `◆ name │ ` in the chain's colour, padded to `width` so the lines form a
/// column; `name<TAB>` otherwise, for `cut` and `awk`.
fn prefix(name: &str, id: Option<u64>, width: usize, stream: ui::Stream) -> String {
    let attended = match stream {
        ui::Stream::Out => ui::rich(),
        ui::Stream::Err => std::io::stderr().is_terminal(),
    };
    if !attended {
        return format!("{name}\t");
    }
    let tag = format!("{} {name}", chainz_core::style::MARK);
    let tag = match id {
        Some(id) => stream.chain(id, &tag),
        None => stream.dim(&tag),
    };
    let pad = " ".repeat(width.saturating_sub(console::measure_text_width(name)));
    format!("{tag}{pad} {} ", stream.faint("│"))
}

/// The closing line of a fan-out that succeeded everywhere, for stderr.
fn summary(chains: usize, took: Duration) -> String {
    let took = chainz_core::fmt::latency(chainz_os::millis(took));
    let count = chainz_core::fmt::count(chains, "chain");
    ui::ERR.success(&ui::ERR.dim(&format!("{count} in {took}")))
}

/// Send `source` on a line at a time until it ends.
fn pump(
    i: usize,
    stream: Stream,
    source: impl Read + Send + 'static,
    tx: Sender<Event>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(source);
        loop {
            let mut line = Vec::new();
            match reader.read_until(b'\n', &mut line) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(Event::Line(i, stream, line)).is_err() {
                        break;
                    }
                }
            }
        }
    })
}
