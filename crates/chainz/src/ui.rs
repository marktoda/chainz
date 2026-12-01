//! The single output vocabulary for chainz. Status and heading lines go
//! through these helpers so glyphs and palette stay coherent; tables and
//! the chain views live in `view`. Text is styled for the stream it is
//! printed on ([`Stream`]): a warning on stderr is `ui::ERR.warn(…)`.
//! `console` styles only when that stream is a TTY, and honors NO_COLOR
//! ([`set_colours`]).
//!
//! Errors that pick their own exit code are typed here: [`Cancelled`]
//! (130) and [`ExitCode`] (for example 127 for a command that does not
//! exist); a `clap::Error` (a handler's usage error) prints as clap's do
//! and exits 2. `main` maps them.

use chainz_core::fmt::Spark;
use chainz_core::model::Config;
use chainz_core::style::Rgb;
use chainz_core::style::{self, Colour};
use console::{StyledObject, style};

#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Cancelled")
    }
}

impl std::error::Error for Cancelled {}

pub fn cancelled() -> anyhow::Error {
    anyhow::Error::new(Cancelled)
}

pub fn is_cancelled(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Cancelled>().is_some()
}

/// An error that exits with a specific code instead of 1.
#[derive(Debug)]
pub struct ExitCode {
    /// The process exit code.
    pub code: i32,
    /// What went wrong.
    pub message: String,
}

impl std::fmt::Display for ExitCode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExitCode {}

/// The exit code an error asks for: 130 when cancelled, 0 for a closed
/// stdout (the reader went away: not a failure), an [`ExitCode`]'s own,
/// else 1.
pub fn exit_code(error: &anyhow::Error) -> i32 {
    if is_cancelled(error) {
        130
    } else if is_broken_pipe(error) {
        0
    } else if let Some(exit) = error.downcast_ref::<ExitCode>() {
        exit.code
    } else if let Some(usage) = error.downcast_ref::<clap::Error>() {
        usage.exit_code()
    } else {
        1
    }
}

/// Print a command's error on stderr: `Cancelled` for a cancellation,
/// a usage error as clap prints its own, nothing for a closed stdout
/// (`chainz … | head`), else `error: …`.
pub fn report(error: &anyhow::Error) {
    if let Some(usage) = error.downcast_ref::<clap::Error>() {
        let _ = usage.print();
    } else if !is_broken_pipe(error) {
        eprintln!("{}", error_text(error));
    }
}

/// How [`report`] words an error, unstyled: `Cancelled`, a usage error's
/// own text (it already starts `error:`), else `error: …`.
pub fn error_text(error: &anyhow::Error) -> String {
    if is_cancelled(error) {
        "Cancelled".to_string()
    } else if let Some(usage) = error.downcast_ref::<clap::Error>() {
        usage.to_string().trim_end().to_string()
    } else {
        format!("error: {error:#}")
    }
}

/// Whether `error` comes from writing to a closed pipe.
pub fn is_broken_pipe(error: &anyhow::Error) -> bool {
    error.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe)
    })
}

/// Make a closed stdout or stderr (`chainz ls eth | head`) end a short
/// command quietly with exit 0, as [`exit_code`] does for an error:
/// `println!` panics on a broken pipe, and this hook turns that panic on
/// the main thread into a silent exit. Every other panic goes to the
/// previous hook.
///
/// `process::exit` skips `Drop`, so `main` does not install it for the
/// long-running commands (see [`crate::cli::Command::runs_long`]): they
/// own files, ports and child processes that `Drop` releases, and write
/// their notices with [`err_line`] / [`out_line`], which never panic.
pub fn exit_quietly_on_broken_pipe() {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let main = std::thread::current().name() == Some("main");
        if main && is_broken_pipe_panic(panic_message(info.payload())) {
            std::process::exit(0);
        }
        previous(info);
    }));
}

/// `eprintln!` that ignores a closed stderr: for long-running commands,
/// which must reach their cleanup whatever happens to the terminal.
pub fn err_line(text: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "{text}");
}

/// `println!` that ignores a closed stdout, like [`err_line`].
pub fn out_line(text: &str) {
    use std::io::Write;
    let _ = writeln!(std::io::stdout(), "{text}");
}

fn panic_message(payload: &(dyn std::any::Any + Send)) -> &str {
    payload
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| payload.downcast_ref::<&str>().copied())
        .unwrap_or_default()
}

