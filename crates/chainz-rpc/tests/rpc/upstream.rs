use std::time::{Duration, Instant};

use crate::common::*;
use bytes::Bytes;
use chainz_rpc::{HttpUpstream, RetryPolicy, RpcClient, RpcError};
use serde_json::json;

const BODY: &str = r#"{"jsonrpc":"2.0","id":7,"method":"eth_blockNumber","params":[]}"#;

fn fast_policy() -> RetryPolicy {
    RetryPolicy {
        backoff: Duration::from_millis(5),
        max_backoff: Duration::from_millis(20),
        ..RetryPolicy::same_endpoint_transient()
    }
}

/// One request, no retry policy: [`HttpUpstream::send`] makes one attempt.
async fn send_once(server: &Mock) -> Result<Bytes, RpcError> {
    HttpUpstream::new(RpcClient::new())
        .send(&server.target(1), Bytes::from_static(BODY.as_bytes()))
        .await
        .map(|answer| answer.body)
}

async fn send(server: &Mock, policy: &RetryPolicy) -> Result<Bytes, RpcError> {
    send_with(server, policy, RpcClient::new()).await
}

async fn send_with(
    server: &Mock,
    policy: &RetryPolicy,
    client: RpcClient,
) -> Result<Bytes, RpcError> {
    let up = HttpUpstream::new(client);
    policy
        .forward(&up, &server.target(1), &Bytes::from_static(BODY.as_bytes()))
        .await
        .map(|answer| answer.body)
}

fn ok(req: &Request) -> Reply {
    Reply::result(req, json!("0x10"))
}

#[tokio::test]
async fn forwards_body_and_headers_verbatim() {
    let server = Mock::http(|_, req| ok(req));
    let r = send_once(&server).await.unwrap();
    assert_eq!(server.hits(), 1);
    let req = &server.requests()[0];
    assert_eq!(req.body, BODY.as_bytes());
    assert_eq!(req.header("x-api-key").as_deref(), Some(HEADER_SECRET));
    assert_eq!(
        req.header("content-type").as_deref(),
        Some("application/json")
    );
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&r).unwrap()["id"],
        7
    );
}

#[tokio::test]
async fn short_429_is_waited_out_on_same_target() {
    let server = Mock::http(|i, req| {
        if i == 0 {
            Reply::status(429).header("Retry-After", "1")
        } else {
            ok(req)
        }
    });
    let start = Instant::now();
    send(&server, &fast_policy()).await.unwrap();
    assert!(start.elapsed() >= Duration::from_secs(1));
    assert_eq!(server.hits(), 2);
}

#[tokio::test]
async fn missing_retry_after_uses_backoff() {
    let server = Mock::http(|i, req| if i == 0 { Reply::status(429) } else { ok(req) });
    send(&server, &fast_policy()).await.unwrap();
    assert_eq!(server.hits(), 2);
}

#[tokio::test]
async fn long_429_returns_rate_limited_without_waiting() {
    let server = Mock::http(|_, _| Reply::status(429).header("Retry-After", "30"));
    let start = Instant::now();
    let err = send(&server, &fast_policy()).await.unwrap_err();
    assert!(start.elapsed() < Duration::from_secs(2));
    assert_eq!(
        err,
        RpcError::RateLimited {
            retry_after: Some(Duration::from_secs(30))
        }
    );
    assert_eq!(server.hits(), 1);
}

#[tokio::test]
async fn gateway_status_is_retried_then_exhausted() {
    let server = Mock::http(|i, req| if i < 2 { Reply::status(503) } else { ok(req) });
    send(&server, &fast_policy()).await.unwrap();
    assert_eq!(server.hits(), 3);

    let server = Mock::http(|_, _| Reply::status(502));
    let err = send(&server, &fast_policy()).await.unwrap_err();
    assert_eq!(err, RpcError::Http(502));
    assert_eq!(server.hits(), 3);
}

#[tokio::test]
async fn non_retryable_status_fails_after_one_attempt() {
    let server = Mock::http(|_, _| Reply::status(400));
    let err = send(&server, &fast_policy()).await.unwrap_err();
    assert_eq!(err, RpcError::Http(400));
    assert_eq!(server.hits(), 1);
}

#[tokio::test]
async fn send_makes_a_single_attempt() {
    for resp in [
        Reply::status(503),
        Reply::status(429).header("Retry-After", "0"),
    ] {
        let server = Mock::http(move |_, _| resp.clone());
        let err = send_once(&server).await.unwrap_err();
        assert!(matches!(
            err,
            RpcError::Http(503) | RpcError::RateLimited { .. }
        ));
        assert_eq!(server.hits(), 1);
    }
}

#[tokio::test]
async fn timeouts_and_connect_errors_are_retried() {
    let server = Mock::http(|i, req| {
        if i == 0 {
            ok(req).delay(Duration::from_secs(5))
        } else {
            ok(req)
        }
    });
    // The per-attempt timeout is the client's.
    send_with(
        &server,
        &fast_policy(),
        RpcClient::with_timeout(Duration::from_millis(200)),
    )
    .await
    .unwrap();
    assert_eq!(server.hits(), 2);

    let up = HttpUpstream::new(RpcClient::new());
    let start = Instant::now();
    let target = dead_target();
    let err = fast_policy()
        .forward(&up, &target, &Bytes::from_static(BODY.as_bytes()))
        .await
        .unwrap_err();
    assert_eq!(err, RpcError::Connect);
    assert!(
        start.elapsed() >= Duration::from_millis(15),
        "backed off twice"
    );
    assert_redacted(&err, &err.to_string());
}

#[tokio::test]
async fn a_body_cut_off_mid_read_is_transient() {
    let server = Mock::http(|i, req| if i == 0 { ok(req).cut() } else { ok(req) });
    send(&server, &fast_policy()).await.unwrap();
    assert_eq!(server.hits(), 2, "retried on the same endpoint");

    let server = Mock::http(|_, req| ok(req).cut());
    let err = send_once(&server).await.unwrap_err();
    assert_eq!(err, RpcError::BodyRead);
    assert!(err.is_transient());
    assert_eq!(server.hits(), 1);
}

#[tokio::test]
async fn a_limit_exceeded_answer_is_retried_then_returned_as_sent() {
    let limited =
        json!({"jsonrpc": "2.0", "id": 7, "error": {"code": -32005, "message": "slow down"}});
    let server = Mock::http({
        let limited = limited.clone();
        move |i, req| {
            if i == 0 {
                Reply::json(limited.clone())
            } else {
                ok(req)
            }
        }
    });
    send(&server, &fast_policy()).await.unwrap();
    assert_eq!(server.hits(), 2);

    let server = Mock::http(move |_, _| Reply::json(limited.clone()));
    let body = send(&server, &fast_policy()).await.unwrap();
    assert_eq!(server.hits(), 3);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap()["error"]["code"],
        -32005
    );
}

#[tokio::test]
async fn once_retries_nothing() {
    let server = Mock::http(|_, _| Reply::status(503));
    let err = send(&server, &RetryPolicy::once()).await.unwrap_err();
    assert_eq!(err, RpcError::Http(503));
    assert_eq!(server.hits(), 1);
}
