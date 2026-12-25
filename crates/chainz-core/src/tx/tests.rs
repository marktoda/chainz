use super::*;
use crate::model::RpcChoice;
use indexmap::IndexMap;

const DOC: &str = "# top comment\nversion = 2\ndefault = \"eth\"\n\n# eth is my main chain\n[chains.eth]\nid = 1 # mainnet\nrpc = \"a\"\nfailover = [\"b\"]\n[chains.eth.rpcs]\na = \"https://a.example\" # keep me\nb = \"https://b.example\"\n\n[addresses.router]\neth = \"0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf\"\n";

fn tx(config: &str) -> Tx {
    Tx::parse(
        config,
        Path::new("config.toml"),
        "",
        Path::new("secrets.toml"),
        Env::from_fn(|_| None),
    )
    .unwrap()
}

/// What `add` passes for a chain with one endpoint, at `url`.
fn at(url: &str) -> ChainEdit {
    ChainEdit {
        rpc: Some(url.into()),
        ..ChainEdit::default()
    }
}

fn text(tx: &Tx) -> String {
    tx.texts().0
}

#[test]
fn edits_preserve_comments_and_order() {
    let mut tx = tx(DOC);
    tx.set_active("eth", "b").unwrap();
    let text = text(&tx);
    assert!(text.contains("# top comment") && text.contains("# eth is my main chain"));
    assert!(text.contains("# keep me") && text.contains("# mainnet"));
    assert!(text.contains("rpc = \"b\""));
    assert!(!text.contains("failover"), "{text}");
    assert!(tx.set_active("eth", "ghost").is_err());
}

#[test]
fn insert_rename_remove_chain() {
    let mut tx = tx(DOC);
    let base = ChainEdit {
        add_aliases: vec!["Base".into(), "l2".into()],
        headers: vec![("x-secret".into(), "${GW}".into())],
        ..at("https://gw.example")
    };
    let (report, _) = tx.add_chain("base", 8453, &base).unwrap();
    assert_eq!(report.added_endpoints, ["gw"]);
    let out = text(&tx);
    assert!(
        out.contains(
            "[chains.base]\nid = 8453\naliases = [\"l2\"]\nrpc = \"gw\"\n\n[chains.base.rpcs]\n"
        ),
        "{out}"
    );
    assert!(
        out.contains("gw = { url = \"https://gw.example\", headers = { x-secret = \"${GW}\" } }"),
        "{out}"
    );
    // The checks `add` relies on.
    let mut err = |name: &str, id: u64, edit: &ChainEdit| {
        tx.add_chain(name, id, edit).unwrap_err().to_string()
    };
    let base = at("https://gw.example");
    let taken = err("base", 8453, &base);
    assert!(taken.contains("already exists"), "{taken}");
    let taken = err("base2", 8453, &base);
    assert!(taken.contains("already configured as 'base'"), "{taken}");
    let ghost = ChainEdit {
        signer: Some(Some("ghost".into())),
        ..base
    };
    let missing = err("other", 99, &ghost);
    assert!(missing.contains("signer 'ghost' not found"), "{missing}");

    tx.rename_chain("eth", "mainnet").unwrap();
    let out = text(&tx);
    assert!(
        out.contains("[chains.mainnet]") && out.contains("default = \"mainnet\""),
        "{out}"
    );
    assert!(out.contains("mainnet = \"0x7E5F"), "{out}");
    assert!(
        out.find("[chains.mainnet]") < out.find("[chains.base]"),
        "{out}"
    );
    assert!(tx.rename_chain("mainnet", "base").is_err());
    assert!(tx.rename_chain("ghost", "x").is_err());
    assert!(tx.rename_chain("mainnet", "Bad Name").is_err());

    let removed = tx.remove_chain("mainnet").unwrap();
    assert_eq!(
        removed,
        RemovedChain {
            endpoints: 2,
            labels: vec!["router".into()],
            was_default: true,
        }
    );
    let out = text(&tx);
    assert!(!out.contains("default") && !out.contains("router"), "{out}");
}

#[test]
fn rename_drops_an_alias_equal_to_the_new_name() {
    let mut tx = tx(
        "version = 2\n[chains.eth]\nid = 1\naliases = [\"Mainnet\", \"ethereum\"]\nrpc = \"a\"\nrpcs.a = \"https://a.example\"\n",
    );
    tx.rename_chain("eth", "mainnet").unwrap();
    assert!(
        text(&tx).contains("aliases = [\"ethereum\"]"),
        "{}",
        text(&tx)
    );
}

#[test]
fn rename_refuses_a_label_scope_clash_instead_of_leaving_the_old_key() {
    let mut tx = tx(
        "version = 2\n[chains.eth]\nid = 1\nrpc = \"a\"\nrpcs.a = \"https://a.example\"\n\n[addresses.router]\neth = \"0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf\"\nmainnet = \"0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf\"\n",
    );
    let err = tx.rename_chain("eth", "mainnet").unwrap_err();
    assert!(
        err.to_string()
            .contains("label 'router' already has an entry for 'mainnet'"),
        "{err}"
    );
}

