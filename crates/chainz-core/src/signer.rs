//! Signer key material: backends, provisioning, unlock and the signer
//! lifecycle ([`Chainz::add_signer`], [`Chainz::move_signer`],
//! [`Chainz::remove_signer`]).
//!
//! The rule: chainz unlocks a key only for `--expose-key`, when moving a
//! key between backends, and to learn a new 1Password signer's address.
//! Everything else uses the cached address.
//!
//! [`KeyBackend`] is the seam to external storage and [`Prompter`] the seam
//! to the person at the terminal. Production uses [`SystemKeyBackend`] (OS
//! keyring, `op`) and the binary's terminal prompter; this crate's tests use
//! in-memory ones and never touch the developer's keyring.

use crate::address::{Address, cached_address_problem};
use crate::model::{Backend, KEYRING_SERVICE, Signer};
use crate::secrets::{Secrets, SignerSecret};
use crate::store::Chainz;
use crate::tx::Users;
use anyhow::{Context, Result, anyhow, bail};
use zeroize::Zeroizing;

/// The environment variable that makes the OS keyring unavailable (the
/// test harness and the perf gate set it).
const DISABLE_KEYRING_VAR: &str = "CHAINZ_DISABLE_KEYRING";

fn keyring_disabled() -> bool {
    std::env::var_os(DISABLE_KEYRING_VAR).is_some()
}

/// The one wording for a signer that has no cached address, which
/// `@wallet`, `@<signer>`, `ETH_FROM` and `fork --fund` need.
///
/// The fix depends on the backend: removing a signer whose key chainz holds
/// deletes that key, so for those the hint is `signer migrate`, which
/// unlocks the key once and caches its address. Only a reference (keystore
/// file, 1Password item) survives `signer rm`.
pub fn no_cached_address(name: &str, backend: Backend) -> String {
    let fix = match backend {
        Backend::Keyring | Backend::Encrypted => format!(
            "run `chainz signer migrate {name} --to {backend}` to unlock it once and cache its address"
        ),
        Backend::Plaintext => format!(
            "run `chainz signer migrate {name}`, which moves it into safe storage and caches its address"
        ),
        Backend::Keystore | Backend::OnePassword => format!(
            "re-add it with `chainz signer rm {name}` and `chainz signer add {name}` (the {backend} item itself stays)"
        ),
    };
    format!("signer '{name}' has no cached address; {fix}")
}

/// External key storage.
pub trait KeyBackend {
    /// Whether the OS keyring is usable.
    fn keyring_available(&self) -> bool;
    fn keyring_get(&self, service: &str, username: &str) -> Result<Zeroizing<String>>;
    /// Store a keyring entry; returns whether this call created it. Refuses
    /// to overwrite a different existing value.
    fn keyring_set(&self, service: &str, username: &str, value: &str) -> Result<bool>;
    /// Delete a keyring entry (missing is fine).
    fn keyring_delete(&self, service: &str, username: &str) -> Result<()>;
    /// Read a 1Password item through `op`.
    fn one_password_get(&self, vault: &str, item: &str) -> Result<Zeroizing<String>>;
}

/// Hidden prompts for passwords and keys.
pub trait Prompter {
    /// Whether a hidden prompt can be shown.
    fn is_interactive(&self) -> bool;
    /// Ask for a hidden value; `label` names it (`Decryption password for
    /// x`), and the prompter adds its own punctuation.
    fn secret(&self, label: &str) -> Result<Zeroizing<String>>;
}

/// The real OS keyring and `op` CLI.
///
/// `CHAINZ_DISABLE_KEYRING` (any value) makes the keyring unavailable; the
/// test harness always sets it.
pub struct SystemKeyBackend;

