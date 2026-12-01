# Contributing

Start with [docs/architecture.md](docs/architecture.md): the crate graph and
the rules every change keeps. Each crate's rustdoc
(`cargo doc --workspace --no-deps --open`) is the API reference.

## Setup and checks

```bash
nix develop            # optional: toolchain, Foundry, hyperfine, strace
scripts/check.sh       # fmt, clippy, rustdoc, tests: CI's checks minus MSRV, perf, package and audit
```

`scripts/check.sh lint` and `scripts/check.sh test` run half each. Tests
that need `anvil` or `strace` skip when it is missing; with
`CHAINZ_REQUIRE_TOOLS=1` they fail instead, as in CI.

The hot-path gate compares release builds against the last release, the
commit the `perf` job in `.github/workflows/test.yml` checks out
(`scripts/perf-gate.sh` holds the ratio, and says why it is loose):

```bash
base=$(grep -oE 'ref: [0-9a-f]{40}' .github/workflows/test.yml | cut -c6-)
git worktree add .worktrees/base "$base"
cargo build --release -p chainz --manifest-path .worktrees/base/Cargo.toml
cargo build --release -p chainz
scripts/perf-gate.sh .worktrees/base/target/release/chainz target/release/chainz
cargo run --release -p chainz-serve --example latency
```

## Never touch your real setup

The binary migrates and writes `~/.config/chainz`, and signers live in the
OS keyring. Never run a development build against them. Point `HOME` and
every XDG directory at a scratch directory and set `CHAINZ_DISABLE_KEYRING=1`:

```bash
s=$(mktemp -d)
export HOME=$s XDG_CONFIG_HOME=$s/config XDG_STATE_HOME=$s/state \
  XDG_CACHE_HOME=$s/cache XDG_RUNTIME_DIR=$s/runtime CHAINZ_DISABLE_KEYRING=1
```

Tests do this for you (see below). Never pick a port by guessing: bind
port 0 (`serve --port 0`, `anvil --port 0`) or let `fork` choose, then read
the port back.

## Adding a command

1. **Arguments** go in `crates/chainz/src/cli.rs`: one `…Args` struct per
   command, with every argument documented (the doc comment is the
   `--help` line). Declare completion on the argument
   (`add = ArgValueCompleter::new(…)`). Removed flags get no hidden alias.
2. **The handler** goes in `crates/chainz/src/commands/`, routed from
   `commands::dispatch`. It returns the exit code: 0, or the code of a
   result it reported itself (as `doctor` does). An `Err` prints
   `error: …` and exits 1; a usage error exits 2 and a cancelled prompt 130.
3. **Rules belong in the library crates.** Validation, resolution and
   formatting that another command or `top` could need go in `chainz-core`
   (or `chainz-rpc` for the network), not in the handler.
4. **Network work** runs inside `net::block_on`, a current-thread runtime
   built on demand. `exec`, `env` and `ls` must never reach it; the strace
   test fails if they open a socket or start a thread.
5. **Prompts** go through the `Ask` seam in `prompt`, so tests can script
   them. Off a terminal, ask nothing: fail with a usage error that names
   the flag.

## Tests

A test earns its place by failing when behaviour regresses, and only then.
Test what a caller sees (output, files written, requests sent, exit codes),
not how the code gets there: no test-only accessors into internals, no
assert that restates a match arm. Test a behaviour once, at the level
closest to its contract; a lower-level test is for what the higher level
can't reach (a prompt on a terminal, a race, a clock).

- **End to end:** `crates/chainz/tests/e2e/`, one test binary with a module
  per command (`add.rs`, `exec.rs`, `doctor.rs`, …). A test of one command
  goes in that command's module; `cli.rs` holds what every command shares
  (usage errors, removed spellings), `config.rs` the config files
  themselves, `hot_path.rs` the strace check of `exec`'s fast path. Every
  run of the binary goes through `Sandbox` in `e2e/common.rs`, which clears
  the environment, points `HOME` and the XDG dirs at a temp dir, disables
  the keyring and empties stdin. A gateway or process a test starts is
  wrapped in `StopGateway` or `ChildGuard`, so a failing test leaves
  nothing running.
- **Integration tests** of the library crates are one binary each too:
  `crates/chainz-rpc/tests/rpc/` and `crates/chainz-serve/tests/serve/`.
- **Golden files** pin output that people and scripts read
  (`crates/chainz/tests/golden/`, written by `e2e/golden.rs`, and
  `crates/chainz-tui/tests/golden/`). Mask what varies run to run (ports,
  latencies, ages) rather than sleeping it into shape.
  `CHAINZ_BLESS=1 cargo test` rewrites them; review the diff.
- **Unit tests** sit beside the code in each crate. `chainz-serve`'s
  `testing` feature runs the real control handler over canned state for
  clients' tests. `chainz-core`'s gives `TempStore`, `MemoryKeyBackend`,
  `ForkRecord::sample`, and `live_fork`, `dead_fork` and `gateway`, which
  register forks and a gateway through the runtime's own writers. Write
  chainz's files the way chainz writes them (`chainz_os::write_private`,
  these fixtures), not by hand; `config.toml` text stays literal, since its
  format is the user's. `health.json` is literal too: it is read across
  releases.
- **`crates/chainz-testkit`** is the shared harness, a dev-dependency of
  `chainz-rpc`, `chainz-serve`, `chainz-tui` and `chainz`, and never
  published (it depends on no chainz crate, and `cargo package` drops it):
  `Mock`, the one JSON-RPC mock, answering per call or per request and
  recording what it was sent (`Mock::start_probed` tells chainz's health
  probes apart by their shape, checked by chainz-rpc's `probe` tests); a
  raw HTTP client; `golden!`; `REFUSED`, an origin nothing listens on;
  `short_tempdir` for unix sockets; `require_tool`, which prints `SKIPPED`
  when `anvil` or `strace` is missing; `ChildGuard`; ABI encoders with
  hand-written selectors; and the anvil test keys. Reach for it before
  writing another mock or helper.
- **Time.** Wait for what you expect with `wait_until` (sync) or
  `wait_until_async`: poll a condition, never sleep a guess. A child
  process says when it is ready (prints a line, touches a file). Assert
  lower bounds on waits a test asked for, never upper bounds on how fast a
  loaded machine runs, and keep the waits short (a fractional
  `Retry-After`). To show something did *not* happen, give it a few of its
  own periods and then show the same loop does react to a real change.
  Never bind a port, drop it and hope it stays free; use `REFUSED`.
- RPCs are local mocks; no test uses the network. A failure path that
  retries (a closed port, a 503) costs real backoff time: answer with an
  error the code doesn't retry instead.

## Docs

Each fact has one home: what a command does is its `--help`; how to use
chainz is the README; what changed for users is CHANGELOG.md (under the
next release); why the code is shaped this way is docs/architecture.md.
Update the one home in the same change.
