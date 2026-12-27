# Changelog

## 2.4.0 - 2026-12-25

- A fork with its own chain ID gets its parent's `@labels` everywhere, not
  only in `exec`: `label ls --chain`, the `label` filter, completion,
  `fork --fund` and `top`.
- A chain added with `--parent` is never offered what describes the public
  network it forks: `init` no longer attaches Etherscan to it,
  `doctor --discover` refuses it (its parent's public RPCs would have been
  added as the fork's) and no longer suggests it when the fork's endpoints
  fail, and `add` gives it no chainlist name as an alias.
- An endpoint that refuses JSON-RPC batches no longer looks dead: a health
  probe asks it again call by call, so `doctor --fix` keeps it and the
  gateway fails over to it.
- Endpoint history is kept per URL: two chains with one ID and endpoint
  name (a fork and its parent) no longer erase each other's latency, errors
  and capability tags, and an open `top` no longer brings an old URL's
  history back.
- `update --explorer`, `--explorer-api`, `--explorer-url` and `--api-key`
  all apply when given together (`--explorer-url` was dropped when
  `--explorer etherscan` defined the explorer); the browser URL is checked,
  and may use only `${CHAIN_ID}` and `${CHAIN}`; the key goes to the
  variable the explorer reads. `--no-explorer` with any of the others is a
  usage error. `add` prints the warnings `update` does.
- `exec --explain` prints a URL's variables by name (`${INFURA_KEY}`) in
  `ETH_RPC_URL`, `VERIFIER_URL` and `@explorer`. It printed their values,
  masked only where they looked like a key, so a secret of digits or
  lowercase letters was shown.
- `doctor` reports a literal credential in an explorer's API URL, as in an
  endpoint's: a problem, so it exits 1.
- "Chain ID N is already configured" suggests `--parent` only for a chain
  that can be a parent, and `--parent` completes no forks.
- A key stored while an environment variable of the same name holds another
  one (`INFURA_KEY`, `ETHERSCAN_API_KEY`) goes to a new variable
  (`INFURA_KEY_2`), so the key given is the one used. `var set` warns and
  `doctor` notes when the environment overrides a stored value.
- `signer rm` and `signer migrate` keep a keyring entry another signer uses.
- `update --header` replaces a header the config spells in another case,
  instead of adding a second one that was exported beside it.
- `serve` reports a broken config once per change to the file, not twice a
  second.
- `fork` of a fork with its own chain ID funds the parent's native token
  and refuses a network anvil can't fork, as for the parent.
- `fork --detach` waits longer when there are more tokens to fund, instead
  of 300 s in every case.
- `doctor CHAIN` counts a dead active endpoint with nothing to replace it as
  one problem, as `doctor` does, not two.
- `label add` says when a label on a fork with its own ID hides one of its
  parent's built-in tokens; `label ls --builtin` no longer calls a token
  shadowed by a label of the same address.
- `top` no longer asks an endpoint for balances a second time when it
  answers that its rate limit is reached (`-32005`).
- `top` keeps a slow request in the feed: one that ended after a request
  begun later was dropped.
- `top`: after a shell opened with `e`, a config that doesn't load is
  reported instead of "back from eth", and a config change no longer makes
  a failed balance read look fresh.
- Counts read "1 chain", not "1 chains", in `top`, `serve`, `doctor` and
  the migration summary.
- `edit` uses `EDITOR` when `VISUAL` is set but empty.
- The Custom chain entry says so when the URL needs `${CHAIN_ID}`, which is
  what it is asking the URL for.
- When chainlist can't be downloaded, `add` gives the command that adds the
  chain without it (`chainz add base --url URL`).

## 2.3.0 - 2026-12-11

- `add`'s chain picker starts with "Custom chain": it asks for an RPC
  URL, reads the chain ID from it, asks whether the chain is a fork when
  that ID is already configured, then asks for a name and an optional
  explorer (verifier API URL, browser URL, API key).

## 2.2.0 - 2026-12-10

- Custom forks as chains: `add --parent eth --name vnet --url URL` adds a
  Tenderly virtual testnet (or any remote fork) as a chain of its own. It
  may share its parent's chain ID, which still names the parent; it gets
  the parent's `@labels` after its own, and while it shares the ID,
  `--expose-key` is refused and `ETH_KEYSTORE` is not exported.
  `update --parent`/`--no-parent` change it, and
  `rm` refuses a parent while forks name it.
- `update --explorer NAME --explorer-api URL [--explorer-url URL]`
  defines an explorer that isn't Etherscan (a Tenderly verifier, a
  Blockscout) without `chainz edit`; on a chain's configured explorer the
  URL flags replace its URLs.