impl KeyBackend for SystemKeyBackend {
    fn keyring_available(&self) -> bool {
        if keyring_disabled() {
            return false;
        }
        // Read-only probe: a missing entry proves the store answers.
        let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, "__chainz_probe__") else {
            return false;
        };
        matches!(entry.get_password(), Ok(_) | Err(keyring::Error::NoEntry))
    }

    fn keyring_get(&self, service: &str, username: &str) -> Result<Zeroizing<String>> {
        self.guard()?;
        Ok(Zeroizing::new(
            keyring::Entry::new(service, username)?.get_password()?,
        ))
    }

    fn keyring_set(&self, service: &str, username: &str, value: &str) -> Result<bool> {
        self.guard()?;
        let entry = keyring::Entry::new(service, username)?;
        match entry.get_password().map(Zeroizing::new) {
            Ok(existing) if existing.as_str() == value => Ok(false),
            Ok(_) => bail!(
                "a different credential already exists in the OS keyring for '{service}/{username}'; refusing to overwrite it"
            ),
            Err(keyring::Error::NoEntry) => {
                entry.set_password(value)?;
                Ok(true)
            }
            Err(e) => Err(e.into()),
        }
    }

    fn keyring_delete(&self, service: &str, username: &str) -> Result<()> {
        self.guard()?;
        match keyring::Entry::new(service, username)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(e.into()),
        }
    }

    fn one_password_get(&self, vault: &str, item: &str) -> Result<Zeroizing<String>> {
        let output = std::process::Command::new("op")
            .args(["read", &format!("op://{vault}/{item}")])
            .output()
            .context("failed to run the 1Password CLI (`op`)")?;
        if !output.status.success() {
            bail!(
                "failed to read from 1Password: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            );
        }
        let stdout = Zeroizing::new(output.stdout);
        let value = std::str::from_utf8(&stdout)
            .map_err(|_| anyhow!("1Password returned a value that is not UTF-8"))?;
        Ok(Zeroizing::new(value.trim().to_string()))
    }
}

impl SystemKeyBackend {
    fn guard(&self) -> Result<()> {
        if keyring_disabled() {
            bail!("the OS keyring is disabled ({DISABLE_KEYRING_VAR} is set)");
        }
        Ok(())
    }
}

/// In-memory key storage and scripted prompts for tests: never touches the
/// OS keyring, `op` or the terminal.
#[cfg(any(test, feature = "testing"))]
#[derive(Default)]
pub struct MemoryKeyBackend {
    /// Keyring entries by (service, username).
    pub entries: std::cell::RefCell<std::collections::HashMap<(String, String), String>>,
    /// Scripted answers for prompts, consumed front to back.
    pub prompts: std::cell::RefCell<Vec<String>>,
    /// Whether the fake keyring is available.
    pub keyring: bool,
    /// Whether prompts are allowed.
    pub interactive: bool,
}

#[cfg(any(test, feature = "testing"))]
impl Prompter for MemoryKeyBackend {
    fn is_interactive(&self) -> bool {
        self.interactive
    }
    fn secret(&self, _: &str) -> Result<Zeroizing<String>> {
        let mut prompts = self.prompts.borrow_mut();
        if prompts.is_empty() {
            bail!("no scripted prompt answer");
        }
        Ok(Zeroizing::new(prompts.remove(0)))
    }
}

#[cfg(any(test, feature = "testing"))]
impl KeyBackend for MemoryKeyBackend {
    fn keyring_available(&self) -> bool {
        self.keyring
    }
    fn keyring_get(&self, service: &str, username: &str) -> Result<Zeroizing<String>> {
        self.entries
            .borrow()
            .get(&(service.into(), username.into()))
            .map(|v| Zeroizing::new(v.clone()))
            .ok_or_else(|| anyhow!("no keyring entry for '{service}/{username}'"))
    }
    fn keyring_set(&self, service: &str, username: &str, value: &str) -> Result<bool> {
        let mut entries = self.entries.borrow_mut();
        match entries.get(&(service.into(), username.into())) {
            Some(existing) if existing == value => Ok(false),
            Some(_) => bail!("a different credential already exists for '{service}/{username}'"),
            None => {
                entries.insert((service.into(), username.into()), value.into());
                Ok(true)
            }
        }
    }
    fn keyring_delete(&self, service: &str, username: &str) -> Result<()> {
        self.entries
            .borrow_mut()
            .remove(&(service.into(), username.into()));
        Ok(())
    }
    fn one_password_get(&self, vault: &str, item: &str) -> Result<Zeroizing<String>> {
        self.keyring_get(&format!("op:{vault}"), item)
    }
}

/// A signer ready to be written: the record for config.toml, the key
/// material for secrets.toml, and what to undo if that write fails.
#[derive(Debug)]
pub(crate) struct Provision {
    /// The `[signers.NAME]` record for config.toml.
    pub(crate) signer: Signer,
    /// Key material for secrets.toml (plaintext and encrypted backends).
    pub(crate) secret: Option<SignerSecret>,
    /// Whether an external keyring entry was created (and must be deleted
    /// on rollback).
    created_external: bool,
}

