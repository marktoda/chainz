//! `doctor CHAIN --discover`: public endpoints from chainlist.

use crate::net;
use crate::probe::{self, probe_urls};
use crate::prompt::Ask;
use crate::ui;
use anyhow::{Result, bail};
use chainz_core::Chainz;
use chainz_core::model::Endpoint;
use chainz_core::tx::ChainEdit;
use chainz_rpc::chainlist;

/// `doctor CHAIN --discover`: the public chainlist endpoints `chain`
/// doesn't have, probed and ranked; the ones picked (on a TTY), or every
/// one that answered (`yes`), are added as spares. Off a TTY without
/// `yes`, the ranked list and how to add them.
pub fn run(
    chainz: &mut Chainz,
    chain: &str,
    refresh: bool,
    yes: bool,
    ask: &mut dyn Ask,
) -> Result<()> {
    let c = chainz.config().chains[chain].clone();
    if c.is_fork() {
        bail!(
            "'{chain}' is a fork, and chainlist lists no endpoint of it; add one with `chainz update {chain} --add-rpc URL`"
        );
    }
    println!("{}", ui::section(&format!("discover {chain}")));
    let registry = net::chainlist(refresh)?;
    let entry = registry.find(c.id)?;
    let vars = &chainz.secrets()?.vars;
    let listed = chainlist::public_http_rpcs(entry);
    let fresh = Endpoint::new_urls(listed.iter().map(String::as_str), Some(&c), vars);
    if fresh.is_empty() {
        println!("Every public chainlist RPC for '{chain}' is already configured");
        return Ok(());
    }
    let probed = probe_urls(c.id, &fresh)?;
    let (ranking, items) = probe::ranked_urls(&probed);
    let order = ranking.order;
    let answered: Vec<usize> = (0..order.len())
        .filter(|&p| probed[order[p]].1.is_ok())
        .collect();
    let picked = if yes {
        answered
    } else if ask.is_interactive() {
        let defaults: Vec<bool> = (0..order.len()).map(|p| answered.contains(&p)).collect();
        ask.multi_select("Endpoints to add", &items, &defaults)?
    } else {
        for item in &items {
            println!("{item}");
        }
        println!(
            "{}",
            ui::dim(&format!(
                "add them with `chainz doctor {chain} --discover --yes`, or one with `chainz update {chain} --add-rpc URL`"
            ))
        );
        return Ok(());
    };
    if picked.is_empty() {
        println!("Nothing added");
        return Ok(());
    }
    let edit = ChainEdit {
        add_rpcs: picked
            .iter()
            .map(|p| (None, probed[order[*p]].0.clone()))
            .collect(),
        ..ChainEdit::default()
    };
    let report = chainz.transact(|tx| tx.edit_chain(chain, &edit))?;
    println!(
        "Added {} to '{chain}': {}",
        chainz_core::fmt::count(report.added_endpoints.len(), "endpoint"),
        report.added_endpoints.join(", ")
    );
    ui::report_moved(&report.moved);
    Ok(())
}
