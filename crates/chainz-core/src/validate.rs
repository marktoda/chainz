//! `Config` invariants: the single definition, run before every write and
//! on every load. Messages name chains, endpoints, headers and variables
//! but never echo a URL, header value or secret.

use crate::address::Address;
use crate::contract::headers;
use crate::model::{self, Backend, CONFIG_VERSION, Config, Explorer, Need, SIGNER_FIELDS};
use crate::names;
use crate::secrets::Secrets;
use crate::template;
use std::collections::HashMap;

/// Every invariant violation in `config` (and `secrets`, when given).
pub fn issues(config: &Config, secrets: Option<&Secrets>) -> Vec<String> {
    let mut out = Vec::new();
    let mut err = |msg: String| out.push(msg);

    if config.version != CONFIG_VERSION {
        err(format!(
            "config version is {}, expected {CONFIG_VERSION}",
            config.version
        ));
    }

    for (name, explorer) in &config.explorers {
        if let Err(e) = names::check_name("explorer", name) {
            err(e.to_string());
        }
        if let Err(e) = Explorer::check_api_text(&explorer.api) {
            err(format!("explorer '{name}': {e}"));
        }
        if let Some(key) = &explorer.key
            && let Err(e) = template::references(key)
        {
            err(format!("explorer '{name}': {e}"));
        }
    }

    let mut taken: HashMap<String, String> = HashMap::new();
    for (name, chain) in &config.chains {
        if let Err(e) = names::check_chain_name(name) {
            err(e.to_string());
        }
        if let Some(parent) = &chain.parent
            && let Err(e) = config.check_parent(name, parent)
        {
            err(format!("chain '{name}': {e}"));
        }
        if let Err(e) = config.check_chain_id(name, chain.id, chain.parent.as_deref()) {
            err(format!("chain '{name}': {e}"));
        }
        for n in std::iter::once(name.as_str()).chain(chain.aliases.iter().map(String::as_str)) {
            if let Err(e) = names::check_alias(n) {
                err(format!("chain '{name}' {e}"));
                continue;
            }
            if let Some(other) = taken.insert(n.to_ascii_lowercase(), name.clone())
                && other != *name
            {
                err(format!(
                    "name or alias '{n}' is shared by '{other}' and '{name}'"
                ));
            }
        }
        if chain.rpcs.is_empty() {
            err(format!("chain '{name}' has no endpoints"));
        }
        if !chain.rpcs.contains_key(&chain.rpc) {
            err(format!(
                "chain '{name}' active endpoint '{}' is not in its rpcs",
                chain.rpc
            ));
        }
        for (i, f) in chain.failover.iter().enumerate() {
            if let Err(e) = chain.check_failover(name, f) {
                err(e.to_string());
            }
            if chain.failover[..i].contains(f) {
                err(format!(
                    "chain '{name}' lists failover endpoint '{f}' twice"
                ));
            }
        }
        for (ep_name, endpoint) in &chain.rpcs {
            if let Err(e) = names::check_name("endpoint", ep_name) {
                err(format!("chain '{name}' {e}"));
            }
            if let Err(e) = model::Endpoint::check_url_text(&endpoint.url) {
                err(format!("chain '{name}' endpoint '{ep_name}': {e}"));
            }
            for (header, value) in &endpoint.headers {
                if !model::is_header_name(header) {
                    err(format!(
                        "chain '{name}' endpoint '{ep_name}' has an invalid header name '{header}'"
                    ));
                }
                // A line break may not be stored at all; a comma only in a
                // literal (a template's value is checked when exported).
                match headers::problem(value) {
                    Some(problem @ headers::Problem::LineBreak) => err(format!(
                        "chain '{name}' endpoint '{ep_name}' header '{header}' contains {problem}"
                    )),
                    Some(problem) if !template::has_templates(value) => err(format!(
                        "chain '{name}' endpoint '{ep_name}' header '{header}' contains {problem}, {}",
                        headers::UNEXPORTABLE
                    )),
                    _ => {}
                }
                if let Err(e) = template::references(value) {
                    err(format!(
                        "chain '{name}' endpoint '{ep_name}' header '{header}': {e}"
                    ));
                }
            }
        }
        if let Some(signer) = &chain.signer
            && let Err(e) = config.check_signer(signer)
        {
            err(format!("chain '{name}': {e}"));
        }
        if let Some(explorer) = &chain.explorer
            && !config.explorers.contains_key(explorer)
        {
            err(format!(
                "chain '{name}' references missing explorer '{explorer}'"
            ));
        }
    }

    if let Some(default) = &config.default
        && !config.chains.contains_key(default)
    {
        err(format!("default chain '{default}' is not configured"));
    }

    for (name, signer) in &config.signers {
        if let Err(e) = names::check_signer_name(name) {
            err(e.to_string());
        }
        let backend = signer.backend;
        for field in &SIGNER_FIELDS {
            if field.backend != backend && (field.get)(signer).is_some() {
                err(format!(
                    "signer '{name}' field '{}' does not apply to backend '{backend}'",
                    field.name
                ));
            }
        }
        for field in &SIGNER_FIELDS {
            if field.backend == backend
                && field.need == Need::Required
                && !(field.get)(signer).is_some_and(|v| !v.trim().is_empty())
            {
                err(format!(
                    "signer '{name}' (backend '{backend}') needs a non-empty '{}'",
                    field.name
                ));
            }
        }
        if let Some(secrets) = secrets {
            let secret = secrets.signers.get(name);
            match signer.backend {
                Backend::Plaintext => match secret.and_then(|s| s.private_key.as_deref()) {
                    None => err(format!(
                        "signer '{name}' (plaintext) has no key in secrets.toml"
                    )),
                    Some(key) => {
                        if let Some(problem) =
                            crate::address::cached_address_problem(name, key, signer.address)
                        {
                            err(problem);
                        }
                    }
                },
                Backend::Encrypted => {
                    if let Err(e) = secret
                        .map(|s| crate::envelope::Envelope::read(s).map(|_| ()))
                        .unwrap_or_else(|| Err(anyhow::anyhow!("no encrypted key in secrets.toml")))
                    {
                        err(format!("signer '{name}' (encrypted): {e}"));
                    }
                }
                _ => {}
            }
        }
    }

    for (label, entries) in &config.addresses {
        if let Err(e) = names::check_label_name(label, config.signers.keys().map(String::as_str)) {
            err(e.to_string());
        }
        for (scope, address) in entries {
            if scope != crate::labels::ALL_CHAINS && !config.chains.contains_key(scope) {
                err(format!("label '{label}' names unknown chain '{scope}'"));
            }
            if let Some((parent, chain)) = config
                .parent_of(scope)
                .filter(|_| config.shares_parent_id(scope))
            {
                err(format!(
                    "label '{label}' on '{scope}': '{scope}' shares chain ID {} with its parent '{parent}', so the label would apply on '{parent}' too; give '{scope}' its own chain ID to label it",
                    chain.id
                ));
            }
            if address.parse::<Address>().is_err() {
                err(format!(
                    "label '{label}' on '{scope}' has an invalid address"
                ));
            }
        }
    }

    if let Some(secrets) = secrets {
        for name in secrets.vars.keys() {
            if let Err(e) = crate::secrets::check_var_name(name) {
                err(e.to_string());
            }
        }
    }
    out
}

