//! The hot path: `exec` (with no command, a subshell) and `env`. Only `chainz-core` APIs: no
//! async runtime, no sockets, no threads before `execvp`.

mod fanout;

use crate::cli::{ContextArgs, EnvArgs, ExecArgs, ShellKind};
use crate::load::open;
use crate::prompt::Ask;
use crate::select::{Missing, NAME_A_CHAIN, select_target};
use crate::ui;
use anyhow::Result;
use chainz_core::Chainz;
use chainz_core::context::{self, Context, ExecOptions, ExpandedArg, Exports};
use chainz_core::resolve::ChainRef;
use chainz_core::runtime::Runtime;
use chainz_core::signer::SystemKeyBackend;

/// The resolved context for `command`: `exec` or `env`, a picker through
/// `ask` when nothing names the chain.
fn context_for(
    command: &str,
    chainz: &Chainz,
    runtime: &Runtime,
    args: &ContextArgs,
    expose_key: bool,
    ask: &mut dyn Ask,
) -> Result<Context> {
    let off_tty = format!("pass one, {NAME_A_CHAIN}");
    let missing = Missing {
        command: &[command],
        off_tty: &off_tty,
    };
    let target = select_target(chainz, runtime, args.chain.as_deref(), ask, &missing)?;
    build(chainz, runtime, &target, args, expose_key)
}

/// The context of `target` under `args`.
fn build(
    chainz: &Chainz,
    runtime: &Runtime,
    target: &ChainRef,
    args: &ContextArgs,
    expose_key: bool,
) -> Result<Context> {
    let opts = ExecOptions {
        expose_key,
        ..ExecOptions::from(args)
    };
    context::build(chainz, runtime, target, &opts)
}

fn warn(warnings: &[String]) {
    for warning in warnings {
        eprintln!("{}", ui::ERR.warn(warning));
    }
}

/// The context's exports, with their warnings printed (`--explain` and
/// `env`, which never run anything).
fn exports(ctx: &Context) -> Result<Exports> {
    let exports = ctx.exports()?;
    warn(&exports.warnings);
    Ok(exports)
}

/// `args` expanded in `ctx`, with the expansion's warnings printed.
fn expand(
    chainz: &Chainz,
    runtime: &Runtime,
    ctx: &Context,
    args: &[String],
) -> Result<Vec<ExpandedArg>> {
    let expanded = ctx.expand(chainz, runtime, args)?;
    warn(&expanded.warnings);
    Ok(expanded.argv)
}

/// `command` ready to run in `ctx` (the key unlocked for `--expose-key`),
/// with the exports' warnings printed.
fn prepare(chainz: &Chainz, ctx: &mut Context, command: &mut std::process::Command) -> Result<()> {
    let warnings = ctx.prepare(chainz, &SystemKeyBackend, &crate::prompt::Terminal, command)?;
    warn(&warnings);
    Ok(())
}

/// The command `argv` names, ready to run in `ctx`.
fn command(
    chainz: &Chainz,
    ctx: &mut Context,
    argv: &[ExpandedArg],
) -> Result<std::process::Command> {
    let mut command = std::process::Command::new(&argv[0].value);
    command.args(argv[1..].iter().map(|a| &a.value));
    prepare(chainz, ctx, &mut command)?;
    Ok(command)
}

/// `chainz exec`: the command with the context, or with none, a subshell.
pub fn exec(args: &ExecArgs, ask: &mut dyn Ask) -> Result<i32> {
    let chainz = open()?;
    let runtime = Runtime::resolve()?;
    if let Some(chains) = fanout::chains(&chainz, args)? {
        return fanout::run(&chainz, &runtime, args, &chains);
    }
    let mut ctx = context_for(
        "exec",
        &chainz,
        &runtime,
        &args.context,
        args.expose_key,
        ask,
    )?;
    if args.command.is_empty() {
        // A subshell reads its commands from stdin: off a terminal that is
        // the caller's input, which was never meant for a shell.
        if !args.explain && !std::io::IsTerminal::is_terminal(&std::io::stdin()) {
            return Err(crate::cli::usage_error(
                &["exec"],
                "no command: pass it after `--` (a subshell opens only on a terminal)",
            ));
        }
        return shell(&chainz, ctx, args.explain);
    }
    let argv = expand(&chainz, &runtime, &ctx, &args.command)?;
    if args.explain {
        // RAW_PRIVATE_KEY shows redacted: no reason to unlock.
        print!("{}", explain(&ctx, &exports(&ctx)?, &quoted(&argv)));
        return Ok(0);
    }
    let command = command(&chainz, &mut ctx, &argv)?;
    // Opt-in (`[ui] banner = true`), and only for a person: a script's
    // stderr stays the command's own.
    if chainz.config().ui.banner && std::io::IsTerminal::is_terminal(&std::io::stderr()) {
        eprintln!("{}", ui::banner(&ctx.explain()));
    }
    run(command, &argv[0].display)
}