/// Whether a panic message is std's "failed printing to stdout: Broken
/// pipe (os error 32)" (or stderr).
fn is_broken_pipe_panic(message: &str) -> bool {
    message.starts_with("failed printing to std") && message.contains("Broken pipe")
}

/// Turn colour on or off for stdout and stderr, once at startup.
pub fn set_colours() {
    let env = ColourEnv {
        caps: style::Caps::from_env(),
        dumb: console::is_dumb(),
        clicolor: std::env::var("CLICOLOR").ok(),
        clicolor_force: std::env::var("CLICOLOR_FORCE").ok(),
    };
    let (colour, truecolor) = env.on(console::Term::stdout().is_term());
    console::set_colors_enabled(colour);
    console::set_true_colors_enabled(truecolor);
    let (colour, truecolor) = env.on(console::Term::stderr().is_term());
    console::set_colors_enabled_stderr(colour);
    console::set_true_colors_enabled_stderr(truecolor);
}

/// What decides whether a stream is coloured: `console`'s own rule, but
/// with `NO_COLOR` read as [`style::Caps`] reads it, so an empty one leaves
/// colour on (no-color.org; `console` turns it off for any value).
struct ColourEnv {
    caps: style::Caps,
    /// `TERM=dumb`.
    dumb: bool,
    clicolor: Option<String>,
    clicolor_force: Option<String>,
}

impl ColourEnv {
    /// Colour, and 24-bit colour, for a stream that is a `terminal` or not.
    fn on(&self, terminal: bool) -> (bool, bool) {
        let colour_terminal = terminal && self.caps.color && !self.dumb;
        let forced = self.clicolor_force.as_deref().is_some_and(|v| v != "0");
        let colour = (colour_terminal && self.clicolor.as_deref() != Some("0")) || forced;
        (colour, colour_terminal && self.caps.truecolor)
    }
}

/// Whether stdout is a person's terminal. There the designed look is
/// drawn (chain colours, sparklines, latency bars); piped or redirected
/// output keeps the plain tables, so scripts read what they always did.
pub fn rich() -> bool {
    Stream::Out.attended()
}

/// The stream a styled text is printed on. Styling follows that stream:
/// colour only when it is a terminal (and `NO_COLOR` is unset), 24-bit only
/// where that terminal says it takes it. [`warn`], [`fail`], [`success`],
/// [`dim`] and [`faint`] are for stdout; text for stderr is styled with
/// [`ERR`] (`ui::ERR.warn(…)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stream {
    Out,
    Err,
}

/// Styles for text printed on stderr.
pub const ERR: Stream = Stream::Err;

impl Stream {
    /// Whether this stream is a terminal (someone is reading it).
    pub fn attended(self) -> bool {
        match self {
            Stream::Out => console::user_attended(),
            Stream::Err => console::user_attended_stderr(),
        }
    }

    /// `text`, to style for this stream.
    pub fn style<D>(self, text: D) -> StyledObject<D> {
        match self {
            Stream::Out => style(text),
            Stream::Err => style(text).for_stderr(),
        }
    }

    fn truecolor(self) -> bool {
        match self {
            Stream::Out => console::true_colors_enabled(),
            Stream::Err => console::true_colors_enabled_stderr(),
        }
    }

    fn paint<D>(self, text: StyledObject<D>, colour: Colour) -> StyledObject<D> {
        match colour {
            Colour::Rgb((r, g, b)) => text.true_color(r, g, b),
            Colour::Indexed(n) => text.color256(n),
        }
    }

    /// `text` in chain `id`'s colour, as a styled object to build on.
    fn chain_style<D>(self, id: u64, text: D) -> StyledObject<D> {
        self.paint(self.style(text), style::chain_colour(id, self.truecolor()))
    }

    /// `text` in an RGB colour: 24-bit where the terminal takes it, else the
    /// nearest of the 256.
    pub fn rgb(self, text: &str, rgb: Rgb) -> String {
        self.paint(self.style(text), style::rgb(rgb, self.truecolor()))
            .to_string()
    }

    /// `text` in chain `id`'s colour.
    pub fn chain(self, id: u64, text: &str) -> String {
        self.chain_style(id, text).to_string()
    }

    pub fn success(self, msg: &str) -> String {
        format!("{} {msg}", self.style("✓").green())
    }

    pub fn warn(self, msg: &str) -> String {
        format!("{} {msg}", self.style("⚠").yellow())
    }

