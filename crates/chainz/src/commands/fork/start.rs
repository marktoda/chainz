//! `chainz fork CHAIN`: start a fork and supervise it until it stops.

use super::fund::{self, FundPlan};
use super::{endpoint, process};
use crate::cli::ForkArgs;
use crate::load::open;
use crate::sys::{self, Started};
use crate::{net, ui};
use anyhow::{Context as _, Result, anyhow, bail};
use chainz_core::Chainz;
use chainz_core::fmt::{group, short_address};
use chainz_core::forks;
use chainz_core::model::{Chain, Config};
use chainz_core::resolve::{self, Policy};
use chainz_core::runtime::{ForkClaim, ForkRecord, LOOPBACK, PortReservation, Runtime};
use chainz_os::LogMode;
use chainz_rpc::RpcClient;
use chainz_serve::{PinnedProxy, Via};
use std::fs::File;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Child, ExitStatus};
use std::time::{Duration, Instant};

/// Fork ports are allocated from here upward.
const FIRST_PORT: u16 = 8601;
/// How long anvil may take to come up (it fetches the fork block first).
const READY_TIMEOUT: Duration = Duration::from_secs(120);
/// How long one request to anvil may take once it is up: a deal walks
/// upstream state through the proxy.
const DEAL_TIMEOUT: Duration = Duration::from_secs(90);
/// How long finding an endpoint and reserving a port may take.
const SETUP_TIMEOUT: Duration = Duration::from_secs(90);

/// How long `--detach` waits for the background supervisor to set up,
/// start anvil and make `grants` grants.
fn detach_timeout(grants: usize) -> Duration {
    let requests = u32::try_from(grants).unwrap_or(u32::MAX).saturating_add(1);
    (SETUP_TIMEOUT + READY_TIMEOUT).saturating_add(DEAL_TIMEOUT.saturating_mul(requests))
}

/// How many auto-allocated ports a fork tries. Each lost attempt means
/// another program (or another user's or runtime dir's chainz, which the
/// reservation does not see) bound that port first, and the next attempt
/// starts above it, so this only stops a fork walking the whole port range
/// should anvil ever report "in use" for something else.
const PORT_ATTEMPTS: u32 = 64;

/// The first port from `start` upward that is not busy.
fn first_free_port(start: u16, mut busy: impl FnMut(u16) -> bool) -> Option<u16> {
    (start..=u16::MAX).find(|port| !busy(*port))
}

/// The first port from `from` upward that no other chainz process has
/// reserved and nothing listens on, reserved for us.
fn reserve_free_port(runtime: &Runtime, from: u16) -> Result<PortReservation> {
    let mut reservation = None;
    first_free_port(from, |port| {
        if port_busy(port) {
            return true;
        }
        reservation = runtime.reserve_port(port).transpose();
        reservation.is_none()
    })
    .ok_or_else(|| anyhow!("no free port from {from} upward"))?;
    reservation
        .expect("reserved the port found")
        .context("unable to reserve a port")
}

/// Whether something already listens on the loopback port.
fn port_busy(port: u16) -> bool {
    TcpListener::bind((LOOPBACK, port)).is_err()
}

/// Who and what to fund. `--no-fund` and a chain without a signer address
/// fund nothing; the latter is an error only when `--fund` was asked for.
fn plan_funding(
    config: &Config,
    chain_name: &str,
    chain: &Chain,
    args: &ForkArgs,
) -> Result<Option<FundPlan>> {
    if args.no_fund {
        return Ok(None);
    }
    let signer = chain.signer.as_ref().and_then(|name| {
        let address = config.signers.get(name)?.address?;
        Some((name.clone(), address))
    });
    let Some((signer, address)) = signer else {
        if args.fund.is_some() {
            bail!(
                "--fund: chain '{chain_name}' has no signer with a cached address to fund (pass --no-fund to fork without funding)"
            );
        }
        eprintln!(
            "{}",
            ui::ERR.warn(&format!(
                "chain '{chain_name}' has no signer with a cached address; nothing funded"
            ))
        );
        return Ok(None);
    };
    Ok(Some(FundPlan {
        signer,
        address,
        native_symbol: chainz_core::chains::native_symbol(config.network_id(chain)),
        tokens: fund::plan_tokens(
            config,
            chain_name,
            chain,
            args.fund.as_deref().unwrap_or(""),
        )?,
    }))
}

