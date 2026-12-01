//! Which endpoint a fork pins ([`pin`], or [`find_archive`] for `--block`),
//! and through what ([`upstream`]): the endpoint itself or a running
//! gateway pinned to it.

use crate::{net, ui};
use anyhow::{Result, anyhow, bail};
use chainz_core::Chainz;
use chainz_core::model::{Chain, Endpoint, RpcChoice};
use chainz_core::redact;
use chainz_core::route::Route;
use chainz_core::runtime::{GatewayState, Runtime};
use chainz_rpc::{Capabilities, RpcClient, Target, probe_capabilities};

/// The endpoint a fork pins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pinned {
    /// Its name: a configured endpoint's, or the name a one-off URL would
    /// get.
    pub name: String,
    pub endpoint: Endpoint,
    /// A `--rpc URL` the chain has no endpoint for: used for this fork only,
    /// and never through the gateway, which doesn't know it.
    pub one_off: bool,
    /// How to name it in messages: the endpoint's name, or the URL redacted.
    pub label: String,
}

impl Pinned {
    /// `--rpc NAME|URL` for `parent`'s `chain` ([`Chain::rpc_choice`]),
    /// resolved once: what it names is what the fork pins.
    pub fn choose(chainz: &Chainz, parent: &str, chain: &Chain, rpc: &str) -> Result<Self> {
        Ok(
            match chain.rpc_choice(parent, rpc, &chainz.secrets()?.vars)? {
                RpcChoice::Existing(name) => Pinned::configured(parent, chain, &name)?,
                RpcChoice::New(name, endpoint) => Pinned {
                    name,
                    label: redact::url(&endpoint.url),
                    endpoint,
                    one_off: true,
                },
            },
        )
    }

    /// `parent`'s endpoint `name`.
    fn configured(parent: &str, chain: &Chain, name: &str) -> Result<Self> {
        let endpoint = chain
            .rpcs
            .get(name)
            .ok_or_else(|| anyhow!("chain '{parent}' has no endpoint '{name}'"))?;
        Ok(Pinned {
            name: name.to_string(),
            endpoint: endpoint.clone(),
            one_off: false,
            label: name.to_string(),
        })
    }
}

/// The endpoint a fork pins without `--block`: `chosen` (`--rpc`, from
/// [`Pinned::choose`]), else the chain's active one. It must be HTTP and
/// serve the chain's ID.
pub async fn pin(
    chainz: &Chainz,
    parent: &str,
    chain: &Chain,
    chosen: Option<Pinned>,
    client: &RpcClient,
) -> Result<Pinned> {
    let asked = chosen.is_some();
    let pinned = match chosen {
        Some(pinned) => pinned,
        None => Pinned::configured(parent, chain, &chain.rpc)?,
    };
    let label = &pinned.label;
    if !pinned.endpoint.is_http() {
        if asked {
            bail!("--rpc {label} is a websocket endpoint, which a fork can't use");
        }
        bail!(
            "chain '{parent}' is on websocket endpoint '{}', which a fork can't use; pass --rpc NAME|URL, or activate an HTTP endpoint with `chainz update {parent} --rpc NAME`",
            pinned.name
        );
    }
    let target = net::target(chainz, parent, chain.id, &pinned.name, &pinned.endpoint)?;
    client.check_chain_id(&target, chain.id).await.map_err(|e| {
        let hint = match asked {
            true => String::new(),
            false => format!(
                " (pin another with --rpc NAME|URL; `chainz doctor {parent}` ranks the endpoints)"
            ),
        };
        anyhow!("can't fork '{parent}' from endpoint '{label}': {e}{hint}")
    })?;
    Ok(pinned)
}

