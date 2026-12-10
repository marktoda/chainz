//! Credential-safe presentation of chains for `ls` (the table, one chain in
//! full, and JSON), and the one plain-text [`table`] layout.
//!
//! Redaction happens when a view is built, so renderers cannot leak raw
//! secrets: `chainz_core::redact` masks only credential-shaped parts
//! (`${VAR}` templates, hosts and ordinary paths print as they are).
//! `--reveal` here shows raw config values (templates unexpanded).
//! Resolved secret values are printed only where the user asks for them:
//! `var ls --reveal`, `exec`'s environment (`env`, `exec` and its
//! subshell, `exec --expose-key`), and `top --reveal`.

use crate::ui;
use chainz_core::fmt::{self, Spark};
use chainz_core::labels::{LabelIndex, LabelSource};
use chainz_core::model::{Chain, Config, Endpoint};
use chainz_core::{names, redact, style as look};
use chainz_rpc::health;
use chainz_rpc::{EndpointId, ErrorClass, Health, HealthSample, HealthStore};
use console::{Alignment, pad_str, style};
use serde::Serialize;
use std::fmt::Write;
use std::time::Duration;

/// How to start from nothing: `chainz` with no chains, `init` off a
/// terminal, and the README (a test keeps them identical).
pub const QUICK_START: &str = "\
Quick start:
  chainz signer add deployer               # store a key (OS keyring by default)
  chainz add base                          # add a chain from chainlist; the signer attaches
  chainz exec base -- cast block-number    # run a tool with the chain's context
On a terminal, `chainz init` walks through the same steps.
";

/// What `chainz` and `ls` print when no chains are configured.
pub fn no_chains() -> String {
    format!("chainz: no chains configured yet.\n{QUICK_START}")
}

/// What `use` with no chain prints: the default chain, and how to change
/// it.
pub fn default_chain(default: Option<&str>) -> String {
    match default {
        Some(name) => {
            format!("default: {name}\nChange it with `chainz use CHAIN`, or `chainz use --clear`\n")
        }
        None => "default: none\nSet one with `chainz use CHAIN`\n".to_string(),
    }
}

/// The marker for an endpoint's role: `●` active, `◐` failover.
pub fn marker(active: bool, failover: bool) -> &'static str {
    if active {
        "●"
    } else if failover {
        "◐"
    } else {
        " "
    }
}

/// What the role markers mean, under a listing that shows them.
pub const LEGEND: &str = "● active  ◐ failover";

/// `-` for an empty cell.
pub fn or_dash(value: &str) -> String {
    if value.is_empty() {
        "-".to_string()
    } else {
        value.to_string()
    }
}

#[derive(Serialize)]
pub struct EndpointView {
    pub name: String,
    pub url: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<(String, String)>,
    pub active: bool,
    pub failover: bool,
    pub websocket: bool,
    #[serde(flatten)]
    pub health: EndpointHealth,
}

/// An endpoint's latest recorded health (`doctor` and `top` record it),
/// and its capability tags.
#[derive(Serialize, Default)]
pub struct EndpointHealth {
    pub latency_ms: Option<u32>,
    pub head: Option<u64>,
    /// When the latest health sample was taken (unix ms).
    pub probed_at_ms: Option<u64>,
    pub error: Option<ErrorClass>,
    pub tags: Vec<String>,
    /// The latest sample judged against the chain's other endpoints'
    /// (lagging is relative); `None` when never checked, or checked too
    /// long before the others to compare.
    #[serde(skip)]
    pub health: Option<Health>,
}

impl EndpointHealth {
    /// The health of each of `chain`'s endpoints, in config order.
    pub fn for_chain(store: &HealthStore, chain: &Chain) -> Vec<Self> {
        let latest: Vec<Option<&HealthSample>> = chain
            .rpcs
            .iter()
            .map(|(name, endpoint)| store.latest(EndpointId::new(chain.id, name, &endpoint.url)))
            .collect();
        let judged = health::judge_latest(&latest);
        chain
            .rpcs
            .iter()
            .zip(latest)
            .zip(judged)
            .map(|(((name, endpoint), sample), judged)| Self {
                latency_ms: sample.filter(|s| s.error.is_none()).map(|s| s.latency_ms),
                head: sample.and_then(|s| s.head),
                probed_at_ms: sample.map(|s| s.at_ms),
                error: sample.and_then(|s| s.error),
                tags: store.tags(
                    EndpointId::new(chain.id, name, &endpoint.url),
                    endpoint.is_websocket(),
                ),
                health: judged.map(|j| j.health),
            })
            .collect()
    }
}

