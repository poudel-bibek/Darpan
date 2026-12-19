//! Optional privileged Windows Service (`LocalSystem`) mode for full Administrator window,
//! UAC Secure Desktop (`Winlogon`), and Windows lock/sign-in screen remote control, plus
//! Win32 desktop-switching, UIPI elevation detection, display wake, and 1 ms timer pacing.
//!
//! Security model:
//! - Service binaries are installed into `%ProgramFiles%\Darpan\service\` (admin/SYSTEM write-only),
//!   never executed as `SYSTEM` from a user-writable `%LOCALAPPDATA%` directory.
//! - Service state lives in `%ProgramData%\Darpan` with a protected DACL granting access only to
//!   `SYSTEM` and `Administrators` (`D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)`).
//! - Session 0 supervisor (`--service`) duplicates its `LocalSystem` token into the active console
//!   session with `TokenUIAccess = 1` to run `--service-worker` at 0% idle CPU.
//! - Browser URLs (`Sign in with Tailscale`) are never opened as `SYSTEM`; they are launched under
//!   the active console user's non-elevated token via `WTSQueryUserToken`.

use std::fs;
use std::path::{Path, PathBuf};

pub const SERVICE_NAME: &str = "DarpanHost";
pub const SERVICE_DISPLAY_NAME: &str = "Darpan Host";
pub const SERVICE_DESCRIPTION: &str =
    "Shares this Windows PC privately over Tailscale with full Administrator, UAC, and lock screen access.";

/// Trusted read-only-for-users directory holding `LocalSystem` service binaries.
pub fn service_install_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(v) = std::env::var("ProgramFiles") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("Darpan").join("service");
            }
        }
        PathBuf::from(r"C:\Program Files\Darpan\service")
    }
    #[cfg(not(windows))]
    {
        std::env::temp_dir().join("darpan-service-bin")
    }
}

/// Protected state directory (`%ProgramData%\Darpan`) used when running as Windows Service.
pub fn service_data_dir() -> PathBuf {
    #[cfg(windows)]
    {
        if let Ok(v) = std::env::var("ProgramData") {
            let trimmed = v.trim();
            if !trimmed.is_empty() {
                return PathBuf::from(trimmed).join("Darpan");
            }
        }
        PathBuf::from(r"C:\ProgramData\Darpan")
    }
    #[cfg(not(windows))]
    {
        std::env::temp_dir().join("darpan-service-data")
    }
}

/// Formats a strictly quoted SCM `lpBinaryPathName` for `DarpanHost`.
pub fn build_service_bin_path(exe_path: &Path) -> String {
    let raw = exe_path.to_string_lossy().replace('"', "");
    format!("\"{raw}\" --service")
}

/// Allowlist of filenames migrated from per-user `%LOCALAPPDATA%\Darpan` into `%ProgramData%\Darpan`
/// during `--install-service` (preserves password + Tailscale node identity without copying ephemeral
/// locks or runtime files).
pub fn is_safe_migration_tailnet_file(name: &str) -> bool {
    if name.is_empty() || name == "." || name == ".." || name == "runtime.json" {
        return false;
    }
    if name.ends_with(".lock") || name.ends_with(".tmp") {
        return false;
    }
    !name.contains('/') && !name.contains('\\') && !name.contains('\0')
}

