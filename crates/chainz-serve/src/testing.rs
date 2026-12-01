//! Test support (feature `testing`): the real control handler over canned
//! state, for tests of control clients such as the dashboard.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chainz_os::SocketFile;
use chainz_rpc::control::{MetricsSnapshot, RequestRecord, Status};

use crate::control::{self, ControlState};
use crate::events::EventRing;
use crate::http::Tasks;

struct Canned {
    status: Mutex<Status>,
    metrics: Mutex<MetricsSnapshot>,
    reloads: AtomicU64,
    events: EventRing,
}

impl ControlState for Canned {
    fn status(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn metrics(&self) -> MetricsSnapshot {
        self.metrics
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn events(&self) -> &EventRing {
        &self.events
    }

    async fn reload(&self) -> anyhow::Result<()> {
        self.reloads.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// A control socket served by the gateway's own handler over the status,
/// metrics and events a test gives it. Every reload succeeds and is
/// counted.
///
/// Dropping it stops the server, closes every connection and removes the
/// socket file.
pub struct ControlServer {
    socket: SocketFile,
    state: Arc<Canned>,
    _server: Tasks,
}

impl std::fmt::Debug for ControlServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ControlServer")
            .field("path", &self.socket.path())
            .finish_non_exhaustive()
    }
}

impl ControlServer {
    /// Bind `socket` (mode 0600; a stale file there is replaced) and serve.
    pub async fn start(
        socket: &Path,
        status: Status,
        metrics: MetricsSnapshot,
    ) -> io::Result<Self> {
        let (listener, socket) = crate::control::bind(socket)?;
        let state = Arc::new(Canned {
            status: Mutex::new(status),
            metrics: Mutex::new(metrics),
            reloads: AtomicU64::new(0),
            events: EventRing::new(),
        });
        let mut server = Tasks::new();
        control::serve(&mut server, listener, state.clone(), Duration::ZERO);
        Ok(ControlServer {
            socket,
            state,
            _server: server,
        })
    }

    /// Keep a record for `backlog` requests and send it to every connected
    /// events client, with the ID it has.
    pub fn push_event(&self, record: RequestRecord) {
        self.state.events.push(record);
    }

    /// Replace the snapshot served by `/_chainz/metrics`.
    pub fn set_metrics(&self, metrics: MetricsSnapshot) {
        *self.state.metrics.lock().unwrap_or_else(|e| e.into_inner()) = metrics;
    }

    /// How many `POST /_chainz/reload` requests were served.
    pub fn reload_count(&self) -> u64 {
        self.state.reloads.load(Ordering::SeqCst)
    }

    /// How many events streams are following right now.
    pub fn event_subscribers(&self) -> usize {
        self.state.events.subscribers()
    }

    /// The socket path.
    pub fn path(&self) -> &Path {
        self.socket.path()
    }
}
