//! Secrets at rest and the small primitives sign-in and webhooks need.
//!
//! Host tokens, webhook secrets and the model key are sealed with
//! AES-256-GCM under `CONSOLE_SECRET_KEY`, so a copy of the database alone
//! does not give access to the git hosts or the model.

use aes_gcm::aead::rand_core::RngCore;
use aes_gcm::aead::{Aead, AeadCore, KeyInit, OsRng};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

const NONCE_LEN: usize = 12;

#[derive(Clone)]
pub struct Vault {
    cipher: Aes256Gcm,
}

impl Vault {
    pub fn new(key: &[u8; 32]) -> Self {
        Self {
            cipher: Aes256Gcm::new_from_slice(key).expect("a 32-byte key fits AES-256"),
        }
    }

    /// Encrypt a secret; the result is `base64(nonce || ciphertext)`.
    pub fn seal(&self, secret: &str) -> String {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let mut sealed = nonce.to_vec();
        sealed.extend(
            self.cipher
                .encrypt(&nonce, secret.as_bytes())
                .expect("AES-GCM encrypts any input of this size"),
        );
        STANDARD.encode(sealed)
    }

    /// Decrypt a sealed secret. An empty input is "no secret stored".
    pub fn open(&self, sealed: &str) -> Result<String, String> {
        if sealed.is_empty() {
            return Ok(String::new());
        }
        let wrong_key = "a stored secret cannot be decrypted; CONSOLE_SECRET_KEY differs from the key it was saved with";
        let bytes = STANDARD.decode(sealed).map_err(|_| wrong_key.to_string())?;
        if bytes.len() <= NONCE_LEN {
            return Err(wrong_key.into());
        }
        let (nonce, ciphertext) = bytes.split_at(NONCE_LEN);
        let plain = self
            .cipher
            .decrypt(Nonce::from_slice(nonce), ciphertext)
            .map_err(|_| wrong_key.to_string())?;
        String::from_utf8(plain).map_err(|_| wrong_key.into())
    }
}

/// A URL-safe random token from the generator of the operating system.
pub fn random_token(bytes: usize) -> String {
    let mut buffer = vec![0u8; bytes];
    OsRng.fill_bytes(&mut buffer);
    URL_SAFE_NO_PAD.encode(buffer)
}

pub fn sha256_hex(input: &[u8]) -> String {
    hex(&Sha256::digest(input))
}

/// The PKCE S256 challenge for a code verifier.
pub fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

pub fn hmac_sha256_hex(secret: &[u8], body: &[u8]) -> String {
    let mut mac =
        <Hmac<Sha256> as Mac>::new_from_slice(secret).expect("HMAC accepts any key length");
    mac.update(body);
    hex(&mac.finalize().into_bytes())
}

/// Byte-wise constant-time equality.
pub fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0u8, |diff, (a, b)| diff | (a ^ b))
        == 0
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sealed_secret_opens_only_with_its_key() {
        let vault = Vault::new(&[7u8; 32]);
        let sealed = vault.seal("glpat-secret");
        assert!(!sealed.contains("glpat"));
        assert_eq!(vault.open(&sealed).unwrap(), "glpat-secret");
        // Two seals of one secret differ: the nonce is fresh every time.
        assert_ne!(sealed, vault.seal("glpat-secret"));
        assert!(Vault::new(&[8u8; 32]).open(&sealed).is_err());
        assert_eq!(vault.open("").unwrap(), "");
    }

    #[test]
    fn pkce_challenge_matches_the_rfc_example() {
        // RFC 7636, appendix B.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn comparison_and_tokens() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert_ne!(random_token(32), random_token(32));
        assert_eq!(random_token(32).len(), 43);
    }
}
