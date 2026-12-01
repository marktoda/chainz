//! Terminal prompts and stdin secrets. Interrupting a prompt (Ctrl-C, Esc)
//! is [`ui::cancelled`], which exits 130.
//!
//! Interactive flows (pickers, the `update` menu, `init`, `add`)
//! ask through [`Ask`], so tests drive them with scripted answers; [`Tty`]
//! is the terminal. Core's hidden prompts (keys, passwords) take a
//! `Prompter`: [`Terminal`] on the terminal, or [`AskPrompter`] to route
//! them through an [`Ask`].

use crate::ui;
use anyhow::{Context, Result, bail};
use console::{Style, style};
use dialoguer::theme::ColorfulTheme;
use dialoguer::{Confirm, FuzzySelect, Input, MultiSelect};
use std::io::IsTerminal;
use zeroize::Zeroizing;

/// The interactivity rule: chainz asks only when the answer can come from
/// a person at a terminal. Prompts go to stderr, so stderr must be one.
/// Pickers and questions ([`Tty`]) read stdin, so stdin must be one too
/// ([`is_tty`]). Hidden prompts ([`Terminal`]) read the controlling
/// terminal instead (`/dev/tty`), so they only need it to open
/// ([`can_prompt_hidden`]): `printf %s "$KEY" | chainz signer add NAME
/// --stdin` still asks for the encryption password.
pub fn is_tty() -> bool {
    std::io::stdin().is_terminal() && std::io::stderr().is_terminal()
}

/// Whether a hidden prompt can reach the person: see [`is_tty`].
pub fn can_prompt_hidden() -> bool {
    std::io::stderr().is_terminal() && controlling_terminal_opens()
}

#[cfg(unix)]
fn controlling_terminal_opens() -> bool {
    std::fs::File::open("/dev/tty").is_ok()
}

/// rpassword reads the console on other platforms.
#[cfg(not(unix))]
fn controlling_terminal_opens() -> bool {
    true
}

/// How every prompt looks: the question behind a `◆`, the item under
/// the cursor behind a `❯`, an answered question ticked off with its
/// answer. Prompts are drawn on stderr, so the styles are stderr's.
fn theme() -> ColorfulTheme {
    let mark = |glyph: &str| style(glyph.to_string()).for_stderr();
    let plain = Style::new().for_stderr();
    ColorfulTheme {
        defaults_style: plain.clone().dim(),
        prompt_style: plain.clone().bold(),
        prompt_prefix: mark(chainz_core::style::MARK).cyan(),
        prompt_suffix: mark("›").dim(),
        success_prefix: mark("✓").green(),
        success_suffix: mark("·").dim(),
        error_prefix: mark("✗").red(),
        error_style: plain.clone().red(),
        hint_style: plain.clone().dim(),
        values_style: plain.clone().cyan(),
        active_item_style: plain.clone().cyan().bold(),
        inactive_item_style: plain.clone(),
        active_item_prefix: mark("❯").cyan(),
        inactive_item_prefix: mark(" "),
        checked_item_prefix: mark("◉").green(),
        unchecked_item_prefix: mark("◯").dim(),
        picked_item_prefix: mark("❯").cyan(),
        unpicked_item_prefix: mark(" "),
        fuzzy_cursor_style: plain.clone().reverse(),
        fuzzy_match_highlight_style: plain.yellow().bold(),
    }
}

/// Yes or no.
fn confirm(message: &str, default: bool) -> Result<bool> {
    terminal_prompt(
        Confirm::with_theme(&theme())
            .with_prompt(message)
            .default(default)
            .interact(),
    )
}

/// Whether to take an optional extra step: `--yes` accepts without asking;
/// on a terminal, ask (default no); off one, skip it and print `note`
/// (how to get it).
pub fn propose(ask: &mut dyn Ask, yes: bool, message: &str, note: &str) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    if !ask.is_interactive() {
        println!("{}", ui::dim(note));
        return Ok(false);
    }
    ask.confirm(message, false)
}

/// A removal [`confirm_removal`] asks about.
pub struct Removal<'a> {
    /// The subcommand (`["var", "rm"]`), for the usage error off a
    /// terminal.
    pub path: &'static [&'static str],
    /// The command as typed after `chainz`, for that error's message.
    pub command: String,
    /// What going ahead does: `removes variable 'X'`.
    pub does: String,
    /// The question on a terminal: `Remove variable 'X'?`.
    pub question: String,
    /// Flags it needs besides `--yes` (`--unassign`), and whether each
    /// was given. The question covers them all.
    pub flags: &'a [(&'a str, bool)],
}