    pub fn fail(self, msg: &str) -> String {
        format!("{} {msg}", self.style("✗").red())
    }

    pub fn dim(self, msg: &str) -> String {
        self.style(msg).dim().to_string()
    }

    /// Structure that should recede: rules, bar tracks, empty cells.
    pub fn faint(self, msg: &str) -> String {
        self.style(msg).color256(style::FAINT).to_string()
    }
}

/// `text` in an RGB colour, for stdout.
pub fn rgb(text: &str, rgb: Rgb) -> String {
    Stream::Out.rgb(text, rgb)
}

/// `text` in chain `id`'s colour, for stdout.
pub fn chain_colored(id: u64, text: &str) -> String {
    Stream::Out.chain(id, text)
}

/// A chain's mark in its colour, for stdout.
pub fn chain_mark(id: u64) -> String {
    chain_colored(id, style::MARK)
}

/// `name` in its chain's colour when it is a configured chain and stdout
/// is a person's terminal ([`rich`]); as it is otherwise (`*`, a fork, a
/// pipe).
pub fn chain_name(config: &Config, name: &str) -> String {
    match config.chains.get(name) {
        Some(chain) if rich() => chain_colored(chain.id, name),
        _ => name.to_string(),
    }
}

/// `text` shaded from one colour to another, a character at a time.
fn gradient(text: &str, from: Rgb, to: Rgb) -> String {
    let last = text.chars().count().saturating_sub(1).max(1) as f64;
    let mix = |a: u8, b: u8, t: f64| (f64::from(a) + (f64::from(b) - f64::from(a)) * t) as u8;
    text.chars()
        .enumerate()
        .map(|(i, c)| {
            let t = i as f64 / last;
            let shade = (
                mix(from.0, to.0, t),
                mix(from.1, to.1, t),
                mix(from.2, to.2, t),
            );
            match c {
                ' ' => " ".to_string(),
                _ => rgb(c.encode_utf8(&mut [0; 4]), shade),
            }
        })
        .collect()
}

/// The two ends of the wordmark's gradient.
const WORDMARK: (Rgb, Rgb) = ((255, 95, 210), (125, 207, 255));

/// `chainz` in block letters over a chain, shaded pink to blue: the head
/// of the top-level help and of `init`, on a person's terminal.
pub fn wordmark() -> String {
    let (from, to) = WORDMARK;
    [
        "█▀▀ █ █ ▄▀█ █ █▄ █ ▀█",
        "█▄▄ █▀█ █▀█ █ █ ▀█ █▄",
        "━━━━━━━━━━━━━━━━━━━━━",
    ]
    .map(|line| gradient(line, from, to))
    .join("\n")
}

/// The one line `exec` prints on stderr before a command when `[ui]
/// banner` is on: the chain in its colour, then its ID, endpoint and
/// wallet.
pub fn banner(context: &chainz_core::context::Explain<'_>) -> String {
    let chain = ERR
        .chain_style(
            context.chain_id,
            format!("{} {}", style::MARK, context.chain),
        )
        .bold();
    let mut parts = vec![context.chain_id.to_string()];
    if let Some((parent, _)) = context.fork {
        parts.push(format!("fork of {parent}"));
    }
    if let Some(endpoint) = context.endpoint {
        parts.push(endpoint.to_string());
    }
    if context.via_gateway {
        parts.push("via gateway".to_string());
    }
    if let Some((_, Some(address), _)) = context.signer {
        parts.push(chainz_core::fmt::short_address(&address));
    }
    let rest: String = parts.iter().map(|part| format!(" · {part}")).collect();
    format!("{chain}{}", ERR.dim(&rest))
}

/// `text` as a terminal hyperlink to `url` (OSC 8) on a person's
/// terminal ([`rich`]); `text` alone otherwise. Terminals without
/// hyperlinks show the text.
pub fn link(text: &str, url: &str) -> String {
    if rich() {
        format!("\x1b]8;;{url}\x1b\\{text}\x1b]8;;\x1b\\")
    } else {
        text.to_string()
    }
}

/// A signer's cached address, or that it has none.
pub fn cached_address(address: Option<chainz_core::Address>) -> String {
    address.map_or_else(|| "no cached address".to_string(), |a| a.to_string())
}

/// Structure that should recede, for stdout.
pub fn faint(msg: &str) -> String {
    Stream::Out.faint(msg)
}

