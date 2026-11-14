//! The single output vocabulary for chainz. Status and heading lines go
//! through these helpers so glyphs and palette stay coherent; tables and
//! the chain views live in `view`. Every warning is [`warn`] on stderr.
//! `console` styles only when stdout is detected as a TTY, and honors NO_COLOR.
//!
//! Errors that pick their own exit code are typed here: [`Cancelled`]
//! (130) and [`ExitCode`] (for example 127 for a command that does not
//! exist); a `clap::Error` (a handler's usage error) prints as clap's do
//! and exits 2. `main` maps them.

use chainz_core::brand::{self, Rgb};
use chainz_core::model::Config;
use console::style;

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
/// nothing for a closed stdout (`chainz … | head`), else `error: …`.
pub fn report(error: &anyhow::Error) {
    if is_cancelled(error) {
        eprintln!("Cancelled");
    } else if let Some(usage) = error.downcast_ref::<clap::Error>() {
        let _ = usage.print();
    } else if !is_broken_pipe(error) {
        eprintln!("error: {error:#}");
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

/// Whether stdout is a person's terminal. There the designed look is
/// drawn (chain colours, sparklines, latency bars); piped or redirected
/// output keeps the plain tables, so scripts read what they always did.
pub fn rich() -> bool {
    console::user_attended()
}

/// `text` in an RGB colour: 24-bit where the terminal says it can
/// (`COLORTERM`), else the nearest of the 256.
pub fn rgb(text: &str, (r, g, b): Rgb) -> String {
    if console::true_colors_enabled() {
        style(text).true_color(r, g, b).to_string()
    } else {
        style(text)
            .color256(brand::nearest_256((r, g, b)))
            .to_string()
    }
}

/// `text` in chain `id`'s colour.
pub fn chain_colored(id: u64, text: &str) -> String {
    rgb(text, brand::chain_rgb(id))
}

/// A chain's mark: `◆` in its colour.
pub fn chain_mark(id: u64) -> String {
    chain_colored(id, "◆")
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
pub fn gradient(text: &str, from: Rgb, to: Rgb) -> String {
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
/// wallet. Styled for stderr, which is where it goes.
pub fn banner(context: &chainz_core::context::Explain<'_>) -> String {
    let (r, g, b) = brand::chain_rgb(context.chain_id);
    let chain = style(format!("◆ {}", context.chain)).for_stderr().bold();
    let chain = if console::true_colors_enabled_stderr() {
        chain.true_color(r, g, b)
    } else {
        chain.color256(brand::nearest_256((r, g, b)))
    };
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
    format!("{chain}{}", style(rest).for_stderr().dim())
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

/// Where `address` is shown on `chain`'s explorer: the explorer's browser
/// `url` (with `${CHAIN_ID}` and `${CHAIN}` filled in), when it has one.
pub fn address_url(config: &Config, chain: &str, address: &str) -> Option<String> {
    let c = config.chains.get(chain)?;
    let base = config
        .explorers
        .get(c.explorer.as_deref()?)?
        .url
        .as_deref()?;
    let base = base
        .replace("${CHAIN_ID}", &c.id.to_string())
        .replace("${CHAIN}", chain);
    Some(format!("{}/address/{address}", base.trim_end_matches('/')))
}

/// What goes before each line a chain's command prints when `exec` runs
/// on several chains: on a terminal `◆ name │ ` in the chain's colour,
/// padded to `width` so the lines form a column; `name<TAB>` otherwise,
/// for `cut` and `awk`. `stderr` says which stream the line goes to.
pub fn fan_prefix(name: &str, id: Option<u64>, width: usize, stderr: bool) -> String {
    use std::io::IsTerminal;
    let attended = match stderr {
        true => std::io::stderr().is_terminal(),
        false => rich(),
    };
    if !attended {
        return format!("{name}\t");
    }
    let on = |text: String| match stderr {
        true => style(text).for_stderr(),
        false => style(text),
    };
    let truecolor = match stderr {
        true => console::true_colors_enabled_stderr(),
        false => console::true_colors_enabled(),
    };
    let tag = on(format!("◆ {name}"));
    let tag = match id.map(brand::chain_rgb) {
        Some((r, g, b)) if truecolor => tag.true_color(r, g, b),
        Some(rgb) => tag.color256(brand::nearest_256(rgb)),
        None => tag.dim(),
    };
    let pad = " ".repeat(width.saturating_sub(console::measure_text_width(name)));
    format!("{tag}{pad} {} ", on("│".to_string()).color256(240))
}

/// `✗ msg`, styled for stderr.
pub fn fail_err(msg: &str) -> String {
    format!("{} {msg}", style("✗").for_stderr().red())
}

/// The closing line of a fan-out that succeeded everywhere, for stderr.
pub fn fan_summary(chains: usize, took: std::time::Duration) -> String {
    let took = chainz_core::fmt::latency(u32::try_from(took.as_millis()).unwrap_or(u32::MAX));
    format!(
        "{} {}",
        style("✓").for_stderr().green(),
        style(format!("{} in {took}", count(chains, "chain")))
            .for_stderr()
            .dim()
    )
}

/// Structure that should recede: rules, bar tracks, empty cells.
pub fn faint(msg: &str) -> String {
    style(msg).color256(240).to_string()
}

/// How a latency reads: the colour of everything drawn from it.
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

    pub fn paint(self, text: &str) -> String {
        match self {
            Speed::Fast => style(text).green().to_string(),
            Speed::Slow => style(text).yellow().to_string(),
            Speed::Crawl => style(text).red().to_string(),
        }
    }
}

/// How many of `width` cells a latency fills: a stopwatch on a log scale
/// from 10ms (one cell) to 5s (all of them), so 40ms and 400ms are both
/// readable.
pub fn bar_cells(ms: u32, width: usize) -> usize {
    let span = (5_000f64 / 10.0).ln();
    let filled = (f64::from(ms.max(10)) / 10.0).ln() / span * width as f64;
    (filled.round() as usize).clamp(1, width)
}

/// A latency as a bar `width` cells wide, coloured by its [`Speed`]:
/// shorter is faster.
pub fn latency_bar(ms: u32, width: usize) -> String {
    let filled = bar_cells(ms, width);
    format!(
        "{}{}",
        Speed::of(ms).paint(&"━".repeat(filled)),
        faint(&"─".repeat(width - filled))
    )
}

/// The last `width` latency samples as a sparkline, each bar coloured by
/// its [`Speed`]; a failed sample is a red `×`. Always `width` cells: `·`
/// stands for each sample not yet taken.
pub fn spark(samples: &[Option<u32>], width: usize) -> String {
    let tail = &samples[samples.len().saturating_sub(width)..];
    let glyphs = chainz_core::fmt::sparkline(samples, width);
    let mut out = faint(&"·".repeat(width - glyphs.len()));
    for (glyph, sample) in glyphs.iter().zip(tail) {
        match (glyph, sample) {
            (Some(bar), Some(ms)) => out.push_str(&Speed::of(*ms).paint(&bar.to_string())),
            _ => out.push_str(&style("×").red().to_string()),
        }
    }
    out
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
    format!("{} {}", style("✓").green(), msg)
}

pub fn warn(msg: &str) -> String {
    format!("{} {}", style("⚠").yellow(), msg)
}

pub fn fail(msg: &str) -> String {
    format!("{} {}", style("✗").red(), msg)
}

/// `1 chain`, `17 chains`: a count with its noun (plural with `s`).
pub use chainz_core::fmt::count;

pub fn dim(msg: &str) -> String {
    style(msg).dim().to_string()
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
        warn(&format!(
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
        assert_eq!(latency_bar(388, 10), "━━━━━━────");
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

    #[test]
    fn addresses_link_to_an_explorer_that_has_a_browser_url() {
        let config = Config::parse(
            "version = 2
[explorers.scan]
api = \"https://api.example/api\"
url = \"https://${CHAIN}.example/${CHAIN_ID}/\"
[explorers.bare]
api = \"https://api.example/api\"
[chains.base]
id = 8453
explorer = \"scan\"
rpc = \"a\"
rpcs.a = \"https://a.example\"
[chains.eth]
id = 1
explorer = \"bare\"
rpc = \"a\"
rpcs.a = \"https://a.example\"
",
        )
        .unwrap();
        assert_eq!(
            address_url(&config, "base", "0xabc").unwrap(),
            "https://base.example/8453/address/0xabc"
        );
        assert_eq!(address_url(&config, "eth", "0xabc"), None);
        assert_eq!(address_url(&config, "*", "0xabc"), None);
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