- `add`'s RPC picker ends with "Enter a URL…", so a chain from chainlist
  can start on your own RPC (an API-key URL, say), checked like `--url`;
  the public RPCs are added as spares. When chainlist lists no public RPC
  or none answers, `add` asks for a URL on a terminal instead of failing.
- `top` off a terminal is a usage error (exit 2, like every other command
  that needs one), not exit 1.
- Colour follows one rule everywhere: `top` and the subshell prompt now
  honour `CLICOLOR=0`, `CLICOLOR_FORCE` and `TERM=dumb` as the other
  commands do, and an empty `NO_COLOR=` no longer turns colour off
  (no-color.org: empty means unset). Warnings and errors on stderr are
  coloured by whether stderr is a terminal, so `2>log` gets no escape codes.
- Testnets take their mainnet's colour and native token symbol (Holesky,
  Hoodi, Unichain Sepolia, BSC, Polygon Amoy, Avalanche Fuji and Linea
  Sepolia testnets lacked them).
- A chain ID is digits only: `+5` is no longer chain 5.
- A missing endpoint's error lists the chain's endpoints wherever it comes
  up.

### Fixed

- serde_json 1.0.157 (RUSTSEC-2026-0649, RUSTSEC-2026-0650,
  RUSTSEC-2026-0659).
- `exec`'s subshell, ended by a signal, exits 128+N like a shell, not 1.
- `label add --chain FORK` writes the labels `label ls --chain FORK`,
  completion and `@name` in `exec` read, also for a fork started with
  `--chain-id`.
- Moving a header or key into `secrets.toml` never names the variable
  after a built-in (`CHAIN_ID`), which the write then refused.
- `health.json` written by a newer chainz is left alone instead of being
  moved aside as corrupt, and an endpoint name reused for another URL
  starts a fresh history instead of inheriting the old node's tags
  (`archive`) in the gateway, `ls` and `top`.
- A fork through the gateway sends each request upstream once: only the
  gateway retries. A fork's own proxy retries a read once after a
  transient failure and never after a timeout, as the gateway does.
- The gateway's rate limiter no longer lets a burst through after a 429
  that followed a quiet spell.
- `serve log --method M` finds batches that call `M`; every batch size
  counts in one `batch` metrics series.
- `serve` no longer prints `warning: warning:`, and reports a migration on
  start as information.
- `top`'s own writes (`s`) no longer print notices over the dashboard.
- `fork --detach` reports an unreadable fork record instead of waiting
  forever.
- `doctor --discover` skips chainlist URLs that differ from a configured
  one only by spelling (a trailing slash).
- A blank API key in `update`'s menu skips the key, as `init` does.
- An `exec` fan-out job's usage error prints `error:` once.

## 2.1.0 - 2026-12-01

- `exec` on several chains at once: `chainz x eth,base,arb -- CMD`, or
  `--all` for every chain. The command runs on all of them in parallel,
  each with its own context and `@token`s; every line of output comes
  behind its chain's name (`name<TAB>line` in a pipe), in the order the
  chains were given. The exit code is the first failing chain's.

How chainz looks on a terminal. Piped and redirected output, and `--json`,
are unchanged.

- Every chain has its own colour (close to its brand's for well-known
  chains, derived from the chain ID otherwise), shown as a `◆` mark in
  `ls`, `doctor`, `fork ls`, `top` and the subshell prompt.
- `ls` shows the active endpoint's recorded health as a sparkline;
  `ls CHAIN` and `doctor CHAIN` draw each latency as a bar.
- `doctor CHAIN` shows the endpoints racing while they are probed, and
  marks the three best healthy ones with a medal; `doctor` shows which
  chain it is probing.
- `top` pulses a chain's HEAD cell in its colour when a new block lands.
- Prompts, pickers and menus share one style; `--help` is coloured, and
  opens with a wordmark.
- An explorer's optional `url` (its site, `${CHAIN}` and `${CHAIN_ID}`
  allowed) makes the wallet in `ls CHAIN` and the addresses in `label ls`
  clickable links.
- New config table `[ui]`: `banner = true` makes `exec` print one line
  naming the chain, endpoint and wallet on stderr before the command, when
  stderr is a terminal. Off by default.

## 2.0.0 - 2026-11-12

A rewrite of chainz as a local multichain workbench: `exec` is faster and
hands tools more context, and a gateway (`serve`), a dashboard (`top`) and
anvil forks (`fork`) are new. 2.0 is the release after 0.4; there is no
1.x, and the `@key` removal 0.4 announced for 1.0 happens here. Linux and
macOS only.