#[test]
fn rename_keeps_every_key_comment_and_format() {
    let input = "version = 2\n\n[chains.eth]\nid = 1\nrpc = \"a\"\nrpcs.a = \"https://a.example\"\n\n[chains.base]\nid = 8453\nrpc = \"a\"\nrpcs.a = \"https://a.example\"\n\n[addresses.router]\n# the mainnet deployment\neth   =   \"0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf\" # trailing\n# the base deployment\nbase = \"0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf\"\n";
    let mut tx = tx(input);
    tx.rename_chain("eth", "mainnet").unwrap();
    let out = text(&tx);
    assert!(
        out.contains(
            "# the mainnet deployment\nmainnet   =   \"0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf\" # trailing\n# the base deployment\nbase = "
        ),
        "{out}"
    );
    assert!(
        out.find("[chains.mainnet]") < out.find("[chains.base]"),
        "{out}"
    );
    // Renaming another key leaves the renamed one's comment in place.
    tx.rename_chain("base", "b").unwrap();
    let out = text(&tx);
    assert!(out.contains("# the base deployment\nb = "), "{out}");
    assert!(
        out.contains("# the mainnet deployment\nmainnet   ="),
        "{out}"
    );
}

#[test]
fn record_writes_touch_only_what_changed() {
    let input = "version = 2\n\n[chains.eth]\nid = 1 # mainnet\n# the active one\nrpc = \"a\"\nrpcs.a = { url = \"https://a.example\" } # inline, no headers\nrpcs.b = 'https://b.example'\n";
    let mut tx = tx(input);
    // An unrelated change leaves every other key exactly as written.
    tx.set_aliases("eth", &["ethereum".to_string()]).unwrap();
    let out = text(&tx);
    assert_eq!(
        out,
        input.replace(
            "rpcs.b = 'https://b.example'\n",
            "rpcs.b = 'https://b.example'\naliases = [\"ethereum\"]\n"
        ),
        "{out}"
    );
    // A changed value is replaced in place, keeping its comment.
    tx.set_active("eth", "b").unwrap();
    let out = text(&tx);
    assert!(out.contains("# the active one\nrpc = \"b\"\n"), "{out}");
    // New endpoints follow the layout of the table they join.
    tx.add_endpoint(
        "eth",
        "c",
        &Endpoint::new("https://c.example"),
        EndpointRole::Spare,
    )
    .unwrap();
    tx.set_failover("eth", &["c".to_string()]).unwrap();
    let out = text(&tx);
    assert!(out.contains("rpcs.c = \"https://c.example\""), "{out}");
    assert!(out.contains("failover = [\"c\"]"), "{out}");
    // Activating a failover endpoint takes it out of failover.
    tx.add_endpoint(
        "eth",
        "d",
        &Endpoint::new("https://d.example"),
        EndpointRole::Active,
    )
    .unwrap();
    tx.set_active("eth", "c").unwrap();
    let out = text(&tx);
    assert!(!out.contains("failover"), "{out}");
    assert!(out.contains("# inline, no headers"), "{out}");
    let err = tx
        .add_endpoint("eth", "c", &Endpoint::new("https://x"), EndpointRole::Spare)
        .unwrap_err();
    assert!(
        err.to_string()
            .contains("already has an endpoint named 'c'")
    );
    tx.remove_endpoint("eth", "b").unwrap();
    assert!(!text(&tx).contains("b.example"));
    assert!(tx.remove_endpoint("eth", "b").is_err());
}

#[test]
fn signer_records_merge_and_remove_with_their_secret() {
    let mut tx = Tx::parse(
        "version = 2\n\n# my hot wallet\n[signers.hot]\nbackend = \"plaintext\" # for tests\n\n[chains.eth]\nid = 1\nsigner = \"hot\"\nrpc = \"a\"\nrpcs.a = \"https://a.example\"\n",
        Path::new("config.toml"),
        "[signers.hot]\nprivate_key = \"0x01\"\n",
        Path::new("secrets.toml"),
        Env::from_fn(|_| None),
    )
    .unwrap();
    let signer: Signer = toml::from_str(
        "backend = \"plaintext\"\naddress = \"0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf\"\n",
    )
    .unwrap();
    tx.set_signer("hot", &signer).unwrap();
    let out = text(&tx);
    assert!(
        out.contains("# my hot wallet\n[signers.hot]\nbackend = \"plaintext\" # for tests\naddress = \"0x7E5F"),
        "{out}"
    );
    assert_eq!(tx.remove_signer("hot", Users::Unassign).unwrap(), ["eth"]);
    let (config, secrets) = tx.texts();
    assert!(!config.contains("hot"), "{config}");
    assert!(!secrets.contains("private_key"), "{secrets}");
    assert!(tx.remove_signer("hot", Users::Keep).is_err());
}

const A1: &str = "0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf";
const A2: &str = "0x2B5AD5c4795c026514f8317c7a215E218DcCD6cF";
const LABELS: &str = "version = 2\n\n[chains.eth]\nid = 1\nrpc = \"a\"\nrpcs.a = \"https://a.example\"\n\n[chains.base]\nid = 8453\nrpc = \"a\"\nrpcs.a = \"https://a.example\"\n\n[signers.funder]\nbackend = \"keyring\"\n\n# my router\n[addresses.router]\neth = \"0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf\" # mainnet deployment\n";

fn addr(s: &str) -> Address {
    s.parse().unwrap()
}

fn valid(tx: &Tx) {
    crate::validate::validate(&tx.config().unwrap(), None).unwrap();
}