/// `Ok` when `config` satisfies every invariant, else the first violation.
pub fn validate(config: &Config, secrets: Option<&Secrets>) -> anyhow::Result<()> {
    match issues(config, secrets).into_iter().next() {
        None => Ok(()),
        Some(first) => Err(anyhow::anyhow!(first)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Config {
        Config::parse(text).unwrap()
    }

    const OK: &str = r#"
version = 2
[chains.eth]
id = 1
aliases = ["Ethereum Mainnet"]
rpc = "a"
failover = ["b"]
rpcs = { a = "https://a.example", b = "https://b.example", c = "wss://c.example" }
"#;

    #[test]
    fn valid_config_passes() {
        assert!(
            issues(&parse(OK), None).is_empty(),
            "{:?}",
            issues(&parse(OK), None)
        );
    }

    #[test]
    fn catches_reference_and_uniqueness_errors() {
        let bad = parse(&format!(
            "{OK}\n[chains.mainnet]\nid = 1\nrpc = \"x\"\nsigner = \"ghost\"\nrpcs = {{ y = \"https://y\" }}\n"
        ));
        let all = issues(&bad, None).join("\n");
        assert!(
            all.contains("chain 'mainnet': chain ID 1 is already configured as 'eth'"),
            "{all}"
        );
        assert!(all.contains("active endpoint 'x'"), "{all}");
        assert!(all.contains("signer 'ghost' not found"), "{all}");
    }

    #[test]
    fn failover_must_be_http_and_distinct() {
        let bad = parse(&OK.replace("failover = [\"b\"]", "failover = [\"c\", \"a\", \"zz\"]"));
        let all = issues(&bad, None).join("\n");
        assert!(all.contains("websocket"), "{all}");
        assert!(all.contains("active endpoint 'a' as failover"), "{all}");
        assert!(all.contains("'zz' is not in its rpcs"), "{all}");
    }

    #[test]
    fn explorer_api_urls_follow_the_endpoint_url_rule() {
        for api in ["", "https://x .example/api", "https://x/${BAD-NAME}"] {
            let bad = parse(&format!("{OK}\n[explorers.x]\napi = \"{api}\"\n"));
            let all = issues(&bad, None).join("\n");
            assert!(all.contains("explorer 'x':"), "{api}: {all}");
            assert!(Explorer::check_api_text(api).is_err(), "{api}");
        }
        assert!(Explorer::check_api_text("https://x/api?chainid=${CHAIN_ID}").is_ok());
    }

    #[test]
    fn header_errors_never_echo_values() {
        let bad = parse(
            "version = 2\n[chains.eth]\nid = 1\nrpc = \"a\"\n[chains.eth.rpcs]\na = { url = \"https://a\", headers = { \"bad name\" = \"x\", ok = \"sec,ret\" } }\n",
        );
        let all = issues(&bad, None).join("\n");
        assert!(all.contains("invalid header name 'bad name'"), "{all}");
        assert!(all.contains("comma"), "{all}");
        assert!(!all.contains("sec,ret"), "{all}");
    }

    #[test]
    fn signer_names_cannot_shadow_tokens() {
        for name in [
            "wallet",
            "key",
            "chainname",
            "verification_url",
            "verifier_api_key",
        ] {
            let bad = parse(&format!("{OK}\n[signers.{name}]\nbackend = \"keyring\"\n"));
            let all = issues(&bad, None).join("\n");
            assert!(
                all.contains(&format!("signer name '{name}' is reserved")),
                "{all}"
            );
        }
        let bad = parse(&format!("{OK}\n[signers.Hot]\nbackend = \"keyring\"\n"));
        assert!(
            issues(&bad, None)
                .join("\n")
                .contains("[a-z0-9][a-z0-9_-]*")
        );
    }

    #[test]
    fn signer_fields_must_fit_the_backend() {
        let cases = [
            (
                "plaintext",
                "item = \"i\"",
                "field 'item' does not apply to backend 'plaintext'",
            ),
            (
                "encrypted",
                "username = \"u\"",
                "field 'username' does not apply",
            ),
            ("keyring", "vault = \"v\"", "field 'vault' does not apply"),
            (
                "keystore",
                "path = \"/k\"\nusername = \"u\"",
                "field 'username' does not apply",
            ),
            (
                "1password",
                "vault = \"v\"\nitem = \"i\"\nservice = \"s\"",
                "field 'service' does not apply",
            ),
            ("keystore", "", "needs a non-empty 'path'"),
            (
                "1password",
                "vault = \"v\"\nitem = \" \"",
                "needs a non-empty 'item'",
            ),
        ];
        for (backend, fields, expected) in cases {
            let bad = parse(&format!(
                "{OK}\n[signers.s]\nbackend = \"{backend}\"\n{fields}\n"
            ));
            let all = issues(&bad, None).join("\n");
            assert!(all.contains(expected), "{backend} {fields}: {all}");
        }
        let ok = parse(&format!(
            "{OK}\n[signers.k]\nbackend = \"keyring\"\nservice = \"s\"\nusername = \"u\"\n[signers.op]\nbackend = \"1password\"\nvault = \"v\"\nitem = \"i\"\n"
        ));
        assert!(issues(&ok, None).is_empty(), "{:?}", issues(&ok, None));
    }

    #[test]
    fn labels_cannot_shadow_context_tokens_or_signers() {
        let bad = parse(&format!(
            "{OK}\n[signers.funder]\nbackend = \"keyring\"\n[addresses.rpc]\neth = \"0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf\"\n[addresses.funder]\n\"*\" = \"0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf\"\n[addresses.x]\nnowhere = \"0x1\"\n"
        ));
        let all = issues(&bad, None).join("\n");
        assert!(all.contains("'rpc' is a context token"), "{all}");
        assert!(all.contains("'funder' is a signer"), "{all}");
        assert!(all.contains("unknown chain 'nowhere'"), "{all}");
        assert!(all.contains("invalid address"), "{all}");
    }
}