/// An endpoint's health in one cell, the same for a recorded sample (`ls
/// CHAIN`) and a fresh probe (`doctor`, `add`): its latency (`42ms`,
/// `1.2s`), with
/// `lag N` when it is that many blocks behind its peers, or what failed
/// (`✗ timed out`); `-` when never checked.
pub fn health_cell(health: Option<Health>, latency: Option<Duration>) -> String {
    match (health, latency) {
        (Some(Health::Failing(class)), _) => ui::fail(class.phrase()),
        (Some(Health::Lagging { behind }), Some(latency)) => {
            format!("{} lag {behind}", latency_text(latency))
        }
        (_, Some(latency)) => latency_text(latency),
        (_, None) => "-".to_string(),
    }
}

#[derive(Serialize)]
pub struct ChainView {
    pub name: String,
    pub id: u64,
    pub aliases: Vec<String>,
    pub rpc: String,
    pub rpc_url: String,
    pub failover: Vec<String>,
    pub signer: Option<String>,
    pub wallet: Option<chainz_core::Address>,
    /// Where the wallet is on the chain's explorer, when the explorer
    /// has a browser URL: the wallet links there on a terminal.
    #[serde(skip)]
    pub wallet_url: Option<String>,
    pub explorer: Option<String>,
    /// The chain this one is a fork of.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<String>,
    pub default: bool,
    /// Your labels that resolve on this chain (signers aside), by name.
    pub labels: Vec<String>,
    pub endpoints: Vec<EndpointView>,
}

impl EndpointView {
    pub fn new(
        name: &str,
        endpoint: &Endpoint,
        chain: &Chain,
        reveal: bool,
        health: EndpointHealth,
    ) -> Self {
        Self {
            name: name.to_string(),
            url: if reveal {
                endpoint.url.clone()
            } else {
                redact::url(&endpoint.url)
            },
            headers: endpoint
                .headers
                .iter()
                .map(|(k, v)| {
                    let v = if reveal { v.clone() } else { redact::header(v) };
                    (k.clone(), v)
                })
                .collect(),
            active: chain.rpc == name,
            failover: chain.failover.iter().any(|f| f == name),
            websocket: endpoint.is_websocket(),
            health,
        }
    }

    /// The role marker (`●` active, `◐` failover).
    pub fn marker(&self) -> &'static str {
        marker(self.active, self.failover)
    }
}

impl ChainView {
    /// `labels` is the config's index, built once by the caller (it parses
    /// every configured address).
    pub fn new(
        config: &Config,
        labels: &LabelIndex,
        name: &str,
        chain: &Chain,
        reveal: bool,
        store: &HealthStore,
    ) -> Self {
        let wallet = chain
            .signer
            .as_ref()
            .and_then(|s| config.signers.get(s))
            .and_then(|s| s.address);
        Self {
            wallet_url: wallet.and_then(|w| config.address_url(name, &w.to_string())),
            name: name.to_string(),
            id: chain.id,
            aliases: chain.aliases.clone(),
            rpc: chain.rpc.clone(),
            rpc_url: chain
                .active()
                .map(|e| {
                    if reveal {
                        e.url.clone()
                    } else {
                        redact::url(&e.url)
                    }
                })
                .unwrap_or_default(),
            failover: chain.failover.clone(),
            signer: chain.signer.clone(),
            wallet,
            explorer: chain.explorer.clone(),
            parent: chain.parent.clone(),
            default: config.default.as_deref() == Some(name),
            labels: chain_labels(config, labels, name, chain),
            endpoints: chain
                .rpcs
                .iter()
                .zip(EndpointHealth::for_chain(store, chain))
                .map(|((n, e), health)| EndpointView::new(n, e, chain, reveal, health))
                .collect(),
        }
    }
}

/// Your labels that resolve on chain `name` (signers aside): its own,
/// then, for a fork with its own ID, its parent's that it doesn't hide.
fn chain_labels(config: &Config, labels: &LabelIndex, name: &str, chain: &Chain) -> Vec<String> {
    let parent = config
        .parent_of(name)
        .map(|(_, p)| p.id)
        .filter(|&id| id != chain.id);
    let mut out: Vec<String> = Vec::new();
    for id in std::iter::once(chain.id).chain(parent) {
        for label in labels.labels_on(id) {
            if !matches!(label.source, LabelSource::Signer) && !out.contains(&label.name) {
                out.push(label.name);
            }
        }
    }
    out
}