fn summary_line(record: &ForkRecord, block: u64) -> String {
    format!(
        "{}  {}  block {}  chain {}",
        record.name,
        record.rpc_url(),
        group(block),
        record.chain_id
    )
}

pub fn start(args: ForkArgs) -> Result<i32> {
    let chainz = open()?;
    let runtime = Runtime::resolve()?;
    let query = args.chain.as_deref().expect("clap requires CHAIN");
    let config = chainz.config();
    let (parent, chain) = resolve::configured(config, query, Policy::Prefix)?;
    let parent = parent.to_string();
    forks::check_forkable(&parent, config.network_id(chain))?;

    process::reap(&runtime)?;
    let name = args
        .name
        .clone()
        .unwrap_or_else(|| forks::default_fork_name(&parent));
    forks::check_fork_name(config, &name)?;
    // Said before anything starts; claiming the name below is the check
    // that holds when two forks race for it.
    if runtime.fork_live(&name).unwrap_or(false) {
        return Err(already_running(&name));
    }
    // Resolved before anything starts (or detaches), and only here.
    let rpc = match &args.rpc {
        Some(rpc) => Some(endpoint::Pinned::choose(&chainz, &parent, chain, rpc)?),
        None => None,
    };
    let funding = plan_funding(config, &parent, chain, &args)?;
    match args.port {
        Some(0) => bail!("--port 0 is not a usable port"),
        Some(port) if port_busy(port) => bail!("port {port} is already in use"),
        _ => {}
    }

    let detached = sys::is_detached();
    if args.detach && !detached {
        let grants = funding.as_ref().map_or(0, |f| f.tokens.len() + 1);
        return detach(&runtime, &name, detach_timeout(grants));
    }

    let job = Job {
        chainz: &chainz,
        runtime: &runtime,
        parent: &parent,
        chain,
        name: &name,
        args: &args,
        rpc,
        chain_id: args.chain_id.unwrap_or(chain.id),
        funding: funding.as_ref(),
        detached,
    };
    net::block_on(async {
        let mut stop = process::StopSignals::new().context("unable to catch stop signals")?;
        let claim = runtime
            .claim_fork(&name)
            .context("unable to claim the fork name")?
            .ok_or_else(|| already_running(&name))?;
        let mut supervisor = Supervisor {
            anvil: None,
            claim,
            port: None,
        };
        supervise(&mut supervisor, &job, &mut stop).await
    })
}

fn already_running(name: &str) -> anyhow::Error {
    anyhow!(
        "fork '{name}' is already running; stop it with `chainz fork stop {name}` or pick another with --name"
    )
}

/// Whether the supervisor `pid` registered fork `name`. A record that can't
/// be read is an error: "not registered" would wait for a supervisor that
/// is still running.
fn registered(runtime: &Runtime, name: &str, pid: u32) -> Result<bool> {
    Ok(runtime.fork(name)?.is_some_and(|record| record.pid == pid))
}

