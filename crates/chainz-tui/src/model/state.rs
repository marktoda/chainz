//! The state the renderer and `--once --json` read, and how updates fold
//! into it.

use std::collections::VecDeque;

use chainz_rpc::health;
use chainz_rpc::{EndpointId, HealthSample, HealthStore};

use super::push_capped;
use super::status::{SLOW_FACTOR, SLOW_FLOOR_MS, lag_blocks};
use super::traffic::{FEED_CAP, FeedItem, TrafficSnapshot};
use super::update::{Fault, GatewayInfo, Head, Sheet, Update};
use crate::plan::{ChainInfo, ChainPlan, EndpointInfo, Plan, SignerPlan, Source};

/// The span the Traffic tab's request rate is measured over.
pub const FEED_RATE_SECS: u64 = 10;

/// One endpoint's live state.
#[derive(Debug, Clone)]
pub struct EndpointState {
    /// Name, displayable URL (redacted unless `--reveal`), websocket, and
    /// why it cannot be used.
    pub info: EndpointInfo,
    /// Its URL as configured (`${VAR}`s unexpanded): with its name, which
    /// node's history this is.
    pub config_url: String,
    /// Whether it is the chain's active endpoint in the config (the one
    /// `s` replaces; not necessarily the one serving, see
    /// [`State::serving`]).
    pub active: bool,
    pub tags: Vec<String>,
    /// Probe history, oldest first: the health store's plus this session's.
    pub samples: VecDeque<HealthSample>,
    /// Whether the latest sample is from this session.
    pub live: bool,
    /// The latest failure's message.
    pub message: Option<String>,
}

impl EndpointState {
    /// Whether this is the node named `name` at configured `url`: the
    /// identity its history is kept under ([`EndpointId`]).
    fn is(&self, name: &str, url: &str) -> bool {
        self.info.name == name && self.config_url == url
    }

    pub fn latest(&self) -> Option<&HealthSample> {
        self.samples.back()
    }

    /// Median latency over the recent successful probes.
    pub fn p50(&self) -> Option<u32> {
        health::p50(&self.samples).map(chainz_os::millis)
    }
}

/// One chain's live state.
#[derive(Debug, Clone)]
pub struct ChainState {
    /// What is shown about it.
    pub info: ChainInfo,
    /// Where its head and balances are read from; updates from another
    /// source are dropped.
    pub source: Source,
    /// The last head read successfully.
    pub head: Option<Head>,
    /// When a poll last found a newer block than the one shown (or the
    /// first), unix milliseconds: the HEAD cell pulses from then.
    pub head_changed_ms: Option<u64>,
    /// Why the last poll failed, if it did.
    pub fault: Option<Fault>,
    /// Whether the last poll went through the gateway.
    pub via_gateway: bool,
    /// Average block time, seconds.
    pub block_time: Option<f64>,
    /// Blocks behind the best head known when the last poll landed.
    pub lag: u64,
    /// Latency history of the active endpoint, oldest first; `None` is a
    /// failure. Seeded from the health store, extended by every poll, and
    /// as long as the store keeps ([`HealthStore::CAPACITY`]).
    pub samples: VecDeque<Option<u32>>,
    /// Its endpoints, in config order.
    pub endpoints: Vec<EndpointState>,
    /// When its endpoints were last probed in this session.
    pub probed_at_ms: Option<u64>,
    /// The last balances read successfully.
    pub balances: Option<Sheet>,
    /// When balances were last read, unix milliseconds.
    pub balances_at_ms: Option<u64>,
    /// Why the last balance read failed, if it did.
    pub balance_fault: Option<Fault>,
}

/// How long a new block's pulse lasts on the HEAD cell.
pub const PULSE_MS: u64 = 700;

impl ChainState {
    /// How long ago (at `now_ms`) the head last advanced, while its pulse
    /// is still showing.
    pub fn pulse_age(&self, now_ms: u64) -> Option<u64> {
        let age = now_ms.checked_sub(self.head_changed_ms?)?;
        (age < PULSE_MS).then_some(age)
    }

    fn new(plan: &ChainPlan, store: &HealthStore) -> Self {
        let id = plan.info.id;
        let endpoints: Vec<EndpointState> = plan
            .endpoints
            .iter()
            .map(|e| {
                let history = EndpointId::new(id, &e.info.name, &e.config_url);
                EndpointState {
                    info: e.info.clone(),
                    config_url: e.config_url.clone(),
                    active: e.info.name == plan.info.active,
                    tags: store.tags(history, e.info.websocket),
                    samples: store.samples(history).into(),
                    live: false,
                    message: None,
                }
            })
            .collect();
        let samples = endpoints
            .iter()
            .find(|e| e.active)
            .map(|e| e.samples.iter().map(HealthSample::ok_latency_ms).collect())
            .unwrap_or_default();
        ChainState {
            info: plan.info.clone(),
            source: plan.source,
            head: None,
            head_changed_ms: None,
            fault: None,
            via_gateway: false,
            block_time: None,
            lag: 0,
            samples,
            endpoints,
            probed_at_ms: None,
            balances: None,
            balances_at_ms: None,
            balance_fault: None,
        }
    }

