//! Raw JSON-RPC forwarding to one chosen endpoint ([`HttpUpstream`]), and
//! the same-endpoint retry loop ([`RetryPolicy`]) for callers without a
//! rate-limit bucket: the pinned fork proxy and `doctor tokens`. The gateway
//! retries in its router, where buckets and failover live, with the same
//! notion of a rate-limited [`Answer`] and the same [`SAME_ENDPOINT_WAIT`].
//!
//! [`HttpUpstream`] makes one attempt and never fails over; what to do
//! next is the caller's decision, made from the returned error
//! ([`RpcError::is_transient`], [`RpcError::is_rate_limited`]) or answer
//! ([`Answer::is_rate_limited`]).

use std::future::Future;
use std::time::Duration;

use bytes::Bytes;

use crate::client::{RpcClient, check_status};
use crate::error::{LIMIT_EXCEEDED, RpcError};
use crate::target::Target;

/// The longest a request waits out rate limits on one endpoint, and the
/// `Retry-After` a proxy names when its upstream named none.
pub const SAME_ENDPOINT_WAIT: Duration = Duration::from_secs(2);

/// How [`RetryPolicy::run`] retries on the same endpoint. Per-attempt
/// timeouts are the [`RpcClient`]'s.
///
/// What is retried is fixed: every transient failure
/// ([`RpcError::is_transient`]) and every rate limit
/// ([`RpcError::is_rate_limited`]; a 429 only while its wait is at most
/// [`RetryPolicy::max_retry_after`]). One attempt retries nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetryPolicy {
    /// Total attempts, including the first (0 is treated as 1).
    pub max_attempts: u32,
    /// Wait before the first retry; doubles after each retry.
    pub backoff: Duration,
    /// Cap on the doubled backoff.
    pub max_backoff: Duration,
    /// A 429 asking to wait longer than this is returned immediately as
    /// [`RpcError::RateLimited`] instead of being waited out.
    pub max_retry_after: Duration,
}

impl RetryPolicy {
    /// 3 attempts, every transient failure retried, backoff 100 ms doubling
    /// to 1 s, `Retry-After` waited out up to [`SAME_ENDPOINT_WAIT`].
    pub fn same_endpoint_transient() -> Self {
        RetryPolicy {
            max_attempts: 3,
            backoff: Duration::from_millis(100),
            max_backoff: Duration::from_secs(1),
            max_retry_after: SAME_ENDPOINT_WAIT,
        }
    }

    /// One attempt: for a caller whose upstream already retries.
    pub fn once() -> Self {
        RetryPolicy {
            max_attempts: 1,
            ..RetryPolicy::same_endpoint_transient()
        }
    }

    /// For many requests in a row to one public endpoint: up to five
    /// attempts on transient failures, waiting 0.5, 1, 2 then 4 s, or a
    /// rate limit's `Retry-After` up to 10 s.
    pub fn patient() -> Self {
        RetryPolicy {
            max_attempts: 5,
            backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(4),
            max_retry_after: Duration::from_secs(10),
        }
    }

    /// Run `call` (one request through [`RpcClient`], say) and retry it per
    /// this policy: up to `max_attempts` in all, waiting the backoff between
    /// attempts, or a 429's `Retry-After` when it is at most
    /// `max_retry_after` (a longer one returns the error at once).
    pub async fn run<T, F, Fut>(&self, call: F) -> Result<T, RpcError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, RpcError>>,
    {
        self.run_until(call, |_| false).await
    }

    /// Send `body` to `target` through `upstream`, retrying per this policy
    /// on errors and on rate-limited answers ([`Answer::is_rate_limited`]).
    /// When the attempts run out on a rate-limited answer, that answer is
    /// returned as it was sent.
    pub async fn forward(
        &self,
        upstream: &HttpUpstream,
        target: &Target,
        body: &Bytes,
    ) -> Result<Answer, RpcError> {
        self.run_until(
            || upstream.send(target, body.clone()),
            Answer::is_rate_limited,
        )
        .await
    }

    /// [`run`](Self::run), also retrying an `Ok` that `retry_ok` accepts
    /// (as a rate limit without `Retry-After`); the last one is returned
    /// when the attempts run out.
    async fn run_until<T, F, Fut>(
        &self,
        mut call: F,
        retry_ok: impl Fn(&T) -> bool,
    ) -> Result<T, RpcError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, RpcError>>,
    {
        let max_attempts = self.max_attempts.max(1);
        let mut attempt = 0;
        loop {
            attempt += 1;
            let result = call().await;
            if attempt >= max_attempts {
                return result;
            }
            let wait = match &result {
                Ok(answer) if retry_ok(answer) => self.backoff_for(attempt),
                Ok(_) => return result,
                Err(error) if !(error.is_transient() || error.is_rate_limited()) => {
                    return result;
                }
                Err(RpcError::RateLimited {
                    retry_after: Some(wait),
                }) if *wait > self.max_retry_after => return result,
                Err(RpcError::RateLimited {
                    retry_after: Some(wait),
                }) => *wait,
                Err(_) => self.backoff_for(attempt),
            };
            tokio::time::sleep(wait).await;
        }
    }

    /// The backoff before retry number `retry` (1-based).
    fn backoff_for(&self, retry: u32) -> Duration {
        let factor = 1u32
            .checked_shl(retry.saturating_sub(1))
            .unwrap_or(u32::MAX);
        self.backoff
            .checked_mul(factor)
            .unwrap_or(self.max_backoff)
            .min(self.max_backoff)
    }
}

