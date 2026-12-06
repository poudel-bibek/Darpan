//! Ed25519-signed Windows update manifest (`darpan-win.json` + `darpan-win.json.sig`),
//! SHA-256 package verification, and update scheduling.
//!
//! Mirrors `mac/Sources/DarpanCore/Update.swift`: the Ed25519 signature over the exact raw
//! manifest bytes is verified BEFORE any JSON is parsed.

use std::fmt;
use std::fs::File;
use std::io::{self, Read};
use std::path::Path;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use serde_json::Value;
use sha2::{Digest, Sha256};
use url::Url;

/// Verified update manifest for Darpan on Windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateManifest {
    pub version: String,
    pub build: u64,
    pub url: String,
    /// Lowercase 64-char SHA-256 hex digest of the installer/package.
    pub sha256: String,
    pub min_windows: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateProblem {
    Signature,
    Format,
    NotNewer,
    Url,
    OsVersion,
}

impl fmt::Display for UpdateProblem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Signature => write!(f, "invalid update manifest signature"),
            Self::Format => write!(f, "malformed update manifest"),
            Self::NotNewer => write!(f, "manifest is not newer than current build"),
            Self::Url => write!(f, "update URL failed repository/asset validation"),
            Self::OsVersion => write!(f, "update requires a newer Windows version"),
        }
    }
}

impl std::error::Error for UpdateProblem {}

/// Windows OS version triple (e.g. `(10, 0, 19041)` for Windows 10 2004, `(10, 0, 22000)` for Win 11).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct WindowsVersion {
    pub major: u32,
    pub minor: u32,
    pub build: u32,
}

impl WindowsVersion {
    pub const fn new(major: u32, minor: u32, build: u32) -> Self {
        Self {
            major,
            minor,
            build,
        }
    }
}