impl Provision {
    /// A reference signer (keystore, 1Password): nothing stored, nothing
    /// to undo.
    pub(crate) fn reference(signer: Signer) -> Self {
        Self {
            signer,
            secret: None,
            created_external: false,
        }
    }

    /// Give up on this provision after `original` went wrong: delete the
    /// external entry it created, and attach a failure to do so to
    /// `original` as context (the original error stays the cause).
    pub(crate) fn abandon(
        &self,
        keys: &dyn KeyBackend,
        name: &str,
        original: anyhow::Error,
    ) -> anyhow::Error {
        let rollback = if self.created_external && self.signer.backend == Backend::Keyring {
            let (service, username) = self.signer.keyring_entry(name);
            keys.keyring_delete(service, username)
        } else {
            Ok(())
        };
        match rollback {
            Ok(()) => original,
            Err(e) => original.context(format!(
                "rolling back the new key entry also failed ({e:#}); remove it by hand"
            )),
        }
    }
}

/// The safe default backend: the keyring when available, else encrypted.
pub fn safe_default(keys: &dyn KeyBackend) -> Backend {
    if keys.keyring_available() {
        Backend::Keyring
    } else {
        Backend::Encrypted
    }
}

/// Store `private_key` for signer `name` in `target` (keyring, encrypted or
/// plaintext).
pub(crate) fn provision(
    keys: &dyn KeyBackend,
    prompter: &dyn Prompter,
    name: &str,
    private_key: &str,
    target: Backend,
) -> Result<Provision> {
    let address = Address::from_private_key(private_key)?;
    let key = normalize_key(private_key);
    match target {
        Backend::Plaintext => Ok(Provision {
            signer: Signer::new(Backend::Plaintext, Some(address)),
            secret: Some({
                let mut secret = SignerSecret::default();
                secret.private_key = Some(key.to_string());
                secret
            }),
            created_external: false,
        }),
        Backend::Keyring => {
            if !keys.keyring_available() {
                bail!("the OS keyring is unavailable; use --backend encrypted instead");
            }
            let signer = Signer::new(Backend::Keyring, Some(address));
            let (service, username) = signer.keyring_entry(name);
            let created = keys.keyring_set(service, username, &key)?;
            Ok(Provision {
                signer,
                secret: None,
                created_external: created,
            })
        }
        Backend::Encrypted => {
            if !prompter.is_interactive() {
                bail!(
                    "encrypted storage needs an interactive password prompt; use --backend plaintext --stdin only if plaintext storage is intentional"
                );
            }
            let password = prompter.secret(&format!("Encryption password for {name}"))?;
            let confirm = prompter.secret("Confirm encryption password")?;
            if password.as_str() != confirm.as_str() {
                bail!("encryption passwords do not match");
            }
            Ok(Provision {
                signer: Signer::new(Backend::Encrypted, Some(address)),
                secret: Some(crate::envelope::seal(&key, &password)?),
                created_external: false,
            })
        }
        Backend::Keystore | Backend::OnePassword => {
            bail!("{target} signers are references; they cannot be populated from a key value")
        }
    }
}

/// What [`Chainz::remove_signer`] did.
#[derive(Debug)]
pub struct Removed {
    /// The chains the signer was unassigned from (they have no signer
    /// now), in config order.
    pub unassigned: Vec<String>,
    /// Deleting the signer's external key material, if it has any. The
    /// signer is gone from the config either way.
    pub external: Result<()>,
}

/// Where a new signer's key comes from.
pub enum NewSigner<'a> {
    /// A key chainz stores, in `backend` (keyring, encrypted or plaintext).
    Key { key: &'a str, backend: Backend },
    /// A Foundry keystore file, by path (`~` allowed).
    Keystore(String),
    /// A 1Password item.
    OnePassword { vault: String, item: String },
}

/// What [`Chainz::add_signer`] wrote.
#[derive(Debug)]
pub struct AddedSigner {
    /// The record, with its cached address.
    pub signer: Signer,
    /// The chains it was attached to: every chain without a signer, when
    /// it is the first signer and attaching was asked for.
    pub attached: Vec<String>,
}

