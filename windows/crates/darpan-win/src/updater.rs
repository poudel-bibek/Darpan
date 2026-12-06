//! Signed self-update checker and Inno Setup silent installer launcher.
//! Uses `darpan_core::update::UpdateManifest::verify` (Ed25519 signature before JSON parse +
//! monotonic version/build check + SHA-256 verification).

use std::os::windows::process::CommandExt;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use darpan_core::update::{UpdateManifest, UpdateProblem, UpdateSchedule};

use crate::net::HttpClient;
use crate::settings::{windows_os_version, Settings};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub fn configured_repo() -> Option<&'static str> {
    option_env!("DARPAN_REPO").filter(|s| !s.is_empty())
}

pub fn current_version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

pub fn current_build() -> u64 {
    option_env!("DARPAN_BUILD")
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(1)
}

pub fn expected_installer_asset() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "Darpan-Setup-arm64.exe"
    } else {
        "Darpan-Setup.exe"
    }
}

fn release_pubkey() -> Option<[u8; 32]> {
    let b64 = option_env!("DARPAN_UPDATE_PUBKEY")?;
    let bytes = B64.decode(b64.trim()).ok()?;
    bytes.try_into().ok()
}

pub fn should_auto_check(settings: &Settings) -> bool {
    let now = now_unix_secs();
    UpdateSchedule::delay(settings.last_update_check_secs, settings.last_update_failed, now) <= 0.0
}

pub fn now_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Debug, Clone)]
pub enum UpdateCheckResult {
    UpToDate,
    Available(UpdateManifest),
    Failed,
}

pub async fn check_for_update(client: &HttpClient) -> UpdateCheckResult {
    let (Some(repo), Some(pubkey)) = (configured_repo(), release_pubkey()) else {
        // Unsigned development build without baked repository or release public key.
        return UpdateCheckResult::UpToDate;
    };

    let json_url = format!("https://github.com/{repo}/releases/latest/download/darpan-win.json");
    let sig_url = format!("{json_url}.sig");

    let json_resp = match client
        .get_bytes(&json_url, None, None, Duration::from_secs(10))
        .await
    {
        Ok(r) if r.status == 200 => r.body,
        _ => return UpdateCheckResult::Failed,
    };
    let sig_resp = match client
        .get_bytes(&sig_url, None, None, Duration::from_secs(10))
        .await
    {
        Ok(r) if r.status == 200 => r.body,
        _ => return UpdateCheckResult::Failed,
    };

    match UpdateManifest::verify(
        &json_resp,
        &sig_resp,
        &pubkey,
        repo,
        Some(expected_installer_asset()),
        current_version(),
        current_build(),
        windows_os_version(),
    ) {
        Ok(manifest) => UpdateCheckResult::Available(manifest),
        Err(UpdateProblem::NotNewer) => UpdateCheckResult::UpToDate,
        Err(_) => UpdateCheckResult::Failed,
    }
}

/// Downloads the verified installer to `%TEMP%`, verifies its SHA-256 digest, and launches
/// Inno Setup silently with `/VERYSILENT /CLOSEAPPLICATIONS /RESTARTAPPLICATIONS`.
pub async fn download_and_install(
    client: &HttpClient,
    manifest: &UpdateManifest,
) -> Result<(), String> {
    let dest = std::env::temp_dir().join(format!(
        "Darpan-Setup-{}-{}.exe",
        manifest.version,
        std::process::id()
    ));
    let (res, _) = client
        .download_to_file(&manifest.url, None, None, None, &dest, None, |_, _| {})
        .await;
    res.map_err(|e| e.message())?;

    let sha_ok = manifest
        .verify_file_sha256(&dest)
        .map_err(|e| format!("SHA-256 check failed: {e}"))?;
    if !sha_ok {
        let _ = std::fs::remove_file(&dest);
        return Err("downloaded installer failed SHA-256 verification".to_string());
    }

    Command::new(&dest)
        .args([
            "/VERYSILENT",
            "/SUPPRESSMSGBOXES",
            "/CLOSEAPPLICATIONS",
            "/RESTARTAPPLICATIONS",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(|e| format!("launch installer: {e}"))?;
    Ok(())
}
