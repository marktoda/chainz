//! The `encrypted` signer backend's envelope in `secrets.toml`: base64
//! AES-256-GCM ciphertext, a 12-byte nonce, an Argon2id salt and the KDF
//! parameters. [`seal`] and [`open`] are the crypto; [`Envelope::read`]
//! decodes and checks a record without a password (validation and v1
//! migration use it).

use crate::secrets::SignerSecret;
use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use anyhow::{Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use rand::RngExt as _;
use zeroize::Zeroizing;

/// The envelope version this build reads and writes.
const VERSION: u8 = 1;
/// The version of a record without one: v1 wrote none.
pub(crate) const UNVERSIONED: u8 = 1;
const NONCE_LEN: usize = 12;
const SALT_LEN: usize = 16;
// Argon2 0.5 defaults, persisted per record so library default changes
// never strand an existing key.
const KDF_MEMORY_KIB: u32 = 19_456;
const KDF_ITERATIONS: u32 = 2;
const KDF_PARALLELISM: u32 = 1;

/// An envelope's decoded parts.
pub(crate) struct Envelope {
    ciphertext: Vec<u8>,
    nonce: [u8; NONCE_LEN],
    salt: Vec<u8>,
    kdf: argon2::Params,
}

impl Envelope {
    /// Decode and check `secret` (no password needed).
    pub(crate) fn read(secret: &SignerSecret) -> Result<Self> {
        if secret.version.unwrap_or(UNVERSIONED) != VERSION {
            bail!("unsupported encrypted-key version");
        }
        let decode = |field: &str, v: &Option<String>| {
            BASE64
                .decode(v.as_deref().unwrap_or_default())
                .map_err(|_| anyhow!("invalid encrypted-key parameters ({field} is not base64)"))
        };
        let ciphertext = decode("ciphertext", &secret.ciphertext)?;
        let nonce = decode("nonce", &secret.nonce)?;
        let salt = decode("salt", &secret.salt)?;
        let Ok(nonce) = <[u8; NONCE_LEN]>::try_from(nonce) else {
            bail!("invalid encrypted-key parameters");
        };
        if ciphertext.is_empty() || salt.len() < SALT_LEN {
            bail!("invalid encrypted-key parameters");
        }
        let envelope = Envelope {
            ciphertext,
            nonce,
            salt,
            kdf: kdf_params(
                secret.kdf_memory_kib.unwrap_or(KDF_MEMORY_KIB),
                secret.kdf_iterations.unwrap_or(KDF_ITERATIONS),
                secret.kdf_parallelism.unwrap_or(KDF_PARALLELISM),
            )?,
        };
        Ok(envelope)
    }

    /// The `secrets.toml` record for freshly encrypted parts, with this
    /// build's KDF parameters.
    fn record(ciphertext: &[u8], nonce: &[u8], salt: &[u8]) -> SignerSecret {
        let mut secret = SignerSecret::default();
        secret.ciphertext = Some(BASE64.encode(ciphertext));
        secret.nonce = Some(BASE64.encode(nonce));
        secret.salt = Some(BASE64.encode(salt));
        secret.version = Some(VERSION);
        secret.kdf_memory_kib = Some(KDF_MEMORY_KIB);
        secret.kdf_iterations = Some(KDF_ITERATIONS);
        secret.kdf_parallelism = Some(KDF_PARALLELISM);
        secret
    }
}

/// Argon2id parameters, within safety limits.
fn kdf_params(memory_kib: u32, iterations: u32, parallelism: u32) -> Result<argon2::Params> {
    if memory_kib > 262_144 || iterations > 10 || parallelism > 16 {
        bail!("key-derivation parameters exceed safety limits");
    }
    argon2::Params::new(memory_kib, iterations, parallelism, Some(32))
        .map_err(|e| anyhow!("invalid key-derivation parameters: {e}"))
}

fn derive(password: &str, salt: &[u8], params: argon2::Params) -> Result<Zeroizing<[u8; 32]>> {
    let mut key = Zeroizing::new([0u8; 32]);
    argon2::Argon2::new(argon2::Algorithm::Argon2id, argon2::Version::V0x13, params)
        .hash_password_into(password.as_bytes(), salt, &mut key[..])
        .map_err(|e| anyhow!("key derivation failed: {e}"))?;
    Ok(key)
}

/// Encrypt a private key with a password.
pub(crate) fn seal(private_key: &str, password: &str) -> Result<SignerSecret> {
    if password.is_empty() {
        bail!("encryption password cannot be empty");
    }
    let mut rng = rand::rng();
    let mut salt = [0u8; SALT_LEN];
    rng.fill(&mut salt);
    let mut nonce = [0u8; NONCE_LEN];
    rng.fill(&mut nonce);
    let params = kdf_params(KDF_MEMORY_KIB, KDF_ITERATIONS, KDF_PARALLELISM)?;
    let key = derive(password, &salt, params)?;
    let cipher = Aes256Gcm::new_from_slice(&key[..])
        .map_err(|_| anyhow!("failed to initialize encryption"))?;
    let ciphertext = cipher
        .encrypt(&Nonce::from(nonce), private_key.as_bytes())
        .map_err(|_| anyhow!("failed to encrypt the private key"))?;
    Ok(Envelope::record(&ciphertext, &nonce, &salt))
}

/// Decrypt an envelope made by [`seal`] (or v1's `EncryptedKey`).
pub(crate) fn open(secret: &SignerSecret, password: &str) -> Result<Zeroizing<String>> {
    let envelope = Envelope::read(secret)?;
    let key = derive(password, &envelope.salt, envelope.kdf)?;
    let cipher = Aes256Gcm::new_from_slice(&key[..])
        .map_err(|_| anyhow!("failed to initialize decryption"))?;
    let plaintext = cipher
        .decrypt(&Nonce::from(envelope.nonce), envelope.ciphertext.as_ref())
        .map_err(|_| anyhow!("wrong password or corrupted key"))?;
    Ok(Zeroizing::new(String::from_utf8(plaintext)?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::Secrets;

    /// Records the released binaries wrote (`key add --type encrypted`,
    /// `signer add --backend encrypted`), both with aes-gcm 0.10. They are
    /// literal because sealing them here would only show that this build
    /// reads its own output. Never regenerate them: a failure means people's
    /// stored keys no longer open.
    const RELEASED: &str = r#"
[signers."0.4.0"]
ciphertext = "16aJMyXkL5AeaM6PlHeiY6QQ4JXGIJJlPMRaxT6JUACXuJGE+646NuIArtttkw8wsLxM5SeVoEIPGu9iJM9yKXa4MudFXJj3Ix86CISMbqU="
nonce = "H+XoE5U25uJbL0nf"
salt = "gBGMGERdKYmhleNtT7iFPg=="
version = 1
kdf_memory_kib = 19456
kdf_iterations = 2
kdf_parallelism = 1

[signers."2.3.0"]
ciphertext = "1sKFErYbWZLI2FPoiKs2EIQIiUguLSL6d7LEltPwMYD/ufYW28xH8SYWmwNl3EDCT+Gcad+XJJpm6gMD72VVfnlj/QAhkiuBWc1vRWTzoJ4="
nonce = "Pz0FplYN1qaEP3Be"
salt = "rHSYz6Wms+9qjvXgn7Bj1A=="
version = 1
kdf_memory_kib = 19456
kdf_iterations = 2
kdf_parallelism = 1
"#;

    #[test]
    fn keys_encrypted_by_released_versions_still_open() {
        // Anvil's test key #0.
        let key = "ac0974bec39a17e36ba4a6b4d238ff944bacb478cbed5efcae784d7bf4f2ff80";
        let secrets = Secrets::parse(RELEASED).unwrap();
        for release in ["0.4.0", "2.3.0"] {
            let secret = &secrets.signers[release];
            let opened = open(secret, "hunter2").unwrap();
            assert_eq!(opened.trim_start_matches("0x"), key, "chainz {release}");
            assert!(open(secret, "wrong").is_err(), "chainz {release}");
        }
    }
}