/// What [`Chainz::move_signer`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Moved {
    /// It already was in the target backend, address cached.
    Already,
    /// It already was in the target backend; its address is now cached.
    CachedAddress(Address),
    /// It moved, from the backend named. A failure to delete its old
    /// keyring entry is a warning.
    From(Backend, Option<String>),
}

impl Chainz {
    /// Add signer `name`, which must not exist yet: store or reference its
    /// key, check `address` (`--address`) against it, and write the record
    /// and key material in one transaction. The first signer is also
    /// attached to every chain without one when `attach` is set.
    ///
    /// A keystore's address comes from its file and a 1Password key's from
    /// reading the item once (chainz never decrypts a keystore); either
    /// can be given instead with `address`.
    pub fn add_signer(
        &mut self,
        keys: &dyn KeyBackend,
        prompter: &dyn Prompter,
        name: &str,
        new: NewSigner<'_>,
        address: Option<Address>,
        attach: bool,
    ) -> Result<AddedSigner> {
        self.config().check_new_signer(name)?;
        let provision = match new {
            NewSigner::Keystore(path) => {
                let address = keystore_signer_address(&crate::paths::expand_tilde(&path), address)?;
                Provision::reference(Signer::keystore(path, Some(address)))
            }
            NewSigner::OnePassword { vault, item } => {
                let address = match address {
                    Some(address) => address,
                    None => Address::from_private_key(&keys.one_password_get(&vault, &item)?)
                        .context("the 1Password item is not a private key")?,
                };
                Provision::reference(Signer::one_password(vault, item, Some(address)))
            }
            NewSigner::Key { key, backend } => {
                let provision = provision(keys, prompter, name, key, backend)?;
                if address.is_some_and(|given| Some(given) != provision.signer.address) {
                    let error = anyhow!("--address does not match the key's address");
                    return Err(provision.abandon(keys, name, error));
                }
                provision
            }
        };
        let attach = attach && self.config().signers.is_empty();
        let written = self.transact(|tx| {
            tx.config()?.check_new_signer(name)?;
            tx.set_signer(name, &provision.signer)?;
            tx.set_signer_secret(name, provision.secret.as_ref())?;
            match attach {
                true => tx.attach_signer_where_missing(name),
                false => Ok(Vec::new()),
            }
        });
        match written {
            Ok(attached) => Ok(AddedSigner {
                signer: provision.signer,
                attached,
            }),
            Err(e) => Err(provision.abandon(keys, name, e)),
        }
    }

    /// Move signer `name`'s key into `target` (keyring, encrypted or
    /// plaintext): unlock it once, store it there and rewrite the record.
    /// Its old keyring entry is deleted once nothing references it. A
    /// signer already in `target` only gets its address cached.
    pub fn move_signer(
        &mut self,
        keys: &dyn KeyBackend,
        prompter: &dyn Prompter,
        name: &str,
        target: Backend,
    ) -> Result<Moved> {
        let old = self.config().signer(name)?.clone();
        if old.backend.is_reference() {
            bail!(
                "signer '{name}' is a {} reference; chainz does not move it",
                old.backend
            );
        }
        if old.backend == target {
            return match old.address {
                Some(_) => Ok(Moved::Already),
                None => self
                    .cache_signer_address(keys, prompter, name)
                    .map(Moved::CachedAddress),
            };
        }
        let key = unlock(keys, prompter, name, &old, self.secrets()?)?;
        let provision = provision(keys, prompter, name, &key, target)?;
        let written = self.transact(|tx| {
            tx.set_signer(name, &provision.signer)?;
            tx.set_signer_secret(name, provision.secret.as_ref())
        });
        if let Err(e) = written {
            return Err(provision.abandon(keys, name, e));
        }
        let warning = self
            .delete_external(keys, name, &old)
            .err()
            .map(|e| format!("the old keyring entry for '{name}' remains: {e:#}"));
        Ok(Moved::From(old.backend, warning))
    }

    /// Unlock signer `name`'s key once and cache the address it derives,
    /// leaving the key where it is (a v1 encrypted key arrives without
    /// an address). Returns the address.
    pub fn cache_signer_address(
        &mut self,
        keys: &dyn KeyBackend,
        prompter: &dyn Prompter,
        name: &str,
    ) -> Result<Address> {
        let mut signer = self.config().signer(name)?.clone();
        let key = unlock(keys, prompter, name, &signer, self.secrets()?)?;
        let address = Address::from_private_key(&key)?;
        signer.address = Some(address);
        self.transact(|tx| tx.set_signer(name, &signer))?;
        Ok(address)
    }