#[test]
fn set_address_per_chain_and_all_chains() {
    let mut tx = tx(LABELS);
    // Lowercase input is stored checksummed; the name is lowercased.
    let lower = addr(&A2.to_ascii_lowercase());
    assert_eq!(
        tx.set_address("Router", "base", &lower).unwrap(),
        SetAddress::Added
    );
    assert_eq!(
        tx.set_address("my-safe", ALL_CHAINS, &addr(A1)).unwrap(),
        SetAddress::Added
    );
    let out = text(&tx);
    assert!(out.contains(&format!("base = \"{A2}\"")), "{out}");
    assert!(
        out.contains(&format!("[addresses.my-safe]\n\"*\" = \"{A1}\"")),
        "{out}"
    );
    assert!(
        out.contains("# my router") && out.contains("# mainnet deployment"),
        "{out}"
    );
    assert!(!out.contains("Router"), "{out}");
    valid(&tx);

    // A first label creates the table.
    let mut fresh = self::tx(&DOC[..DOC.find("[addresses").unwrap()]);
    fresh.set_address("x", "eth", &addr(A1)).unwrap();
    assert!(
        text(&fresh).contains(&format!("[addresses.x]\neth = \"{A1}\"")),
        "{}",
        text(&fresh)
    );
}

#[test]
fn set_address_refuses_to_overwrite_and_write_address_replaces() {
    let mut tx = tx(LABELS);
    let before = text(&tx);
    // Same address: nothing to do.
    assert_eq!(
        tx.set_address("router", "eth", &addr(A1)).unwrap(),
        SetAddress::Unchanged
    );
    assert_eq!(text(&tx), before);
    let err = tx.set_address("router", "eth", &addr(A2)).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.contains(&format!("@router is already {A1} on eth"))
            && msg.contains("chainz label rm router --chain 'eth'"),
        "{msg}"
    );
    assert_eq!(text(&tx), before);
    assert_eq!(
        tx.write_address(&AddressWrite {
            name: "router".into(),
            chain: "eth".into(),
            address: addr(A2),
        })
        .unwrap(),
        SetAddress::Replaced(addr(A1))
    );
    let out = text(&tx);
    assert!(
        out.contains(&format!("eth = \"{A2}\" # mainnet deployment")),
        "{out}"
    );
    // The "*" entry is a separate scope from a chain entry.
    tx.set_address("router", ALL_CHAINS, &addr(A1)).unwrap();
    let err = tx.set_address("router", ALL_CHAINS, &addr(A2)).unwrap_err();
    assert!(err.to_string().contains("on every chain"), "{err}");
}

#[test]
fn set_address_rejects_reserved_names_signers_and_unknown_chains() {
    let mut tx = tx(LABELS);
    let before = text(&tx);
    let set = |tx: &mut Tx, name: &str, scope: &str| {
        tx.write_address(&AddressWrite {
            name: name.into(),
            chain: scope.into(),
            address: addr(A1),
        })
    };
    for name in names::context_tokens() {
        let err = set(&mut tx, name, "eth").unwrap_err();
        assert!(err.to_string().contains("context token"), "{name}: {err}");
    }
    for name in ["chainname", "verification_url", "key", "RPC", "Wallet"] {
        let err = set(&mut tx, name, "eth").unwrap_err();
        assert!(err.to_string().contains("context token"), "{name}: {err}");
    }
    for name in ["funder", "FUNDER"] {
        let err = set(&mut tx, name, ALL_CHAINS).unwrap_err();
        assert!(err.to_string().contains("is a signer"), "{name}: {err}");
    }
    for name in ["", "my router", "a.b", "a/b", "@", "x:base", "é"] {
        let err = set(&mut tx, name, "eth").unwrap_err();
        assert!(err.to_string().contains("[a-z0-9_-]+"), "{name:?}: {err}");
    }
    for scope in ["ghost", "ETH", "1", ""] {
        let err = set(&mut tx, "x", scope).unwrap_err();
        assert!(err.to_string().contains("not found"), "{scope:?}: {err}");
    }
    assert_eq!(text(&tx), before);
    // Built-in token names may be shadowed.
    tx.set_address("usdc", "eth", &addr(A1)).unwrap();
    valid(&tx);
}

#[test]
fn remove_address_one_entry_or_the_whole_label() {
    let mut tx = tx(LABELS);
    tx.set_address("router", "base", &addr(A2)).unwrap();
    tx.set_address("router", ALL_CHAINS, &addr(A2)).unwrap();
    tx.set_address("other", "base", &addr(A2)).unwrap();

    assert!(tx.remove_address("ghost", None).is_err());
    let err = tx.remove_address("other", Some("eth")).unwrap_err();
    assert!(err.to_string().contains("no address on eth"), "{err}");

    assert_eq!(
        tx.remove_address("Router", Some("base")).unwrap(),
        vec![("base".to_string(), A2.to_string())]
    );
    let out = text(&tx);
    assert!(
        out.contains("[addresses.router]") && out.contains("eth = "),
        "{out}"
    );
    assert_eq!(
        tx.remove_address("router", None).unwrap(),
        vec![
            ("eth".to_string(), A1.to_string()),
            ("*".to_string(), A2.to_string())
        ]
    );
    // Removing the last entry removes the label's table.
    tx.remove_address("other", Some("base")).unwrap();
    let out = text(&tx);
    assert!(!out.contains("addresses"), "{out}");
    valid(&tx);
}

#[test]
fn variables_go_to_secrets_only() {
    let mut tx = tx(DOC);
    tx.set_var("K", "value").unwrap();
    assert!(tx.set_var("CHAIN_ID", "1").is_err());
    assert!(tx.set_var("1BAD", "1").is_err());
    let (config, secrets) = tx.texts();
    assert_eq!(config, DOC);
    assert_eq!(secrets, "[vars]\nK = \"value\"\n");
    tx.remove_var("K").unwrap();
    let err = tx.remove_var("K").unwrap_err().to_string();
    assert!(err.contains("is not set"), "{err}");
    let err = tx.set_var("K", "").unwrap_err().to_string();
    assert!(err.contains("cannot be empty"), "{err}");
}