/// Safely migrates `host-auth.json` and non-symlink regular files inside `tailnet/` from `src`
/// into `dst` if `dst/host-auth.json` does not already exist. Never follows symlinks.
pub fn migrate_user_state_if_needed(src: &Path, dst: &Path) -> Result<bool, String> {
    if src == dst || !src.is_dir() {
        return Ok(false);
    }
    fs::create_dir_all(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    let dst_auth = dst.join("host-auth.json");
    if dst_auth.exists() {
        return Ok(false);
    }
    let mut copied_any = false;
    let src_auth = src.join("host-auth.json");
    if let Ok(meta) = fs::symlink_metadata(&src_auth) {
        if meta.file_type().is_file() {
            fs::copy(&src_auth, &dst_auth)
                .map_err(|e| format!("copy host-auth.json: {e}"))?;
            copied_any = true;
        }
    }
    let src_tn = src.join("tailnet");
    let dst_tn = dst.join("tailnet");
    if let Ok(meta) = fs::symlink_metadata(&src_tn) {
        if meta.file_type().is_dir() && !dst_tn.join("tailscaled.state").exists() {
            fs::create_dir_all(&dst_tn)
                .map_err(|e| format!("create {}: {e}", dst_tn.display()))?;
            if let Ok(entries) = fs::read_dir(&src_tn) {
                for ent in entries.flatten() {
                    let fname = ent.file_name();
                    let name = fname.to_string_lossy();
                    if !is_safe_migration_tailnet_file(&name) {
                        continue;
                    }
                    let path = ent.path();
                    if let Ok(m) = fs::symlink_metadata(&path) {
                        if m.file_type().is_file() {
                            let target = dst_tn.join(&*name);
                            if !target.exists() {
                                let _ = fs::copy(&path, &target);
                                copied_any = true;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(copied_any)
}

/// RAII guard enabling 1 ms Windows timer resolution while actively streaming so 60 fps pacing
/// is not quantized to 15.6 ms system clock ticks; restores default timer resolution on drop.
pub struct TimerResolutionGuard {
    #[cfg(windows)]
    active: bool,
}

impl TimerResolutionGuard {
    pub fn acquire() -> Self {
        #[cfg(windows)]
        {
            use windows::Win32::Media::{timeBeginPeriod, TIMERR_NOERROR};
            let ok = unsafe { timeBeginPeriod(1) == TIMERR_NOERROR };
            Self { active: ok }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for TimerResolutionGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.active {
            use windows::Win32::Media::timeEndPeriod;
            unsafe {
                let _ = timeEndPeriod(1);
            }
        }
    }
}

/// Keeps the Windows display awake (and wakes a powered-off monitor) while a viewer is actively
/// streaming; clears the execution-state override on drop so idle hosts sleep/dim normally.
pub struct DisplayWakeGuard {
    #[cfg(windows)]
    active: bool,
}

impl DisplayWakeGuard {
    pub fn acquire() -> Self {
        #[cfg(windows)]
        {
            use windows::Win32::System::Power::{
                SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
            };
            unsafe {
                let _ = SetThreadExecutionState(
                    ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED,
                );
            }
            Self { active: true }
        }
        #[cfg(not(windows))]
        {
            Self {}
        }
    }
}

impl Drop for DisplayWakeGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.active {
            use windows::Win32::System::Power::{SetThreadExecutionState, ES_CONTINUOUS};
            unsafe {
                let _ = SetThreadExecutionState(ES_CONTINUOUS);
            }
        }
    }
}

/// One-shot display wake pulse (e.g. on viewer connect or incoming input).
pub fn pulse_display_wake() {
    #[cfg(windows)]
    {
        use windows::Win32::System::Power::{
            SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
        };
        unsafe {
            let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
        }
    }
}

#[cfg(not(windows))]
pub fn is_running_as_system() -> bool {
    false
}

#[cfg(not(windows))]
pub fn is_service_installed() -> bool {
    false
}

#[cfg(not(windows))]
pub fn is_service_running() -> bool {
    false
}

#[cfg(not(windows))]
pub fn is_foreground_window_elevated() -> bool {
    false
}

#[cfg(not(windows))]
pub fn sync_thread_to_input_desktop() -> bool {
    false
}

#[cfg(not(windows))]
pub fn active_console_user_home() -> Option<PathBuf> {
    None
}

#[cfg(not(windows))]
pub fn open_url_as_console_user(_url: &str) -> bool {
    false
}

#[cfg(not(windows))]
pub fn send_sas_if_system() -> bool {
    false
}

#[cfg(not(windows))]
pub fn request_elevated_service_install(_migrate_from: &Path) -> Result<(), String> {
    Err("Windows Service mode is only supported on Windows".into())
}

#[cfg(not(windows))]
pub fn request_elevated_service_uninstall() -> Result<(), String> {
    Err("Windows Service mode is only supported on Windows".into())
}

#[cfg(not(windows))]
pub fn install_service(_migrate_from: Option<&Path>) -> Result<(), String> {
    Err("Windows Service mode is only supported on Windows".into())
}

#[cfg(not(windows))]
pub fn uninstall_service() -> Result<(), String> {
    Err("Windows Service mode is only supported on Windows".into())
}

#[cfg(not(windows))]
pub fn signal_service_stop() -> Result<(), String> {
    Ok(())
}

#[cfg(not(windows))]
pub fn stop_service_if_running() -> Result<(), String> {
    Ok(())
}

#[cfg(not(windows))]
pub fn run_service_dispatcher() -> Result<(), String> {
    Err("Windows Service mode is only supported on Windows".into())
}

#[cfg(windows)]
mod win_impl {
    use super::*;
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use windows::core::{w, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, ERROR_SERVICE_ALREADY_RUNNING,
        ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS, HANDLE, HLOCAL, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SetNamedSecurityInfoW,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        CheckTokenMembership, CreateWellKnownSid, DuplicateTokenEx, GetSecurityDescriptorDacl,
        GetTokenInformation, SecurityImpersonation, SetTokenInformation, TokenElevation,
        TokenPrimary, TokenSessionId, TokenUIAccess, WinBuiltinAdministratorsSid,
        WinLocalSystemSid, ACL, DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, TOKEN_ALL_ACCESS, TOKEN_ELEVATION, TOKEN_QUERY,
    };
    use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
    use windows::Win32::System::RemoteDesktop::{
        WTSGetActiveConsoleSessionId, WTSQueryUserToken,
    };
    use windows::Win32::System::Services::{
        ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
        CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx,
        RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
        StartServiceW, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_ALL_ACCESS,
        SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_ACCEPT_SESSIONCHANGE,
        SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_AUTO_START,
        SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_INTERROGATE,
        SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
        SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW,
        SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
        SERVICE_STATUS_HANDLE, SERVICE_STATUS_PROCESS, SERVICE_STOPPED, SERVICE_STOP_PENDING,
        SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS, SERVICE_ALL_ACCESS, SERVICE_STOP,
    };
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop,
        SetThreadDesktop, DESKTOP_ACCESS_FLAGS, HDESK, UOI_NAME,
    };
    use windows::Win32::System::Threading::{
        CreateEventW, CreateProcessAsUserW, GetCurrentProcess, GetCurrentThreadId, OpenProcess,
        OpenProcessToken, ResetEvent, SetEvent, TerminateProcess, WaitForMultipleObjects,
        WaitForSingleObject, CREATE_NO_WINDOW, NORMAL_PRIORITY_CLASS,
        PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
    };
    use windows::Win32::UI::Shell::{
        FOLDERID_Profile, SHGetKnownFolderPath, ShellExecuteW, KF_FLAG_DEFAULT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, SW_HIDE,
    };

    const NO_CONSOLE_SESSION: u32 = 0xFFFF_FFFF;

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn check_well_known_sid(sid_type: windows::Win32::Security::WELL_KNOWN_SID_TYPE) -> bool {
        unsafe {
            let mut sid_buf = [0u8; 68];
            let mut sid_len = sid_buf.len() as u32;
            let psid = PSID(sid_buf.as_mut_ptr() as *mut c_void);
            if CreateWellKnownSid(sid_type, None, Some(psid), &mut sid_len).is_err() {
                return false;
            }
            let mut is_member = windows::core::BOOL(0);
            if CheckTokenMembership(None, psid, &mut is_member).is_err() {
                return false;
            }
            is_member.as_bool()
        }
    }

    pub fn is_running_as_system() -> bool {
        static CACHED: OnceLock<bool> = OnceLock::new();
        *CACHED.get_or_init(|| check_well_known_sid(WinLocalSystemSid))
    }

    pub fn is_running_as_admin() -> bool {
        is_running_as_system() || check_well_known_sid(WinBuiltinAdministratorsSid)
    }

    fn query_service_state() -> Option<u32> {
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT).ok()?;
            let svc_name = to_wide(SERVICE_NAME);
            let svc = OpenServiceW(scm, PCWSTR(svc_name.as_ptr()), SERVICE_QUERY_STATUS);
            let state = match svc {
                Ok(h) => {
                    let mut ssp = SERVICE_STATUS_PROCESS::default();
                    let mut needed = 0u32;
                    let slice = std::slice::from_raw_parts_mut(
                        (&mut ssp as *mut SERVICE_STATUS_PROCESS) as *mut u8,
                        std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
                    );
                    let ok = QueryServiceStatusEx(
                        h,
                        SC_STATUS_PROCESS_INFO,
                        Some(slice),
                        &mut needed,
                    )
                    .is_ok();
                    let _ = CloseServiceHandle(h);
                    if ok {
                        Some(ssp.dwCurrentState.0)
                    } else {
                        Some(0)
                    }
                }
                Err(_) => None,
            };
            let _ = CloseServiceHandle(scm);
            state
        }
    }

    pub fn is_service_installed() -> bool {
        query_service_state().is_some()
    }

    pub fn is_service_running() -> bool {
        query_service_state() == Some(SERVICE_RUNNING.0)
    }

    /// Detects whether the current foreground window belongs to an elevated (or higher-integrity
    /// protected) process, which triggers Windows UIPI input blocking for per-user hosts.
    pub fn is_foreground_window_elevated() -> bool {
        unsafe {
            let fg = GetForegroundWindow();
            if fg.0.is_null() {
                return false;
            }
            let mut pid = 0u32;
            let _ = GetWindowThreadProcessId(fg, Some(&mut pid));
            if pid == 0 {
                return false;
            }
            let proc = match OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                Ok(h) => h,
                Err(e) => return e.code() == ERROR_ACCESS_DENIED.to_hresult(),
            };
            let mut tok = HANDLE::default();
            let elevated = if OpenProcessToken(proc, TOKEN_QUERY, &mut tok).is_ok() {
                let mut te = TOKEN_ELEVATION::default();
                let mut ret_len = 0u32;
                let ok = GetTokenInformation(
                    tok,
                    TokenElevation,
                    Some((&mut te as *mut TOKEN_ELEVATION) as *mut c_void),
                    std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                    &mut ret_len,
                )
                .is_ok();
                let _ = CloseHandle(tok);
                ok && te.TokenIsElevated != 0
            } else {
                GetLastError() == ERROR_ACCESS_DENIED
            };
            let _ = CloseHandle(proc);
            elevated
        }
    }

    fn desktop_name(hdesk: HDESK) -> Option<String> {
        unsafe {
            let mut buf = [0u16; 128];
            let mut needed = 0u32;
            GetUserObjectInformationW(
                HANDLE(hdesk.0),
                UOI_NAME,
                Some(buf.as_mut_ptr() as *mut c_void),
                (buf.len() * 2) as u32,
                Some(&mut needed),
            )
            .ok()?;
            let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            Some(String::from_utf16_lossy(&buf[..len]))
        }
    }

    /// Attaches the current windowless worker thread to the active Win32 input desktop
    /// (`Default` vs `Winlogon` for UAC / Lock Screen). Returns `true` when the active input
    /// desktop is a non-Default secure desktop (`Winlogon` / `Screen-saver`).
    ///
    /// SAFETY: Must ONLY be called on dedicated worker threads that own zero HWNDs or hooks.
    pub fn sync_thread_to_input_desktop() -> bool {
        unsafe {
            // GENERIC_ALL (0x10000000) / DESKTOP_ALL_ACCESS needed for both capture & SendInput.
            let access = DESKTOP_ACCESS_FLAGS(0x000F_01FF);
            let Ok(h_in) = OpenInputDesktop(Default::default(), false, access) else {
                return false;
            };
            let in_name = desktop_name(h_in).unwrap_or_default();
            let cur = GetThreadDesktop(GetCurrentThreadId()).ok();
            let cur_name = cur.and_then(desktop_name).unwrap_or_default();
            if !in_name.eq_ignore_ascii_case(&cur_name) {
                let _ = SetThreadDesktop(h_in);
            }
            let _ = CloseDesktop(h_in);
            !in_name.is_empty() && !in_name.eq_ignore_ascii_case("Default")
        }
    }

    /// Resolves the active console user's home profile directory when running as `SYSTEM`.
    pub fn active_console_user_home() -> Option<PathBuf> {
        unsafe {
            let sid = WTSGetActiveConsoleSessionId();
            if sid == NO_CONSOLE_SESSION {
                return None;
            }
            let mut tok = HANDLE::default();
            if WTSQueryUserToken(sid, &mut tok).is_err() {
                return None;
            }
            let res = SHGetKnownFolderPath(&FOLDERID_Profile, KF_FLAG_DEFAULT, Some(tok));
            let _ = CloseHandle(tok);
            let pwstr = res.ok()?;
            let s = pwstr.to_string().ok();
            windows::Win32::System::Com::CoTaskMemFree(Some(pwstr.0 as *const c_void));
            s.filter(|p| !p.trim().is_empty()).map(PathBuf::from)
        }
    }

    /// Opens an `https://` URL in the active console user's default browser using the user's
    /// non-elevated token (never spawns a browser process as `SYSTEM`).
    pub fn open_url_as_console_user(url: &str) -> bool {
        if !url.starts_with("https://")
            || url.len() > 2048
            || url.chars().any(|c| c.is_whitespace() || c.is_control() || matches!(c, '"' | '\'' | '`' | '&' | '|' | ';' | '<' | '>'))
        {
            return false;
        }
        unsafe {
            let sid = WTSGetActiveConsoleSessionId();
            if sid == NO_CONSOLE_SESSION {
                return false;
            }
            let mut user_tok = HANDLE::default();
            if WTSQueryUserToken(sid, &mut user_tok).is_err() {
                return false;
            }
            let mut primary_tok = HANDLE::default();
            let dup_ok = DuplicateTokenEx(
                user_tok,
                TOKEN_ALL_ACCESS,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut primary_tok,
            )
            .is_ok();
            let _ = CloseHandle(user_tok);
            if !dup_ok {
                return false;
            }
            let sys_dir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
            let app = to_wide(&format!(r"{sys_dir}\System32\rundll32.exe"));
            let mut cmdline = to_wide(&format!(
                r#""{sys_dir}\System32\rundll32.exe" url.dll,FileProtocolHandler {url}"#
            ));
            let mut desktop = to_wide(r"winsta0\default");
            let mut si = STARTUPINFOW::default();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = PWSTR(desktop.as_mut_ptr());
            let mut pi = PROCESS_INFORMATION::default();
            let ok = CreateProcessAsUserW(
                Some(primary_tok),
                PCWSTR(app.as_ptr()),
                Some(PWSTR(cmdline.as_mut_ptr())),
                None,
                None,
                false,
                NORMAL_PRIORITY_CLASS,
                None,
                PCWSTR::null(),
                &si,
                &mut pi,
            )
            .is_ok();
            let _ = CloseHandle(primary_tok);
            if ok {
                let _ = CloseHandle(pi.hThread);
                let _ = CloseHandle(pi.hProcess);
            }
            ok
        }
    }

    /// Invokes `sas.dll!SendSAS(FALSE)` when running as `SYSTEM` so a remote viewer sending
    /// Ctrl+Alt+Del can unlock a Windows sign-in screen.
    pub fn send_sas_if_system() -> bool {
        if !is_running_as_system() {
            return false;
        }
        unsafe {
            let Ok(hmod) = LoadLibraryW(w!("sas.dll")) else {
                return false;
            };
            let Some(proc) = GetProcAddress(hmod, windows::core::s!("SendSAS")) else {
                return false;
            };
            let send_sas: extern "system" fn(windows::core::BOOL) = std::mem::transmute(proc);
            send_sas(windows::core::BOOL(0));
            true
        }
    }

    fn apply_system_admin_only_dacl(path: &Path) -> Result<(), String> {
        unsafe {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            // Protected DACL: SYSTEM Full Control + Builtin Administrators Full Control, inherited.
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                w!("D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)"),
                SDDL_REVISION_1,
                &mut sd,
                None,
            )
            .map_err(|e| format!("ConvertStringSecurityDescriptor: {e}"))?;

            let mut dacl_present = windows::core::BOOL(0);
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut dacl_defaulted = windows::core::BOOL(0);
            let res = GetSecurityDescriptorDacl(
                sd,
                &mut dacl_present,
                &mut dacl,
                &mut dacl_defaulted,
            )
            .map_err(|e| format!("GetSecurityDescriptorDacl: {e}"))
            .and_then(|()| {
                let mut wpath = to_wide(&path.to_string_lossy());
                let err = SetNamedSecurityInfoW(
                    PCWSTR(wpath.as_mut_ptr()),
                    SE_FILE_OBJECT,
                    DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                    None,
                    None,
                    Some(dacl),
                    None,
                );
                if err.is_err() {
                    Err(format!("SetNamedSecurityInfoW({}): {:?}", path.display(), err))
                } else {
                    Ok(())
                }
            });
            let _ = LocalFree(Some(HLOCAL(sd.0)));
            res
        }
    }

    fn shutdown_existing_host_via_ctl(dir: &Path) {
        let ctl_path = dir.join("host-ctl.json");
        let Ok(bytes) = fs::read(&ctl_path) else {
            return;
        };
        let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
            return;
        };
        let (Some(ctl), Some(tok)) = (
            v.get("ctl").and_then(|x| x.as_str()),
            v.get("token").and_then(|x| x.as_str()),
        ) else {
            return;
        };
        let Some(host_port) = crate::control::parse_loopback_host_port(ctl) else {
            return;
        };
        if let Ok(mut s) = std::net::TcpStream::connect(&host_port) {
            use std::io::Write;
            let _ = s.set_write_timeout(Some(Duration::from_secs(1)));
            let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
            let req = format!(
                "POST /ctl/shutdown HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {tok}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            );
            let _ = s.write_all(req.as_bytes());
            let _ = s.flush();
            std::thread::sleep(Duration::from_millis(500));
        }
    }

    fn wait_service_stopped(svc: SC_HANDLE, timeout: Duration) {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            unsafe {
                let mut ssp = SERVICE_STATUS_PROCESS::default();
                let mut needed = 0u32;
                let slice = std::slice::from_raw_parts_mut(
                    (&mut ssp as *mut SERVICE_STATUS_PROCESS) as *mut u8,
                    std::mem::size_of::<SERVICE_STATUS_PROCESS>(),
                );
                if QueryServiceStatusEx(svc, SC_STATUS_PROCESS_INFO, Some(slice), &mut needed)
                    .is_ok()
                    && ssp.dwCurrentState == SERVICE_STOPPED
                {
                    return;
                }
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// Signals SCM to stop `DarpanHost` without waiting (returns in <2 ms; safe on UI thread).
    pub fn signal_service_stop() -> Result<(), String> {
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
                .map_err(|e| format!("OpenSCManagerW: {e}"))?;
            let svc_name = to_wide(SERVICE_NAME);
            let res = match OpenServiceW(scm, PCWSTR(svc_name.as_ptr()), SERVICE_STOP) {
                Ok(svc) => {
                    let mut st = SERVICE_STATUS::default();
                    let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
                    let _ = CloseServiceHandle(svc);
                    Ok(())
                }
                Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => Ok(()),
                Err(e) => Err(format!("OpenServiceW: {e}")),
            };
            let _ = CloseServiceHandle(scm);
            res
        }
    }

    pub fn stop_service_if_running() -> Result<(), String> {
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_CONNECT)
                .map_err(|e| format!("OpenSCManagerW: {e}"))?;
            let svc_name = to_wide(SERVICE_NAME);
            let res = match OpenServiceW(
                scm,
                PCWSTR(svc_name.as_ptr()),
                SERVICE_QUERY_STATUS | SERVICE_STOP,
            ) {
                Ok(svc) => {
                    let mut st = SERVICE_STATUS::default();
                    let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
                    wait_service_stopped(svc, Duration::from_secs(8));
                    let _ = CloseServiceHandle(svc);
                    Ok(())
                }
                Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => Ok(()),
                Err(e) => Err(format!("OpenServiceW: {e}")),
            };
            let _ = CloseServiceHandle(scm);
            res
        }
    }

    pub fn request_elevated_service_install(migrate_from: &Path) -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let w_exe = to_wide(&exe.to_string_lossy());
        let params = format!(
            "--install-service --migrate-from \"{}\"",
            migrate_from.to_string_lossy().replace('"', "")
        );
        let w_params = to_wide(&params);
        unsafe {
            let h = ShellExecuteW(
                None,
                w!("runas"),
                PCWSTR(w_exe.as_ptr()),
                PCWSTR(w_params.as_ptr()),
                PCWSTR::null(),
                SW_HIDE,
            );
            if (h.0 as isize) <= 32 {
                return Err(format!("UAC elevation cancelled or failed (code {})", h.0 as isize));
            }
        }
        Ok(())
    }

    pub fn request_elevated_service_uninstall() -> Result<(), String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let w_exe = to_wide(&exe.to_string_lossy());
        let w_params = to_wide("--uninstall-service");
        unsafe {
            let h = ShellExecuteW(
                None,
                w!("runas"),
                PCWSTR(w_exe.as_ptr()),
                PCWSTR(w_params.as_ptr()),
                PCWSTR::null(),
                SW_HIDE,
            );
            if (h.0 as isize) <= 32 {
                return Err(format!("UAC elevation cancelled or failed (code {})", h.0 as isize));
            }
        }
        Ok(())
    }

    pub fn install_service(migrate_from: Option<&Path>) -> Result<(), String> {
        if !is_running_as_admin() {
            return Err("--install-service requires Administrator privileges".into());
        }

        // 1) Stop existing service (if updating) and any running user-mode host so port 47470 is free.
        let _ = stop_service_if_running();
        if let Some(src) = migrate_from {
            shutdown_existing_host_via_ctl(src);
        }
        shutdown_existing_host_via_ctl(&crate::data_dir());

        // 2) Copy binaries into protected %ProgramFiles%\Darpan\service\ (never run SYSTEM from LOCALAPPDATA).
        let current_exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let src_dir = current_exe
            .parent()
            .ok_or("cannot determine darpan-host.exe directory")?;
        let dst_dir = service_install_dir();
        fs::create_dir_all(&dst_dir)
            .map_err(|e| format!("create {}: {e}", dst_dir.display()))?;
        let dst_host = dst_dir.join("darpan-host.exe");
        if current_exe != dst_host {
            fs::copy(&current_exe, &dst_host)
                .map_err(|e| format!("copy darpan-host.exe to {}: {e}", dst_host.display()))?;
        }
        let src_net = src_dir.join("darpan-net.exe");
        let dst_net = dst_dir.join("darpan-net.exe");
        if src_net.is_file() && src_net != dst_net {
            fs::copy(&src_net, &dst_net)
                .map_err(|e| format!("copy darpan-net.exe to {}: {e}", dst_net.display()))?;
        }

        // 3) Create protected %ProgramData%\Darpan and migrate existing password + tailnet state once.
        let svc_data = service_data_dir();
        fs::create_dir_all(&svc_data)
            .map_err(|e| format!("create {}: {e}", svc_data.display()))?;
        apply_system_admin_only_dacl(&svc_data)?;
        if let Some(src) = migrate_from {
            let _ = migrate_user_state_if_needed(src, &svc_data)?;
            let _ = apply_system_admin_only_dacl(&svc_data);
        }

        // 4) Remove per-user HKCU autostart so user-mode doesn't collide with the boot service.
        let _ = crate::control::set_autostart(false);

        // 5) Register or update DarpanHost SCM service as LocalSystem + auto-restart recovery.
        let bin_path = build_service_bin_path(&dst_host);
        let w_name = to_wide(SERVICE_NAME);
        let w_disp = to_wide(SERVICE_DISPLAY_NAME);
        let w_bin = to_wide(&bin_path);
        let mut w_desc = to_wide(SERVICE_DESCRIPTION);

        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
                .map_err(|e| format!("OpenSCManagerW: {e}"))?;
            let svc = match CreateServiceW(
                scm,
                PCWSTR(w_name.as_ptr()),
                PCWSTR(w_disp.as_ptr()),
                SERVICE_ALL_ACCESS,
                SERVICE_WIN32_OWN_PROCESS,
                SERVICE_AUTO_START,
                SERVICE_ERROR_NORMAL,
                PCWSTR(w_bin.as_ptr()),
                PCWSTR::null(),
                None,
                PCWSTR::null(),
                PCWSTR::null(), // LocalSystem
                PCWSTR::null(),
            ) {
                Ok(h) => h,
                Err(e) if e.code() == ERROR_SERVICE_EXISTS.to_hresult() => {
                    let h = OpenServiceW(scm, PCWSTR(w_name.as_ptr()), SERVICE_ALL_ACCESS)
                        .map_err(|e2| {
                            let _ = CloseServiceHandle(scm);
                            format!("OpenServiceW existing: {e2}")
                        })?;
                    let _ = ChangeServiceConfigW(
                        h,
                        SERVICE_WIN32_OWN_PROCESS,
                        SERVICE_AUTO_START,
                        SERVICE_ERROR_NORMAL,
                        PCWSTR(w_bin.as_ptr()),
                        PCWSTR::null(),
                        None,
                        PCWSTR::null(),
                        PCWSTR::null(),
                        PCWSTR::null(),
                        PCWSTR(w_disp.as_ptr()),
                    );
                    h
                }
                Err(e) => {
                    let _ = CloseServiceHandle(scm);
                    return Err(format!("CreateServiceW: {e}"));
                }
            };

            let desc = SERVICE_DESCRIPTIONW {
                lpDescription: PWSTR(w_desc.as_mut_ptr()),
            };
            let _ = ChangeServiceConfig2W(
                svc,
                SERVICE_CONFIG_DESCRIPTION,
                Some((&desc as *const SERVICE_DESCRIPTIONW) as *const c_void),
            );

            let mut actions = [
                SC_ACTION {
                    Type: SC_ACTION_RESTART,
                    Delay: 5_000,
                },
                SC_ACTION {
                    Type: SC_ACTION_RESTART,
                    Delay: 10_000,
                },
                SC_ACTION {
                    Type: SC_ACTION_RESTART,
                    Delay: 30_000,
                },
            ];
            let fail_cfg = SERVICE_FAILURE_ACTIONSW {
                dwResetPeriod: 86_400,
                lpRebootMsg: PWSTR::null(),
                lpCommand: PWSTR::null(),
                cActions: actions.len() as u32,
                lpsaActions: actions.as_mut_ptr(),
            };
            let _ = ChangeServiceConfig2W(
                svc,
                SERVICE_CONFIG_FAILURE_ACTIONS,
                Some((&fail_cfg as *const SERVICE_FAILURE_ACTIONSW) as *const c_void),
            );

            let start_res = StartServiceW(svc, None);
            let _ = CloseServiceHandle(svc);
            let _ = CloseServiceHandle(scm);
            match start_res {
                Ok(()) => Ok(()),
                Err(e) if e.code() == ERROR_SERVICE_ALREADY_RUNNING.to_hresult() => Ok(()),
                Err(e) => Err(format!("StartServiceW: {e}")),
            }
        }
    }

    pub fn uninstall_service() -> Result<(), String> {
        if !is_running_as_admin() {
            return Err("--uninstall-service requires Administrator privileges".into());
        }
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
                .map_err(|e| format!("OpenSCManagerW: {e}"))?;
            let w_name = to_wide(SERVICE_NAME);
            let res = match OpenServiceW(scm, PCWSTR(w_name.as_ptr()), SERVICE_ALL_ACCESS) {
                Ok(svc) => {
                    let mut st = SERVICE_STATUS::default();
                    let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
                    wait_service_stopped(svc, Duration::from_secs(10));
                    let del = DeleteService(svc).map_err(|e| format!("DeleteService: {e}"));
                    let _ = CloseServiceHandle(svc);
                    del
                }
                Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => Ok(()),
                Err(e) => Err(format!("OpenServiceW: {e}")),
            };
            let _ = CloseServiceHandle(scm);
            res?;
        }
        let dir = service_install_dir();
        let _ = fs::remove_file(dir.join("darpan-host.exe"));
        let _ = fs::remove_file(dir.join("darpan-net.exe"));
        Ok(())
    }

    // ========================================================================= Session 0 SCM Supervisor

    struct SvcRuntime {
        status_handle: SERVICE_STATUS_HANDLE,
        stop_event: HANDLE,
        session_event: HANDLE,
        stopping: AtomicBool,
        checkpoint: AtomicU32,
    }
    unsafe impl Send for SvcRuntime {}
    unsafe impl Sync for SvcRuntime {}

    static SVC_RT: Mutex<Option<SvcRuntime>> = Mutex::new(None);

    fn report_status(state: u32, exit_code: u32, wait_hint_ms: u32) {
        let guard = SVC_RT.lock().unwrap();
        let Some(rt) = guard.as_ref() else { return };
        let controls = if state == SERVICE_RUNNING.0 {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        };
        let cp = if state == SERVICE_RUNNING.0 || state == SERVICE_STOPPED.0 {
            0
        } else {
            rt.checkpoint.fetch_add(1, Ordering::AcqRel) + 1
        };
        let st = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE(state),
            dwControlsAccepted: controls,
            dwWin32ExitCode: exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: cp,
            dwWaitHint: wait_hint_ms,
        };
        unsafe {
            let _ = SetServiceStatus(rt.status_handle, &st);
        }
    }

    unsafe extern "system" fn service_ctrl_handler(
        ctrl: u32,
        _event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        match ctrl {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                if let Some(rt) = SVC_RT.lock().unwrap().as_ref() {
                    rt.stopping.store(true, Ordering::Release);
                    let _ = SetEvent(rt.stop_event);
                }
                report_status(SERVICE_STOP_PENDING.0, 0, 5_000);
                0
            }
            SERVICE_CONTROL_SESSIONCHANGE => {
                if let Some(rt) = SVC_RT.lock().unwrap().as_ref() {
                    let _ = SetEvent(rt.session_event);
                }
                0
            }
            SERVICE_CONTROL_INTERROGATE => 0,
            _ => 120, // ERROR_CALL_NOT_IMPLEMENTED
        }
    }

    /// Spawns `--service-worker` in the target active console session with a duplicated
    /// `LocalSystem` token + `TokenUIAccess = 1` so it can capture and inject into normal apps,
    /// Administrator windows, UAC prompts, and the Windows lock/sign-in screen.
    fn spawn_console_worker(session_id: u32, data_dir: &Path) -> Result<HANDLE, String> {
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        unsafe {
            let mut self_tok = HANDLE::default();
            OpenProcessToken(GetCurrentProcess(), TOKEN_ALL_ACCESS, &mut self_tok)
                .map_err(|e| format!("OpenProcessToken: {e}"))?;
            let mut worker_tok = HANDLE::default();
            let dup = DuplicateTokenEx(
                self_tok,
                TOKEN_ALL_ACCESS,
                None,
                SecurityImpersonation,
                TokenPrimary,
                &mut worker_tok,
            );
            let _ = CloseHandle(self_tok);
            dup.map_err(|e| format!("DuplicateTokenEx: {e}"))?;

            let sid_val = session_id;
            if let Err(e) = SetTokenInformation(
                worker_tok,
                TokenSessionId,
                (&sid_val as *const u32) as *const c_void,
                std::mem::size_of::<u32>() as u32,
            ) {
                let _ = CloseHandle(worker_tok);
                return Err(format!("SetTokenInformation(TokenSessionId={sid_val}): {e}"));
            }
            let ui_access: u32 = 1;
            let _ = SetTokenInformation(
                worker_tok,
                TokenUIAccess,
                (&ui_access as *const u32) as *const c_void,
                std::mem::size_of::<u32>() as u32,
            );

            let w_exe = to_wide(&exe.to_string_lossy());
            let mut w_cmd = to_wide(&format!(
                "\"{}\" --service-worker --data-dir \"{}\"",
                exe.to_string_lossy().replace('"', ""),
                data_dir.to_string_lossy().replace('"', ""),
            ));
            let mut desktop = to_wide(r"winsta0\default");
            let mut si = STARTUPINFOW::default();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = PWSTR(desktop.as_mut_ptr());
            let mut pi = PROCESS_INFORMATION::default();

            let res = CreateProcessAsUserW(
                Some(worker_tok),
                PCWSTR(w_exe.as_ptr()),
                Some(PWSTR(w_cmd.as_mut_ptr())),
                None,
                None,
                false,
                NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW,
                None,
                PCWSTR::null(),
                &si,
                &mut pi,
            );
            let _ = CloseHandle(worker_tok);
            res.map_err(|e| format!("CreateProcessAsUserW(session={session_id}): {e}"))?;
            let _ = CloseHandle(pi.hThread);
            Ok(pi.hProcess)
        }
    }

    fn stop_worker_gracefully(child: HANDLE, data_dir: &Path) {
        shutdown_existing_host_via_ctl(data_dir);
        unsafe {
            if WaitForSingleObject(child, 3_500) != WAIT_OBJECT_0 {
                let _ = TerminateProcess(child, 0);
                let _ = WaitForSingleObject(child, 1_500);
            }
            let _ = CloseHandle(child);
        }
    }

    unsafe extern "system" fn service_main(_argc: u32, _argv: *mut PWSTR) {
        let w_name = to_wide(SERVICE_NAME);
        let Ok(sh) =
            RegisterServiceCtrlHandlerExW(PCWSTR(w_name.as_ptr()), Some(service_ctrl_handler), None)
        else {
            return;
        };
        let Ok(stop_ev) = CreateEventW(None, true, false, PCWSTR::null()) else {
            return;
        };
        let Ok(sess_ev) = CreateEventW(None, true, false, PCWSTR::null()) else {
            let _ = CloseHandle(stop_ev);
            return;
        };

        *SVC_RT.lock().unwrap() = Some(SvcRuntime {
            status_handle: sh,
            stop_event: stop_ev,
            session_event: sess_ev,
            stopping: AtomicBool::new(false),
            checkpoint: AtomicU32::new(0),
        });

        report_status(SERVICE_START_PENDING.0, 0, 5_000);
        let data_dir = service_data_dir();
        let _ = fs::create_dir_all(&data_dir);
        let _ = apply_system_admin_only_dacl(&data_dir);
        crate::control::append_host_log(&data_dir, "Windows Service supervisor started (LocalSystem)");
        report_status(SERVICE_RUNNING.0, 0, 0);

        let mut active_child: Option<(u32, HANDLE)> = None;
        let mut backoff_ms: u32 = 1_500;

        loop {
            let stopping = SVC_RT
                .lock()
                .unwrap()
                .as_ref()
                .is_none_or(|rt| rt.stopping.load(Ordering::Acquire));
            if stopping {
                break;
            }

            // Reset session_event BEFORE sampling console session ID so no SESSIONCHANGE is lost.
            let _ = ResetEvent(sess_ev);
            let console_sid = WTSGetActiveConsoleSessionId();

            // If console session changed, tear down worker in stale session first.
            if let Some((child_sid, h_child)) = active_child {
                if console_sid != child_sid {
                    crate::control::append_host_log(
                        &data_dir,
                        &format!("service supervisor: console session changed {child_sid} -> {console_sid}; respawning worker"),
                    );
                    stop_worker_gracefully(h_child, &data_dir);
                    active_child = None;
                    backoff_ms = 1_500;
                }
            }

            // Spawn worker in active console session if none running.
            if active_child.is_none() && console_sid != NO_CONSOLE_SESSION {
                match spawn_console_worker(console_sid, &data_dir) {
                    Ok(h_child) => {
                        crate::control::append_host_log(
                            &data_dir,
                            &format!("service supervisor: spawned elevated worker in session {console_sid}"),
                        );
                        active_child = Some((console_sid, h_child));
                    }
                    Err(e) => {
                        crate::control::append_host_log(
                            &data_dir,
                            &format!("service supervisor: spawn failed: {e}"),
                        );
                        let handles = [stop_ev, sess_ev];
                        let wr = WaitForMultipleObjects(&handles, false, backoff_ms);
                        backoff_ms = (backoff_ms * 2).min(15_000);
                        if wr == WAIT_OBJECT_0 {
                            break;
                        }
                        let _ = ResetEvent(sess_ev);
                        continue;
                    }
                }
            }

            // Zero-idle wait until STOP, SESSIONCHANGE, or worker exit.
            if let Some((_, h_child)) = active_child {
                let started = Instant::now();
                let handles = [stop_ev, sess_ev, h_child];
                let wr = WaitForMultipleObjects(&handles, false, 0xFFFF_FFFF);
                if wr == WAIT_OBJECT_0 {
                    break;
                } else if wr == windows::Win32::Foundation::WAIT_EVENT(WAIT_OBJECT_0.0 + 1) {
                    continue;
                } else if wr == windows::Win32::Foundation::WAIT_EVENT(WAIT_OBJECT_0.0 + 2) {
                    let _ = CloseHandle(h_child);
                    active_child = None;
                    if started.elapsed() >= Duration::from_secs(10) {
                        backoff_ms = 1_500;
                    }
                    crate::control::append_host_log(
                        &data_dir,
                        &format!("service supervisor: worker exited; restarting in {backoff_ms} ms"),
                    );
                    let wait_h = [stop_ev, sess_ev];
                    let w2 = WaitForMultipleObjects(&wait_h, false, backoff_ms);
                    backoff_ms = (backoff_ms * 2).min(15_000);
                    if w2 == WAIT_OBJECT_0 {
                        break;
                    }
                }
            } else {
                // No active console session yet; block at 0% CPU until session connects or STOP.
                let handles = [stop_ev, sess_ev];
                let wr = WaitForMultipleObjects(&handles, false, 3_000);
                if wr == WAIT_OBJECT_0 {
                    break;
                }
            }
        }

        if let Some((_, h_child)) = active_child.take() {
            stop_worker_gracefully(h_child, &data_dir);
        }
        crate::control::append_host_log(&data_dir, "Windows Service supervisor stopped");
        report_status(SERVICE_STOPPED.0, 0, 0);
        let _ = SVC_RT.lock().unwrap().take();
        let _ = CloseHandle(sess_ev);
        let _ = CloseHandle(stop_ev);
    }

    pub fn run_service_dispatcher() -> Result<(), String> {
        let mut w_name = to_wide(SERVICE_NAME);
        let table = [
            SERVICE_TABLE_ENTRYW {
                lpServiceName: PWSTR(w_name.as_mut_ptr()),
                lpServiceProc: Some(service_main),
            },
            SERVICE_TABLE_ENTRYW::default(),
        ];
        unsafe {
            StartServiceCtrlDispatcherW(table.as_ptr())
                .map_err(|e| format!("StartServiceCtrlDispatcherW: {e}"))
        }
    }
}