/// `--detach`: run this command again as a background supervisor and
/// return once it is ready: it prints the summary, then closes the pipe.
/// Its stderr, and later its stdout, is the log.
fn detach(runtime: &Runtime, name: &str, timeout: Duration) -> Result<i32> {
    let log_path = process::log_path(name)?;
    let mut child = sys::launch_detached(&log_path, LogMode::Truncate)
        .context("unable to start the background supervisor")?;
    let started = child.wait_started(timeout, process::SUPERVISOR_GRACE, |pid| {
        registered(runtime, name, pid)
    })?;
    let why = match started {
        Started::Up(summary) => {
            print!("{summary}");
            eprintln!(
                "{}",
                ui::ERR.dim(&format!(
                    "detached (pid {}); log {}; stop with `chainz fork stop {name}`",
                    child.pid(),
                    log_path.display()
                ))
            );
            return Ok(0);
        }
        Started::Failed(status) => format!("({status})"),
        Started::TimedOut => format!("within {} s", timeout.as_secs()),
    };
    bail!(
        "the fork did not start {why}:\n{}",
        process::log_tail(&log_path, 0, process::DETACHED_TAIL_LINES)
    )
}

/// Everything the supervisor needs to start one fork.
struct Job<'a> {
    chainz: &'a Chainz,
    runtime: &'a Runtime,
    parent: &'a str,
    chain: &'a Chain,
    name: &'a str,
    /// `--block`, `--port` and `--chain-id` say what to start.
    args: &'a ForkArgs,
    /// `--rpc`, resolved.
    rpc: Option<endpoint::Pinned>,
    /// The chain ID the fork reports: `--chain-id`, else the parent's.
    chain_id: u64,
    funding: Option<&'a FundPlan>,
    detached: bool,
}

/// Owns the claim on the name, the anvil child and its port. Dropping it
/// stops anvil, then releases the claim (which removes the fork's files)
/// and the port, on every exit path.
struct Supervisor {
    anvil: Option<Child>,
    claim: ForkClaim,
    port: Option<PortReservation>,
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        if let Some(mut anvil) = self.anvil.take() {
            process::stop_child(&mut anvil);
        }
    }
}

/// A fork that is up and registered.
struct Running {
    /// Keeps the proxy serving for the fork's whole life.
    _proxy: PinnedProxy,
    log_path: PathBuf,
}

/// Start the fork, then wait. A stop signal exits with 128 + its number
/// (130 for Ctrl-C) whether it arrives while starting or once running.
async fn supervise(
    supervisor: &mut Supervisor,
    job: &Job<'_>,
    stop: &mut process::StopSignals,
) -> Result<i32> {
    let running = tokio::select! {
        result = start_fork(supervisor, job) => result?,
        code = stop.recv() => return Ok(code),
    };
    let mut poll = tokio::time::interval(Duration::from_millis(200));
    loop {
        tokio::select! {
            code = stop.recv() => {
                ui::err_line(&ui::ERR.dim(&format!("stopped {}", job.name)));
                return Ok(code);
            }
            _ = poll.tick() => {}
        }
        if let Some(anvil) = supervisor.anvil.as_mut()
            && let Some(status) = anvil.try_wait()?
        {
            ui::err_line(&ui::ERR.fail(&format!(
                "anvil exited ({status}); {} is gone. Log: {}",
                job.name,
                running.log_path.display()
            )));
            return Ok(1);
        }
    }
}