#[test]
fn a_variable_in_use_is_not_removed() {
    let mut tx = tx(&DOC.replace("https://b.example", "https://b.example/${KEY}"));
    tx.set_var("KEY", "k").unwrap();
    let err = tx.remove_var("KEY").unwrap_err().to_string();
    assert!(err.contains("used by chains.eth.rpcs.b"), "{err}");
}

#[test]
fn chain_snippet_round_trips() {
    let mut tx = tx(DOC);
    let snippet = tx.chain_snippet("eth").unwrap();
    assert!(
        snippet.contains("[chains.eth]") && snippet.contains("# keep me"),
        "{snippet}"
    );
    let edited = snippet.replace("id = 1", "id = 1\naliases = [\"ethereum\"]");
    tx.replace_chain_snippet("eth", &edited).unwrap();
    assert!(text(&tx).contains("aliases = [\"ethereum\"]"));
    let renamed = tx
        .replace_chain_snippet("eth", "[chains.other]\nid = 2\n")
        .unwrap_err();
    assert!(
        renamed
            .to_string()
            .ends_with("(rename with `chainz update eth --name NEW`)"),
        "{renamed}"
    );
    let err = tx
        .replace_chain_snippet("eth", "[chains.eth]\nx = \"super-secret\" trailing\n")
        .unwrap_err();
    assert!(!err.to_string().contains("super-secret"), "{err}");
}

#[test]
fn config_errors_do_not_echo_the_source_line() {
    let tx = tx(
        "version = 2\nchains.eth = { id = 1, rpc = 5, rpcs = { a = \"https://x.example/v3/super-secret-key\" } }\n",
    );
    let err = format!("{:#}", tx.config().unwrap_err());
    assert!(!err.contains("super-secret-key"), "{err}");
    assert!(err.contains("edited config does not parse"), "{err}");
}

const SIGNER: &str = "[signers.deployer]\nbackend = \"keystore\"\npath = \"/k\"\naddress = \"0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf\"\n";

#[test]
fn edit_chain_applies_one_patch() {
    let mut tx = tx(&format!("{DOC}{SIGNER}"));
    let edit = ChainEdit {
        signer: Some(Some("deployer".into())),
        rpc: Some("https://mainnet.infura.io/v3/0123456789abcdef0123456789abcdef".into()),
        headers: vec![("x-tag".into(), "chainz".into())],
        failover: Some(vec!["a".into()]),
        explorer: Some(Some("etherscan".into())),
        api_key: Some(zeroize::Zeroizing::new(" es-key\n".into())),
        add_aliases: vec!["Mainnet".into(), "eth".into()],
        name: Some("mainnet-eth".into()),
        ..ChainEdit::default()
    };
    let report = tx.edit_chain("eth", &edit).unwrap();
    assert_eq!(report.chain, "mainnet-eth");
    assert_eq!(report.added_endpoints, ["infura"]);
    assert_eq!(report.created_explorer.as_deref(), Some("etherscan"));
    assert_eq!(report.api_key_var.as_deref(), Some("ETHERSCAN_API_KEY"));
    assert_eq!(report.moved.len(), 1, "{:?}", report.moved);
    let config = tx.config().unwrap();
    let chain = &config.chains["mainnet-eth"];
    assert_eq!(chain.rpc, "infura");
    assert_eq!(
        chain.rpcs["infura"].url,
        "https://mainnet.infura.io/v3/${INFURA_KEY}"
    );
    assert_eq!(chain.rpcs["infura"].headers["x-tag"], "chainz");
    assert_eq!(chain.failover, ["a"]);
    assert_eq!(chain.signer.as_deref(), Some("deployer"));
    assert_eq!(chain.explorer.as_deref(), Some("etherscan"));
    assert_eq!(chain.aliases, ["Mainnet"]);
    assert_eq!(
        config.explorers["etherscan"].api,
        "https://api.etherscan.io/v2/api?chainid=${CHAIN_ID}"
    );
    let secrets = tx.secrets().unwrap();
    assert_eq!(secrets.vars["ETHERSCAN_API_KEY"], "es-key");
    assert!(secrets.vars["INFURA_KEY"].starts_with("0123"));
    let (config_text, _) = tx.texts();
    assert!(
        config_text.contains("# eth is my main chain"),
        "{config_text}"
    );
    assert!(config_text.contains("# keep me"), "{config_text}");
    assert_eq!(config.default.as_deref(), Some("mainnet-eth"));
}

#[test]
fn edit_chain_rejects_what_it_cannot_apply() {
    let err = |edit: ChainEdit| tx(DOC).edit_chain("eth", &edit).unwrap_err().to_string();
    assert!(
        err(ChainEdit {
            rpc: Some("nope".into()),
            ..Default::default()
        })
        .contains("no endpoint 'nope'")
    );
    assert!(
        err(ChainEdit {
            signer: Some(Some("ghost".into())),
            ..Default::default()
        })
        .contains("chainz signer add ghost")
    );
    assert!(
        err(ChainEdit {
            failover: Some(vec!["a".into()]),
            ..Default::default()
        })
        .contains("active endpoint")
    );
    assert!(
        err(ChainEdit {
            explorer: Some(Some("blockscout".into())),
            ..Default::default()
        })
        .contains("built in")
    );
    assert!(
        err(ChainEdit {
            add_aliases: vec!["10".into()],
            ..Default::default()
        })
        .contains("number")
    );
    assert!(
        err(ChainEdit {
            remove_aliases: vec!["x".into()],
            ..Default::default()
        })
        .contains("no alias")
    );
    assert!(
        err(ChainEdit {
            api_key: Some(zeroize::Zeroizing::new("k".into())),
            ..Default::default()
        })
        .contains("no explorer")
    );
    // An existing URL activates its endpoint; nothing is added.
    let mut doc = tx(DOC);
    let edit = ChainEdit {
        rpc: Some("https://b.example".into()),
        ..Default::default()
    };
    let report = doc.edit_chain("eth", &edit).unwrap();
    assert!(report.added_endpoints.is_empty());
    let chain = &doc.config().unwrap().chains["eth"];
    assert_eq!((chain.rpc.as_str(), chain.failover.len()), ("b", 0));
}