impl Removal<'_> {
    /// Removing `what` (`variable 'X'`) with `chainz {path} {args}`.
    pub fn of(path: &'static [&'static str], args: &str, what: &str) -> Self {
        Removal {
            path,
            command: format!("{} {args}", path.join(" ")),
            does: format!("removes {what}"),
            question: format!("Remove {what}?"),
            flags: &[],
        }
    }
}

/// The one confirmation every `rm` goes through (`rm`, `label rm`, `var
/// rm`, `signer rm`): `--yes` (with every flag in `removal.flags`) removes
/// without asking; otherwise, on a terminal, ask the question (default
/// no; declining cancels); off one, or with `--yes` but a flag missing,
/// it is a usage error (exit 2) naming every missing flag.
pub fn confirm_removal(ask: &mut dyn Ask, yes: bool, removal: &Removal<'_>) -> Result<()> {
    let mut missing: Vec<&str> = removal
        .flags
        .iter()
        .filter(|(_, given)| !given)
        .map(|(flag, _)| *flag)
        .collect();
    if !yes {
        missing.push("--yes");
    }
    if missing.is_empty() {
        return Ok(());
    }
    if yes || !ask.is_interactive() {
        return Err(crate::cli::usage_error(
            removal.path,
            &format!(
                "`chainz {}` {}; pass {} to confirm",
                removal.command,
                removal.does,
                missing.join(" ")
            ),
        ));
    }
    if ask.confirm(&removal.question, false)? {
        Ok(())
    } else {
        Err(ui::cancelled())
    }
}

/// What Esc means in a picker ([`Ask::choose`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Esc {
    /// Leave the flow (the picker's hint says "ESC to exit").
    Exit,
    /// Go back one step, as in a `update` menu's sub-picker ("ESC:
    /// back").
    Back,
}

impl Esc {
    fn hint(self) -> &'static str {
        match self {
            Esc::Exit => "ESC to exit",
            Esc::Back => "ESC: back",
        }
    }
}

/// The questions an interactive flow asks. Every method is a cancellation
/// point: Ctrl-C or Esc is [`ui::cancelled`].
pub trait Ask {
    /// Whether questions can be asked at all (on the terminal: stdin and
    /// stderr are both terminals). Off a terminal a flow takes its
    /// non-interactive path instead of asking.
    fn is_interactive(&self) -> bool;
    /// Pick one of `items`, starting on `default`; `None` when the user
    /// pressed Esc (`esc` says what that means, for the hint).
    fn choose(
        &mut self,
        message: &str,
        items: &[String],
        default: usize,
        esc: Esc,
    ) -> Result<Option<usize>>;
    /// Pick one of `items`, starting on `default`; Esc is
    /// [`ui::cancelled`].
    fn select(&mut self, message: &str, items: &[String], default: usize) -> Result<usize> {
        self.choose(message, items, default, Esc::Exit)?
            .ok_or_else(ui::cancelled)
    }
    /// Pick any of `items` (`defaults` says which start picked).
    fn multi_select(
        &mut self,
        message: &str,
        items: &[String],
        defaults: &[bool],
    ) -> Result<Vec<usize>>;
    /// A line of text (`default` when the user just presses enter).
    fn text(&mut self, message: &str, default: Option<&str>) -> Result<String>;
    /// A hidden line (a key).
    fn secret(&mut self, message: &str) -> Result<Zeroizing<String>>;
    /// Yes or no.
    fn confirm(&mut self, message: &str, default: bool) -> Result<bool>;
}

/// [`Ask`] on the terminal.
pub struct Tty;

impl Ask for Tty {
    fn is_interactive(&self) -> bool {
        is_tty()
    }

    fn choose(
        &mut self,
        message: &str,
        items: &[String],
        default: usize,
        esc: Esc,
    ) -> Result<Option<usize>> {
        terminal_prompt(
            FuzzySelect::with_theme(&theme())
                .with_prompt(format!("{message} ({})", esc.hint()))
                .items(items)
                .default(default)
                .interact_opt(),
        )
    }

