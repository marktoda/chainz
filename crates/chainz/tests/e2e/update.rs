//! `update`: endpoints, signer, explorer, name and aliases.

use crate::common::*;

/// Writes say what changed, from → to, with side effects; a no-op says
/// "No changes".
#[test]
fn update_reports_what_changed() {
    let sb = Sandbox::new();
    sb.write_config(
        "version = 2\n[chains.eth]\nid = 1\nrpc = \"a\"\nfailover = [\"b\", \"c\"]\n[chains.eth.rpcs]\na = \"http://127.0.0.1:1/a\"\nb = \"http://127.0.0.1:1/b\"\nc = \"http://127.0.0.1:1/c\"\n",
    );
    let before = sb.config();
    assert_eq!(
        sb.ok(&["update", "eth", "--rpc", "a"]),
        "No changes ('eth' already has these settings)\n"
    );
    assert_eq!(sb.config(), before);
    assert_eq!(
        sb.ok(&["update", "eth", "--rpc", "b"]),
        "Updated chain 'eth'\n  active endpoint: a → b\n  failover: b, c → c\n"
    );
    let out = sb.ok(&["update", "eth", "--rm-rpc", "c"]);
    assert_eq!(
        out,
        "Updated chain 'eth'\n  removed endpoint 'c'\n  failover: c → none\n"
    );
    sb.ok(&["use", "eth"]);
    assert!(sb.ok(&["use", "eth"]).starts_with("No changes"));
}

/// Header names have no case: `--header` replaces one written by hand in
/// another, also where an earlier update left both.
#[test]
fn update_header_replaces_one_in_another_case() {
    for held in [
        "X-Key = \"${OLD}\"",
        "X-Key = \"${OLD}\", x-key = \"${OLD}\"",
    ] {
        let sb = Sandbox::new();
        sb.write_config(&format!(
            "version = 2\n[chains.eth]\nid = 1\nrpc = \"a\"\n[chains.eth.rpcs]\na = {{ url = \"http://127.0.0.1:1\", headers = {{ {held}, x-team = \"t\" }} }}\n"
        ));
        sb.ok(&["update", "eth", "--header", "x-key: ${NEW}", "--no-check"]);
        let out = sb
            .process()
            .args([
                "exec",
                "eth",
                "--direct",
                "--",
                "printenv",
                "ETH_RPC_HEADERS",
            ])
            .envs([("OLD", "old"), ("NEW", "new")])
            .output()
            .unwrap();
        assert_eq!(stdout(&out).trim(), "X-Key: new,x-team: t", "{held}");
    }
}

#[test]
fn update_applies_every_flag_in_one_write() {
    let sb = Sandbox::new();
    sb.seed(&[("eth", 1)]);
    let rpc = Mock::chain_id(1);
    let url = rpc.url();
    let text = sb
        .cmd()
        .args([
            "update",
            "eth",
            "--rpc",
            &url,
            "--header",
            "x-team: ${TEAM}",
            "--no-signer",
            "--failover",
            "local",
            "--alias",
            "l1",
        ])
        .env("TEAM", "team-1")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let text = String::from_utf8_lossy(&text);
    assert!(text.contains("Updated chain 'eth'"), "{text}");
    assert!(text.contains("signer: default → none"), "{text}");
    let show = sb.ok(&["ls", "eth", "--json"]);
    let show: serde_json::Value = serde_json::from_str(&show).unwrap();
    assert_eq!(show["failover"], serde_json::json!(["local"]));
    assert_eq!(show["aliases"], serde_json::json!(["l1"]));
    assert_eq!(show["signer"], serde_json::Value::Null);
    assert_ne!(show["rpc"], "local");
    // A new URL with the wrong chain ID is refused, and nothing is written.
    let before = sb.config();
    let wrong_rpc = Mock::chain_id(10);
    let wrong = wrong_rpc.url();
    sb.cmd()
        .args(["update", "eth", "--rpc", &wrong, "--name", "x"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("RPC check failed"));
    assert_eq!(sb.config(), before);
    // An API key needs an explorer.
    sb.cmd()
        .args(["update", "eth", "--api-key-stdin"])
        .write_stdin("KEY")
        .assert()
        .failure()
        .stderr(predicate::str::contains("no explorer"));
    sb.cmd()
        .args([
            "update",
            "eth",
            "--explorer",
            "etherscan",
            "--api-key-stdin",
        ])
        .write_stdin("KEY")
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "explorer key: stored in ${ETHERSCAN_API_KEY}",
        ));
    assert!(
        sb.secrets().contains("ETHERSCAN_API_KEY = \"KEY\""),
        "{}",
        sb.secrets()
    );
}

