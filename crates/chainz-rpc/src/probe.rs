//! Health probes: `eth_chainId` + `eth_blockNumber` in one batch.

use std::time::{Duration, Instant};

use serde_json::json;

use crate::client::{RpcClient, expect_chain};
use crate::error::RpcError;
use crate::hex;
use crate::target::Target;

/// The deadline for one whole probe.
const PROBE_DEADLINE: Duration = Duration::from_secs(4);

/// The outcome of one probe.
#[derive(Debug, Clone)]
pub struct ProbeResult {
    /// Wall time of the probe (up to the deadline on timeout).
    pub latency: Duration,
    /// The reported head block; `None` whenever the probe failed.
    pub head: Option<u64>,
    /// Why the probe failed, if it did.
    pub error: Option<RpcError>,
}

impl ProbeResult {
    /// Whether the probe succeeded.
    pub fn is_ok(&self) -> bool {
        self.error.is_none()
    }
}

/// One batch `[eth_chainId, eth_blockNumber]`, given 4 s in all; a chain
/// ID other than the target's is an error.
pub async fn probe(client: &RpcClient, target: &Target) -> ProbeResult {
    let start = Instant::now();
    let outcome = tokio::time::timeout(PROBE_DEADLINE, run(client, target))
        .await
        .unwrap_or(Err(RpcError::Timeout));
    let latency = start.elapsed();
    match outcome {
        Ok(head) => ProbeResult {
            latency,
            head: Some(head),
            error: None,
        },
        Err(e) => ProbeResult {
            latency,
            head: None,
            error: Some(e),
        },
    }
}

async fn run(client: &RpcClient, target: &Target) -> Result<u64, RpcError> {
    let mut results = client
        .batch(
            target,
            &[("eth_chainId", json!([])), ("eth_blockNumber", json!([]))],
        )
        .await?
        .into_iter();
    let (Some(chain), Some(head)) = (results.next(), results.next()) else {
        return Err(RpcError::InvalidResponse("short batch response".into()));
    };
    expect_chain(target.chain_id(), hex::value_u64(&chain?)?)?;
    hex::value_u64(&head?)
}
