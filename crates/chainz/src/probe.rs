//! Probing endpoints that are not configured yet, for `add`, `update` and
//! `doctor --discover`. What "healthy" means and how endpoints rank is
//! `chainz_rpc::health`; probing the configured endpoints is `doctor`'s.

use anyhow::{Result, anyhow};
use chainz_core::model::Endpoint;
use chainz_core::redact;
use chainz_core::{Chainz, names};
use chainz_rpc::{ProbeResult, Ranking, RpcClient, Target};

use crate::{net, ui, view};

/// Check that `endpoint` answers with chain ID `chain_id`.
pub fn check(
    chainz: &Chainz,
    chain: &str,
    chain_id: u64,
    ep: &str,
    endpoint: &Endpoint,
) -> Result<()> {
    let target = net::target(chainz, chain, chain_id, ep, endpoint)?;
    net::block_on(RpcClient::new().check_chain_id(&target, chain_id))
        .map_err(|e| anyhow!("RPC check failed for {}: {e}", redact::url(&endpoint.url)))
}

/// Probe `urls` for chain `chain_id`. A URL that is not a valid endpoint is
/// dropped (with a warning), so each result is paired with the URL it
/// probed.
pub fn probe_urls(chain_id: u64, urls: &[String]) -> Vec<(String, ProbeResult)> {
    let mut probed: Vec<String> = Vec::with_capacity(urls.len());
    let mut targets = Vec::with_capacity(urls.len());
    for url in urls {
        match Target::new(chain_id, names::endpoint_name_for_url(url), url, &[]) {
            Ok(target) => {
                probed.push(url.clone());
                targets.push(target);
            }
            Err(e) => eprintln!(
                "{}",
                ui::ERR.warn(&format!("skipping {}: {e}", redact::url(url)))
            ),
        }
    }
    let mut results = net::block_on(async {
        let mut rx = chainz_rpc::probe_all(&RpcClient::new(), targets, chain_id);
        let mut out: Vec<Option<ProbeResult>> = vec![None; probed.len()];
        while let Some((i, r)) = rx.recv().await {
            out[i] = Some(r);
        }
        out
    });
    probed
        .into_iter()
        .zip(results.iter_mut())
        .filter_map(|(url, result)| Some((url, result.take()?)))
        .collect()
}

/// `probed` ranked, with one list item per URL in rank order: the URL
/// (redacted) and its latency, or what went wrong.
pub fn ranked_urls(probed: &[(String, ProbeResult)]) -> (Ranking, Vec<String>) {
    let results: Vec<&ProbeResult> = probed.iter().map(|(_, r)| r).collect();
    let ranking = Ranking::new(&results);
    let items = ranking
        .order
        .iter()
        .map(|&i| {
            let (url, result) = &probed[i];
            let health = view::health_cell(Some(ranking.health[i]), Some(result.latency));
            format!("{}  {health}", redact::url(url))
        })
        .collect();
    (ranking, items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chainz_rpc::RpcError;
    use std::time::Duration;

    #[test]
    fn ranked_urls_are_redacted() {
        let probed = vec![
            (
                "https://rpc.example/v2/abcdef0123456789abcdef0123456789".to_string(),
                ProbeResult {
                    latency: Duration::from_millis(12),
                    head: Some(1),
                    error: None,
                },
            ),
            (
                "https://down.example".to_string(),
                ProbeResult {
                    latency: Duration::from_millis(1),
                    head: None,
                    error: Some(RpcError::Connect),
                },
            ),
        ];
        let (ranking, items) = ranked_urls(&probed);
        assert_eq!(ranking.order, [0, 1]);
        assert!(!items[0].contains("abcdef0123456789"), "{}", items[0]);
        assert!(items[0].ends_with("  12ms"), "{}", items[0]);
        assert!(items[1].starts_with("https://down.example"), "{}", items[1]);
        assert!(items[1].ends_with("  ✗ connection failed"), "{}", items[1]);
    }
}