    fn multi_select(
        &mut self,
        message: &str,
        items: &[String],
        defaults: &[bool],
    ) -> Result<Vec<usize>> {
        terminal_prompt(
            MultiSelect::with_theme(&theme())
                .with_prompt(message)
                .items(items)
                .defaults(defaults)
                .interact_opt(),
        )?
        .ok_or_else(ui::cancelled)
    }

    fn text(&mut self, message: &str, default: Option<&str>) -> Result<String> {
        let theme = theme();
        let mut input = Input::<String>::with_theme(&theme)
            .with_prompt(message)
            .allow_empty(true);
        if let Some(default) = default {
            input = input.default(default.to_string());
        }
        terminal_prompt(input.interact_text())
    }

    fn secret(&mut self, message: &str) -> Result<Zeroizing<String>> {
        chainz_core::signer::Prompter::secret(&Terminal, message)
    }

    fn confirm(&mut self, message: &str, default: bool) -> Result<bool> {
        confirm(message, default)
    }
}

/// What a pick from a list ending in "Enter a URL…" gave
/// ([`pick_or_url`]).
#[derive(Debug, PartialEq, Eq)]
pub enum UrlPick {
    /// One of the items.
    Item(usize),
    /// A URL the user typed, trimmed (empty when they typed nothing).
    Url(String),
}

/// Pick one of `items` or, by an "Enter a URL…" entry after them, type a
/// URL. `None` when the user pressed Esc.
pub fn pick_or_url(
    ask: &mut dyn Ask,
    message: &str,
    items: &[String],
    default: usize,
    esc: Esc,
) -> Result<Option<UrlPick>> {
    let mut options = items.to_vec();
    options.push("Enter a URL…".to_string());
    Ok(match ask.choose(message, &options, default, esc)? {
        None => None,
        Some(i) if i < items.len() => Some(UrlPick::Item(i)),
        Some(_) => Some(UrlPick::Url(enter_url(ask)?)),
    })
}

/// A hidden answer the user may leave empty to skip: trimmed, `None` when
/// blank (an optional API key).
pub fn optional_secret(ask: &mut dyn Ask, message: &str) -> Result<Option<Zeroizing<String>>> {
    let key = ask.secret(message)?;
    let key = key.trim();
    Ok((!key.is_empty()).then(|| Zeroizing::new(key.to_string())))
}

/// An RPC URL the user types, trimmed (empty when they typed nothing).
pub fn enter_url(ask: &mut dyn Ask) -> Result<String> {
    Ok(ask.text("RPC URL", None)?.trim().to_string())
}

/// How a value piped on stdin is normalized before use.
#[derive(Clone, Copy, Debug)]
pub enum StdinTrim {
    /// Trim surrounding whitespace (keys, API tokens).
    Whitespace,
    /// Strip only the trailing newline(s) `echo` adds, preserving any other
    /// intentional whitespace (variable values).
    TrailingNewlines,
}

/// A secret a command takes as an argument, from stdin, or (where the
/// command asks for it) at a hidden prompt.
pub struct SecretInput<'a> {
    /// What it is, for the warning about an argument: `a private key`.
    pub what: &'a str,
    /// What to use instead of an argument: `--stdin or the prompt`.
    pub instead: &'a str,
    /// Its name in the error for an empty stdin: `private key`.
    pub stdin_label: &'a str,
    pub trim: StdinTrim,
}

impl SecretInput<'_> {
    /// The secret from the argument (with a warning that it shows in
    /// history and `ps`) or stdin, if either was given.
    pub fn given(&self, arg: Option<&str>, stdin: bool) -> Result<Option<Zeroizing<String>>> {
        if let Some(arg) = arg {
            warn_secret_argument(self.what, self.instead);
            return Ok(Some(Zeroizing::new(arg.to_string())));
        }
        if stdin {
            return read_stdin_secret(self.stdin_label, self.trim).map(Some);
        }
        Ok(None)
    }

    /// [`given`](Self::given), else asked at a hidden prompt as `label`;
    /// off a terminal that is a usage error of `command`: `missing`.
    pub fn given_or_asked(
        &self,
        arg: Option<&str>,
        stdin: bool,
        terminal: &dyn chainz_core::signer::Prompter,
        label: &str,
        command: &[&str],
        missing: &str,
    ) -> Result<Zeroizing<String>> {
        if let Some(secret) = self.given(arg, stdin)? {
            return Ok(secret);
        }
        if !terminal.is_interactive() {
            return Err(crate::cli::usage_error(command, missing));
        }
        terminal.secret(label)
    }
}