#[test]
fn defaults_attach_the_only_signer_and_the_builtin_explorer() {
    let mut tx = tx(&format!(
        "{DOC}{SIGNER}[explorers.etherscan]\napi = \"https://api.etherscan.io/v2/api?chainid=${{CHAIN_ID}}\"\n"
    ));
    let (_, attached) = tx
        .add_chain("base", 8453, &at("https://base.example"))
        .unwrap();
    assert_eq!(attached.signer.as_deref(), Some("deployer"));
    assert_eq!(attached.explorer.as_deref(), Some("etherscan"));
    let no_signer = ChainEdit {
        signer: Some(None),
        ..at("https://op.example")
    };
    let (_, attached) = tx.add_chain("op", 10, &no_signer).unwrap();
    assert_eq!(attached.signer, None);
    assert_eq!(attached.explorer.as_deref(), Some("etherscan"));
    let attached = tx.attach_signer_where_missing("deployer").unwrap();
    assert_eq!(attached, ["eth", "op"]);
    let config = tx.config().unwrap();
    assert!(
        config
            .chains
            .values()
            .all(|c| c.signer.as_deref() == Some("deployer"))
    );
    assert!(tx.attach_signer_where_missing("ghost").is_err());
}

#[test]
fn the_builtin_explorer_attaches_only_where_etherscan_covers_the_chain() {
    let mut tx = tx(&format!(
        "{DOC}[explorers.etherscan]\napi = \"https://api.etherscan.io/v2/api?chainid=${{CHAIN_ID}}\"\n"
    ));
    let (_, attached) = tx
        .add_chain("local", 31337, &at("http://127.0.0.1:8545"))
        .unwrap();
    assert_eq!(attached.explorer, None);
    assert_eq!(
        attached.explorer_skipped.as_deref(),
        Some("etherscan doesn't cover chain ID 31337")
    );
    assert_eq!(tx.config().unwrap().chains["local"].explorer, None);

    // Asked for by name, it still attaches, with a warning.
    let edit = ChainEdit {
        explorer: Some(Some("etherscan".into())),
        ..Default::default()
    };
    let report = tx.edit_chain("local", &edit).unwrap();
    assert_eq!(
        report.warnings,
        ["etherscan doesn't cover chain ID 31337; its API will reject this chain"]
    );
    assert_eq!(
        tx.config().unwrap().chains["local"].explorer.as_deref(),
        Some("etherscan")
    );
    let report = tx.edit_chain("eth", &edit).unwrap();
    assert!(report.warnings.is_empty());
}

/// A fork is not on Etherscan, whatever its ID: neither `add` nor `init`
/// attaches the built-in explorer to one, or asks for a key for it.
#[test]
fn a_fork_gets_no_builtin_explorer() {
    let mut tx = tx(&format!(
        "{DOC}[explorers.etherscan]\napi = \"https://api.etherscan.io/v2/api?chainid=${{CHAIN_ID}}\"\n"
    ));
    let fork = ChainEdit {
        parent: Some(Some("eth".into())),
        ..at("https://vnet.example")
    };
    let (_, attached) = tx.add_chain("vnet", 1, &fork).unwrap();
    assert_eq!(attached, Attached::default());
    let missing = MissingExplorers::of(&tx.config().unwrap());
    assert_eq!(missing.covered, ["eth"]);
    assert!(missing.skipped.is_empty());
}

#[test]
fn alias_edits_ignore_case_in_the_preview_and_the_write() {
    let mut tx = tx(&DOC.replace(
        "id = 1 # mainnet",
        "id = 1 # mainnet\naliases = [\"mainnet\"]",
    ));
    let chain = tx.config().unwrap().chains["eth"].clone();
    let mut edit = ChainEdit::default();
    assert_eq!(edit.aliases_after("eth", &chain), None);
    edit.want_aliases(&chain, &["MAINNET".into(), "l1".into()]);
    assert_eq!(edit.add_aliases, ["l1"]);
    assert!(edit.remove_aliases.is_empty());
    let edit = ChainEdit {
        remove_aliases: vec!["MainNet".into()],
        add_aliases: vec![" l1 ".into(), "ETH".into(), "L1".into()],
        ..ChainEdit::default()
    };
    let after = edit.aliases_after("eth", &chain).unwrap();
    assert_eq!(after, ["l1"]);
    tx.edit_chain("eth", &edit).unwrap();
    assert_eq!(tx.config().unwrap().chains["eth"].aliases, after);
}

#[test]
fn several_signers_attach_none_and_say_why() {
    let mut tx = tx(&format!(
        "{DOC}{SIGNER}[signers.ops]\nbackend = \"keyring\"\n"
    ));
    let (_, attached) = tx
        .add_chain("base", 8453, &at("https://base.example"))
        .unwrap();
    assert_eq!(attached.signer, None);
    assert_eq!(
        attached.signer_skipped.as_deref(),
        Some("2 signers to choose from: deployer, ops")
    );
    // Not asked to attach one: no reason either.
    let no_signer = ChainEdit {
        signer: Some(None),
        ..at("https://op.example")
    };
    let (_, attached) = tx.add_chain("op", 10, &no_signer).unwrap();
    assert_eq!(attached.signer_skipped, None);
}