#[test]
fn update_renames_and_aliases() {
    let sb = Sandbox::new();
    sb.seed(&[("eth", 1)]);
    sb.cmd().args(["use", "eth"]).assert().success();
    sb.cmd()
        .args(["update", "eth", "--name", "mainnet"])
        .assert()
        .success();
    sb.cmd()
        .args(["update", "mainnet", "--alias", "ethereum"])
        .assert()
        .success();
    let text = sb.config();
    assert!(text.contains("default = \"mainnet\""));
    assert!(text.contains("aliases = [\"ethereum\"]"));
    sb.cmd()
        .args(["exec", "ethereum", "--", "sh", "-c", "echo $CHAINZ_CHAIN"])
        .assert()
        .success()
        .stdout("mainnet\n");
}

#[test]
fn update_adds_an_endpoint_with_headers_and_removes_it() {
    let sb = Sandbox::new();
    sb.seed(&[("eth", 1)]);
    sb.cmd()
        .args(["var", "set", "KEY", "hdrvalue1234"])
        .assert()
        .success();
    let out = sb.ok(&[
        "update",
        "eth",
        "--add-rpc",
        "priv=https://private.invalid",
        "--add-rpc",
        "wss://ws.invalid",
        "--no-check",
    ]);
    assert!(
        out.contains("added endpoint 'priv'") && out.contains("added endpoint 'ws-ws'"),
        "{out}"
    );
    assert!(sb.config().contains("rpc = \"local\""), "not activated");
    // --header goes to the one --add-rpc endpoint; --rpc activates it.
    sb.ok(&["update", "eth", "--rm-rpc", "priv"]);
    sb.ok(&[
        "update",
        "eth",
        "--add-rpc",
        "priv=https://private.invalid",
        "--header",
        "x-api-key: ${KEY}",
        "--no-check",
    ]);
    assert!(
        sb.config().contains("\"x-api-key\" = \"${KEY}\"")
            || sb.config().contains("x-api-key = \"${KEY}\""),
        "{}",
        sb.config()
    );
    sb.ok(&["update", "eth", "--rpc", "priv"]);
    sb.cmd()
        .args(["exec", "eth", "--", "sh", "-c", "echo $ETH_RPC_HEADERS"])
        .assert()
        .success()
        .stdout("x-api-key: hdrvalue1234\n");
    sb.cmd()
        .args(["update", "eth", "--rm-rpc", "priv"])
        .assert()
        .failure()
        .stderr(predicate::str::contains(
            "'priv' is the active endpoint of 'eth'; activate another in the same command with --rpc NAME",
        ));
    let out = sb.ok(&["update", "eth", "--rpc", "local", "--rm-rpc", "priv"]);
    assert!(
        out.contains("removed endpoint 'priv'") && out.contains("active endpoint: priv → local"),
        "{out}"
    );
    // A new URL is checked unless --no-check (nothing listens here).
    sb.cmd()
        .args(["update", "eth", "--add-rpc", "http://127.0.0.1:1/x"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("RPC check failed"));
    assert!(!sb.config().contains("127.0.0.1:1/x"));
}

/// Pasting the same Alchemy URL again names the endpoint its key moved
/// into a variable for, instead of adding `alchemy-2`.
#[test]
fn update_with_a_url_whose_key_moved_adds_nothing() {
    let sb = Sandbox::new();
    sb.seed(&[("base", 8453)]);
    let url = "https://base-mainnet.g.alchemy.com/v2/abcdef0123456789abcdef0123455678";
    let out = sb.ok(&["update", "base", "--rpc", url, "--no-check"]);
    assert!(out.contains("added endpoint 'alchemy'"), "{out}");
    let out = sb.ok(&["update", "base", "--rpc", "local"]);
    assert!(out.contains("active endpoint"), "{out}");
    // `update --rpc` with the URL again activates `alchemy`.
    let out = sb.ok(&["update", "base", "--rpc", url, "--no-check"]);
    assert!(!out.contains("added endpoint"), "{out}");
    assert!(sb.config().contains("rpc = \"alchemy\""));
    // `--add-rpc` refuses it by name.
    sb.cmd()
        .args(["update", "base", "--add-rpc", url, "--no-check"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("as endpoint 'alchemy'"));
    assert!(!sb.config().contains("alchemy-2"));
}

#[test]
fn update_off_a_tty_needs_a_chain_and_flags() {
    let sb = Sandbox::new();
    sb.seed(&[("eth", 1)]);
    for (args, usage) in [
        (&["update", "eth"][..], "Usage: chainz update"),
        (&["update"], "Usage: chainz update"),
        (&["update", "--no-signer"], "Usage: chainz update"),
    ] {
        sb.cmd()
            .args(args)
            .assert()
            .code(2)
            .stderr(predicate::str::contains(usage))
            .stderr(predicate::str::contains("--help"));
    }
    // A usage error or an unknown chain is reported before stdin is read
    // (an empty stdin would fail as "API key from stdin was empty").
    for (args, error) in [
        (&["update", "--api-key-stdin"][..], "Usage: chainz update"),
        (
            &["update", "nope", "--api-key-stdin"],
            "chain 'nope' not found",
        ),
    ] {
        sb.cmd()
            .args(args)
            .write_stdin("")
            .assert()
            .failure()
            .stderr(predicate::str::contains(error))
            .stderr(predicate::str::contains("from stdin").not());
    }
}

/// `--explorer NAME --explorer-api URL` defines an explorer the CLI
/// doesn't know (a Tenderly verifier, say); on a configured explorer the
/// URL flags replace its URLs.
#[test]
fn update_defines_a_custom_explorer() {
    let sb = Sandbox::new();
    sb.seed(&[("eth", 1)]);
    let out = sb.run(&["update", "eth", "--explorer", "vnet"]);
    assert!(!out.status.success());
    assert!(
        stderr(&out).contains("define it with --explorer-api URL"),
        "{}",
        stderr(&out)
    );
    let out = sb.ok(&[
        "update",
        "eth",
        "--explorer",
        "vnet",
        "--explorer-api",
        "https://vnet.example/abc/verify/etherscan",
        "--explorer-url",
        "https://dash.example/abc",
    ]);
    assert!(out.contains("created [explorers.vnet]"), "{out}");
    let config = sb.config();
    assert!(config.contains("[explorers.vnet]"), "{config}");
    assert!(
        config.contains("api = \"https://vnet.example/abc/verify/etherscan\""),
        "{config}"
    );
    assert!(
        config.contains("url = \"https://dash.example/abc\""),
        "{config}"
    );
    let out = sb.ok(&["exec", "eth", "--", "printenv", "VERIFIER_URL"]);
    assert_eq!(out.trim(), "https://vnet.example/abc/verify/etherscan");

    let out = sb.ok(&[
        "update",
        "eth",
        "--explorer-api",
        "https://vnet.example/def/verify/etherscan",
    ]);
    assert!(out.contains("explorer 'vnet': API URL changed"), "{out}");
    let out = sb.ok(&[
        "update",
        "eth",
        "--explorer-api",
        "https://vnet.example/def/verify/etherscan",
    ]);
    assert!(out.contains("No changes"), "{out}");

    let out = sb.run(&[
        "update",
        "eth",
        "--explorer-api",
        "ftp://x",
        "--no-explorer",
    ]);
    assert!(!out.status.success());
    let out = sb.run(&["update", "eth", "--explorer-url", "not a url"]);
    assert!(!out.status.success());
}

/// `--parent` and `--no-parent`: a chain that shares an ID becomes a
/// fork, and one can only be detached once its ID is its own.
#[test]
fn update_sets_and_clears_the_parent() {
    let sb = Sandbox::new();
    sb.seed(&[("eth", 1), ("vnet", 73571), ("own", 5)]);
    let out = sb.ok(&["update", "vnet", "--parent", "eth"]);
    assert!(out.contains("parent: none → eth"), "{out}");
    let out = sb.run(&["update", "own", "--parent", "vnet"]);
    assert!(
        stderr(&out).contains("'vnet' is a fork itself"),
        "{}",
        stderr(&out)
    );
    let out = sb.run(&["update", "eth", "--parent", "own"]);
    assert!(
        stderr(&out).contains("chain 'eth' is the parent of vnet, so it cannot be a fork itself"),
        "{}",
        stderr(&out)
    );
    let out = sb.run(&["update", "eth", "--parent", "eth"]);
    assert!(
        stderr(&out).contains("cannot be its own parent"),
        "{}",
        stderr(&out)
    );
    let out = sb.ok(&["update", "vnet", "--no-parent"]);
    assert!(out.contains("parent: eth → none"), "{out}");
    assert!(!sb.config().contains("parent"));
}

/// The environment wins over `secrets.toml`, so a key goes to a variable the
/// environment gives no other value: the key given is the key used.
#[test]
fn a_key_given_is_used_whatever_the_environment_holds() {
    let sb = Sandbox::new();
    sb.seed(&[("eth", 1)]);
    let env = [
        ("INFURA_KEY", "env-infura"),
        ("ETHERSCAN_API_KEY", "env-scan"),
    ];
    let run = |args: &[&str]| {
        let out = sb.process().args(args).envs(env).output().unwrap();
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        (stdout(&out), stderr(&out))
    };
    let key = "0123456789abcdef0123456789abcdef";
    let url = format!("https://mainnet.infura.io/v3/{key}");
    run(&["update", "eth", "--rpc", &url, "--no-check"]);
    let scan = |key: &str| run(&["update", "eth", "--explorer", "etherscan", "--api-key", key]).0;
    scan("typed-1");
    assert!(sb.config().contains("${INFURA_KEY_2}"), "{}", sb.config());
    assert!(
        sb.config().contains("${ETHERSCAN_API_KEY_2}"),
        "{}",
        sb.config()
    );
    // The same key again changes nothing; another replaces it in place.
    let out = scan("typed-1");
    assert!(out.contains("No changes"), "{out}");
    scan("typed-2");
    assert!(!sb.secrets().contains("ETHERSCAN_API_KEY_3"));
    let print = "echo $ETH_RPC_URL $ETHERSCAN_API_KEY";
    let (out, _) = run(&["exec", "eth", "--direct", "--", "sh", "-c", print]);
    assert_eq!(out.trim(), format!("{url} typed-2"));
}

/// A key stored before the environment held another moves to a variable
/// that gives it when it is given again.
#[test]
fn a_key_the_environment_hides_is_repointed_when_given_again() {
    let sb = Sandbox::new();
    sb.seed(&[("eth", 1)]);
    let set: &[&str] = &[
        "update",
        "eth",
        "--explorer",
        "etherscan",
        "--api-key",
        "typed",
    ];
    sb.ok(set);
    assert!(sb.config().contains("${ETHERSCAN_API_KEY}"));
    let out = sb
        .process()
        .args(set)
        .env("ETHERSCAN_API_KEY", "env-scan")
        .output()
        .unwrap();
    let text = stdout(&out);
    assert!(text.contains("stored in ${ETHERSCAN_API_KEY_2}"), "{text}");
    assert!(sb.config().contains("${ETHERSCAN_API_KEY_2}"));
}

/// Where the user names the variable, the environment hiding its value is
/// said: by `var set`, and by `doctor` for the ones the config uses.
#[test]
fn a_variable_the_environment_overrides_is_reported() {
    let sb = Sandbox::new();
    sb.seed(&[("eth", 1)]);
    let warning = "$INFURA_KEY is set to another value in your environment";
    let run = |args: &[&str], env: &[(&str, &str)]| {
        let out = sb.process().args(args).envs(env.to_vec()).output().unwrap();
        format!("{}{}", stdout(&out), stderr(&out))
    };
    let set: &[&str] = &["var", "set", "INFURA_KEY", "stored-key"];
    let out = run(set, &[("INFURA_KEY", "env-key")]);
    assert!(out.contains(warning), "{out}");
    assert!(!out.contains("env-key"), "{out}");
    // The same value, or none, changes nothing.
    for env in [&[("INFURA_KEY", "stored-key")][..], &[]] {
        assert!(!run(set, env).contains(warning));
    }

    sb.ok(&["var", "set", "UNUSED", "a"]);
    let url = "https://mainnet.infura.io/v3/${INFURA_KEY}";
    sb.ok(&["update", "eth", "--add-rpc", url, "--no-check"]);
    let out = run(&["doctor"], &[("INFURA_KEY", "env-key"), ("UNUSED", "b")]);
    assert!(out.contains(warning), "{out}");
    assert!(!out.contains("UNUSED"), "{out}");
}