async fn start_fork(supervisor: &mut Supervisor, job: &Job<'_>) -> Result<Running> {
    let Job {
        chainz,
        runtime,
        parent,
        chain,
        name,
        args,
        chain_id,
        ..
    } = *job;
    let client = RpcClient::new();
    let endpoint = match (job.rpc.clone(), args.block) {
        (None, Some(block)) => {
            endpoint::find_archive(chainz, parent, chain, block, &client).await?
        }
        (rpc, _) => endpoint::pin(chainz, parent, chain, rpc, &client).await?,
    };

    // One upstream for the fork's whole life, always behind our own
    // proxy: the real endpoint, or a running gateway pinned to it. Anvil's
    // argv (world-readable in /proc) then only ever holds the proxy's
    // per-fork token, never the gateway's token or an endpoint secret.
    // Retries stay on that endpoint: mixing nodes would corrupt the fork.
    let (target, via) = endpoint::upstream(chainz, runtime, parent, chain.id, &endpoint)?;
    let route = match via {
        Via::Gateway => "gateway",
        Via::Endpoint => "proxy",
    };
    let proxy = PinnedProxy::start(target, via)
        .await
        .context("unable to start the fork proxy")?;

    let log_path = process::log_path(name)?;
    // Detached, `detach` already emptied the log before starting us.
    let mode = if job.detached {
        LogMode::Append
    } else {
        LogMode::Truncate
    };
    let log = chainz_os::open_own_log(&log_path, mode)
        .with_context(|| format!("unable to open {}", log_path.display()))?;
    let mut record = spawn_on_free_port(supervisor, job, &proxy.url(), &log, &log_path).await?;
    let port = record.port;

    let anvil_client = RpcClient::with_timeout(DEAL_TIMEOUT);
    let anvil = process::anvil_target(chain_id, port)?;
    let block = anvil_client
        .block_number(&anvil)
        .await
        .map_err(|e| anyhow!("the fork does not answer eth_blockNumber: {e}"))?;
    let report = match job.funding {
        Some(plan) => Some((plan, fund::fund(&anvil_client, &anvil, plan).await)),
        None => None,
    };

    record.ready = true;
    supervisor
        .claim
        .register(&record)
        .context("unable to register the fork")?;

    ui::out_line(&summary_line(&record, block));
    if let Some((plan, report)) = &report {
        if !report.funded.is_empty() {
            ui::out_line(&format!(
                "funded {} ({}): {}",
                short_address(&plan.address),
                plan.signer,
                report.funded.join(", ")
            ));
        }
        for (what, why) in &report.failed {
            ui::out_line(&ui::warn(&format!("could not fund {what}: {why}")));
        }
    }
    let notice = format!(
        "upstream {parent}/{} (pinned, via {route}); log {}",
        endpoint.label,
        log_path.display()
    );
    if job.detached {
        // Closing the stdout pipe releases the waiting `--detach` parent.
        sys::detached_ready().context("unable to redirect output to the log")?;
        ui::err_line(&format!("chainz fork: {name} up; {notice}"));
    } else {
        use std::io::Write;
        let _ = std::io::stdout().flush();
        ui::err_line(&ui::ERR.dim(&format!("{notice}; ctrl-c to stop")));
    }
    Ok(Running {
        _proxy: proxy,
        log_path,
    })
}

/// Spawn anvil on `--port`, or on the first free port from
/// [`FIRST_PORT`] up, and wait until it serves. The port is reserved
/// first ([`Runtime::reserve_port`]), so no other chainz process of ours
/// picks it; anything else can still bind an auto-allocated port before
/// anvil does (anvil binds only after fetching the fork's first block):
/// then the next port up is tried. `--port` is used as given, or it is an
/// error. Registers each anvil (not yet ready) as it is spawned, and
/// returns the record.
async fn spawn_on_free_port(
    supervisor: &mut Supervisor,
    job: &Job<'_>,
    fork_url: &str,
    log: &File,
    log_path: &Path,
) -> Result<ForkRecord> {
    let Job {
        runtime,
        parent,
        name,
        args,
        chain_id,
        ..
    } = *job;
    let mut from = FIRST_PORT;
    let mut attempt = 0;
    loop {
        attempt += 1;
        let reservation = match args.port {
            Some(port) => runtime
                .reserve_port(port)
                .context("unable to reserve the port")?
                .ok_or_else(|| anyhow!("port {port} is already in use by another fork"))?,
            None => reserve_free_port(runtime, from)?,
        };
        let port = reservation.port();
        // Releases the port of an attempt that lost it.
        supervisor.port = Some(reservation);
        let log_start = log.metadata().map(|m| m.len()).unwrap_or(0);
        let spec = process::AnvilSpec {
            fork_url,
            port,
            block: args.block,
            chain_id: args.chain_id,
        };
        let anvil = process::spawn_anvil(&spec, log)?;
        let record = ForkRecord {
            format: ForkRecord::FORMAT,
            name: name.to_string(),
            pid: std::process::id(),
            anvil_pid: anvil.id(),
            port,
            parent: parent.to_string(),
            chain_id,
            fork_block: args.block,
            started_at: chainz_os::now_secs(),
            ready: false,
        };
        supervisor.anvil = Some(anvil);
        supervisor
            .claim
            .register(&record)
            .context("unable to register the fork")?;
        let anvil = supervisor.anvil.as_mut().expect("just spawned");
        match wait_ready(anvil, chain_id, port, log_path, log_start).await? {
            None => return Ok(record),
            Some(status) => {
                supervisor.anvil = None;
                // Lost a race for an auto-allocated port (the winner may
                // already have let go of it again): take the next.
                let lost_port =
                    port_busy(port) || log_contains(log_path, log_start, "Address already in use");
                if args.port.is_none()
                    && attempt < PORT_ATTEMPTS
                    && lost_port
                    && let Some(next) = port.checked_add(1)
                {
                    from = next;
                    continue;
                }
                bail!(
                    "anvil exited before the fork was ready ({status}):\n{}",
                    process::log_tail(log_path, log_start, process::ERROR_TAIL_LINES)
                );
            }
        }
    }
}