#[test]
fn etherscan_attaches_where_missing_and_covered_with_one_key() {
    let mut tx = tx(&format!(
        "{DOC}[chains.base]\nid = 8453\nexplorer = \"blockscout\"\nrpc = \"a\"\nrpcs = {{ a = \"https://base.example\" }}\n[chains.op]\nid = 10\nrpc = \"a\"\nrpcs = {{ a = \"https://op.example\" }}\n[chains.local]\nid = 31337\nrpc = \"a\"\nrpcs = {{ a = \"http://127.0.0.1:8545\" }}\n[explorers.blockscout]\napi = \"https://blockscout.example/api\"\n"
    ));
    let before = MissingExplorers::of(&tx.config().unwrap());
    assert_eq!(before.covered, ["eth", "op"]);
    assert_eq!(before.skipped, ["local"], "etherscan doesn't cover 31337");
    let attached = tx
        .attach_explorer_where_missing(zeroize::Zeroizing::new("KEY".into()))
        .unwrap();
    assert_eq!(attached.chains, before);
    let var = attached.api_key_var.unwrap();
    assert_eq!(tx.secrets().unwrap().vars[&var], "KEY");
    let config = tx.config().unwrap();
    for (name, explorer) in [
        ("eth", Some("etherscan")),
        ("op", Some("etherscan")),
        ("base", Some("blockscout")),
        ("local", None),
    ] {
        assert_eq!(config.chains[name].explorer.as_deref(), explorer, "{name}");
    }
}

/// `update --add-rpc URL` on `eth`: the new endpoint's name and how many
/// secrets moved.
fn add_rpc(doc: &mut Tx, url: &str, name: Option<&str>) -> Result<(String, usize)> {
    let edit = ChainEdit {
        add_rpcs: vec![(name.map(str::to_string), url.to_string())],
        ..Default::default()
    };
    let report = doc.edit_chain("eth", &edit)?;
    Ok((report.added_endpoints[0].clone(), report.moved.len()))
}

#[test]
fn endpoints_from_urls_are_checked_named_and_matched_one_way() {
    let mut doc = tx(DOC);
    // Named after the host, unique among the chain's endpoints.
    let url = "https://mainnet.infura.io/v3/0123456789abcdef0123456789abcdef";
    assert_eq!(add_rpc(&mut doc, url, None).unwrap(), ("infura".into(), 1));
    let (name, _) = add_rpc(&mut doc, "https://other.infura.io", None).unwrap();
    assert_eq!(name, "infura-2");
    let chain = doc.config().unwrap().chains["eth"].clone();

    let err =
        |url: &str, name: Option<&str>| add_rpc(&mut tx(DOC), url, name).unwrap_err().to_string();
    // A URL the chain has, up to a trailing slash, is refused by name.
    assert!(err("https://b.example/", None).contains("as endpoint 'b'"));
    assert!(err("ftp://x.example", None).contains("http(s)://"));
    assert!(err("https://c.example", Some("a")).contains("named 'a'"));
    // `update --rpc` sees the same match: it activates `b`.
    let no_vars = IndexMap::new();
    assert_eq!(chain.endpoint_at("https://b.example/", &no_vars), Some("b"));
    let edit = ChainEdit {
        rpc: Some("https://new.example".into()),
        ..Default::default()
    };
    let Some(RpcChoice::New(name, endpoint)) = edit.rpc_choice("eth", &chain, &no_vars).unwrap()
    else {
        panic!("a new URL is a new endpoint");
    };
    assert_eq!(
        (name.as_str(), endpoint.url.as_str()),
        ("new", "https://new.example")
    );
    let by = |rpc: &str| {
        let edit = ChainEdit {
            rpc: Some(rpc.into()),
            ..Default::default()
        };
        edit.rpc_choice("eth", &chain, &no_vars)
    };
    let existing = Some(RpcChoice::Existing("b".to_string()));
    assert_eq!(by("b").unwrap(), existing);
    assert_eq!(by("https://b.example/").unwrap(), existing);
    assert!(
        by("nope")
            .unwrap_err()
            .to_string()
            .contains("no endpoint 'nope'")
    );
}

/// Re-adding a URL whose key an earlier write moved into a variable is the
/// same endpoint (not a new `alchemy-2`), for `update --add-rpc` and
/// `update --rpc` alike.
#[test]
fn a_url_whose_key_moved_is_still_the_same_endpoint() {
    let url = "https://base-mainnet.g.alchemy.com/v2/abcdef0123456789abcdef0123455678";
    let mut doc = tx(DOC);
    assert_eq!(add_rpc(&mut doc, url, None).unwrap(), ("alchemy".into(), 1));
    let stored = doc.config().unwrap().chains["eth"].rpcs["alchemy"]
        .url
        .clone();
    assert!(stored.ends_with("/v2/${ALCHEMY_KEY}"), "{stored}");

    // The pasted URL again, with or without a trailing slash: refused.
    for again in [url.to_string(), format!("{url}/")] {
        let err = add_rpc(&mut doc, &again, None).unwrap_err();
        assert!(err.to_string().contains("as endpoint 'alchemy'"), "{err}");
    }
    // `update --rpc URL` activates it instead of adding one.
    let edit = ChainEdit {
        rpc: Some(url.into()),
        ..Default::default()
    };
    let report = doc.edit_chain("eth", &edit).unwrap();
    assert!(report.added_endpoints.is_empty());
    let chain = doc.config().unwrap().chains["eth"].clone();
    assert_eq!(chain.rpc, "alchemy");
    assert_eq!(chain.rpcs.len(), 3);

    // The rule: references the variables hold are expanded on both sides;
    // others compare as written.
    let mut vars = IndexMap::new();
    vars.insert("K".to_string(), "secret".to_string());
    assert!(Endpoint::same_url(
        "https://x/${K}",
        "https://x/secret/",
        &vars
    ));
    assert!(Endpoint::same_url(
        "https://x/${U}",
        "https://x/${U}",
        &vars
    ));
    assert!(!Endpoint::same_url(
        "https://x/${U}",
        "https://x/secret",
        &vars
    ));
    assert!(!Endpoint::same_url(
        "https://x/${K}",
        "https://x/other",
        &vars
    ));
}

