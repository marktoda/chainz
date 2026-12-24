//! `--once`: poll every chain once, then print the Chains table and one
//! Balances table per signer as plain text, or the JSON snapshot.

use std::sync::Arc;
use std::sync::mpsc::channel;

use anyhow::{Context, Result};
use chainz_core::Chainz;
use chainz_core::runtime::Runtime;
use chainz_os::now_ms;
use chainz_rpc::HealthStore;

use crate::app::{App, Tab};
use crate::data::{self, Event, Shared, Tuning};
use crate::model::{State, Status};
use crate::plan::Plan;
use crate::snapshot;
use crate::ui::theme::Theme;
use crate::ui::{self, Content, Ctx};

/// Prints a warning for `--once` (an unreadable gateway record, a health
/// history that cannot be saved); the live dashboard shows them in its
/// footer instead.
pub type WarnFn = Box<dyn FnMut(&str)>;

/// The width the text tables are laid out for.
const WIDTH: u16 = 120;

/// Poll every chain once and print the result; warnings go to `warn`.
pub(crate) fn run(
    chainz: &Chainz,
    runtime: Runtime,
    store: HealthStore,
    reveal: bool,
    json: bool,
    mut warn: WarnFn,
) -> Result<i32> {
    let plan = Arc::new(Plan::build(chainz, reveal));
    let mut state = State::new(&plan, &store);
    let (events, received) = channel();
    let shared = Shared::new(store, runtime, Tuning::default(), events);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start the async runtime")?;
    rt.block_on(data::collect_once(&shared, &plan));
    for event in received.try_iter() {
        match event {
            Event::Update(update) => state.apply(update),
            Event::Warning(text) => warn(&text),
        }
    }
    let now = now_ms();
    if json {
        let snapshot = snapshot::Snapshot::new(&state, now);
        println!("{}", serde_json::to_string_pretty(&snapshot)?);
    } else {
        print!("{}", text(&state, now));
    }
    Ok(0)
}

/// The Chains table, then one Balances table per signer with a cached
/// address, as plain text: the live tabs' bodies without the tab bar, the
/// key hints, the selection or colour. Chains that are down (with no
/// balances read) are left out of the Balances tables and named in one
/// line after them.
pub(crate) fn text(state: &State, now_ms: u64) -> String {
    let theme = Theme::new(false);
    let mut app = App::default();
    let page = |app: &App, state: &State, heading: Option<String>| {
        let ctx = Ctx {
            app,
            state,
            theme,
            now_ms,
        };
        let mut body = match app.tab {
            Tab::Balances => ui::balances::body(ctx),
            _ => ui::chains::body(ctx),
        };
        if let Content::Table { selected, .. } = &mut body.content {
            *selected = None;
        }
        let text = ui::body_text(ctx, WIDTH, body);
        let (context, table) = text.split_once('\n').unwrap_or((&text, ""));
        let first = heading.as_deref().unwrap_or(context);
        format!("{first}\n{table}").trim_end().to_string()
    };
    let mut pages = vec![page(&app, state, None)];
    app.tab = Tab::Balances;
    let (up, down) = without_down_chains(state);
    let mut signed = false;
    for (i, signer) in up.signers.iter().enumerate() {
        let Some(address) = signer.address else {
            continue;
        };
        signed = true;
        if !up.chains.is_empty() {
            app.signer = i;
            // The signer chips become one plain heading, never cut.
            let heading = format!(" signer {} {}", signer.name, address.to_checksum());
            pages.push(page(&app, &up, Some(heading)));
        }
    }
    if signed && !down.is_empty() {
        pages.push(skipped_note(&down));
    }
    pages.join("\n\n") + "\n"
}

/// `state` without the chains that are down and have no balances to
/// show, and those chains' names: `--once` prints one line for them
/// instead of a row of `–` per signer.
fn without_down_chains(state: &State) -> (State, Vec<String>) {
    let slow = state.slow_threshold();
    let mut up = state.clone();
    let mut down = Vec::new();
    up.chains.retain(|c| {
        let skip = matches!(c.status(slow), Status::Down(_)) && c.balances.is_none();
        if skip {
            down.push(c.info.name.clone());
        }
        !skip
    });
    (up, down)
}

/// The line that stands for the balances of the chains that are down.
fn skipped_note(down: &[String]) -> String {
    format!(
        " balances skipped on down chains: {}",
        chainz_core::fmt::names_or_count(down, "chain")
    )
}