/// An upstream's 2xx answer, JSON-RPC errors included.
#[derive(Debug, Clone, PartialEq)]
pub struct Answer {
    /// The body as the endpoint sent it.
    pub body: Bytes,
    /// The JSON-RPC error code of a single-object answer.
    pub code: Option<i64>,
}

impl Answer {
    /// Whether the answer is a rate limit: providers send
    /// [`LIMIT_EXCEEDED`] inside a 2xx.
    pub fn is_rate_limited(&self) -> bool {
        self.code == Some(LIMIT_EXCEEDED)
    }
}

/// Forwards raw JSON-RPC bodies (single or batch) to one chosen endpoint
/// over [`RpcClient`]'s connection pool.
#[derive(Debug, Clone)]
pub struct HttpUpstream {
    client: RpcClient,
}

impl HttpUpstream {
    /// Forward through `client`'s pool (and under its timeouts).
    pub fn new(client: RpcClient) -> Self {
        HttpUpstream { client }
    }

    /// Send `body` to `target` once and return the 2xx answer.
    ///
    /// POST with `content-type: application/json` and the target's
    /// headers. A 429 is [`RpcError::RateLimited`], another non-2xx is
    /// [`RpcError::Http`]. A 2xx body is returned as it is, JSON-RPC errors
    /// included.
    pub async fn send(&self, target: &Target, body: Bytes) -> Result<Answer, RpcError> {
        target.require_http()?;
        let raw = self.client.post_raw(target, body).await?;
        check_status(&raw)?;
        let code = rpc_error_code(&raw.body);
        Ok(Answer {
            body: raw.body,
            code,
        })
    }
}

/// Answers larger than this are not parsed for an error code (or, by the
/// gateway, for filter IDs and transaction hashes): an error answer, an ID
/// or a hash is small.
pub const MAX_INSPECTED_BODY: usize = 16 * 1024;

/// The JSON-RPC error code of a single-object response body, if any: the
/// one way chainz tells a 2xx answer that is an error (a
/// [`LIMIT_EXCEEDED`](crate::error::LIMIT_EXCEEDED) rate limit, say).
/// Batch (array) bodies, bodies without an error and bodies over
/// [`MAX_INSPECTED_BODY`] yield `None`.
fn rpc_error_code(body: &[u8]) -> Option<i64> {
    if body.len() > MAX_INSPECTED_BODY {
        return None;
    }
    #[derive(serde::Deserialize)]
    struct Single {
        error: Option<ErrorObj>,
    }
    #[derive(serde::Deserialize)]
    struct ErrorObj {
        code: i64,
    }
    serde_json::from_slice::<Single>(body)
        .ok()?
        .error
        .map(|e| e.code)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn quick(max_attempts: u32) -> RetryPolicy {
        RetryPolicy {
            max_attempts,
            backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(2),
            max_retry_after: Duration::from_millis(50),
        }
    }

    #[tokio::test]
    async fn run_retries_transient_errors_up_to_max_attempts() {
        let calls = AtomicU32::new(0);
        let ok = quick(3)
            .run(|| {
                let n = calls.fetch_add(1, Ordering::SeqCst);
                async move { if n < 2 { Err(RpcError::Timeout) } else { Ok(n) } }
            })
            .await;
        assert_eq!(ok, Ok(2));

        // Exhausted: the last error.
        calls.store(0, Ordering::SeqCst);
        let failed: Result<(), _> = quick(2)
            .run(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(RpcError::Connect) }
            })
            .await;
        assert_eq!(failed, Err(RpcError::Connect));
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Not transient: one attempt.
        calls.store(0, Ordering::SeqCst);
        let failed: Result<(), _> = quick(5)
            .run(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                async { Err(RpcError::Http(404)) }
            })
            .await;
        assert_eq!(failed, Err(RpcError::Http(404)));
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        // A Retry-After beyond the policy's limit is not waited out.
        calls.store(0, Ordering::SeqCst);
        let long = RpcError::RateLimited {
            retry_after: Some(Duration::from_secs(60)),
        };
        let failed: Result<(), _> = quick(5)
            .run(|| {
                calls.fetch_add(1, Ordering::SeqCst);
                let long = long.clone();
                async move { Err(long) }
            })
            .await;
        assert_eq!(failed, Err(long));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn error_code_helper() {
        assert_eq!(
            rpc_error_code(br#"{"jsonrpc":"2.0","id":1,"error":{"code":-32005,"message":"x"}}"#),
            Some(-32005)
        );
        assert_eq!(
            rpc_error_code(br#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#),
            None
        );
        assert_eq!(rpc_error_code(br#"[{"error":{"code":-32005}}]"#), None);
        assert_eq!(rpc_error_code(b"garbage"), None);
        let mut big = br#"{"error":{"code":-32005},"pad":""#.to_vec();
        big.resize(MAX_INSPECTED_BODY, b' ');
        big.extend(br#""}"#);
        assert_eq!(rpc_error_code(&big), None);
    }

    #[test]
    fn backoff_doubles_and_caps() {
        let p = RetryPolicy {
            backoff: Duration::from_millis(10),
            max_backoff: Duration::from_millis(50),
            ..quick(5)
        };
        let waits: Vec<_> = [1, 2, 3, 4, 60]
            .map(|r| p.backoff_for(r).as_millis())
            .into();
        assert_eq!(waits, [10, 20, 40, 50, 50]);
    }
}
