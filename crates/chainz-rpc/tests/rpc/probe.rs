use crate::common::*;
use chainz_rpc::{RpcClient, RpcError, probe};
use serde_json::{Value, json};

/// A mock answering the probe batch with the given chain ID and head.
fn node(chain_id: u64, head: u64) -> Mock {
    Mock::http(move |_, req| {
        let out: Vec<Value> = req
            .json()
            .as_array()
            .unwrap()
            .iter()
            .map(|c| {
                let v = match c["method"].as_str().unwrap() {
                    "eth_chainId" => format!("0x{chain_id:x}"),
                    _ => format!("0x{head:x}"),
                };
                json!({"jsonrpc":"2.0","id":c["id"],"result":v})
            })
            .collect();
        Reply::json(Value::Array(out))
    })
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