/// All chains as views.
pub fn chains(config: &Config, reveal: bool, store: &HealthStore) -> Vec<ChainView> {
    let labels = LabelIndex::new(config);
    config
        .chains
        .iter()
        .map(|(name, chain)| ChainView::new(config, &labels, name, chain, reveal, store))
        .collect()
}

/// The compact `ls` table: the active endpoint by name, its host only
/// when the name doesn't already say it (the full URL with `--reveal`),
/// and the endpoint count.
///
/// With `health` (a person's terminal: see [`ui::rich`]) it is the
/// designed table instead: each chain behind its coloured mark, the
/// active endpoint's recorded health as a sparkline, and a summary line.
pub fn compact(config: &Config, reveal: bool, health: Option<(&HealthStore, u64)>) -> String {
    if config.chains.is_empty() {
        return no_chains();
    }
    let rich = health.is_some();
    let quiet = |text: String| if rich { ui::dim(&text) } else { text };
    let rows: Vec<Vec<String>> = config
        .chains
        .iter()
        .map(|(name, chain)| {
            let default = config.default.as_deref() == Some(name);
            // The host is a terse label (stricter than `redact::url`);
            // `ls CHAIN` shows the URL.
            let host = match chain.active() {
                Some(e) if reveal => format!(" {}", ui::dim(&e.url)),
                Some(e) if !names::named_after_url(&chain.rpc, &e.url) => {
                    format!(" {}", ui::dim(&redact::summarize(&e.url)))
                }
                _ => String::new(),
            };
            let first = if rich {
                let pointer = if default {
                    ui::chain_colored(chain.id, "❯")
                } else {
                    " ".to_string()
                };
                let name = if default {
                    style(name).bold().to_string()
                } else {
                    name.clone()
                };
                format!("{pointer} {} {name}", ui::chain_mark(chain.id))
            } else {
                format!("{}{name}", if default { "*" } else { " " })
            };
            let mut row = vec![
                first,
                quiet(chain.id.to_string()),
                quiet(or_dash(&chain.aliases.join(", "))),
                format!("{}{host}", chain.rpc),
                quiet(chain.rpcs.len().to_string()),
            ];
            if let Some((store, now_ms)) = health {
                row.push(recorded_health(store, chain, now_ms));
            }
            row.push(or_dash(chain.signer.as_deref().unwrap_or_default()));
            row.push(quiet(or_dash(
                chain.explorer.as_deref().unwrap_or_default(),
            )));
            row
        })
        .collect();
    if !rich {
        return table(
            &[" NAME", "ID", "ALIASES", "RPC", "EPS", "SIGNER", "EXPLORER"],
            &rows,
        );
    }
    let mut out = table(
        &[
            "    CHAIN",
            "ID",
            "ALIASES",
            "RPC",
            "EPS",
            "HEALTH",
            "SIGNER",
            "EXPLORER",
        ],
        &rows,
    );
    let mut summary = vec![chainz_core::fmt::count(config.chains.len(), "chain")];
    if let Some(default) = &config.default {
        summary.push(format!("default {default}"));
    }
    let checked = health.and_then(|(store, now_ms)| {
        let latest = config
            .chains
            .values()
            .filter_map(|c| store.latest(active_history(c)?))
            .map(|s| s.at_ms)
            .max()?;
        Some(fmt::age_since(now_ms, latest))
    });
    if let Some(age) = checked {
        summary.push(format!("health checked {age} ago"));
    }
    let _ = writeln!(out, "    {}", ui::dim(&summary.join(" · ")));
    out
}

/// The health history of `chain`'s active endpoint, when it has one.
fn active_history(chain: &Chain) -> Option<EndpointId<'_>> {
    let endpoint = chain.active()?;
    Some(EndpointId::new(chain.id, &chain.rpc, &endpoint.url))
}

/// Recorded health older than this is drawn dim, with its age.
const STALE_MS: u64 = 60 * 60 * 1_000;