/// Read a secret from stdin for non-interactive use. The raw buffer is
/// zeroized; an empty result is an error naming `label`.
fn read_stdin_secret(label: &str, trim: StdinTrim) -> Result<Zeroizing<String>> {
    use std::io::Read;
    let mut raw = Zeroizing::new(String::new());
    std::io::stdin()
        .read_to_string(&mut raw)
        .with_context(|| format!("Failed to read {label} from stdin"))?;
    normalize_stdin(&raw, label, trim)
}

fn normalize_stdin(raw: &str, label: &str, trim: StdinTrim) -> Result<Zeroizing<String>> {
    let normalized = match trim {
        StdinTrim::Whitespace => raw.trim(),
        StdinTrim::TrailingNewlines => raw.trim_end_matches(['\r', '\n']),
    };
    if normalized.is_empty() {
        bail!("{label} from stdin was empty");
    }
    Ok(Zeroizing::new(normalized.to_string()))
}

/// A secret given as a command-line argument lands in shell history and is
/// visible to other local users in `ps`: say so.
fn warn_secret_argument(what: &str, instead: &str) {
    eprintln!(
        "{}",
        ui::ERR.warn(&format!(
            "{what} given as an argument is visible in shell history and `ps`; prefer {instead}"
        ))
    );
}

/// Hidden prompts on the controlling terminal, for passwords and keys
/// (rpassword never reads stdin).
pub struct Terminal;

impl chainz_core::signer::Prompter for Terminal {
    fn is_interactive(&self) -> bool {
        can_prompt_hidden()
    }

    fn secret(&self, label: &str) -> Result<Zeroizing<String>> {
        Ok(Zeroizing::new(
            rpassword::prompt_password(format!("{label}: "))
                .context("failed to read the password")?,
        ))
    }
}

/// Core's hidden prompts through an [`Ask`] (a flow that asks everything
/// else there, `init` say).
pub struct AskPrompter<'a>(std::cell::RefCell<&'a mut dyn Ask>);

impl<'a> AskPrompter<'a> {
    pub fn new(ask: &'a mut dyn Ask) -> Self {
        Self(std::cell::RefCell::new(ask))
    }
}

impl chainz_core::signer::Prompter for AskPrompter<'_> {
    fn is_interactive(&self) -> bool {
        self.0.borrow().is_interactive()
    }

    fn secret(&self, label: &str) -> Result<Zeroizing<String>> {
        self.0.borrow_mut().secret(label)
    }
}