impl UpdateManifest {
    /// Allowed Windows release asset filenames under `https://github.com/<repo>/releases/download/.../`.
    pub const ALLOWED_ASSETS: &'static [&'static str] = &[
        "Darpan-Setup-x64.exe",
        "Darpan-Setup-arm64.exe",
        "Darpan-Setup.exe",
        "Darpan-win-x64.zip",
        "Darpan-win-arm64.zip",
    ];

    /// Verifies `signature` (base64 text) against `json` using raw 32-byte Ed25519 `public_key`
    /// BEFORE parsing JSON, then validates schema, GitHub release URL, monotonicity (no rollback),
    /// and minimum Windows version.
    ///
    /// If `expected_asset` is `Some(name)`, the URL's final path segment must equal `name` exactly;
    /// otherwise it must be in [`Self::ALLOWED_ASSETS`].
    #[allow(clippy::too_many_arguments)]
    pub fn verify(
        json: &[u8],
        signature: &[u8],
        public_key: &[u8],
        repo: &str,
        expected_asset: Option<&str>,
        current_version: &str,
        current_build: u64,
        windows_version: WindowsVersion,
    ) -> Result<Self, UpdateProblem> {
        // 1. Verify Ed25519 signature BEFORE parsing JSON.
        let sig_text = std::str::from_utf8(signature).map_err(|_| UpdateProblem::Signature)?;
        let sig_bytes = B64
            .decode(sig_text.trim())
            .map_err(|_| UpdateProblem::Signature)?;
        let sig_arr: [u8; 64] = sig_bytes
            .try_into()
            .map_err(|_| UpdateProblem::Signature)?;
        let key_arr: [u8; 32] = public_key
            .try_into()
            .map_err(|_| UpdateProblem::Signature)?;
        let vk = VerifyingKey::from_bytes(&key_arr).map_err(|_| UpdateProblem::Signature)?;
        let sig = Signature::from_bytes(&sig_arr);
        vk.verify(json, &sig).map_err(|_| UpdateProblem::Signature)?;

        // 2. Parse manifest fields.
        let val: Value = serde_json::from_slice(json).map_err(|_| UpdateProblem::Format)?;
        let obj = val.as_object().ok_or(UpdateProblem::Format)?;

        let version = obj
            .get("version")
            .and_then(Value::as_str)
            .ok_or(UpdateProblem::Format)?;
        let v_parts = parse_version_parts(version).ok_or(UpdateProblem::Format)?;
        if v_parts.len() != 3 {
            return Err(UpdateProblem::Format);
        }

        let build = match obj.get("build") {
            Some(Value::String(s)) => s.parse::<u64>().map_err(|_| UpdateProblem::Format)?,
            Some(Value::Number(n)) => n.as_u64().ok_or(UpdateProblem::Format)?,
            _ => return Err(UpdateProblem::Format),
        };

        let url_str = obj
            .get("url")
            .and_then(Value::as_str)
            .ok_or(UpdateProblem::Format)?;
        let parsed_url = Url::parse(url_str).map_err(|_| UpdateProblem::Format)?;

        let sha = obj
            .get("sha256")
            .and_then(Value::as_str)
            .ok_or(UpdateProblem::Format)?;
        if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(UpdateProblem::Format);
        }

        let min_windows = obj
            .get("min_windows")
            .and_then(Value::as_str)
            .ok_or(UpdateProblem::Format)?;
        let min_parts = parse_version_parts(min_windows).ok_or(UpdateProblem::Format)?;

        // 3. Validate download URL against pinned GitHub repository and asset filename.
        let path_lower = parsed_url.path().to_ascii_lowercase();
        let expected_prefix = format!("/{}/releases/download/", repo.to_ascii_lowercase());
        let asset = parsed_url
            .path_segments()
            .and_then(|mut s| s.next_back())
            .unwrap_or("");
        let asset_ok = match expected_asset {
            Some(want) => asset == want,
            None => Self::ALLOWED_ASSETS.contains(&asset),
        };
        if parsed_url.scheme() != "https"
            || parsed_url.host_str() != Some("github.com")
            || parsed_url.port().is_some()
            || !parsed_url.username().is_empty()
            || parsed_url.password().is_some()
            || parsed_url.query().is_some()
            || parsed_url.fragment().is_some()
            || !path_lower.starts_with(&expected_prefix)
            || !asset_ok
        {
            return Err(UpdateProblem::Url);
        }

        // 4. Monotonic version/build check (no rollback).
        let current_parts = parse_version_parts(current_version).unwrap_or_else(|| vec![0, 0, 0]);
        let cur3 = [
            *current_parts.first().unwrap_or(&0),
            *current_parts.get(1).unwrap_or(&0),
            *current_parts.get(2).unwrap_or(&0),
        ];
        let new3 = [v_parts[0], v_parts[1], v_parts[2]];
        if new3 < cur3 || (new3 == cur3 && build <= current_build) {
            return Err(UpdateProblem::NotNewer);
        }

        // 5. Minimum Windows OS version check.
        let required_os = WindowsVersion::new(
            *min_parts.first().unwrap_or(&0),
            *min_parts.get(1).unwrap_or(&0),
            *min_parts.get(2).unwrap_or(&0),
        );
        if windows_version < required_os {
            return Err(UpdateProblem::OsVersion);
        }

        Ok(Self {
            version: version.to_string(),
            build,
            url: url_str.to_string(),
            sha256: sha.to_ascii_lowercase(),
            min_windows: min_windows.to_string(),
        })
    }

    /// Computes lowercase hex SHA-256 of a file, streaming in 1 MiB chunks.
    pub fn sha256_file(path: &Path) -> io::Result<String> {
        let mut f = File::open(path)?;
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; 1 << 20];
        loop {
            let n = f.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
        }
        let digest = hasher.finalize();
        Ok(digest.iter().map(|b| format!("{b:02x}")).collect())
    }

    /// Constant-time-style lowercase hex comparison verifying a downloaded file matches `self.sha256`.
    pub fn verify_file_sha256(&self, path: &Path) -> io::Result<bool> {
        let actual = Self::sha256_file(path)?;
        Ok(actual.eq_ignore_ascii_case(&self.sha256))
    }
}