/// The recorded health of `chain`'s active endpoint in one `ls` cell: its
/// last samples as a sparkline and the latest latency (or what failed),
/// all dim once it is over an hour old; `-` when never checked.
fn recorded_health(store: &HealthStore, chain: &Chain, now_ms: u64) -> String {
    let samples = active_history(chain)
        .map(|id| store.samples(id))
        .unwrap_or_default();
    let Some(latest) = samples.last() else {
        return ui::faint("-");
    };
    let series: Vec<Option<u32>> = samples
        .iter()
        .map(|s| s.error.is_none().then_some(s.latency_ms))
        .collect();
    let word = match latest.error {
        Some(class) => failed(class),
        None => fmt::latency(latest.latency_ms),
    };
    if now_ms.saturating_sub(latest.at_ms) > STALE_MS {
        let glyphs: String = fmt::sparkline(&series, look::SPARK_WIDTH)
            .into_iter()
            .map(Spark::glyph)
            .collect();
        return ui::dim(&format!("{glyphs} {word}"));
    }
    let word = match latest.error {
        Some(_) => style(word).red().to_string(),
        None => ui::Speed::of(latest.latency_ms).paint(ui::Stream::Out, &word),
    };
    format!("{} {word}", ui::spark(&series, look::SPARK_WIDTH))
}

/// Left-aligned columns two spaces apart, a dim bold header row first.
/// Widths are display widths, so styled and wide cells line up; trailing
/// spaces are trimmed.
pub fn table<R: AsRef<[String]>>(headers: &[&str], rows: &[R]) -> String {
    table_lines(headers, rows)
        .into_iter()
        .map(|line| line + "\n")
        .collect()
}

/// [`table`] as lines without their newline: the header, then one per row,
/// for a caller that puts lines between them (sections, sub-lines).
pub fn table_lines<R: AsRef<[String]>>(headers: &[&str], rows: &[R]) -> Vec<String> {
    let mut widths: Vec<usize> = headers
        .iter()
        .map(|h| console::measure_text_width(h))
        .collect();
    for row in rows {
        for (width, cell) in widths.iter_mut().zip(row.as_ref()) {
            *width = (*width).max(console::measure_text_width(cell));
        }
    }
    let line = |cells: &mut dyn Iterator<Item = String>| {
        let mut text = cells
            .zip(&widths)
            .map(|(cell, width)| pad_str(&cell, *width, Alignment::Left, None).into_owned())
            .collect::<Vec<_>>()
            .join("  ");
        text.truncate(text.trim_end().len());
        text
    };
    let mut out = vec![line(
        &mut headers.iter().map(|h| style(h).bold().dim().to_string()),
    )];
    for row in rows {
        out.push(line(&mut row.as_ref().iter().cloned()));
    }
    out
}

/// One chain in full (`ls CHAIN`): its settings, wallet and labels, then
/// its endpoints with their latest health (as of `now_ms`) and headers,
/// and the legend of the role markers. `rich` (see [`ui::rich`]) heads it
/// with the chain's coloured mark and draws each latency as a bar.
pub fn show(view: &ChainView, now_ms: u64, rich: bool) -> String {
    let mut out = String::new();
    let aliases = if view.aliases.is_empty() {
        String::new()
    } else if rich {
        ui::dim(&format!("  {}", view.aliases.join(", ")))
    } else {
        ui::dim(&format!(" ({})", view.aliases.join(", ")))
    };
    if rich {
        let _ = writeln!(
            out,
            "{} {}{aliases}",
            ui::chain_mark(view.id),
            style(ui::chain_colored(view.id, &view.name)).bold(),
        );
    } else {
        let _ = writeln!(
            out,
            "{} {}{}",
            style("Chain").cyan().bold(),
            ui::emph(&view.name),
            aliases
        );
    }
    let mut field = |key: &str, value: &str| {
        let key = format!("{key:<8}");
        let key = if rich { ui::dim(&key) } else { key };
        let _ = writeln!(out, "  {key}  {value}");
    };
    field("id", &view.id.to_string());
    if let Some(parent) = &view.parent {
        field("parent", parent);
    }
    field("default", if view.default { "yes" } else { "no" });
    field(
        "signer",
        &or_dash(view.signer.as_deref().unwrap_or_default()),
    );
    field(
        "explorer",
        &or_dash(view.explorer.as_deref().unwrap_or_default()),
    );
    field("failover", &or_dash(&view.failover.join(", ")));
    if let Some(wallet) = view.wallet {
        let wallet = wallet.to_string();
        match &view.wallet_url {
            Some(url) if rich => field("wallet", &ui::link(&wallet, url)),
            _ => field("wallet", &wallet),
        }
    }
    if !view.labels.is_empty() {
        let labels: Vec<String> = view.labels.iter().map(|l| format!("@{l}")).collect();
        field("labels", &labels.join(" "));
    }
    let _ = writeln!(out);
    out.push_str(&endpoint_table(&view.endpoints, now_ms, rich));
    if !view.endpoints.is_empty() {
        let _ = writeln!(out, "\n{}", ui::dim(LEGEND));
    }
    out
}