    /// Remove signer `name` (record and key material in one transaction),
    /// then delete its external key material.
    pub fn remove_signer(
        &mut self,
        keys: &dyn KeyBackend,
        name: &str,
        users: Users,
    ) -> Result<Removed> {
        let record = self.config().signer(name)?.clone();
        let unassigned = self.transact(|tx| tx.remove_signer(name, users))?;
        Ok(Removed {
            unassigned,
            external: self.delete_external(keys, name, &record),
        })
    }

    /// Delete the keyring entry of `old` (signer `name` as it was, before
    /// it left the config or moved), unless another signer reads the same
    /// one.
    fn delete_external(&self, keys: &dyn KeyBackend, name: &str, old: &Signer) -> Result<()> {
        if old.backend != Backend::Keyring {
            return Ok(());
        }
        let entry = old.keyring_entry(name);
        let shared = self
            .config()
            .signers
            .iter()
            .any(|(n, s)| s.backend == Backend::Keyring && s.keyring_entry(n) == entry);
        if !shared {
            keys.keyring_delete(entry.0, entry.1)?;
        }
        Ok(())
    }
}

/// Unlock a signer's private key.
pub(crate) fn unlock(
    keys: &dyn KeyBackend,
    prompter: &dyn Prompter,
    name: &str,
    signer: &Signer,
    secrets: &Secrets,
) -> Result<Zeroizing<String>> {
    let key = match signer.backend {
        Backend::Plaintext => Zeroizing::new(
            secrets
                .signers
                .get(name)
                .and_then(|s| s.private_key.clone())
                .ok_or_else(|| anyhow!("signer '{name}' has no key in secrets.toml"))?,
        ),
        Backend::Encrypted => {
            let secret = secrets
                .signers
                .get(name)
                .ok_or_else(|| anyhow!("signer '{name}' has no encrypted key in secrets.toml"))?;
            if !prompter.is_interactive() {
                bail!("signer '{name}' is encrypted and needs an interactive password prompt");
            }
            let password = prompter.secret(&format!("Decryption password for {name}"))?;
            crate::envelope::open(secret, &password)
                .with_context(|| format!("failed to decrypt signer '{name}'"))?
        }
        Backend::Keyring => {
            let (service, username) = signer.keyring_entry(name);
            keys.keyring_get(service, username)?
        }
        Backend::OnePassword => {
            let (Some(vault), Some(item)) = (signer.vault.as_deref(), signer.item.as_deref())
            else {
                bail!("signer '{name}' (backend '1password') needs a 'vault' and an 'item'");
            };
            keys.one_password_get(vault, item)?
        }
        Backend::Keystore => bail!(
            "signer '{name}' is a Foundry keystore; chainz never decrypts it. Foundry reads it via ETH_KEYSTORE"
        ),
    };
    match cached_address_problem(name, &key, signer.address) {
        Some(problem) => bail!("{problem}"),
        None => Ok(key),
    }
}

pub(crate) fn normalize_key(key: &str) -> Zeroizing<String> {
    Zeroizing::new(key.trim().to_string())
}

/// Read the address field of a Foundry keystore file without decrypting
/// it: `None` when it has none (`cast wallet new` writes none). A missing
/// or unreadable file, or one that is not a keystore, is an error.
pub(crate) fn keystore_address(path: &std::path::Path) -> Result<Option<Address>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("keystore not found: {}", path.display())
        }
        Err(e) => {
            return Err(e).with_context(|| format!("failed to read keystore {}", path.display()));
        }
    };
    let json: serde_json::Value = serde_json::from_str(&text)
        .with_context(|| format!("keystore {} is not JSON", path.display()))?;
    if !json.is_object() {
        bail!("keystore {} is not a keystore", path.display());
    }
    let Some(raw) = json.get("address").and_then(|a| a.as_str()) else {
        return Ok(None);
    };
    let hex = raw.strip_prefix("0x").unwrap_or(raw).to_ascii_lowercase();
    format!("0x{hex}")
        .parse()
        .map(Some)
        .map_err(|_| anyhow!("keystore address is malformed"))
}