/// The endpoint a fork pins with `--block`: the first archive-capable HTTP
/// endpoint in [`Chain::endpoints_by_preference`] order (cached capability
/// tags first, then a fresh probe). The fork refuses to start when none
/// qualifies.
pub async fn find_archive(
    chainz: &Chainz,
    parent: &str,
    chain: &Chain,
    block: u64,
    client: &RpcClient,
) -> Result<Pinned> {
    let mut candidates: Vec<(String, Target)> = Vec::new();
    for (name, endpoint) in chain.endpoints_by_preference(true) {
        match net::target(chainz, parent, chain.id, name, endpoint) {
            Ok(target) => candidates.push((name.to_string(), target)),
            Err(e) => eprintln!("{}", ui::ERR.warn(&format!("{e:#}"))),
        }
    }
    let mut store = crate::load::health_store();
    for (name, target) in &candidates {
        let cached = store
            .capabilities(chain.id, name)
            .is_some_and(|c| c.archive == Some(true));
        if cached && client.check_chain_id(target, chain.id).await.is_ok() {
            return Pinned::configured(parent, chain, name);
        }
    }

    eprintln!(
        "{}",
        ui::ERR.dim(&format!(
            "--block {block}: probing {} of '{parent}' for archive state…",
            chainz_core::fmt::count(candidates.len(), "endpoint")
        ))
    );
    let probes = candidates.iter().map(|(_, target)| {
        let (client, target, id) = (client.clone(), target.clone(), chain.id);
        async move {
            match client.check_chain_id(&target, id).await {
                Ok(()) => Some(probe_capabilities(&client, &target).await),
                Err(_) => None,
            }
        }
    });
    let probed: Vec<Option<Capabilities>> = net::join_indexed(probes.collect()).await?;
    let mut chosen = None;
    for ((name, _), capabilities) in candidates.iter().zip(probed) {
        let Some(capabilities) = capabilities else {
            continue;
        };
        if chosen.is_none() && capabilities.archive == Some(true) {
            chosen = Some(name.clone());
        }
        store.set_capabilities(chain.id, name, capabilities);
    }
    if let Some(warning) = store.save_or_warn() {
        eprintln!("{}", ui::ERR.warn(&warning));
    }
    let chosen = chosen.ok_or_else(|| {
        anyhow!(
            "--block {block} needs an archive endpoint, and none of the {} of '{parent}' serves historical state; add one with `chainz update {parent} --add-rpc URL`",
            chainz_core::fmt::count(candidates.len(), "HTTP endpoint")
        )
    })?;
    Pinned::configured(parent, chain, &chosen)
}

/// The upstream the fork's proxy forwards to: the endpoint itself, or,
/// when a gateway is running, the gateway pinned to that endpoint (so fork
/// traffic shows in its inspector; never for a one-off URL, which the
/// gateway doesn't know). Returns the route's name too. A gateway whose
/// record can't be read is said, and the fork goes direct.
pub fn upstream(
    chainz: &Chainz,
    runtime: &Runtime,
    parent: &str,
    chain_id: u64,
    pinned: &Pinned,
) -> Result<(Target, &'static str)> {
    let gateway = match runtime.gateway() {
        _ if pinned.one_off => None,
        Ok(GatewayState::Up(info)) => Route::through_gateway(
            &info,
            parent,
            chain_id,
            &pinned.name,
            pinned.endpoint.is_websocket(),
            false,
            true,
        ),
        Ok(_) => None,
        Err(e) => {
            eprintln!(
                "{}",
                ui::ERR.warn(&format!(
                    "not using the running gateway: its record can't be read: {e}"
                ))
            );
            None
        }
    };
    let route = match gateway {
        Some(route) => route,
        None => chainz.direct_route(parent, chain_id, &pinned.name, &pinned.endpoint)?,
    };
    let name = if route.via_gateway {
        "gateway"
    } else {
        "proxy"
    };
    Ok((net::to_target(&route)?, name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chainz_core::testing::TempStore;

    fn store(url: &str) -> TempStore {
        TempStore::new(
            &format!("version = 2\n[chains.eth]\nid = 1\nrpc = \"a\"\nrpcs.a = \"{url}\"\n"),
            None,
        )
    }

    fn pinned(store: &TempStore) -> Pinned {
        let chain = &store.chainz.config().chains["eth"];
        Pinned::configured("eth", chain, "a").unwrap()
    }

    /// A gateway whose record can't be read is passed over: the fork goes
    /// straight to the endpoint.
    #[test]
    fn an_unreadable_gateway_record_falls_back_to_the_endpoint() {
        let store = store("https://a.example");
        let _lock = store.runtime.acquire_serve_lock().unwrap().unwrap();
        std::fs::write(store.runtime.serve_json_path(), "not json").unwrap();
        assert!(store.runtime.gateway().is_err());
        let (target, route) =
            upstream(&store.chainz, &store.runtime, "eth", 1, &pinned(&store)).unwrap();
        assert_eq!(route, "proxy");
        assert!(
            target.url().as_str().starts_with("https://a.example"),
            "{target:?}"
        );
    }

    /// Anything else that stops the route is the fork's error, not a
    /// reason to say the gateway is unused.
    #[test]
    fn an_endpoint_that_does_not_resolve_is_an_error() {
        let store = store("https://a.example/${MISSING_KEY}");
        let error = upstream(&store.chainz, &store.runtime, "eth", 1, &pinned(&store)).unwrap_err();
        let error = format!("{error:#}");
        assert!(error.contains("MISSING_KEY"), "{error}");
    }
}