/// Why a command could not be started, with the shell's exit code for it:
/// 127 when it does not exist, 126 when it can't be executed.
fn spawn_error(program: &str, error: &std::io::Error) -> anyhow::Error {
    let (code, why) = match error.kind() {
        std::io::ErrorKind::NotFound => (127, "command not found".to_string()),
        std::io::ErrorKind::PermissionDenied => (126, "permission denied".to_string()),
        _ => (126, error.to_string()),
    };
    anyhow::Error::new(ui::ExitCode {
        code,
        message: format!("failed to run '{program}': {why}"),
    })
}

fn run(mut command: std::process::Command, program: &str) -> Result<i32> {
    use std::os::unix::process::CommandExt;
    // execvp: same PID; signals and the exit status belong to the command.
    let error = command.exec();
    Err(spawn_error(program, &error))
}

/// The `--explain` text; `argv` is the command line as it would run.
fn explain(ctx: &Context, exports: &Exports, argv: &str) -> String {
    use std::fmt::Write;
    let view = ctx.explain();
    let mut out = String::new();
    let fork = view
        .fork
        .map(|(parent, port)| format!(" fork of {parent} on :{port}"))
        .unwrap_or_default();
    let _ = writeln!(out, "chain     {} ({}){fork}", view.chain, view.chain_id);
    let route = if view.via_gateway {
        "via gateway"
    } else {
        "direct"
    };
    let _ = writeln!(
        out,
        "rpc       {} {} ({route})",
        view.endpoint.unwrap_or("-"),
        view.rpc
    );
    let _ = match view.signer {
        Some((name, address, backend)) => writeln!(
            out,
            "signer    {name} {} ({backend})",
            ui::cached_address(address)
        ),
        None => writeln!(out, "signer    -"),
    };
    let _ = writeln!(out, "explorer  {}", view.explorer.unwrap_or("-"));
    let _ = writeln!(out, "env");
    for var in &exports.set {
        let _ = writeln!(out, "  {}={}", var.name(), var.display());
    }
    if !exports.unset.is_empty() {
        let _ = writeln!(out, "unset     {}", exports.unset.join(" "));
    }
    let _ = writeln!(out, "argv      {argv}");
    out
}

/// `chainz exec CHAIN` with no command: `$SHELL` with the context
/// exported (the key too with `--expose-key`), until it exits.
fn shell(chainz: &Chainz, mut ctx: Context, explain_only: bool) -> Result<i32> {
    let shell = user_shell();
    if explain_only {
        print!(
            "{}",
            explain(
                &ctx,
                &exports(&ctx)?,
                &format!("{} (subshell)", shell_quote(&shell))
            )
        );
        return Ok(0);
    }
    let mut command = std::process::Command::new(&shell);
    prepare(chainz, &mut ctx, &mut command)?;
    eprintln!(
        "{} {}",
        ui::banner(&ctx.explain()),
        ui::ERR.dim(&format!(
            "· entering {} shell — ctrl-d to exit",
            ctx.chain()
        ))
    );
    command.env(
        "PS1",
        format!(
            "{} {}",
            prompt_tag(&shell, ctx.chain(), ctx.chain_id()),
            std::env::var("PS1").unwrap_or_default()
        ),
    );
    let status = command
        .status()
        .map_err(|error| spawn_error(&shell, &error))?;
    eprintln!("{}", ui::ERR.dim(&format!("left {} shell", ctx.chain())));
    Ok(crate::sys::exit_code(status))
}

