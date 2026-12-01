use crate::common::*;
use chainz_rpc::{RpcClient, RpcError, probe};
use serde_json::json;

/// A mock answering the probe batch with the given chain ID and head.
fn node(chain_id: u64, head: u64) -> Mock {
    Mock::start(move |call| {
        Answer::Result(match call.method.as_str() {
            "eth_chainId" => json!(format!("{chain_id:#x}")),
            _ => json!(format!("{head:#x}")),
        })
    })
}

/// testkit's `Mock::start_probed` tells probes from other requests by their
/// shape; this is the check that the shape is still chainz's.
#[tokio::test]
async fn testkit_recognises_a_probe() {
    let server = Mock::start_probed(|_| Answer::Error(-32601));
    server.set_head(7);
    let r = probe(&RpcClient::new(), &server.target(1)).await;
    assert_eq!(r.head, Some(7), "{r:?}");
    assert_eq!((server.probes(), server.hits()), (1, 0));
}

#[tokio::test]
async fn probe_ok_and_chain_mismatch() {
    let server = node(8453, 1000);
    let client = RpcClient::new();

    let r = probe(&client, &server.target(8453)).await;
    assert!(r.is_ok(), "{r:?}");
    assert_eq!(r.head, Some(1000));
    assert_eq!(server.hits(), 1, "one batch request");

    let r = probe(&client, &server.target(1)).await;
    assert!(!r.is_ok());
    assert_eq!(
        r.error,
        Some(RpcError::ChainMismatch {
            expected: 1,
            actual: 8453
        })
    );
    assert_eq!(r.head, None);
    assert_redacted(&r, "");
}