/// The address to cache for a keystore signer at `path` (`given` is
/// `--address`): the keystore's own, which `given` must match, else
/// `given`. A keystore with no address field and no `--address` is an
/// error that says how to get it; chainz never decrypts a keystore.
pub(crate) fn keystore_signer_address(
    path: &std::path::Path,
    given: Option<Address>,
) -> Result<Address> {
    match (keystore_address(path)?, given) {
        (Some(found), Some(given)) if found != given => {
            bail!("--address does not match the keystore's address {found}")
        }
        (Some(found), _) | (None, Some(found)) => Ok(found),
        (None, None) => bail!(
            "keystore {path} has no address field (`cast wallet new` writes none), and chainz never decrypts it; pass --address \"$(cast wallet address --keystore {path})\"",
            path = path.display()
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const KEY: &str = "0000000000000000000000000000000000000000000000000000000000000001";
    const ADDR: &str = "0x7E5F4552091A69125d5DfCb7b8C2659029395Bdf";

    /// `signer rm` deletes a key chainz holds, so the hint for those
    /// backends must never suggest it.
    #[test]
    fn the_no_address_hint_never_removes_a_held_key() {
        for backend in [Backend::Keyring, Backend::Encrypted, Backend::Plaintext] {
            let hint = no_cached_address("cold", backend);
            assert!(!hint.contains("signer rm"), "{hint}");
            assert!(hint.contains("`chainz signer migrate cold"), "{hint}");
        }
        for backend in [Backend::Keystore, Backend::OnePassword] {
            let hint = no_cached_address("cold", backend);
            assert!(hint.contains("`chainz signer rm cold`"), "{hint}");
        }
    }

    /// The hint for an encrypted signer without an address leads here
    /// (`signer migrate NAME --to encrypted`): one password, the address
    /// cached, and secrets.toml left byte for byte.
    #[test]
    fn caching_an_address_keeps_the_key() {
        let b = mem(false, true);
        b.prompts
            .borrow_mut()
            .extend(["pw".to_string(), "pw".to_string()]);
        let secret = provision(&b, &b, "cold", KEY, Backend::Encrypted)
            .unwrap()
            .secret
            .unwrap();
        let secrets = format!(
            "[signers.cold]\n{}",
            toml_edit::ser::to_string(&secret).unwrap()
        );
        let store = crate::testing::TempStore::new(
            "version = 2\n\n[signers.cold]\nbackend = \"encrypted\"\n",
            Some(&secrets),
        );
        let secrets_path = store.paths().secrets().to_path_buf();
        let before = std::fs::read(&secrets_path).unwrap();
        let mut chainz = store.chainz;

        b.prompts.borrow_mut().push("wrong".into());
        assert!(chainz.cache_signer_address(&b, &b, "cold").is_err());
        assert_eq!(chainz.config().signers["cold"].address, None);

        b.prompts.borrow_mut().push("pw".into());
        let addr = chainz.cache_signer_address(&b, &b, "cold").unwrap();
        assert_eq!(addr.to_string(), ADDR);
        assert!(b.prompts.borrow().is_empty(), "asked for one password only");
        assert_eq!(chainz.config().signers["cold"].address, Some(addr));
        assert_eq!(std::fs::read(&secrets_path).unwrap(), before);
    }

    fn mem(keyring: bool, interactive: bool) -> MemoryKeyBackend {
        MemoryKeyBackend {
            keyring,
            interactive,
            ..Default::default()
        }
    }

    #[test]
    fn keyring_provision_caches_address_and_rolls_back() {
        let b = mem(true, false);
        let p = provision(&b, &b, "default", KEY, Backend::Keyring).unwrap();
        assert_eq!(p.signer.address.unwrap().to_string(), ADDR);
        assert!(p.created_external);
        assert_eq!(b.entries.borrow().len(), 1);
        let err = p.abandon(&b, "default", anyhow!("config write failed"));
        assert_eq!(err.to_string(), "config write failed");
        assert!(b.entries.borrow().is_empty());
    }

    #[test]
    fn keyring_unavailable_or_noninteractive_fails_safe() {
        let b = mem(false, false);
        assert!(provision(&b, &b, "k", KEY, Backend::Keyring).is_err());
        let err = provision(&b, &b, "k", KEY, Backend::Encrypted).unwrap_err();
        assert!(err.to_string().contains("interactive"));
        assert_eq!(safe_default(&b), Backend::Encrypted);
    }

    #[test]
    fn encrypted_round_trip_through_unlock() {
        let b = mem(false, true);
        b.prompts
            .borrow_mut()
            .extend(["pw".to_string(), "pw".to_string(), "pw".to_string()]);
        let p = provision(&b, &b, "cold", KEY, Backend::Encrypted).unwrap();
        let mut secrets = Secrets::default();
        secrets
            .signers
            .insert("cold".into(), p.secret.clone().unwrap());
        let key = unlock(&b, &b, "cold", &p.signer, &secrets).unwrap();
        assert_eq!(key.as_str(), KEY);
        b.prompts.borrow_mut().push("wrong".into());
        assert!(unlock(&b, &b, "cold", &p.signer, &secrets).is_err());
    }

    #[test]
    fn keystore_addresses_come_from_the_file_or_address() {
        let dir = tempfile::tempdir().unwrap();
        let with = dir.path().join("with.json");
        std::fs::write(
            &with,
            r#"{"address":"7e5f4552091a69125d5dfcb7b8c2659029395bdf"}"#,
        )
        .unwrap();
        let without = dir.path().join("without.json");
        std::fs::write(&without, r#"{"crypto":{}}"#).unwrap();
        let addr: Address = ADDR.parse().unwrap();
        let other: Address = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"
            .parse()
            .unwrap();

        assert_eq!(keystore_signer_address(&with, None).unwrap(), addr);
        assert_eq!(keystore_signer_address(&with, Some(addr)).unwrap(), addr);
        let err = keystore_signer_address(&with, Some(other)).unwrap_err();
        assert!(err.to_string().contains("does not match"), "{err}");

        assert_eq!(
            keystore_signer_address(&without, Some(other)).unwrap(),
            other
        );
        let err = keystore_signer_address(&without, None)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("no address field") && err.contains("cast wallet address --keystore"),
            "{err}"
        );

        let missing = dir.path().join("missing.json");
        let err = keystore_signer_address(&missing, Some(addr)).unwrap_err();
        assert!(err.to_string().starts_with("keystore not found: "), "{err}");
        std::fs::write(&missing, "[]").unwrap();
        assert!(keystore_signer_address(&missing, Some(addr)).is_err());
    }

    #[test]
    fn keystore_is_never_unlocked() {
        let b = mem(true, true);
        let s = Signer::keystore("/x".into(), None);
        let err = unlock(&b, &b, "dep", &s, &Secrets::default()).unwrap_err();
        assert!(err.to_string().contains("ETH_KEYSTORE"));
    }

    #[test]
    fn unlock_rejects_a_key_that_does_not_match_the_cached_address() {
        let b = mem(true, false);
        b.keyring_set(KEYRING_SERVICE, "x", &"2".repeat(64))
            .unwrap();
        let s = Signer::keyring("x", None, None, Some(ADDR.parse().unwrap()));
        assert!(unlock(&b, &b, "x", &s, &Secrets::default()).is_err());
    }

    #[test]
    fn a_failed_rollback_is_context_on_the_original_error() {
        let b = MemoryKeyBackend {
            keyring: true,
            ..Default::default()
        };
        let p = provision(&b, &b, "default", KEY, Backend::Keyring).unwrap();
        b.entries.borrow_mut().clear();
        // The memory backend's delete never fails; a failing one is a
        // keyring that went away.
        struct Gone;
        impl KeyBackend for Gone {
            fn keyring_available(&self) -> bool {
                false
            }
            fn keyring_get(&self, _: &str, _: &str) -> Result<Zeroizing<String>> {
                bail!("gone")
            }
            fn keyring_set(&self, _: &str, _: &str, _: &str) -> Result<bool> {
                bail!("gone")
            }
            fn keyring_delete(&self, _: &str, _: &str) -> Result<()> {
                bail!("keyring locked")
            }
            fn one_password_get(&self, _: &str, _: &str) -> Result<Zeroizing<String>> {
                bail!("gone")
            }
        }
        let both = p.abandon(&Gone, "default", anyhow!("config write failed"));
        let text = format!("{both:#}");
        assert!(text.contains("keyring locked"), "{text}");
        assert!(text.ends_with("config write failed"), "{text}");
        assert_eq!(both.root_cause().to_string(), "config write failed");
    }

    #[test]
    fn add_move_and_remove_a_signer_with_its_keyring_entry() {
        let dir = tempfile::tempdir().unwrap();
        let paths = crate::StorePaths::in_dir(dir.path().to_path_buf());
        let mut chainz = Chainz::open_at(paths.clone(), crate::LoadMode::Strict).unwrap();
        let b = mem(true, true);
        let key = |backend| NewSigner::Key { key: KEY, backend };
        let added = chainz
            .add_signer(&b, &b, "hot", key(Backend::Keyring), None, true)
            .unwrap();
        assert_eq!(added.signer.address.unwrap().to_string(), ADDR);
        assert_eq!(chainz.config().signers["hot"].backend, Backend::Keyring);
        assert_eq!(b.entries.borrow().len(), 1);
        let err = chainz
            .add_signer(&b, &b, "hot", key(Backend::Keyring), None, true)
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");

        // Moving it out of the keyring deletes the old entry.
        let moved = chainz.move_signer(&b, &b, "hot", Backend::Plaintext);
        assert_eq!(moved.unwrap(), Moved::From(Backend::Keyring, None));
        assert!(b.entries.borrow().is_empty());
        assert!(chainz.secrets().unwrap().signers.contains_key("hot"));
        let moved = chainz.move_signer(&b, &b, "hot", Backend::Plaintext);
        assert_eq!(moved.unwrap(), Moved::Already);

        let removed = chainz.remove_signer(&b, "hot", Users::Keep).unwrap();
        assert!(removed.unassigned.is_empty());
        assert!(removed.external.is_ok());
        assert!(chainz.config().signers.is_empty());
        assert!(chainz.secrets().unwrap().signers.is_empty());

        // An entry another signer reads stays until that one goes too.
        b.keyring_set("chainz", "both", KEY).unwrap();
        std::fs::write(
            paths.config(),
            "version = 2\n[signers.one]\nbackend = \"keyring\"\nusername = \"both\"\n[signers.both]\nbackend = \"keyring\"\n",
        )
        .unwrap();
        let mut chainz = Chainz::open_at(paths.clone(), crate::LoadMode::Strict).unwrap();
        chainz.remove_signer(&b, "one", Users::Keep).unwrap();
        assert_eq!(b.entries.borrow().len(), 1);
        chainz.remove_signer(&b, "both", Users::Keep).unwrap();
        assert!(b.entries.borrow().is_empty());

        // A failed write undoes the keyring entry it created.
        std::fs::write(paths.config(), "not toml [").unwrap();
        assert!(
            chainz
                .add_signer(&b, &b, "hot", key(Backend::Keyring), None, true)
                .is_err()
        );
        assert!(b.entries.borrow().is_empty());
    }

    #[test]
    fn a_first_signer_attaches_and_a_1password_address_is_read_once() {
        let store = crate::testing::TempStore::new(
            "version = 2\n[chains.eth]\nid = 1\nrpc = \"a\"\nrpcs.a = \"https://a.example\"\n",
            None,
        );
        let mut chainz = store.chainz;
        let b = mem(false, false);
        b.entries
            .borrow_mut()
            .insert(("op:v".into(), "i".into()), KEY.into());
        let item = || NewSigner::OnePassword {
            vault: "v".into(),
            item: "i".into(),
        };
        let added = chainz.add_signer(&b, &b, "op", item(), None, true).unwrap();
        assert_eq!(added.signer.address.unwrap().to_string(), ADDR);
        assert_eq!(added.attached, ["eth"]);
        assert_eq!(chainz.config().chains["eth"].signer.as_deref(), Some("op"));

        // Not the first: nothing attached; a wrong --address is refused.
        let other: Address = "0x70997970C51812dc3A010C7d01b50e0d17dc79C8"
            .parse()
            .unwrap();
        let added = chainz
            .add_signer(&b, &b, "op2", item(), Some(other), true)
            .unwrap();
        assert_eq!(added.signer.address, Some(other));
        assert!(added.attached.is_empty());
        let key = NewSigner::Key {
            key: KEY,
            backend: Backend::Plaintext,
        };
        let err = chainz
            .add_signer(&b, &b, "hot", key, Some(other), true)
            .unwrap_err();
        assert!(err.to_string().contains("does not match"), "{err}");
    }
}