/// The chain's tag before the subshell's prompt: `◆ base` in the chain's
/// colour for bash and zsh (each with its own marks around the escapes,
/// so the shell still measures the prompt right), plain `(⛓ base)` for
/// any other shell. A prompt the shell's own startup files set replaces
/// it; `CHAINZ_CHAIN` is exported for those.
fn prompt_tag(shell: &str, chain: &str, chain_id: u64) -> String {
    use chainz_core::style::{self, Caps, Colour};
    let caps = Caps::for_stream(true);
    let colour = (caps.color && caps.truecolor).then(|| style::chain_colour(chain_id, true));
    let mark = style::MARK;
    match (shell.rsplit('/').next().unwrap_or_default(), colour) {
        ("zsh", Some(Colour::Rgb((r, g, b)))) => {
            format!("%F{{#{r:02x}{g:02x}{b:02x}}}{mark} {chain}%f")
        }
        ("bash", Some(Colour::Rgb((r, g, b)))) => {
            format!("\\[\\e[38;2;{r};{g};{b}m\\]{mark} {chain}\\[\\e[0m\\]")
        }
        _ => format!("(⛓ {chain})"),
    }
}

/// `chainz env`: shell exports for `eval`.
pub fn env(args: &EnvArgs, ask: &mut dyn Ask) -> Result<i32> {
    let chainz = open()?;
    let runtime = Runtime::resolve()?;
    let ctx = context_for("env", &chainz, &runtime, &args.context, false, ask)?;
    let exports = exports(&ctx)?;
    let kind =
        args.shell.unwrap_or_else(
            || match user_shell().rsplit('/').next().unwrap_or_default() {
                "fish" => ShellKind::Fish,
                "zsh" => ShellKind::Zsh,
                _ => ShellKind::Bash,
            },
        );
    let mut out = String::new();
    for name in exports.shell_unset() {
        out.push_str(&match kind {
            ShellKind::Fish => format!("set -e {name};\n"),
            _ => format!("unset {name};\n"),
        });
    }
    for var in &exports.set {
        out.push_str(&match kind {
            ShellKind::Fish => format!("set -gx {} {};\n", var.name(), fish_quote(var.value())),
            _ => format!("export {}={};\n", var.name(), shell_quote(var.value())),
        });
    }
    print!("{out}");
    Ok(0)
}

/// The user's shell: `$SHELL`, else `sh`.
fn user_shell() -> String {
    std::env::var("SHELL").unwrap_or_else(|_| "sh".to_string())
}

/// The command line as `--explain` shows it.
fn quoted(argv: &[ExpandedArg]) -> String {
    let argv: Vec<String> = argv.iter().map(|a| shell_quote(&a.display)).collect();
    argv.join(" ")
}

/// POSIX single-quoting (only when needed).
fn shell_quote(value: &str) -> String {
    if !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"@%+=:,./-_".contains(&b))
    {
        return value.to_string();
    }
    format!("'{}'", value.replace('\'', r"'\''"))
}

fn fish_quote(value: &str) -> String {
    format!("'{}'", value.replace('\\', r"\\").replace('\'', r"\'"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_and_unrunnable_commands_have_shell_exit_codes() {
        use std::io::{Error, ErrorKind};
        let code = |kind| ui::exit_code(&spawn_error("x", &Error::from(kind)));
        assert_eq!(code(ErrorKind::NotFound), 127);
        assert_eq!(code(ErrorKind::PermissionDenied), 126);
        let error = spawn_error("nope", &Error::from(ErrorKind::NotFound));
        assert_eq!(error.to_string(), "failed to run 'nope': command not found");
    }

    #[test]
    fn quoting() {
        assert_eq!(
            shell_quote("https://x.example/v3/abc"),
            "https://x.example/v3/abc"
        );
        assert_eq!(shell_quote("a b'c"), r"'a b'\''c'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(fish_quote(r"a'b\c"), r"'a\'b\\c'");
    }
}