    /// Median latency of the active endpoint over the recent polls, by
    /// the probes' rule ([`health::p50`]).
    pub fn p50(&self) -> Option<u32> {
        health::p50_ms(self.samples.iter().copied())
    }

    /// Seconds since the head block was produced.
    pub fn block_age(&self, now_ms: u64) -> Option<u64> {
        let timestamp = self.head.as_ref()?.timestamp?;
        Some((now_ms / 1_000).saturating_sub(timestamp))
    }

    /// The best head any endpoint of this chain reported in this session.
    fn best_probed_head(&self) -> Option<u64> {
        self.endpoints
            .iter()
            .filter(|e| e.live)
            .filter_map(|e| e.latest()?.head)
            .max()
    }
}

/// Everything the dashboard knows right now.
#[derive(Debug, Clone, Default)]
pub struct State {
    /// Chains, in config order.
    pub chains: Vec<ChainState>,
    /// Signers, in config order: the plan's, copied when the state is
    /// built (it is rebuilt with every new plan).
    pub signers: Vec<SignerPlan>,
    /// Token label names, the Balances tab's columns: the plan's
    /// [`Plan::token_names`], taken when the state is built.
    pub token_names: Vec<String>,
    pub gateway: Option<GatewayInfo>,
    /// The gateway's latest status and metrics.
    pub traffic: Option<TrafficSnapshot>,
    /// Why the gateway's control socket could not be read.
    pub traffic_error: Option<String>,
    /// The most recent proxied requests, oldest first.
    pub feed: VecDeque<FeedItem>,
}

impl State {
    /// A fresh state for `plan`, seeded with the persisted health history.
    pub fn new(plan: &Plan, store: &HealthStore) -> Self {
        State {
            chains: plan
                .chains
                .iter()
                .map(|c| ChainState::new(c, store))
                .collect(),
            signers: plan.signers.clone(),
            token_names: plan.token_names(),
            ..State::default()
        }
    }

    /// A state for a reloaded `plan` that keeps what is still true of the
    /// old one, so a config change does not blank the screen. What was read
    /// from the chain's source (head, latency, lag) is kept only where the
    /// source is the same ([`Plan::inherit`]).
    pub fn rebuilt(&self, plan: &Plan, store: &HealthStore) -> Self {
        let mut next = State::new(plan, store);
        for chain in &mut next.chains {
            let Some(old) = self
                .chains
                .iter()
                .find(|c| c.info.name == chain.info.name && c.info.id == chain.info.id)
            else {
                continue;
            };
            // Every field by name, so a new one is kept or dropped on
            // purpose.
            let ChainState {
                info,
                source,
                head,
                head_changed_ms: _,
                fault,
                via_gateway,
                block_time,
                lag,
                samples,
                endpoints,
                probed_at_ms,
                balances,
                balances_at_ms,
                balance_fault,
            } = old;
            chain.block_time = *block_time;
            chain.probed_at_ms = *probed_at_ms;
            // A sheet holds its amounts in the order of the chain's tokens.
            if info.tokens == chain.info.tokens {
                chain.balances = balances.clone();
                chain.balances_at_ms = *balances_at_ms;
            }
            if *source == chain.source {
                chain.head = head.clone();
                chain.fault = fault.clone();
                chain.balance_fault = balance_fault.clone();
                chain.via_gateway = *via_gateway;
                chain.lag = *lag;
                chain.samples = samples.clone();
            }
            for endpoint in &mut chain.endpoints {
                if let Some(previous) = endpoints
                    .iter()
                    .find(|e| e.is(&endpoint.info.name, &endpoint.config_url))
                {
                    endpoint.samples = previous.samples.clone();
                    endpoint.live = previous.live;
                    endpoint.message = previous.message.clone();
                }
            }
        }
        next.gateway = self.gateway.clone();
        next.traffic = self.traffic.clone();
        next.traffic_error = self.traffic_error.clone();
        next.feed = self.feed.clone();
        next
    }

    /// The endpoint serving `chain`: the one the gateway reports serving
    /// it from when the last head poll went through the gateway (it may
    /// have failed over from the configured one), else the configured
    /// active endpoint. The RPC column, `y`, the Endpoints tab's marker
    /// and the JSON all name this one.
    pub fn serving<'a>(&'a self, chain: &'a ChainState) -> &'a str {
        let from_gateway = chain
            .via_gateway
            .then_some(self.traffic.as_ref())
            .flatten()
            .and_then(|t| t.chains.iter().find(|c| c.chain == chain.info.name))
            .map(|c| c.active.as_str());
        from_gateway.unwrap_or(&chain.info.active)
    }