fn terminal_prompt<T>(result: dialoguer::Result<T>) -> Result<T> {
    match result {
        Ok(value) => Ok(value),
        Err(dialoguer::Error::IO(error)) if error.kind() == std::io::ErrorKind::Interrupted => {
            Err(ui::cancelled())
        }
        Err(dialoguer::Error::IO(error)) => Err(error.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removals_ask_or_need_yes() {
        use script::{Answer::Yes, Script};
        let x = Removal::of(&["var", "rm"], "X", "variable 'X'");
        confirm_removal(&mut Script::off_tty(), true, &x).unwrap();
        let err = confirm_removal(&mut Script::off_tty(), false, &x).unwrap_err();
        assert_eq!(ui::exit_code(&err), 2);
        assert!(
            err.to_string()
                .contains("`chainz var rm X` removes variable 'X'; pass --yes to confirm"),
            "{err}"
        );
        let mut script = Script::new([Yes(true), Yes(false)]);
        confirm_removal(&mut script, false, &x).unwrap();
        let err = confirm_removal(&mut script, false, &x).unwrap_err();
        assert!(ui::is_cancelled(&err));
        assert_eq!(
            script.asked,
            ["Remove variable 'X'?", "Remove variable 'X'?"]
        );
    }

    #[test]
    fn stdin_normalization_modes() {
        let whitespace = normalize_stdin("  token \n", "API key", StdinTrim::Whitespace).unwrap();
        assert_eq!(whitespace.as_str(), "token");
        let newlines =
            normalize_stdin("  value \r\n", "Value", StdinTrim::TrailingNewlines).unwrap();
        assert_eq!(newlines.as_str(), "  value ");
        let error = normalize_stdin(" \n", "Value", StdinTrim::Whitespace).unwrap_err();
        assert_eq!(error.to_string(), "Value from stdin was empty");
    }

    #[test]
    fn a_proposal_is_skipped_off_a_terminal() {
        use script::{Answer::Yes, Script};
        let off_tty = &mut Script::off_tty();
        assert!(propose(off_tty, true, "sure?", "skipped").unwrap());
        assert!(!propose(off_tty, false, "sure?", "skipped").unwrap());
        let mut script = Script::new([Yes(true), Yes(false)]);
        assert!(propose(&mut script, false, "sure?", "skipped").unwrap());
        assert!(!propose(&mut script, false, "sure?", "skipped").unwrap());
    }
}

/// Scripted answers for tests of interactive flows.
#[cfg(test)]
pub(crate) mod script {
    use super::{Ask, Esc};
    use anyhow::Result;
    use std::collections::VecDeque;
    use zeroize::Zeroizing;

    /// One answer.
    #[derive(Debug)]
    pub(crate) enum Answer {
        /// Pick item `i` (a select).
        Pick(usize),
        /// Press enter on a select: its default.
        Enter,
        /// Press Esc on a select.
        Esc,
        /// Type this (a text or a secret).
        Text(&'static str),
        /// Yes or no (a confirm).
        Yes(bool),
    }

    /// Answers every question in order; running out, or a question of
    /// the wrong kind, is a test failure. Records what was asked.
    pub(crate) struct Script {
        answers: VecDeque<Answer>,
        interactive: bool,
        /// Every question asked, in order.
        pub(crate) asked: Vec<String>,
        /// The default each select started on, in order.
        pub(crate) defaults: Vec<usize>,
    }

    impl Script {
        pub(crate) fn new(answers: impl IntoIterator<Item = Answer>) -> Self {
            Script {
                answers: answers.into_iter().collect(),
                interactive: true,
                asked: Vec::new(),
                defaults: Vec::new(),
            }
        }

        /// No terminal: nothing may be asked.
        pub(crate) fn off_tty() -> Self {
            Script {
                interactive: false,
                ..Script::new([])
            }
        }

        /// Whether every answer was used.
        pub(crate) fn done(&self) -> bool {
            self.answers.is_empty()
        }

        fn next(&mut self, message: &str) -> Answer {
            assert!(self.interactive, "'{message}' asked off a terminal");
            self.asked.push(message.to_string());
            self.answers
                .pop_front()
                .unwrap_or_else(|| panic!("no scripted answer for '{message}'"))
        }
    }

    impl Ask for Script {
        fn is_interactive(&self) -> bool {
            self.interactive
        }
        fn choose(
            &mut self,
            message: &str,
            items: &[String],
            default: usize,
            _: Esc,
        ) -> Result<Option<usize>> {
            self.defaults.push(default);
            match self.next(message) {
                Answer::Pick(i) => {
                    assert!(i < items.len(), "'{message}' has no item {i}: {items:?}");
                    Ok(Some(i))
                }
                Answer::Enter => Ok(Some(default)),
                Answer::Esc => Ok(None),
                other => panic!("'{message}' is a select, not {other:?}"),
            }
        }
        fn multi_select(&mut self, message: &str, _: &[String], _: &[bool]) -> Result<Vec<usize>> {
            panic!("'{message}' is a multi-select: not scripted")
        }
        fn text(&mut self, message: &str, _: Option<&str>) -> Result<String> {
            match self.next(message) {
                Answer::Text(t) => Ok(t.to_string()),
                other => panic!("'{message}' is a text, not {other:?}"),
            }
        }
        fn secret(&mut self, message: &str) -> Result<Zeroizing<String>> {
            match self.next(message) {
                Answer::Text(t) => Ok(Zeroizing::new(t.to_string())),
                other => panic!("'{message}' is a secret, not {other:?}"),
            }
        }
        fn confirm(&mut self, message: &str, _: bool) -> Result<bool> {
            match self.next(message) {
                Answer::Yes(yes) => Ok(yes),
                other => panic!("'{message}' is a confirm, not {other:?}"),
            }
        }
    }
}