/// How a latency reads in a listing (`ls`, `doctor`): the colour of
/// everything drawn from it, judged on its own. The dashboard instead
/// judges an endpoint against its chain's others (see
/// [`chainz_core::style`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Speed {
    /// Under 300ms.
    Fast,
    /// Under 1.5s.
    Slow,
    /// Slower than that.
    Crawl,
}

impl Speed {
    pub fn of(ms: u32) -> Self {
        match ms {
            0..300 => Speed::Fast,
            300..1_500 => Speed::Slow,
            _ => Speed::Crawl,
        }
    }

    /// `text` in this speed's colour, for `stream`.
    pub fn paint(self, stream: Stream, text: &str) -> String {
        let text = stream.style(text);
        match self {
            Speed::Fast => text.green(),
            Speed::Slow => text.yellow(),
            Speed::Crawl => text.red(),
        }
        .to_string()
    }
}

/// How many of `width` cells a latency fills: a stopwatch on a log scale
/// from 10ms (one cell) to 5s (all of them), so 40ms and 400ms are both
/// readable.
fn bar_cells(ms: u32, width: usize) -> usize {
    let span = (5_000f64 / 10.0).ln();
    let filled = (f64::from(ms.max(10)) / 10.0).ln() / span * width as f64;
    (filled.round() as usize).clamp(1, width)
}

/// A latency as a bar `width` cells wide, coloured by its [`Speed`]:
/// shorter is faster.
pub fn latency_bar(stream: Stream, ms: u32, width: usize) -> String {
    let filled = bar_cells(ms, width);
    format!(
        "{}{}",
        Speed::of(ms).paint(stream, &"━".repeat(filled)),
        stream.faint(&"─".repeat(width - filled))
    )
}

/// The last `width` latency samples as a sparkline, each bar coloured by
/// its [`Speed`]; a failed sample is a red `×`, a sample not yet taken a
/// faint `·`.
pub fn spark(samples: &[Option<u32>], width: usize) -> String {
    chainz_core::fmt::sparkline(samples, width)
        .into_iter()
        .map(|cell| match cell {
            Spark::Unseen => faint(&style::UNSEEN.to_string()),
            Spark::Bar(bar, ms) => Speed::of(ms).paint(Stream::Out, &bar.to_string()),
            Spark::Failed => style(style::FAILED).red().to_string(),
        })
        .collect()
}

/// How far a section's rule runs, in cells.
const RULE: usize = 44;

/// A section title: a blank line, then the title in bold cyan; on a
/// person's terminal ([`rich`]) a faint rule runs on from it, so the
/// sections of a long report (`doctor`, `init`) are easy to find.
pub fn section(title: &str) -> String {
    let heading = style(title).cyan().bold();
    if !rich() {
        return format!("\n{heading}");
    }
    let rule = RULE.saturating_sub(console::measure_text_width(title) + 1);
    format!("\n{heading} {}", faint(&"─".repeat(rule)))
}

pub fn success(msg: &str) -> String {
    Stream::Out.success(msg)
}

pub fn warn(msg: &str) -> String {
    Stream::Out.warn(msg)
}

pub fn fail(msg: &str) -> String {
    Stream::Out.fail(msg)
}

pub fn dim(msg: &str) -> String {
    Stream::Out.dim(msg)
}

pub fn emph(msg: &str) -> String {
    style(msg).yellow().to_string()
}

/// Warn that `chains` have no signer (`why`), naming the command that
/// attaches one: after a write that leaves chains signerless (`signer rm
/// --unassign`, `add` with several signers to choose from).
pub fn warn_signerless(chains: &[String], why: &str) {
    let target = match chains {
        [one] => one.as_str(),
        _ => "CHAIN",
    };
    eprintln!(
        "{}",
        ERR.warn(&format!(
            "{} {} no signer ({why}); attach one with `chainz update {target} --signer NAME`",
            chains.join(", "),
            if chains.len() == 1 { "has" } else { "have" }
        ))
    );
}

/// `Updated chain 'NAME'`, then each change on its own indented line
/// (`update`, `edit CHAIN`).
pub fn updated_chain(name: &str, changes: &[String]) -> String {
    let mut out = format!("Updated chain '{name}'");
    for change in changes {
        out.push_str(&format!("\n  {change}"));
    }
    out
}

/// Say which secrets moved out of `config.toml` (stdout, after the
/// command's own report).
pub fn report_moved(moved: &[chainz_core::extract::Moved]) {
    for m in moved {
        println!("  moved the secret in {m} (secrets.toml)");
    }
}