/// Wait until our anvil serves `eth_chainId` on `port`. `Ok(Some(status))`
/// means anvil exited first.
async fn wait_ready(
    anvil: &mut Child,
    chain_id: u64,
    port: u16,
    log_path: &Path,
    log_start: u64,
) -> Result<Option<ExitStatus>> {
    let client = RpcClient::with_timeout(Duration::from_secs(2));
    let target = process::anvil_target(chain_id, port)?;
    let listening = format!("Listening on {LOOPBACK}:{port}");
    let deadline = Instant::now() + READY_TIMEOUT;
    let mut first_answer: Option<Instant> = None;
    loop {
        if let Some(status) = anvil.try_wait()? {
            return Ok(Some(status));
        }
        // An answer alone could come from another process that won the
        // port; anvil's own "Listening on" line says the listener is ours.
        // Should that line ever change, a few seconds of answers with our
        // anvil still alive is accepted instead.
        let announced = log_contains(log_path, log_start, &listening);
        if announced || first_answer.is_some_and(|t| t.elapsed() > Duration::from_secs(3)) {
            match client.chain_id(&target).await {
                Ok(actual) if actual == chain_id => return Ok(None),
                Ok(actual) => {
                    bail!("the fork on port {port} reports chain ID {actual}, expected {chain_id}")
                }
                Err(_) => {}
            }
        } else if first_answer.is_none() && client.chain_id(&target).await.is_ok() {
            first_answer = Some(Instant::now());
        }
        if Instant::now() > deadline {
            bail!(
                "anvil did not come up within {}s:\n{}",
                READY_TIMEOUT.as_secs(),
                process::log_tail(log_path, log_start, process::ERROR_TAIL_LINES)
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

fn log_contains(path: &Path, from: u64, needle: &str) -> bool {
    process::read_log_from(path, from).is_ok_and(|text| text.contains(needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unreadable_fork_record_is_an_error_not_a_failed_start() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::at(dir.path());
        let record = ForkRecord::sample("f", "eth", 8601);
        let _claim = chainz_core::testing::live_fork(&runtime, &record);
        assert!(registered(&runtime, "f", record.pid).unwrap());
        assert!(!registered(&runtime, "f", record.pid + 1).unwrap());
        std::fs::write(runtime.forks_dir().join("f.json"), "{").unwrap();
        assert!(registered(&runtime, "f", record.pid).is_err());
    }

    fn config() -> Config {
        Config::parse(
            r#"
version = 2
[signers.default]
backend = "keyring"
address = "0xf39Fd6e51aad88F6F4ce6aB8827279cffFb92266"
[signers.cold]
backend = "keyring"
[chains.eth]
id = 1
aliases = ["Ethereum Mainnet", "mainnet"]
rpc = "a"
rpcs.a = "https://a"
[chains.base]
id = 8453
signer = "default"
rpc = "b"
failover = ["c", "missing"]
rpcs.a = "https://a"
rpcs.b = "https://b"
rpcs.c = "https://c"
[chains.zksync]
id = 324
signer = "cold"
rpc = "a"
rpcs.a = "https://a"
"#,
        )
        .unwrap()
    }

    fn fund_options(spec: Option<&str>, skip: bool) -> ForkArgs {
        ForkArgs {
            fund: spec.map(str::to_string),
            no_fund: skip,
            ..ForkArgs::default()
        }
    }

    #[test]
    fn ports_are_allocated_upward_skipping_busy_ones() {
        assert_eq!(first_free_port(FIRST_PORT, |_| false), Some(8601));
        assert_eq!(
            first_free_port(FIRST_PORT, |p| [8601, 8602, 8604].contains(&p)),
            Some(8603)
        );
        assert_eq!(first_free_port(u16::MAX, |_| true), None);
        assert_eq!(first_free_port(u16::MAX, |_| false), Some(u16::MAX));
        // A port with a listener is busy (whether it is free once released
        // is up to every other process on the machine, so not asserted).
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        assert!(port_busy(port));
        assert_eq!(
            first_free_port(port, port_busy).map(|p| p > port),
            Some(true)
        );
    }

    #[test]
    fn a_free_port_is_one_no_other_fork_has_reserved() {
        let dir = tempfile::tempdir().unwrap();
        let rt = Runtime::at(dir.path());
        // The listener keeps `port` busy for the whole test, so the ports
        // compared are ours to reason about, not free ones that another
        // process could take: `taken` is reserved but not bound.
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let next = port.checked_add(1).expect("an ephemeral port below 65535");
        let first = reserve_free_port(&rt, port).unwrap();
        assert!(first.port() >= next, "skips the bound port");
        let second = reserve_free_port(&rt, port).unwrap();
        assert!(second.port() > first.port(), "skips the reserved port");
        drop(first);
        drop(listener);
    }

    #[test]
    fn funding_defaults_to_the_chain_signer_native_only() {
        let c = config();
        let plan = plan_funding(&c, "base", &c.chains["base"], &fund_options(None, false))
            .unwrap()
            .unwrap();
        assert_eq!(plan.signer, "default");
        assert_eq!(plan.native_symbol, "ETH");
        assert!(plan.tokens.is_empty());
        let plan = plan_funding(
            &c,
            "base",
            &c.chains["base"],
            &fund_options(Some("usdc=10000,weth=5"), false),
        )
        .unwrap()
        .unwrap();
        let symbols: Vec<&str> = plan.tokens.iter().map(|t| t.symbol.as_str()).collect();
        assert_eq!(symbols, ["USDC", "WETH"]);
        // --no-fund.
        assert!(
            plan_funding(&c, "base", &c.chains["base"], &fund_options(None, true))
                .unwrap()
                .is_none()
        );
        // No signer (eth) or no cached address (zksync): nothing by
        // default, an error when funding was asked for.
        for chain in ["eth", "zksync"] {
            assert!(
                plan_funding(&c, chain, &c.chains[chain], &fund_options(None, false))
                    .unwrap()
                    .is_none()
            );
            let err = plan_funding(&c, chain, &c.chains[chain], &fund_options(Some(""), false))
                .unwrap_err()
                .to_string();
            assert!(err.contains("no signer with a cached address"), "{err}");
        }
    }

    #[test]
    fn summary() {
        let record = ForkRecord::sample("base-fork", "base", 8601);
        assert_eq!(
            summary_line(&record, 38_112_904),
            "base-fork  http://127.0.0.1:8601  block 38,112,904  chain 8453"
        );
    }
}