/// The report says what changed, from → to, side effects included; an
/// edit that changes nothing reports nothing.
#[test]
fn edit_reports_transitions_and_no_ops() {
    let mut doc = tx(&format!("{DOC}{SIGNER}"));
    // `b` is in failover: activating it drops it from there.
    let edit = ChainEdit {
        rpc: Some("b".into()),
        signer: Some(Some("deployer".into())),
        ..ChainEdit::default()
    };
    let report = doc.edit_chain("eth", &edit).unwrap();
    assert_eq!(
        report.changes,
        [
            "active endpoint: a → b",
            "failover: b → none",
            "signer: none → deployer"
        ]
    );
    assert!(!report.is_empty());
    // The same again: nothing changes, nothing is reported.
    let report = doc.edit_chain("eth", &edit).unwrap();
    assert!(report.is_empty(), "{report:?}");
    let report = doc
        .edit_chain(
            "eth",
            &ChainEdit {
                add_aliases: vec!["eth".into()],
                failover: Some(vec![]),
                ..ChainEdit::default()
            },
        )
        .unwrap();
    assert!(report.is_empty(), "{report:?}");

    // The explorer key: stored, unchanged, then replaced.
    let key = |k: &str| ChainEdit {
        explorer: Some(Some("etherscan".into())),
        api_key: Some(zeroize::Zeroizing::new(k.into())),
        ..ChainEdit::default()
    };
    let report = doc.edit_chain("eth", &key("one")).unwrap();
    assert!(
        report
            .changes
            .contains(&"explorer: none → etherscan".to_string())
    );
    assert!(
        report
            .changes
            .last()
            .unwrap()
            .contains("stored in ${ETHERSCAN_API_KEY}")
    );
    assert!(doc.edit_chain("eth", &key("one")).unwrap().is_empty());
    let report = doc.edit_chain("eth", &key("two")).unwrap();
    assert_eq!(
        report.changes,
        ["explorer key: replaced the value of ${ETHERSCAN_API_KEY} (used by eth)"]
    );
}

#[test]
fn header_arguments_split_at_the_first_colon() {
    let parse = ChainEdit::parse_header;
    assert_eq!(
        parse(" X-Key : a:b ").unwrap(),
        ("x-key".to_string(), "a:b".to_string())
    );
    assert!(
        parse("no colon")
            .unwrap_err()
            .to_string()
            .contains("'name: value'")
    );
    assert!(
        parse(" : v")
            .unwrap_err()
            .to_string()
            .contains("cannot be empty")
    );
}

#[test]
fn add_rpc_arguments_name_an_endpoint_or_stay_a_url() {
    let parse = ChainEdit::parse_add_rpc;
    assert_eq!(
        parse("gw=https://gw.example/1"),
        (Some("gw".into()), "https://gw.example/1".into())
    );
    assert_eq!(
        parse("https://x.example/?k=v"),
        (None, "https://x.example/?k=v".into())
    );
    assert_eq!(parse("wss://x.example"), (None, "wss://x.example".into()));
    assert_eq!(
        parse("=https://x.example"),
        (None, "=https://x.example".into())
    );
}