/// Print a core notice on stderr, `chainz: ` before each line.
pub fn notice(notice: &chainz_core::store::Notice) {
    for line in notice.to_string().lines() {
        eprintln!("chainz: {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_is_typed() {
        let error = cancelled();
        assert!(is_cancelled(&error));
        assert_eq!(error.to_string(), "Cancelled");
        assert_eq!(exit_code(&error), 130);
    }

    #[test]
    fn only_broken_pipe_panics_exit_quietly() {
        assert!(is_broken_pipe_panic(
            "failed printing to stdout: Broken pipe (os error 32)"
        ));
        assert!(is_broken_pipe_panic(
            "failed printing to stderr: Broken pipe (os error 32)"
        ));
        assert!(!is_broken_pipe_panic("index out of bounds"));
        assert!(!is_broken_pipe_panic(
            "failed printing to stdout: No space left on device (os error 28)"
        ));
    }

    #[test]
    fn bars_grow_with_latency_on_a_log_scale() {
        assert_eq!(bar_cells(0, 10), 1);
        assert_eq!(bar_cells(10, 10), 1);
        assert_eq!(bar_cells(41, 10), 2);
        assert_eq!(bar_cells(388, 10), 6);
        assert_eq!(bar_cells(5_000, 10), 10);
        assert_eq!(bar_cells(60_000, 10), 10);
        console::set_colors_enabled(false);
        assert_eq!(latency_bar(Stream::Out, 388, 10), "━━━━━━────");
    }

    #[test]
    fn sparklines_fill_their_width_and_mark_failures() {
        console::set_colors_enabled(false);
        assert_eq!(spark(&[Some(40), None, Some(400)], 5), "··▁×█");
        assert_eq!(spark(&[], 3), "···");
        assert_eq!(Speed::of(299), Speed::Fast);
        assert_eq!(Speed::of(300), Speed::Slow);
        assert_eq!(Speed::of(1_500), Speed::Crawl);
    }

    #[test]
    fn gradients_and_the_wordmark_keep_their_text() {
        console::set_colors_enabled(false);
        assert_eq!(gradient("a b", (0, 0, 0), (255, 255, 255)), "a b");
        let mark = wordmark();
        let widths: Vec<usize> = mark.lines().map(console::measure_text_width).collect();
        assert_eq!(widths, [21, 21, 21]);
    }

    /// `chainz exec … 2>log` on a terminal: stdout is coloured, stderr not,
    /// and the warning that goes to stderr has no escape codes.
    #[test]
    fn stderr_text_follows_stderr() {
        console::set_colors_enabled(false);
        console::set_colors_enabled_stderr(true);
        assert!(ERR.warn("x").contains("\x1b["));
        assert_eq!(warn("x"), "⚠ x");
        console::set_colors_enabled_stderr(false);
        assert_eq!(ERR.warn("x"), "⚠ x");
    }

    #[test]
    fn an_empty_no_color_leaves_colour_on() {
        // Caps' own test covers reading NO_COLOR; here an empty one has
        // given `color: true`, a non-empty one `false`.
        let env = |color| ColourEnv {
            caps: style::Caps {
                color,
                truecolor: true,
            },
            dumb: false,
            clicolor: None,
            clicolor_force: None,
        };
        assert_eq!(env(true).on(true), (true, true));
        assert_eq!(env(false).on(true), (false, false));
        assert_eq!(env(true).on(false), (false, false));
        let forced = ColourEnv {
            clicolor_force: Some("1".into()),
            ..env(false)
        };
        assert_eq!(forced.on(false), (true, false));
    }

    #[test]
    fn a_usage_error_is_worded_once() {
        let usage = crate::cli::usage_error(&["exec"], "no command");
        let text = error_text(&usage);
        assert!(text.starts_with("error: no command"), "{text}");
        assert_eq!(error_text(&anyhow::anyhow!("boom")), "error: boom");
        assert_eq!(error_text(&cancelled()), "Cancelled");
    }

    #[test]
    fn exit_codes_are_typed() {
        let error = anyhow::Error::new(ExitCode {
            code: 127,
            message: "no such command".into(),
        });
        assert_eq!(exit_code(&error), 127);
        assert_eq!(exit_code(&error.context("outer")), 127);
        assert_eq!(exit_code(&anyhow::anyhow!("plain")), 1);
    }
}