/// How wide a latency bar is drawn (`ls CHAIN`, `doctor CHAIN`).
pub const BAR: usize = 10;

/// [`health_cell`] as a person's terminal shows it: the latency as a bar
/// before the number, both in the colour of its speed; a failure in red.
pub fn health_cell_rich(health: Option<Health>, latency: Option<Duration>) -> String {
    rich_cell(ui::Stream::Out, health, latency)
}

/// [`health_cell_rich`] styled for `stream`: `doctor`'s race draws it on
/// stderr.
pub fn rich_cell(stream: ui::Stream, health: Option<Health>, latency: Option<Duration>) -> String {
    match (health, latency) {
        (Some(Health::Failing(class)), _) => stream.style(failed(class)).red().to_string(),
        (health, Some(latency)) => {
            let ms = chainz_os::millis(latency);
            let mut cell = format!(
                "{} {}",
                ui::latency_bar(stream, ms, BAR),
                ui::Speed::of(ms).paint(stream, &fmt::latency(ms))
            );
            if let Some(Health::Lagging { behind }) = health {
                let lag = stream.style(format!("lag {behind}")).magenta();
                let _ = write!(cell, " {lag}");
            }
            cell
        }
        (_, None) => stream.faint("-"),
    }
}

/// What failed, as every health cell words it: `✗ timed out`.
fn failed(class: ErrorClass) -> String {
    format!("✗ {}", class.phrase())
}

/// A latency as `ls`, `doctor` and the dashboard show it.
pub fn latency_text(latency: Duration) -> String {
    fmt::latency(chainz_os::millis(latency))
}

