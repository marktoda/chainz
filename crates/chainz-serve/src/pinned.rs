//! A pinned proxy: one loopback URL, `http://127.0.0.1:<port>/<token>`,
//! that forwards every JSON-RPC body to **one** endpoint and nowhere else.
//!
//! This is what a fork needs: anvil fetches state lazily, so every request
//! must reach the same node, and anvil's argv (visible in `ps`) must carry
//! no endpoint secret. Retries stay on that endpoint
//! ([`RetryPolicy::same_endpoint_transient`], a `-32005` answer included);
//! there is no failover, no rate-limit smoothing and no inspector. When the
//! upstream is a running gateway's pinned route, the gateway retries and
//! the proxy only waits for it ([`Via::Gateway`]).
//!
//! The same loopback rules as the gateway apply: the
//! token, a `Host` naming this server, `POST` with `application/json`, no
//! CORS headers.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use chainz_core::runtime::{GatewayAddr, LOOPBACK};
use chainz_rpc::{HttpUpstream, RetryPolicy, RpcClient, Target};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::auth;
use crate::http::{self, BoxBody, PINNED, Reply, json};

/// A running pinned proxy; dropping it stops it at once (its only client,
/// the fork's anvil, is stopped with it).
pub struct PinnedProxy {
    addr: GatewayAddr,
    stop: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl std::fmt::Debug for PinnedProxy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PinnedProxy")
            .field("port", &self.addr.port)
            .finish_non_exhaustive()
    }
}

/// What a pinned proxy forwards to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Via {
    /// The endpoint itself: the proxy retries there.
    Endpoint,
    /// A running gateway's pinned route to the endpoint, which retries
    /// itself: the proxy sends each request once and waits as long as the
    /// gateway may take to answer it.
    Gateway,
}

impl Via {
    fn upstream(self) -> (RpcClient, RetryPolicy) {
        match self {
            Via::Endpoint => (RpcClient::new(), RetryPolicy::same_endpoint_transient()),
            Via::Gateway => (
                RpcClient::with_timeout(
                    crate::router::longest_pinned_answer(crate::gateway::UPSTREAM_TIMEOUT)
                        + GATEWAY_SLACK,
                ),
                RetryPolicy::once(),
            ),
        }
    }
}

/// What the proxy allows a gateway past its longest answer.
const GATEWAY_SLACK: Duration = Duration::from_secs(5);

struct State {
    upstream: HttpUpstream,
    retry: RetryPolicy,
    target: Target,
    addr: GatewayAddr,
}

impl PinnedProxy {
    /// Bind a free loopback port and serve: each request body goes to
    /// `target`, reached [`via`](Via) the endpoint or a gateway. The
    /// proxy's tasks live on the runtime that calls this.
    pub async fn start(target: Target, via: Via) -> io::Result<PinnedProxy> {
        let listener = TcpListener::bind(SocketAddr::from((LOOPBACK, 0))).await?;
        let addr = GatewayAddr {
            port: listener.local_addr()?.port(),
            token: auth::new_token(),
        };
        let (client, retry) = via.upstream();
        let state = Arc::new(State {
            upstream: HttpUpstream::new(client),
            retry,
            target,
            addr: addr.clone(),
        });
        let (stop, stopped) = watch::channel(false);
        let handler = move |request| {
            let state = state.clone();
            async move { handle(&state, request).await }
        };
        let task = tokio::spawn(http::serve(listener, handler, stopped, Duration::ZERO));
        Ok(PinnedProxy { addr, stop, task })
    }

    /// The URL to hand out (for example to `anvil --fork-url`). Contains
    /// the token: treat it as a secret from other local users.
    pub fn url(&self) -> String {
        self.addr.base_url()
    }
}

impl Drop for PinnedProxy {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        self.task.abort();
    }
}

/// One request: auth, then forwarding.
async fn handle(state: &State, request: Request<Incoming>) -> Response<BoxBody> {
    // Only `/<token>`: a chain or endpoint segment means nothing here.
    let authorize = |path: &str| {
        let token = GatewayAddr::parse_path(path)
            .filter(|path| path.chain.is_none())
            .map(|path| path.token);
        match token.is_some_and(|token| auth::token_matches(token, &state.addr.token)) {
            true => Ok(()),
            false => Err(http::forbidden()),
        }
    };
    let body = match http::guard(request, state.addr.port, authorize).await {
        Ok(((), body)) => body,
        Err(response) => return *response,
    };
    match state
        .retry
        .forward(&state.upstream, &state.target, &body)
        .await
    {
        Ok(answer) => json(StatusCode::OK, answer.body),
        // An HTTP error, so a client (anvil) treats it as a transport
        // failure and never as chain state.
        Err(error) => {
            Reply::failure(&error, &serde_json::Value::Null, PINNED, "upstream").into_response()
        }
    }
}
