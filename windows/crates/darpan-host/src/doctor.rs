//! `--doctor` diagnostic report (`#88`, `#94`):
//! Reports DXGI adapters/outputs (distinguishing hardware vs WARP), Media Foundation HW vs SW
//! H.264 encoders, WASAPI loopback endpoint, `darpan-net.exe` presence, and UAC/integrity level.

use crate::audio::probe_wasapi_loopback;
use crate::capture::probe_dxgi_adapters;
use crate::control::find_tailnet_binary;
use crate::encode::probe_mf_encoders;
use crate::{hostname, HOST_VERSION};

/// Runs diagnostics and prints a concise human-readable report.
pub fn run_doctor() {
    println!("Darpan Host {HOST_VERSION} — diagnostics");
    println!("  Host name:     {}", hostname());
    println!("  OS / Arch:     {} / {}", std::env::consts::OS, std::env::consts::ARCH);
    println!("  Integrity:     {}", probe_integrity_level());

    match find_tailnet_binary() {
        Some(p) => println!("  Tailnet bin:   found ({})", p.display()),
        None => println!("  Tailnet bin:   not found beside executable (darpan-net.exe)"),
    }

    println!("  WASAPI audio:  {}", probe_wasapi_loopback());

    let (hw_enc, sw_enc) = probe_mf_encoders();
    println!(
        "  MF H.264 HW:   {}",
        if hw_enc.is_empty() {
            "none".to_string()
        } else {
            hw_enc.join(", ")
        }
    );
    println!(
        "  MF H.264 SW:   {}",
        if sw_enc.is_empty() {
            "none (Server-Media-Foundation may be absent on Windows Server)".to_string()
        } else {
            sw_enc.join(", ")
        }
    );

    println!("  DXGI adapters:");
    for line in probe_dxgi_adapters() {
        println!("    - {line}");
    }
}

fn probe_integrity_level() -> String {
    #[cfg(windows)]
    {
        use windows::Win32::Foundation::{CloseHandle, HANDLE};
        use windows::Win32::Security::{
            GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation, TokenIntegrityLevel,
            TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

        unsafe {
            let mut token = HANDLE::default();
            if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
                return "unknown (OpenProcessToken failed)".to_string();
            }
            let mut needed = 0u32;
            let _ = GetTokenInformation(token, TokenIntegrityLevel, None, 0, &mut needed);
            if needed == 0 {
                let _ = CloseHandle(token);
                return "unknown".to_string();
            }
            let mut buf = vec![0u8; needed as usize];
            let ok = GetTokenInformation(
                token,
                TokenIntegrityLevel,
                Some(buf.as_mut_ptr() as *mut core::ffi::c_void),
                needed,
                &mut needed,
            )
            .is_ok();
            let _ = CloseHandle(token);
            if !ok {
                return "unknown".to_string();
            }
            let tml = &*(buf.as_ptr() as *const TOKEN_MANDATORY_LABEL);
            let sid = tml.Label.Sid;
            let count_ptr = GetSidSubAuthorityCount(sid);
            if count_ptr.is_null() || *count_ptr == 0 {
                return "unknown".to_string();
            }
            let rid = *GetSidSubAuthority(sid, (*count_ptr as u32) - 1);
            let label = match rid {
                0x0000..=0x1FFF => "Low",
                0x2000..=0x2FFF => "Medium (standard per-user; cannot inject into elevated UAC windows)",
                0x3000..=0x3FFF => "High (elevated)",
                _ => "System",
            };
            format!("{label} (RID 0x{rid:04X})")
        }
    }
    #[cfg(not(windows))]
    {
        "POSIX user (non-Windows)".to_string()
    }
}
