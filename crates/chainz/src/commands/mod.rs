//! Command handlers, one module per noun, routed from [`dispatch`]. A
//! handler returns the process exit code: 0, or the code of a failure it
//! has already reported itself (`doctor`, `label 0x…`, `serve status`). Any
//! other failure is an error: `main` prints it as `error: …` and exits 1,
//! or with the code a typed error carries (`ui::exit_code`).

mod chain;
mod doctor;
mod edit;
mod exec;
mod fork;
mod init;
mod label;
mod serve;
mod signer;
mod top;
mod var;

use crate::cli::{Command, Opt};
use crate::prompt::{Ask, Tty};
use anyhow::Result;

/// Route a parsed command line to its handler.
pub fn dispatch(opt: Opt) -> Result<i32> {
    let Some(cmd) = opt.cmd else {
        return init::no_command();
    };
    let ask: &mut dyn Ask = &mut Tty;
    match cmd {
        Command::Exec(args) => exec::exec(&args, ask),
        Command::Env(args) => exec::env(&args, ask),
        Command::Use(args) => chain::use_default(&args),
        Command::Ls(args) => chain::ls(&args),
        Command::Top(args) => top::run(&args),
        Command::Serve { cmd, args } => serve::run(cmd, args),
        Command::Fork { cmd, args } => fork::run(cmd, args),
        Command::Init => init::run(ask),
        Command::Add(args) => chain::add(&args, ask),
        Command::Update(args) => chain::update(&args, ask),
        Command::Rm(args) => chain::rm(&args, ask),
        Command::Edit(args) => edit::run(&args, ask),
        Command::Signer { cmd } => signer::run(cmd, ask),
        Command::Label { cmd, args } => label::run(cmd, args, ask),
        Command::Var { cmd } => var::run(cmd, ask),
        Command::Doctor(args) => doctor::run(&args, ask),
        Command::Completions(args) => {
            crate::complete::write_loader(args.shell, &mut std::io::stdout().lock())?;
            Ok(0)
        }
    }
}