fn parse_version_parts(s: &str) -> Option<Vec<u32>> {
    let parts: Vec<&str> = s.split('.').collect();
    if parts.is_empty() || parts.len() > 3 {
        return None;
    }
    let mut out = Vec::with_capacity(parts.len());
    for p in parts {
        out.push(p.parse::<u32>().ok()?);
    }
    Some(out)
}

/// Background update check schedule (matches `UpdateSchedule` in `Update.swift`).
pub struct UpdateSchedule;

impl UpdateSchedule {
    pub const INTERVAL_SECS: f64 = 24.0 * 3600.0;
    pub const RETRY_SECS: f64 = 3600.0;

    pub fn delay(last_answer: f64, failed_since: bool, now: f64) -> f64 {
        if failed_since {
            Self::RETRY_SECS
        } else {
            (last_answer + Self::INTERVAL_SECS - now).max(0.0)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    #[test]
    fn update_schedule_matches_mac_vectors() {
        let now = 1_800_000_000.0;
        assert_eq!(UpdateSchedule::delay(0.0, false, now), 0.0);
        assert_eq!(
            UpdateSchedule::delay(now - 2.0 * 3600.0, false, now),
            22.0 * 3600.0
        );
        assert_eq!(UpdateSchedule::delay(now - 30.0 * 3600.0, false, now), 0.0);
        assert_eq!(
            UpdateSchedule::delay(now - 2.0 * 3600.0, true, now),
            3600.0
        );
        assert_eq!(
            UpdateSchedule::delay(now - 30.0 * 3600.0, true, now),
            3600.0
        );
    }

    #[test]
    fn update_manifest_ed25519_and_policy_checks() {
        let key = SigningKey::from_bytes(&[7u8; 32]);
        let other_key = SigningKey::from_bytes(&[9u8; 32]);
        let pub_bytes = key.verifying_key().to_bytes();
        let repo = "someone/Darpan";
        let sha = "ab".repeat(32);
        let win10 = WindowsVersion::new(10, 0, 19045);

        let make = |version: &str, build: &str, url: Option<&str>, min_win: &str| -> Vec<u8> {
            let default_url = format!(
                "https://github.com/{repo}/releases/download/v{version}/Darpan-Setup-x64.exe"
            );
            let u = url.unwrap_or(&default_url);
            format!(
                r#"{{"version":"{version}","build":"{build}","url":"{u}","sha256":"{sha}","min_windows":"{min_win}"}}"#
            )
            .into_bytes()
        };
        let sign = |data: &[u8], k: &SigningKey| -> Vec<u8> {
            B64.encode(k.sign(data).to_bytes()).into_bytes()
        };
        let run = |json: &[u8], sig: Option<&[u8]>| {
            let owned;
            let s = match sig {
                Some(x) => x,
                None => {
                    owned = sign(json, &key);
                    &owned
                }
            };
            UpdateManifest::verify(
                json,
                s,
                &pub_bytes,
                repo,
                Some("Darpan-Setup-x64.exe"),
                "1.5.0",
                3,
                win10,
            )
        };

        let m = make("1.6.0", "4", None, "10.0.19041");
        let ok = run(&m, None).unwrap();
        assert_eq!(ok.version, "1.6.0");
        assert_eq!(ok.build, 4);
        assert_eq!(ok.sha256, sha);

        // Signature checks (verified before JSON parse).
        let wrong_sig = sign(&m, &other_key);
        assert_eq!(run(&m, Some(&wrong_sig)), Err(UpdateProblem::Signature));
        let mut tampered = m.clone();
        tampered[12] ^= 1;
        let good_sig = sign(&m, &key);
        assert_eq!(
            run(&tampered, Some(&good_sig)),
            Err(UpdateProblem::Signature)
        );
        assert_eq!(run(&m, Some(b"not base64")), Err(UpdateProblem::Signature));
        // Invalid JSON with bad signature must fail with Signature, NOT Format.
        assert_eq!(
            run(b"not json at all", Some(&good_sig)),
            Err(UpdateProblem::Signature)
        );

        // Version monotonicity / no rollback.
        assert_eq!(
            run(&make("1.5.0", "3", None, "10.0.19041"), None),
            Err(UpdateProblem::NotNewer)
        );
        assert_eq!(
            run(&make("1.4.9", "9", None, "10.0.19041"), None),
            Err(UpdateProblem::NotNewer)
        );
        assert_eq!(
            run(&make("1.5.0", "4", None, "10.0.19041"), None)
                .unwrap()
                .build,
            4
        );
        assert_eq!(
            run(&make("1.10.0", "1", None, "10.0.19041"), None)
                .unwrap()
                .version,
            "1.10.0"
        );

        // URL restrictions.
        assert_eq!(
            run(
                &make(
                    "1.6.0",
                    "4",
                    Some("http://github.com/someone/Darpan/releases/download/v1.6.0/Darpan-Setup-x64.exe"),
                    "10.0.19041"
                ),
                None
            ),
            Err(UpdateProblem::Url)
        );
        assert_eq!(
            run(
                &make(
                    "1.6.0",
                    "4",
                    Some("https://example.com/someone/Darpan/releases/download/v1.6.0/Darpan-Setup-x64.exe"),
                    "10.0.19041"
                ),
                None
            ),
            Err(UpdateProblem::Url)
        );
        assert_eq!(
            run(
                &make(
                    "1.6.0",
                    "4",
                    Some("https://github.com/other/Darpan/releases/download/v1.6.0/Darpan-Setup-x64.exe"),
                    "10.0.19041"
                ),
                None
            ),
            Err(UpdateProblem::Url)
        );
        assert_eq!(
            run(
                &make(
                    "1.6.0",
                    "4",
                    Some("https://github.com/someone/Darpan/releases/download/v1.6.0/Other.exe"),
                    "10.0.19041"
                ),
                None
            ),
            Err(UpdateProblem::Url)
        );
        assert_eq!(
            run(
                &make(
                    "1.6.0",
                    "4",
                    Some("https://github.com:8443/someone/Darpan/releases/download/v1.6.0/Darpan-Setup-x64.exe"),
                    "10.0.19041"
                ),
                None
            ),
            Err(UpdateProblem::Url)
        );
        let cred_url = format!(
            "https://user:pw@{}/someone/Darpan/releases/download/v1.6.0/Darpan-Setup-x64.exe",
            "github.com"
        );
        assert_eq!(
            run(&make("1.6.0", "4", Some(&cred_url), "10.0.19041"), None),
            Err(UpdateProblem::Url)
        );
        // Repo compared case-insensitively.
        assert_eq!(
            run(
                &make(
                    "1.6.0",
                    "4",
                    Some("https://github.com/SOMEONE/DARPAN/releases/download/v1.6.0/Darpan-Setup-x64.exe"),
                    "10.0.19041"
                ),
                None
            )
            .unwrap()
            .build,
            4
        );

        // OS version & format errors.
        assert_eq!(
            run(&make("1.6.0", "4", None, "10.0.22000"), None),
            Err(UpdateProblem::OsVersion)
        );
        assert_eq!(
            run(&make("1.6", "4", None, "10.0.19041"), None),
            Err(UpdateProblem::Format)
        );
        assert_eq!(run(b"[]", None), Err(UpdateProblem::Format));

        // File SHA-256 verification.
        let f = std::env::temp_dir().join(format!("darpan-sha-{}.tmp", std::process::id()));
        std::fs::write(&f, b"abc").unwrap();
        assert_eq!(
            UpdateManifest::sha256_file(&f).unwrap(),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        let _ = std::fs::remove_file(&f);
    }
}
