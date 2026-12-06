//! Challenge-response authentication (`PROTOCOL.md` §2).
//!
//! The password never crosses the wire: only `PBKDF2-HMAC-SHA256(NFC(password), salt, iter, 32)`
//! is kept locally, and each session proves knowledge of it via
//! `HMAC-SHA256(key, "darpan-auth-v1" || nonce)`.

use std::fmt;
use std::ops::RangeInclusive;

use hmac::{Hmac, Mac};
use pbkdf2::pbkdf2_hmac;
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use unicode_normalization::UnicodeNormalization;

use crate::DARPAN_VERSION;

pub const AUTH_LABEL: &[u8] = b"darpan-auth-v1";
pub const KEY_LENGTH: usize = 32;
/// A host asking for fewer iterations would make an overheard proof cheap to brute-force.
pub const ITERATION_RANGE: RangeInclusive<u32> = 100_000..=10_000_000;
pub const MAX_SALT_LEN: usize = 1024;

type HmacSha256 = Hmac<Sha256>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthError {
    BadParameters,
}

impl fmt::Display for AuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadParameters => write!(f, "unsafe or invalid key-derivation parameters"),
        }
    }
}

impl std::error::Error for AuthError {}

/// Sign-in material that may be kept in Credential Manager: PBKDF2 output, never the password.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedKey {
    pub key: Vec<u8>,
    /// Base64 salt, exactly as the host sent it.
    pub salt: String,
    pub iter: u32,
}

impl SavedKey {
    pub fn new(key: Vec<u8>, salt: impl Into<String>, iter: u32) -> Self {
        Self {
            key,
            salt: salt.into(),
            iter,
        }
    }
}

/// Derives the 32-byte session key via PBKDF2-HMAC-SHA256 over the NFC-normalised UTF-8 password.
pub fn derive_key(password: &str, salt: &[u8], iterations: u32) -> Result<[u8; KEY_LENGTH], AuthError> {
    if !ITERATION_RANGE.contains(&iterations) || salt.is_empty() || salt.len() > MAX_SALT_LEN {
        return Err(AuthError::BadParameters);
    }
    let normalized: String = password.nfc().collect();
    let mut key = [0u8; KEY_LENGTH];
    pbkdf2_hmac::<Sha256>(normalized.as_bytes(), salt, iterations, &mut key);
    Ok(key)
}

/// Computes `HMAC-SHA256(key, "darpan-auth-v1" || nonce)`.
pub fn proof(key: &[u8], nonce: &[u8]) -> [u8; KEY_LENGTH] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key length");
    mac.update(AUTH_LABEL);
    mac.update(nonce);
    let result = mac.finalize().into_bytes();
    let mut out = [0u8; KEY_LENGTH];
    out.copy_from_slice(&result);
    out
}

/// `auth.client` value shown in the host's session list.
pub fn client_name(version: &str, os_label: &str) -> String {
    format!("Darpan for Windows {version} on {os_label}")
}

/// Default `auth.client` string using the crate version.
pub fn default_client_name(os_label: &str) -> String {
    client_name(DARPAN_VERSION, os_label)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD as B64;
    use base64::Engine;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn pbkdf2_and_hmac_known_answer_vector() {
        let salt = B64.decode("c2FsdHNhbHRzYWx0c2FsdA==").unwrap();
        let nonce = B64
            .decode("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=")
            .unwrap();
        let key = derive_key("correct horse battery", &salt, 200_000).unwrap();
        assert_eq!(
            hex(&key),
            "a58c2cefe9e01e0464dad113872d0867db9889f547e517fb39ce046b3506a845"
        );
        assert_eq!(
            B64.encode(proof(&key, &nonce)),
            "AG+vUe6kdYyGhR8kh0ntx1CxNRsbCrdjnHuzYug1Sgg="
        );
    }

    #[test]
    fn nfc_normalisation_matches() {
        let salt = B64.decode("c2FsdHNhbHRzYWx0c2FsdA==").unwrap();
        let a = derive_key("caf\u{00e9}", &salt, 100_000).unwrap();
        let b = derive_key("cafe\u{0301}", &salt, 100_000).unwrap();
        assert_eq!(a, b);
    }

    #[test]
    fn rejects_unsafe_kdf_parameters() {
        let salt = b"saltsaltsaltsalt";
        assert_eq!(derive_key("x", salt, 1_000), Err(AuthError::BadParameters));
        assert_eq!(
            derive_key("x", salt, 10_000_001),
            Err(AuthError::BadParameters)
        );
        assert_eq!(derive_key("x", b"", 200_000), Err(AuthError::BadParameters));
        let huge = vec![0u8; 1025];
        assert_eq!(
            derive_key("x", &huge, 200_000),
            Err(AuthError::BadParameters)
        );
        assert!(derive_key("", salt, 100_000).is_ok());
    }

    #[test]
    fn client_name_format() {
        let name = default_client_name("Windows 11");
        assert!(name.starts_with(&format!("Darpan for Windows {DARPAN_VERSION} on Windows 11")));
    }
}