### Upgrading from 0.4

The first run of 2.0 migrates `config.json` into `config.toml` and
`secrets.toml` and renames the old file to `config.v1.json.bak`; the
[README](https://github.com/marktoda/chainz#upgrading-from-04) lists what
migration does. The old command spellings are gone (each is an unknown command or
flag, exit 2). "0.4" is the v0.4.0 release; builds of main after it also
had `--header` and `--clear-headers` on `add`/`update --rpc-url`, which in
2.0 are `update CHAIN --header H` and `--clear-headers` (2.0 `add` takes no
headers).

| 0.4 | 2.0 |
| --- | --- |
| `list` | `ls` |
| `show CHAIN` | `ls CHAIN` |
| `list --verbose` | `ls CHAIN`, one chain at a time |
| `list --show-secrets`, `show --show-secrets` | `ls --reveal`, `ls CHAIN --reveal` |
| `remove CHAIN` | `rm CHAIN` (asks first; `--yes` off a terminal) |
| `add --chain-id ID --name NAME --rpc-url URL` | `add ID --name NAME --url URL` |
| `add … --key NAME` | `add … --signer NAME` |
| `add … --verification-url URL --verification-api-key[-stdin]` | `add`, then `update CHAIN --explorer NAME --api-key-stdin` |
| `add --force` (replace a chain) | `rm CHAIN --yes`, then `add` |
| `update --rpc-url URL` | `update --rpc URL` |
| `update --key NAME`, `--no-key` | `update --signer NAME`, `--no-signer` |
| `update --verification-url URL` | `update --explorer NAME` (`etherscan` is built in; define others as `[explorers.NAME]` with `chainz edit`) |
| `update --verification-api-key[-stdin]` | `update --api-key-stdin` |
| `update --clear-verification` | `update --no-explorer` |
| `update --refresh` | gone (`add --refresh` remains) |
| `exec -k NAME`, `exec --key NAME` | `exec --signer NAME` |
| `@key` | `exec --expose-key` (exports `RAW_PRIVATE_KEY`) |
| `shell CHAIN` | `exec CHAIN` with no command |
| `use` with no chain (a picker) | `use CHAIN`; `use` alone prints the default |
| `key add NAME --key KEY` | `printf %s "$KEY" \| chainz signer add NAME --stdin` |
| `key add NAME --type TYPE` | `signer add NAME --backend BACKEND` (`private-key` is `plaintext`, `one-password` is `1password`) |
| `key list` | `signer ls` |
| `key remove NAME [--force]` | `signer rm NAME [--unassign]` |
| `key migrate` | `signer migrate` |
| `var get NAME [--show]` | `var ls NAME [--reveal]` |
| `var list [--show]` | `var ls [--reveal]` |
| `var list --json` (values shown) | `var ls --json --reveal` |
| `var remove NAME` | `var rm NAME` |
| `completions SHELL > FILE` | delete the file you generated (0.4's static completions still offer `list`, `key`, …), then `source <(chainz completions SHELL)` at shell startup |

What `exec` exports changed too:

- `CHAIN_NAME`, `@chainname`, `@verification_url` and `@verifier_api_key`
  still work, with a warning, and will be removed in a later release. Use
  `CHAINZ_CHAIN`, `@chain`, `@explorer` and `@explorer_key`.
  `CHAIN_NAME` now holds the short name.
- The explorer key is `ETHERSCAN_API_KEY`, which forge and cast read.
  `VERIFIER_URL` and `VERIFIER_API_KEY` are exported only for explorers
  other than Etherscan.
- A value that isn't set is not exported (0.4 exported `UNDEFINED`).
- New: `ETH_FROM` (the signer's address), `ETH_KEYSTORE` (keystore
  signers) and `CHAINZ_CHAIN` (now from `exec` too, not only `shell`).

### Added

See the [README](https://github.com/marktoda/chainz#readme) for each.

- `exec` replaces itself with the command (`execvp`), adding about 3 ms.
  Labels (`@usdc`) and signer names (`@funder`) are tokens, `@name:chain`
  reads another chain, `--rpc NAME|URL` picks an endpoint for one run, and
  `--explain` shows the context without running anything. `x` is short for
  `exec`; `env` prints the context as shell exports.
- Named endpoints per chain: `update --rpc`, `--add-rpc`, `--rm-rpc` and
  `--failover`, and per-endpoint HTTP headers (`--header`); `ls CHAIN`
  shows each endpoint's latest health.
- `doctor CHAIN` probes, ranks and tags a chain's endpoints; `--fix`
  activates the best, and `--discover` adds public ones from chainlist.
- `edit [CHAIN]` opens the config, or one chain's table, in `$EDITOR` and
  validates it on save.
- Explorers are defined once and attached to chains by name; `etherscan`
  (Etherscan's v2 API) is built in.
- The first signer attaches to every chain without one, and `add` attaches
  the only signer and the `etherscan` explorer.
- An address book: `label add/ls/rm`, built-in major-token labels, `label
  0x…` to look an address up, `… | chainz label` to annotate any output,
  and `label import` for Foundry broadcast output.
- `serve`: a local RPC gateway with approved-only failover, rate-limit
  smoothing, a request inspector and metrics. `exec` uses it while it runs.
- `top`: a live dashboard of chain heads, endpoint health, signer balances
  and gateway traffic.
- `fork`: an anvil fork in one command, funded and usable as a chain name.
- Foundry keystore signers (`signer add --backend keystore`).
- Dynamic shell completions for chains, endpoints, signers, labels,
  variables and `@tokens`.
- `--json` on every listing.

### Changed

- The config is TOML, kept in your order with your comments, and secrets
  live in `secrets.toml` as `${NAME}` variables. Reads take no lock, so
  parallel `exec`s no longer wait on each other.
- `${NAME}` resolves in one pass: built-ins (`${CHAIN_ID}`, `${CHAIN}`),
  then the environment, then `secrets.toml`. An unresolved name is an
  error.
- Writing a URL with a known API key (Infura, Alchemy) or a credential
  header moves the secret into a variable, and says so.
- Every removal (`rm`, `signer rm`, `label rm`, `var rm`) asks on a
  terminal and needs `--yes` off one; `rm` names what goes with the chain.
  0.4 removed without asking.
- `exec` says on stderr when it falls back to the default chain.
- `--reveal` is the only flag that shows secrets (was `--show-secrets` and
  `--show`). Only the credential-shaped parts of a URL or header are
  masked, and `var ls --json` is masked too.
- Errors print as `error: …`. Usage errors, including a missing argument
  or `--yes` off a terminal, exit 2; `exec` exits 127 when the command doesn't exist
  and 126 when it can't run. See the README for every exit code.
- Commands that write say what changed (`active endpoint: alchemy →
  infura`), or "No changes".

### Removed

- Windows support.
- `@key`; use `--expose-key`.
- The 0.4 command and flag spellings above, with no hidden aliases.

## 0.4.0 - 2026-07-16

### Security

- OS keyring storage is now the default, with password-encrypted storage as
  the interactive fallback. Plaintext storage requires `--type private-key`.
- Added `--stdin` for private keys and variables; argv inputs now warn.
- Added `chainz key migrate` and interactive plaintext migration through
  `doctor --fix`.
- Redact verification keys, variable values, and credential-bearing URLs from
  ordinary and JSON output unless `--show-secrets` is explicit.
- `@wallet` no longer injects a raw private key. `--expose-key` provides an
  env-only alternative to the compatibility `@key` expansion.
- Key debug formatting is redacted and key backend tests are hermetic.

### Reliability

- `init` now stages the complete wizard and preserves the existing config on
  cancellation or failure.
- Legacy migration and unsafe permission failures are no longer ignored.
- Config writes validate chain identities, RPC selection, defaults, variables,
  keys, and key references.
- Referenced keys cannot be removed, and chain replacement preserves the
  default-chain invariant.
- Encrypted records now persist their envelope version and Argon2 parameters;
  existing encrypted records remain compatible.
- Config read-modify-write operations are serialized across processes, and
  durable atomic replacement now uses a portable Unix/Windows implementation.
- External key provisioning and migration roll back newly created credentials
  when the corresponding config transaction cannot be committed.

### Tooling

- CI now tests Linux, macOS, and Windows and verifies the crates.io package.
- Added a protected, tag-gated crates.io and GitHub release workflow.
- Interactive workflows now use a testable prompt adapter.
- Narrowed the pre-1.0 Rust interface to the CLI entry point and serialized
  records under `chainz::model`; command implementation modules are private.

### Breaking changes

- Bare `key add --key` no longer silently creates plaintext storage.
- Variable values and verification keys are redacted by default.
- Duplicate chain IDs and colliding aliases are rejected.
- `@key` is deprecated and scheduled for removal in 1.0; use `--expose-key`.
- Pre-1.0 Rust model imports now live under `chainz::model`.