#[cfg(windows)]
pub use win_impl::{
    active_console_user_home, install_service, is_foreground_window_elevated, is_running_as_system,
    is_service_installed, is_service_running, open_url_as_console_user,
    request_elevated_service_install, request_elevated_service_uninstall, run_service_dispatcher,
    send_sas_if_system, signal_service_stop, stop_service_if_running,
    sync_thread_to_input_desktop, uninstall_service,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn service_bin_path_quotes_and_strips_embedded_quotes() {
        let p = Path::new(r#"C:\Program Files\Darpan\service\darpan-host.exe"#);
        assert_eq!(
            build_service_bin_path(p),
            r#""C:\Program Files\Darpan\service\darpan-host.exe" --service"#
        );
        let bad = Path::new(r#"C:\Bad"Dir\darpan-host.exe"#);
        assert_eq!(
            build_service_bin_path(bad),
            r#""C:\BadDir\darpan-host.exe" --service"#
        );
    }

    #[test]
    fn migration_allowlist_filters_ephemeral_and_traversal_names() {
        assert!(is_safe_migration_tailnet_file("tailscaled.state"));
        assert!(is_safe_migration_tailnet_file("prefs.json"));
        assert!(!is_safe_migration_tailnet_file("runtime.json"));
        assert!(!is_safe_migration_tailnet_file("tailnet.lock"));
        assert!(!is_safe_migration_tailnet_file("state.tmp"));
        assert!(!is_safe_migration_tailnet_file(".."));
        assert!(!is_safe_migration_tailnet_file("a/b"));
        assert!(!is_safe_migration_tailnet_file("a\\b"));
    }

    #[test]
    fn migrate_user_state_copies_auth_and_tailnet_once_without_clobbering() {
        let base = std::env::temp_dir().join(format!(
            "darpan-svc-migrate-test-{}",
            crate::hex_encode(&crate::random_bytes::<6>())
        ));
        let src = base.join("user");
        let dst = base.join("programdata");
        fs::create_dir_all(src.join("tailnet")).unwrap();
        fs::write(src.join("host-auth.json"), b"{\"pw\":\"hash\"}").unwrap();
        fs::write(src.join("tailnet").join("tailscaled.state"), b"state1").unwrap();
        fs::write(src.join("tailnet").join("runtime.json"), b"ephemeral").unwrap();
        fs::write(src.join("tailnet").join("darpan.lock"), b"lock").unwrap();

        let copied = migrate_user_state_if_needed(&src, &dst).unwrap();
        assert!(copied);
        assert_eq!(
            fs::read_to_string(dst.join("host-auth.json")).unwrap(),
            "{\"pw\":\"hash\"}"
        );
        assert_eq!(
            fs::read_to_string(dst.join("tailnet").join("tailscaled.state")).unwrap(),
            "state1"
        );
        assert!(!dst.join("tailnet").join("runtime.json").exists());
        assert!(!dst.join("tailnet").join("darpan.lock").exists());

        // Second run must never overwrite existing ProgramData auth/state.
        fs::write(src.join("host-auth.json"), b"{\"pw\":\"changed\"}").unwrap();
        let copied_again = migrate_user_state_if_needed(&src, &dst).unwrap();
        assert!(!copied_again);
        assert_eq!(
            fs::read_to_string(dst.join("host-auth.json")).unwrap(),
            "{\"pw\":\"hash\"}"
        );

        let _ = fs::remove_dir_all(&base);
    }
}