/// `--add-rpc` adds spares (headers on the one added), `--rm-rpc` removes
/// after `--rpc` switches, so the active one can be replaced in one edit.
#[test]
fn edit_chain_adds_and_removes_endpoints() {
    let mut tx = tx(DOC);
    let edit = ChainEdit {
        add_rpcs: vec![(Some("gw".into()), "https://gw.example/1".into())],
        headers: vec![("x-api-key".into(), "${GW}".into())],
        failover: Some(vec!["b".into(), "gw".into()]),
        ..ChainEdit::default()
    };
    let report = tx.edit_chain("eth", &edit).unwrap();
    assert_eq!(report.added_endpoints, ["gw"]);
    let chain = tx.config().unwrap().chains["eth"].clone();
    assert_eq!(chain.rpc, "a");
    assert_eq!(chain.failover, ["b", "gw"]);
    assert_eq!(chain.rpcs["gw"].headers["x-api-key"], "${GW}");
    assert!(chain.rpcs["a"].headers.is_empty());
    assert!(
        report.changes.contains(&"added endpoint 'gw'".to_string()),
        "{report:?}"
    );

    // Several unnamed URLs get unique names; a URL the chain has is refused.
    let edit = ChainEdit {
        add_rpcs: vec![
            (None, "https://c.example/x".into()),
            (None, "https://c.example/y".into()),
        ],
        ..ChainEdit::default()
    };
    let added = tx.edit_chain("eth", &edit).unwrap().added_endpoints;
    assert_eq!(added.len(), 2);
    assert_ne!(added[0], added[1]);
    let dup = ChainEdit {
        add_rpcs: vec![(None, "https://a.example".into())],
        ..ChainEdit::default()
    };
    assert!(
        tx.edit_chain("eth", &dup)
            .unwrap_err()
            .to_string()
            .contains("already has this URL")
    );
    let ambiguous = ChainEdit {
        add_rpcs: vec![
            (None, "https://d.example".into()),
            (None, "https://e.example".into()),
        ],
        headers: vec![("x".into(), "y".into())],
        ..ChainEdit::default()
    };
    assert!(
        tx.edit_chain("eth", &ambiguous)
            .unwrap_err()
            .to_string()
            .contains("ambiguous")
    );

    // The active endpoint can't go alone; with --rpc it can.
    let rm_active = ChainEdit {
        remove_rpcs: vec!["a".into()],
        ..ChainEdit::default()
    };
    assert!(
        tx.edit_chain("eth", &rm_active)
            .unwrap_err()
            .to_string()
            .contains("is the active endpoint")
    );
    let switch = ChainEdit {
        rpc: Some("gw".into()),
        remove_rpcs: vec!["a".into(), "b".into()],
        ..ChainEdit::default()
    };
    let report = tx.edit_chain("eth", &switch).unwrap();
    let chain = tx.config().unwrap().chains["eth"].clone();
    assert_eq!(chain.rpc, "gw");
    assert!(!chain.rpcs.contains_key("a") && !chain.rpcs.contains_key("b"));
    assert!(chain.failover.is_empty());
    assert!(
        report.changes.contains(&"removed endpoint 'a'".to_string()),
        "{report:?}"
    );
    let missing = ChainEdit {
        remove_rpcs: vec!["nope".into()],
        ..ChainEdit::default()
    };
    assert!(
        tx.edit_chain("eth", &missing)
            .unwrap_err()
            .to_string()
            .contains("has no endpoint 'nope'")
    );
}

/// Each explorer flag applies whichever others come with it, and a URL is
/// checked before anything is written.
#[test]
fn explorer_flags_apply_together_and_are_checked() {
    let explorer = |name: Option<&str>, api: Option<&str>, url: Option<&str>| ChainEdit {
        explorer: name.map(|n| Some(n.into())),
        explorer_api: api.map(str::to_string),
        explorer_url: url.map(str::to_string),
        ..ChainEdit::default()
    };
    let mut doc = tx(DOC);
    // The built-in explorer, new here, with a browser URL.
    let edit = explorer(Some("etherscan"), None, Some("https://etherscan.io"));
    let report = doc.edit_chain("eth", &edit).unwrap();
    assert_eq!(report.created_explorer.as_deref(), Some("etherscan"));
    let stored = doc.config().unwrap().explorers["etherscan"].clone();
    assert!(stored.is_etherscan());
    assert_eq!(stored.url.as_deref(), Some("https://etherscan.io"));
    // A new one of your own needs its API URL.
    let edit = explorer(Some("scout"), None, Some("https://scout.example"));
    let err = format!("{:#}", doc.edit_chain("eth", &edit).unwrap_err());
    assert!(err.contains("--explorer-api"), "{err}");
    let edit = explorer(Some("scout"), Some("https://scout.example/api"), None);
    doc.edit_chain("eth", &edit).unwrap();
    // Its flags alone change the chain's explorer.
    let edit = explorer(None, None, Some("https://scout.example/${CHAIN_ID}"));
    let report = doc.edit_chain("eth", &edit).unwrap();
    assert_eq!(report.changes, ["explorer 'scout': browser URL changed"]);
    for (api, url) in [
        (Some("scout.example/api"), None),
        (Some("ws://scout.example"), None),
        (None, Some("scout.example")),
        (None, Some("https://scout.example/${TOKEN}")),
    ] {
        let before = text(&doc);
        assert!(doc.edit_chain("eth", &explorer(None, api, url)).is_err());
        assert_eq!(text(&doc), before);
    }
}

/// A key goes to the variable the explorer references already; a new
/// variable never takes the name of one that holds something else.
#[test]
fn an_explorer_key_goes_where_the_explorer_reads_it() {
    let mut doc = tx(&format!(
        "{DOC}[explorers.scout]\napi = \"https://scout.example/api\"\nkey = \"${{MY_SCOUT}}\"\n[explorers.other]\napi = \"https://other.example/api\"\n"
    ));
    doc.set_var("MY_SCOUT", "old").unwrap();
    doc.set_var("OTHER_API_KEY", "not an explorer key").unwrap();
    let key = |explorer: &str, key: &str| ChainEdit {
        explorer: Some(Some(explorer.into())),
        api_key: Some(zeroize::Zeroizing::new(key.into())),
        ..ChainEdit::default()
    };
    let report = doc.edit_chain("eth", &key("scout", "new")).unwrap();
    assert_eq!(report.api_key_var.as_deref(), Some("MY_SCOUT"));
    let report = doc.edit_chain("eth", &key("other", "fresh")).unwrap();
    assert_eq!(report.api_key_var.as_deref(), Some("OTHER_API_KEY_2"));
    let vars = doc.secrets().unwrap().vars.clone();
    assert_eq!(vars["MY_SCOUT"], "new");
    assert_eq!(vars["OTHER_API_KEY"], "not an explorer key");
    assert_eq!(vars["OTHER_API_KEY_2"], "fresh");
    let explorers = doc.config().unwrap().explorers.clone();
    assert_eq!(explorers["scout"].key.as_deref(), Some("${MY_SCOUT}"));
    assert_eq!(
        explorers["other"].key.as_deref(),
        Some("${OTHER_API_KEY_2}")
    );
}
