//! Health probes: `eth_chainId` + `eth_blockNumber` in one batch, or one
//! by one where batches are refused.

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
    /// Wall time of the probe (up to the deadline on timeout), without the
    /// batch an endpoint refused.
    pub latency: Duration,
    /// The reported head block; `None` whenever the probe failed.
    pub head: Option<u64>,
    /// Why the probe failed, if it did.
    pub error: Option<RpcError>,
}

impl ProbeResult {
    pub fn is_ok(&self) -> bool {
        self.error.is_none()
    }
}

/// One batch `[eth_chainId, eth_blockNumber]`, given 4 s in all; a chain
/// ID other than the target's is an error. An endpoint that answers but may
/// have refused the batch as such is asked again, one call per request: not
/// every endpoint takes batches, and it serves everything else.
pub async fn probe(client: &RpcClient, target: &Target) -> ProbeResult {
    let mut start = Instant::now();
    let asked = async {
        match batched(client, target).await {
            Err(e) if may_be_the_batch(&e) => {
                start = Instant::now();
                one_by_one(client, target).await
            }
            outcome => outcome,
        }
    };
    let outcome = tokio::time::timeout(PROBE_DEADLINE, asked)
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

/// Whether `error`, a batch's answer, may be about the batch rather than
/// the endpoint. Not when the endpoint is unreachable, refuses the caller
/// or asks it to slow down: another request would say the same.
fn may_be_the_batch(error: &RpcError) -> bool {
    match error {
        RpcError::Rpc { .. } => !error.is_rate_limited(),
        RpcError::Http(status) => !matches!(status, 401 | 403) && !error.is_transient(),
        RpcError::InvalidResponse(_) => true,
        _ => false,
    }
}

async fn one_by_one(client: &RpcClient, target: &Target) -> Result<u64, RpcError> {
    let (chain, head) = tokio::join!(client.check_chain_id(target), client.block_number(target));
    chain?;
    head
}

async fn batched(client: &RpcClient, target: &Target) -> Result<u64, RpcError> {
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