    /// The median latency above which a chain is `slow`: three times the
    /// (lower) median of the chains' medians, and never under
    /// [`SLOW_FLOOR_MS`].
    pub fn slow_threshold(&self) -> u32 {
        health::median(self.chains.iter().filter_map(ChainState::p50)).map_or(SLOW_FLOOR_MS, |m| {
            m.saturating_mul(SLOW_FACTOR).max(SLOW_FLOOR_MS)
        })
    }

    /// Requests per second over the last [`FEED_RATE_SECS`] of the feed.
    pub fn feed_rate(&self, now_ms: u64) -> f64 {
        let since = now_ms.saturating_sub(FEED_RATE_SECS * 1_000);
        // Records come in the order requests end, `at_ms` is when they began.
        let recent = self.feed.iter().filter(|r| r.at_ms >= since);
        recent.count() as f64 / FEED_RATE_SECS as f64
    }

    /// The chain named `name`, if it still reads from `source`: what was
    /// read from another source (an endpoint since replaced) is dropped.
    fn chain_from(&mut self, name: &str, source: Source) -> Option<&mut ChainState> {
        self.chains
            .iter_mut()
            .find(|c| c.info.name == name && c.source == source)
    }

    /// Fold one worker message into the state.
    pub fn apply(&mut self, update: Update) {
        match update {
            Update::Head {
                chain,
                source,
                at_ms,
                via_gateway,
                result,
                block_time,
            } => {
                let gateway_head = self.traffic.as_ref().and_then(|t| {
                    t.chains
                        .iter()
                        .find(|c| c.chain == chain)
                        .and_then(|c| c.head)
                });
                let Some(c) = self.chain_from(&chain, source) else {
                    return;
                };
                c.via_gateway = via_gateway;
                if block_time.is_some() {
                    c.block_time = block_time;
                }
                match result {
                    Ok(head) => {
                        push_capped(&mut c.samples, Some(head.latency_ms), HealthStore::CAPACITY);
                        let best = c.best_probed_head().max(gateway_head);
                        c.lag = lag_blocks(&head, best, c.block_time, at_ms);
                        if c.head
                            .as_ref()
                            .is_none_or(|shown| head.number > shown.number)
                        {
                            c.head_changed_ms = Some(at_ms);
                        }
                        c.head = Some(head);
                        c.fault = None;
                    }
                    Err(fault) => {
                        push_capped(&mut c.samples, None, HealthStore::CAPACITY);
                        c.fault = Some(fault);
                    }
                }
            }
            Update::Probes {
                chain,
                source,
                at_ms,
                results,
            } => {
                let Some(c) = self.chain_from(&chain, source) else {
                    return;
                };
                c.probed_at_ms = Some(at_ms);
                for probed in results {
                    let Some(e) = c
                        .endpoints
                        .iter_mut()
                        .find(|e| e.is(&probed.endpoint, &probed.url))
                    else {
                        continue;
                    };
                    e.live = true;
                    e.message = probed.message;
                    push_capped(&mut e.samples, probed.sample, HealthStore::CAPACITY);
                }
            }
            Update::Balances {
                chain,
                source,
                at_ms,
                result,
            } => {
                let Some(c) = self.chain_from(&chain, source) else {
                    return;
                };
                c.balances_at_ms = Some(at_ms);
                match result {
                    Ok(sheet) => {
                        c.balances = Some(sheet);
                        c.balance_fault = None;
                    }
                    Err(fault) => c.balance_fault = Some(fault),
                }
            }
            Update::Gateway(info) => {
                if info.is_none() {
                    self.traffic = None;
                    self.traffic_error = None;
                }
                self.gateway = info;
            }
            // A poll that was under way when the gateway stopped.
            Update::Traffic(_) | Update::Feed(_) if self.gateway.is_none() => {}
            Update::Traffic(Ok(snapshot)) => {
                self.traffic = Some(snapshot);
                self.traffic_error = None;
            }
            Update::Traffic(Err(message)) => self.traffic_error = Some(message),
            // A resubscription replays the backlog: keep only what is newer
            // than the newest record shown, so nothing doubles and nothing
            // lands out of order. IDs tell, given as requests end; `at_ms`
            // does not, being when they began, which for a slow one is
            // before requests already shown. But a restarted gateway counts
            // from 1 again: what began after every record shown is new too.
            Update::Feed(item) => {
                let newer = self.feed.back().is_none_or(|last| item.id > last.id)
                    || self.feed.iter().all(|shown| item.at_ms > shown.at_ms);
                if newer {
                    push_capped(&mut self.feed, item, FEED_CAP);
                }
            }
        }
    }
}