/// The endpoint table of [`show`]: role marker, name, latest health and
/// its age, the URL with capability tags, and each endpoint's headers
/// under it.
fn endpoint_table(endpoints: &[EndpointView], now_ms: u64, rich: bool) -> String {
    let cells: Vec<[String; 5]> = endpoints
        .iter()
        .map(|e| {
            let h = &e.health;
            let latency = h.latency_ms.map(|ms| Duration::from_millis(u64::from(ms)));
            let health = if rich {
                health_cell_rich(h.health, latency)
            } else {
                health_cell(h.health, latency)
            };
            let checked = h.probed_at_ms.map_or_else(
                || "-".to_string(),
                |at| format!("{} ago", fmt::age_since(now_ms, at)),
            );
            let url = match h.tags.is_empty() {
                true => e.url.clone(),
                false => format!("{} {}", e.url, ui::dim(&h.tags.join(" "))),
            };
            let marker = match (e.active, e.failover) {
                (true, _) => style(e.marker()).green().to_string(),
                (false, true) => style(e.marker()).yellow().to_string(),
                _ => e.marker().to_string(),
            };
            [marker, e.name.clone(), health, checked, url]
        })
        .collect();
    let lines = table_lines(&["", "NAME", "HEALTH", "CHECKED", "URL"], &cells);
    let mut out = format!("  {}\n", lines[0]);
    for (e, line) in endpoints.iter().zip(&lines[1..]) {
        let _ = writeln!(out, "  {line}");
        for (k, v) in &e.headers {
            let _ = writeln!(out, "      {}", ui::dim(&format!("{k}: {v}")));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Endpoint `name`'s history on the chain with ID `id`.
    fn history<'a>(config: &'a Config, id: u64, name: &'a str) -> EndpointId<'a> {
        let (_, chain) = config.chain_by_id(id).unwrap();
        EndpointId::new(id, name, &chain.rpcs[name].url)
    }

    #[test]
    fn health_cells_show_latency_lag_or_the_failure() {
        let ms = Some(Duration::from_millis(42));
        assert_eq!(health_cell(Some(Health::Healthy), ms), "42ms");
        assert_eq!(
            health_cell(Some(Health::Lagging { behind: 30 }), ms),
            "42ms lag 30"
        );
        assert_eq!(
            health_cell(Some(Health::Failing(ErrorClass::Timeout)), ms),
            "✗ timed out"
        );
        assert_eq!(health_cell(None, None), "-");
    }

    #[test]
    fn long_names_keep_the_endpoint_columns_aligned() {
        console::set_colors_enabled(false);
        let mut rpcs = indexmap::IndexMap::new();
        for name in ["a", "gw-uniswap-internal-prod"] {
            rpcs.insert(
                name.to_string(),
                Endpoint::new(format!("https://{name}.example")),
            );
        }
        let chain = Chain {
            id: 1,
            aliases: vec![],
            parent: None,
            signer: None,
            explorer: None,
            rpc: "a".into(),
            failover: vec![],
            rpcs,
        };
        let now = 1_000_000_000;
        let store = HealthStore::empty();
        let mut endpoints: Vec<EndpointView> = chain
            .rpcs
            .iter()
            .zip(EndpointHealth::for_chain(&store, &chain))
            .map(|((n, e), health)| EndpointView::new(n, e, &chain, false, health))
            .collect();
        endpoints[0].health.latency_ms = Some(42);
        endpoints[0].health.probed_at_ms = Some(now - 120_000);
        endpoints[0].health.health = Some(Health::Healthy);
        assert_eq!(
            endpoint_table(&endpoints, now, false),
            "     NAME                      HEALTH  CHECKED  URL
  ●  a                         42ms    2m ago   https://a.example
     gw-uniswap-internal-prod  -       -        https://gw-uniswap-internal-prod.example
"
        );
    }

    #[test]
    fn the_terminal_table_marks_chains_and_draws_recorded_health() {
        console::set_colors_enabled(false);
        let chain = |id: u64, rpc: &str| Chain {
            id,
            aliases: vec![],
            parent: None,
            signer: Some("default".into()),
            explorer: None,
            rpc: rpc.into(),
            failover: vec![],
            rpcs: [(
                rpc.to_string(),
                Endpoint::new(format!("https://{rpc}.example")),
            )]
            .into_iter()
            .collect(),
        };
        let mut config = Config::default();
        config.chains.insert("eth".into(), chain(1, "infura"));
        config.chains.insert("base".into(), chain(8453, "public"));
        config.chains.insert("arb".into(), chain(42161, "down"));
        config.default = Some("base".into());
        let now = 1_000_000_000;
        let sample = |at_ms, latency_ms, error| HealthSample {
            at_ms,
            latency_ms,
            head: Some(1),
            error,
        };
        let mut store = HealthStore::empty();
        store.record(history(&config, 1, "infura"), sample(now - 9_000, 40, None));
        store.record(
            history(&config, 1, "infura"),
            sample(now - 5_000, 400, None),
        );
        // Over an hour old: drawn dim, the failure as a cross.
        store.record(
            history(&config, 42161, "down"),
            sample(now - 2 * STALE_MS, 5, Some(ErrorClass::Timeout)),
        );
        assert_eq!(
            compact(&config, false, Some((&store, now))),
            "    CHAIN  ID     ALIASES  RPC     EPS  HEALTH                SIGNER   EXPLORER
  ◆ eth    1      -        infura  1    ······▁█ 400ms        default  -
❯ ◆ base   8453   -        public  1    -                     default  -
  ◆ arb    42161  -        down    1    ·······× ✗ timed out  default  -
    3 chains · default base · health checked 5s ago
"
        );
        // A pipe gets the plain table.
        assert!(compact(&config, false, None).starts_with(" NAME  ID "));
    }

    #[test]
    fn rich_health_cells_draw_the_latency_as_a_bar() {
        console::set_colors_enabled(false);
        let ms = Some(Duration::from_millis(388));
        assert_eq!(
            health_cell_rich(Some(Health::Healthy), ms),
            "━━━━━━──── 388ms"
        );
        assert_eq!(
            health_cell_rich(Some(Health::Lagging { behind: 30 }), ms),
            "━━━━━━──── 388ms lag 30"
        );
        assert_eq!(
            health_cell_rich(Some(Health::Failing(ErrorClass::Timeout)), ms),
            "✗ timed out"
        );
        assert_eq!(health_cell_rich(None, None), "-");
    }

    #[test]
    fn tables_align_on_display_width() {
        console::set_colors_enabled(false);
        let rows = [
            vec![
                "base-fork".to_string(),
                "0x0123…4567".to_string(),
                "5s".into(),
            ],
            // Wide characters take two cells.
            vec!["日本".to_string(), "-".to_string(), "1s".into()],
            vec!["x".to_string(), "-".to_string(), String::new()],
        ];
        assert_eq!(
            table(&["NAME", "ADDRESS", "UP"], &rows),
            "NAME       ADDRESS      UP\nbase-fork  0x0123…4567  5s\n日本       -            1s\nx          -\n"
        );
    }
}
