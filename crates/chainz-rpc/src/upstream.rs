//! Raw JSON-RPC forwarding to one chosen endpoint ([`HttpUpstream`]), the
//! one rule for trying a request again on the endpoint it went to
//! ([`SameEndpoint`]), which the gateway's router and the pinned fork proxy
//! both follow, and a patient retry loop for many reads in a row to one
//! public endpoint ([`RetryPolicy`], `doctor tokens`).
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
/// First wait after a rate limit that names none; doubles each time.
const RATE_LIMIT_BACKOFF: Duration = Duration::from_millis(250);
/// Wait before the one retry after a transient failure.
const RETRY_PAUSE: Duration = Duration::from_millis(100);

/// Whether to send a request again to the endpoint it just went to.
///
/// - A rate limit is waited out: a 429 always (a rejected request was not
///   processed), a [`LIMIT_EXCEEDED`] answer only for a read with a single
///   candidate endpoint (a pinned request, or a chain without failover). The wait is the `Retry-After`, else a backoff from 250 ms
///   doubling, and all the request's waits together stay within
///   [`SAME_ENDPOINT_WAIT`].
/// - Such a single-candidate read is sent again once after a transient
///   failure, but not after a timeout: that already took long enough.
///
/// Anything else stops here, and so does anything another endpoint can
/// take: the caller moves on.
#[derive(Debug, Clone)]
pub struct SameEndpoint {
    read: bool,
    alone: bool,
    waited: Duration,
    backoff: Duration,
    retried: bool,
}

impl SameEndpoint {
    /// For a request that is a `read` (safe to send twice), `alone` when
    /// this endpoint is the only one it may use.
    pub fn new(read: bool, alone: bool) -> Self {
        SameEndpoint {
            read,
            alone,
            waited: Duration::ZERO,
            backoff: RATE_LIMIT_BACKOFF,
            retried: false,
        }
    }

    /// Everything the request has waited on this endpoint so far.
    pub fn waited(&self) -> Duration {
        self.waited
    }

    /// Count a wait spent before sending (a rate-limit bucket's).
    pub fn spend(&mut self, wait: Duration) {
        self.waited += wait;
    }

    /// After an attempt ended with `result`: the wait before sending the
    /// request again here, or `None` to stop with this result. The wait is
    /// counted as spent.
    pub fn again(&mut self, result: &Result<Answer, RpcError>) -> Option<Duration> {
        let wait = match result {
            Err(RpcError::RateLimited { retry_after }) => retry_after.unwrap_or(self.backoff),
            Ok(answer) if answer.is_rate_limited() && self.read && self.alone => self.backoff,
            Err(error)
                if error.is_transient()
                    && *error != RpcError::Timeout
                    && self.read
                    && self.alone
                    && !self.retried =>
            {
                self.retried = true;
                return Some(RETRY_PAUSE);
            }
            _ => return None,
        };
        if self.waited + wait > SAME_ENDPOINT_WAIT {
            return None;
        }
        self.waited += wait;
        self.backoff *= 2;
        Some(wait)
    }

    /// Send a read through `upstream` to `target`, its only endpoint,
    /// trying again per the rule: the pinned fork proxy.
    pub async fn forward(
        upstream: &HttpUpstream,
        target: &Target,
        body: &Bytes,
    ) -> Result<Answer, RpcError> {
        let mut rule = SameEndpoint::new(true, true);
        loop {
            let result = upstream.send(target, body.clone()).await;
            match rule.again(&result) {
                Some(wait) => tokio::time::sleep(wait).await,
                None => return result,
            }
        }
    }
}

/// How [`RetryPolicy::run`] retries many reads in a row to one endpoint.
/// Per-attempt timeouts are the [`RpcClient`]'s.
///
/// What is retried is fixed: every transient failure
/// ([`RpcError::is_transient`]) and every rate limit
/// ([`RpcError::is_rate_limited`]; a 429 only while its wait is at most
/// [`RetryPolicy::max_retry_after`]).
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
    pub async fn run<T, F, Fut>(&self, mut call: F) -> Result<T, RpcError>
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

    fn limited() -> Result<Answer, RpcError> {
        Ok(Answer {
            body: Bytes::new(),
            code: Some(LIMIT_EXCEEDED),
        })
    }

    #[test]
    fn rate_limits_are_waited_out_within_the_same_endpoint_budget() {
        let mut rule = SameEndpoint::new(true, true);
        let waits: Vec<_> = std::iter::from_fn(|| rule.again(&limited())).collect();
        // 250 + 500 + 1000 ms; another 2 s would pass the 2 s budget.
        assert_eq!(waits, [250, 500, 1000].map(Duration::from_millis));

        let mut rule = SameEndpoint::new(true, true);
        rule.spend(Duration::from_millis(1_900));
        let short = Err(RpcError::RateLimited {
            retry_after: Some(Duration::from_millis(100)),
        });
        assert_eq!(rule.again(&short), Some(Duration::from_millis(100)));
        assert_eq!(rule.again(&short), None, "the budget is spent");
    }

    #[test]
    fn a_limit_exceeded_answer_is_waited_out_only_by_a_read_with_nowhere_else_to_go() {
        assert!(SameEndpoint::new(true, true).again(&limited()).is_some());
        assert_eq!(SameEndpoint::new(false, true).again(&limited()), None);
        assert_eq!(SameEndpoint::new(true, false).again(&limited()), None);
        // A 429 was not processed: any request waits it out.
        let rejected = Err(RpcError::RateLimited { retry_after: None });
        assert!(SameEndpoint::new(false, false).again(&rejected).is_some());
    }

    #[test]
    fn a_lone_read_is_tried_once_more_after_a_transient_failure_but_not_a_timeout() {
        let mut rule = SameEndpoint::new(true, true);
        assert_eq!(rule.again(&Err(RpcError::Connect)), Some(RETRY_PAUSE));
        assert_eq!(rule.again(&Err(RpcError::Connect)), None, "once");
        assert_eq!(
            SameEndpoint::new(true, true).again(&Err(RpcError::Timeout)),
            None
        );
        assert_eq!(
            SameEndpoint::new(false, true).again(&Err(RpcError::Connect)),
            None
        );
        assert_eq!(
            SameEndpoint::new(true, false).again(&Err(RpcError::Connect)),
            None
        );
        assert_eq!(
            SameEndpoint::new(true, true).again(&Err(RpcError::Http(400))),
            None
        );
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
