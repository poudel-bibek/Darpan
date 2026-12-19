//! Optional privileged Windows Service (`LocalSystem`) mode for full Administrator window,
//! UAC Secure Desktop (`Winlogon`), and Windows lock/sign-in screen remote control, plus
//! Win32 desktop-switching, UIPI elevation detection, display wake, and 1 ms timer pacing.
//!
//! Security model:
//! - Service binaries are installed into `%ProgramFiles%\Darpan\service\` (known-folder resolved,
//!   reparse-point rejected, owned by Administrators, protected DACL `SYSTEM + Administrators` write
//!   / `Users` read+execute), never executed as `SYSTEM` from a user-writable directory.
//! - `darpan-net.exe` integrity is verified against the build-time pinned SHA-256 digest (and
//!   validated as a regular PE file opened via `FILE_FLAG_OPEN_REPARSE_POINT`) before installing.
//! - Service state lives in `%ProgramData%\Darpan` with `SYSTEM` owner and a protected DACL
//!   granting access only to `SYSTEM` and `Administrators`
//!   (`O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)`), enforced via handle-based `SetSecurityInfo`
//!   after rejecting reparse points/junctions.
//! - Session 0 supervisor (`--service`) duplicates its `LocalSystem` token into the active console
//!   session with `TokenUIAccess = 1` inside a kill-on-close Job Object at 0% idle CPU.
//! - `/fs/` operations impersonate the active console user (`ConsoleUserImpersonationGuard`) and
//!   fail closed when no console user is signed in.
//! - Browser URLs (`Sign in with Tailscale`) are never opened as `SYSTEM`; they are launched under
//!   the active console user's non-elevated token with the user's environment block.

use std::fs;
use std::io::Write;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

pub const SERVICE_NAME: &str = "DarpanHost";
pub const SERVICE_DISPLAY_NAME: &str = "Darpan Host";
pub const SERVICE_DESCRIPTION: &str =
    "Shares this Windows PC privately over Tailscale with full Administrator, UAC, and lock screen access.";

/// SHA-256 digest of the co-built `darpan-net.exe` embedded by `windows/build.ps1` + `build.rs`.
#[cfg(windows)]
const EXPECTED_NET_SHA256: Option<&str> = option_env!("DARPAN_EXPECTED_NET_SHA256");

/// Monotonic counter incremented whenever a Win32 desktop switch (`Default` <-> `Winlogon`)
/// is observed, letting windowless capture/input workers re-sync without per-event syscalls.
static DESKTOP_SWITCH_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

pub fn notify_desktop_switched() {
    DESKTOP_SWITCH_GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
}

pub fn desktop_switch_gen() -> u64 {
    DESKTOP_SWITCH_GEN.load(std::sync::atomic::Ordering::Acquire)
}

/// Active Win32 input desktop state returned by [`query_input_desktop`] and
/// [`sync_thread_to_input_desktop`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputDesktop {
    Default,
    Secure,
    Unavailable,
}

/// Trusted read-only-for-users directory holding `LocalSystem` service binaries.
pub fn service_install_dir() -> PathBuf {
    #[cfg(windows)]
    {
        win_impl::known_program_files_dir()
            .join("Darpan")
            .join("service")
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
        win_impl::known_program_data_dir().join("Darpan")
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

/// Strict allowlist of persistent `tailnet/` filenames migrated from per-user state into
/// `%ProgramData%\Darpan\tailnet` during Host-Only `--install-service`.
pub fn is_safe_migration_tailnet_file(name: &str) -> bool {
    matches!(name, "tailscaled.state" | "prefs.json" | "serve.json")
}

/// Validates a `darpan-net.exe` binary payload before installing it into the `LocalSystem` service
/// directory: requires a valid Windows PE (`MZ`) header and, when compiled with a pinned digest,
/// an exact SHA-256 match.
pub fn verify_net_binary_bytes(bytes: &[u8], expected_sha256: Option<&str>) -> Result<(), String> {
    if bytes.len() < 64 || &bytes[..2] != b"MZ" {
        return Err("darpan-net.exe is not a valid Windows PE binary".into());
    }
    if let Some(expected) = expected_sha256 {
        let digest = Sha256::digest(bytes);
        let actual = crate::hex_encode(&digest);
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            return Err(format!(
                "refusing to install darpan-net.exe: SHA-256 mismatch (got {actual}, expected {expected})"
            ));
        }
    }
    Ok(())
}

/// Validates a `https://` URL before passing it to `rundll32 url.dll,FileProtocolHandler`.
pub fn is_safe_console_https_url(raw: &str) -> bool {
    if raw.len() > 2048
        || raw.chars().any(|c| {
            c.is_whitespace()
                || c.is_control()
                || matches!(c, '"' | '\'' | '`' | '&' | '|' | ';' | '<' | '>')
        })
    {
        return false;
    }
    url::Url::parse(raw)
        .ok()
        .is_some_and(|u| u.scheme() == "https" && u.host_str().is_some())
}

#[cfg(not(windows))]
fn read_regular_file_bounded(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
    use std::io::Read;
    let meta = fs::symlink_metadata(path)
        .map_err(|e| format!("stat {}: {e}", path.display()))?;
    if !meta.file_type().is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > max_bytes {
        return Err(format!(
            "{} exceeds maximum allowed size ({max_bytes} bytes)",
            path.display()
        ));
    }
    let f = fs::File::open(path).map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut buf = Vec::with_capacity(meta.len() as usize);
    f.take(max_bytes + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if (buf.len() as u64) > max_bytes {
        return Err(format!(
            "{} grew past maximum allowed size ({max_bytes} bytes)",
            path.display()
        ));
    }
    Ok(buf)
}

fn write_file_create_new(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .map_err(|e| format!("create {}: {e}", path.display()))?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("write {}: {e}", path.display()))
}

/// Safely migrates `host-auth.json` (re-protecting `dpapi_pw` for the service account) and,
/// when `migrate_tailnet` is true (Host-Only install without `Darpan.exe`), moves allowlisted
/// `tailnet/` state files from `src` into `dst` without following symlinks/reparse points on
/// either parent directories or leaf files, and without duplicating a live Tailscale node key.
pub fn migrate_user_state_if_needed(
    src: &Path,
    dst: &Path,
    migrate_tailnet: bool,
) -> Result<bool, String> {
    const MAX_AUTH_BYTES: u64 = 64 * 1024;
    const MAX_TAILNET_BYTES: u64 = 4 * 1024 * 1024;

    if src == dst {
        return Ok(false);
    }
    let Ok(src_canon) = validate_non_reparse_dir(src) else {
        return Ok(false);
    };
    fs::create_dir_all(dst).map_err(|e| format!("create {}: {e}", dst.display()))?;
    let dst_auth = dst.join("host-auth.json");
    if dst_auth.exists() {
        return Ok(false);
    }

    let mut copied_any = false;
    let src_auth = src.join("host-auth.json");
    if let Ok(raw_auth) = read_regular_file_under(&src_canon, &src_auth, MAX_AUTH_BYTES) {
        let out_bytes = crate::auth::reprotect_auth_file_for_service(&raw_auth).unwrap_or(raw_auth);
        write_file_create_new(&dst_auth, &out_bytes)?;
        copied_any = true;
    }

    if migrate_tailnet {
        let src_tn = src.join("tailnet");
        let dst_tn = dst.join("tailnet");
        if let Ok(src_tn_canon) = validate_non_reparse_dir(&src_tn) {
            if is_path_strictly_under(&src_tn_canon, &src_canon)
                && !dst_tn.join("tailscaled.state").exists()
            {
                fs::create_dir_all(&dst_tn)
                    .map_err(|e| format!("create {}: {e}", dst_tn.display()))?;
                for name in ["tailscaled.state", "prefs.json", "serve.json"] {
                    if !is_safe_migration_tailnet_file(name) {
                        continue;
                    }
                    let src_file = src_tn.join(name);
                    let dst_file = dst_tn.join(name);
                    if dst_file.exists() {
                        continue;
                    }
                    if let Ok(bytes) =
                        read_regular_file_under(&src_tn_canon, &src_file, MAX_TAILNET_BYTES)
                    {
                        write_file_create_new(&dst_file, &bytes)?;
                        copied_any = true;
                    }
                }
                // Move node-key ownership cleanly via verified handle-based deletion so per-user
                // mode and the service can never run the same Tailscale node identity concurrently
                // and a junction swap on `src\tailnet` can never delete files outside `src_tn`.
                if dst_tn.join("tailscaled.state").is_file() {
                    let _ = delete_regular_file_under(
                        &src_tn_canon,
                        &src_tn.join("tailscaled.state"),
                    );
                }
            }
        }
    }

    Ok(copied_any)
}

fn is_path_strictly_under(child: &str, parent: &str) -> bool {
    #[cfg(windows)]
    {
        let c = child.trim_end_matches('\\').to_ascii_lowercase();
        let p = parent.trim_end_matches('\\').to_ascii_lowercase();
        c.len() > p.len() + 1 && c.starts_with(&p) && c.as_bytes()[p.len()] == b'\\'
    }
    #[cfg(not(windows))]
    {
        let c = child.trim_end_matches('/');
        let p = parent.trim_end_matches('/');
        c.len() > p.len() + 1 && c.starts_with(p) && c.as_bytes()[p.len()] == b'/'
    }
}

fn validate_non_reparse_dir(path: &Path) -> Result<String, String> {
    #[cfg(windows)]
    {
        win_impl::canonical_non_reparse_dir(path)
    }
    #[cfg(not(windows))]
    {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("stat {}: {e}", path.display()))?;
        if !meta.file_type().is_dir() {
            return Err(format!("{} is not a real directory", path.display()));
        }
        fs::canonicalize(path)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| format!("canonicalize {}: {e}", path.display()))
    }
}

fn read_regular_file_under(
    parent_canon: &str,
    path: &Path,
    max_bytes: u64,
) -> Result<Vec<u8>, String> {
    #[cfg(windows)]
    {
        win_impl::read_regular_file_no_reparse_under(Some(parent_canon), path, max_bytes)
    }
    #[cfg(not(windows))]
    {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("stat {}: {e}", path.display()))?;
        if !meta.file_type().is_file() {
            return Err(format!("{} is not a regular file", path.display()));
        }
        let canon = fs::canonicalize(path)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| format!("canonicalize {}: {e}", path.display()))?;
        if !is_path_strictly_under(&canon, parent_canon) {
            return Err(format!("{} escapes source directory", path.display()));
        }
        read_regular_file_bounded(path, max_bytes)
    }
}

fn delete_regular_file_under(parent_canon: &str, path: &Path) -> Result<(), String> {
    #[cfg(windows)]
    {
        win_impl::delete_regular_file_no_reparse_under(parent_canon, path)
    }
    #[cfg(not(windows))]
    {
        let meta = fs::symlink_metadata(path)
            .map_err(|e| format!("stat {}: {e}", path.display()))?;
        if !meta.file_type().is_file() {
            return Err(format!("{} is not a regular file", path.display()));
        }
        let canon = fs::canonicalize(path)
            .map(|p| p.to_string_lossy().into_owned())
            .map_err(|e| format!("canonicalize {}: {e}", path.display()))?;
        if !is_path_strictly_under(&canon, parent_canon) {
            return Err(format!("{} escapes source directory", path.display()));
        }
        fs::remove_file(path).map_err(|e| format!("remove {}: {e}", path.display()))
    }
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
/// `!Send` because `SetThreadExecutionState` is thread-affine.
pub struct DisplayWakeGuard {
    #[cfg(windows)]
    active: bool,
    _not_send: PhantomData<*mut ()>,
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
            Self {
                active: true,
                _not_send: PhantomData,
            }
        }
        #[cfg(not(windows))]
        {
            Self {
                _not_send: PhantomData,
            }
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

/// Thread-affine, re-entrant RAII guard that impersonates the active interactive console user
/// whenever the host is running as `LocalSystem`, reverting via `RevertToSelf` only when the
/// outermost guard on the thread drops. Fails closed (`Err(())`) when running as `SYSTEM` with
/// no signed-in console user so `/fs/` never runs with `SYSTEM` privileges.
pub struct ConsoleUserImpersonationGuard {
    #[cfg(windows)]
    impersonating: bool,
    _not_send: PhantomData<*mut ()>,
}

#[cfg(windows)]
thread_local! {
    static IMPERSONATE_DEPTH: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl ConsoleUserImpersonationGuard {
    #[allow(clippy::result_unit_err)]
    pub fn enter_if_system() -> Result<Self, ()> {
        #[cfg(windows)]
        {
            if !is_running_as_system() {
                return Ok(Self {
                    impersonating: false,
                    _not_send: PhantomData,
                });
            }
            let depth = IMPERSONATE_DEPTH.with(|c| c.get());
            if depth == 0 {
                win_impl::impersonate_active_console_user()?;
            }
            IMPERSONATE_DEPTH.with(|c| c.set(depth + 1));
            Ok(Self {
                impersonating: true,
                _not_send: PhantomData,
            })
        }
        #[cfg(not(windows))]
        {
            Ok(Self {
                _not_send: PhantomData,
            })
        }
    }
}

impl Drop for ConsoleUserImpersonationGuard {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.impersonating {
            let next = IMPERSONATE_DEPTH.with(|c| {
                let d = c.get().saturating_sub(1);
                c.set(d);
                d
            });
            if next == 0 {
                win_impl::revert_impersonation();
            }
        }
    }
}

#[cfg(not(windows))]
pub fn is_running_as_system() -> bool {
    false
}

#[cfg(not(windows))]
pub fn is_running_as_admin() -> bool {
    false
}

#[cfg(not(windows))]
pub fn is_console_user_admin() -> bool {
    true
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
pub fn is_service_starting_or_running() -> bool {
    false
}

#[cfg(not(windows))]
pub fn is_foreground_window_elevated() -> bool {
    false
}

#[cfg(not(windows))]
pub fn query_input_desktop() -> InputDesktop {
    InputDesktop::Default
}

#[cfg(not(windows))]
pub fn sync_thread_to_input_desktop() -> InputDesktop {
    InputDesktop::Default
}

#[cfg(not(windows))]
pub fn active_console_user_home() -> Option<PathBuf> {
    None
}

#[cfg(not(windows))]
pub fn active_console_user_desktop() -> Option<PathBuf> {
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
    use std::cell::RefCell;
    use std::ffi::c_void;
    use std::io::Read;
    use std::os::windows::io::FromRawHandle;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::time::{Duration, Instant};

    use windows::core::{w, GUID, PCWSTR, PWSTR};
    use windows::Win32::Foundation::{
        CloseHandle, GetLastError, LocalFree, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS,
        ERROR_SERVICE_ALREADY_RUNNING, ERROR_SERVICE_DOES_NOT_EXIST, ERROR_SERVICE_EXISTS,
        ERROR_SUCCESS, HANDLE, HLOCAL, LUID, WAIT_FAILED, WAIT_OBJECT_0,
    };
    use windows::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, GetSecurityInfo, SetSecurityInfo,
        SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows::Win32::Security::{
        AdjustTokenPrivileges, CheckTokenMembership, CreateWellKnownSid, DuplicateTokenEx,
        GetSecurityDescriptorDacl, GetSecurityDescriptorGroup, GetSecurityDescriptorOwner,
        GetTokenInformation, ImpersonateLoggedOnUser, IsWellKnownSid, LookupPrivilegeValueW,
        RevertToSelf, SecurityImpersonation, SetTokenInformation, TokenElevation,
        TokenElevationType, TokenElevationTypeLimited, TokenLinkedToken, TokenPrimary,
        TokenSessionId, TokenUIAccess, WinBuiltinAdministratorsSid, WinLocalSystemSid, ACL,
        DACL_SECURITY_INFORMATION, GROUP_SECURITY_INFORMATION, LUID_AND_ATTRIBUTES,
        OWNER_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR,
        PSID, SECURITY_ATTRIBUTES, SE_PRIVILEGE_ENABLED, TOKEN_ADJUST_PRIVILEGES,
        TOKEN_ALL_ACCESS, TOKEN_DUPLICATE, TOKEN_ELEVATION, TOKEN_ELEVATION_TYPE,
        TOKEN_IMPERSONATE, TOKEN_LINKED_TOKEN, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows::Win32::Storage::FileSystem::{
        CreateDirectoryW, CreateFileW, FileDispositionInfo, GetFileInformationByHandle,
        GetFileType, GetFinalPathNameByHandleW, MoveFileExW, SetFileInformationByHandle,
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_GENERIC_READ, FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK, MOVEFILE_DELAY_UNTIL_REBOOT,
        MOVEFILE_REPLACE_EXISTING, OPEN_EXISTING, READ_CONTROL, WRITE_DAC, WRITE_OWNER,
    };
    use windows::Win32::System::Com::{
        CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED,
        COINIT_DISABLE_OLE1DDE,
    };
    use windows::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
    use windows::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows::Win32::System::LibraryLoader::{
        GetProcAddress, LoadLibraryExW, LOAD_LIBRARY_SEARCH_SYSTEM32,
    };
    use windows::Win32::System::Registry::{
        RegCloseKey, RegCreateKeyExW, RegGetValueW, RegSetValueExW, HKEY, HKEY_LOCAL_MACHINE,
        KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_OPTION_NON_VOLATILE, RRF_RT_REG_DWORD,
    };
    use windows::Win32::System::RemoteDesktop::{
        WTSGetActiveConsoleSessionId, WTSQueryUserToken,
    };
    use windows::Win32::System::Services::{
        ChangeServiceConfig2W, ChangeServiceConfigW, CloseServiceHandle, ControlService,
        CreateServiceW, DeleteService, OpenSCManagerW, OpenServiceW, QueryServiceStatusEx,
        RegisterServiceCtrlHandlerExW, SetServiceStatus, StartServiceCtrlDispatcherW,
        StartServiceW, SC_ACTION, SC_ACTION_RESTART, SC_HANDLE, SC_MANAGER_ALL_ACCESS,
        SC_MANAGER_CONNECT, SC_STATUS_PROCESS_INFO, SERVICE_ACCEPT_SESSIONCHANGE,
        SERVICE_ACCEPT_SHUTDOWN, SERVICE_ACCEPT_STOP, SERVICE_ALL_ACCESS, SERVICE_AUTO_START,
        SERVICE_CONFIG_DESCRIPTION, SERVICE_CONFIG_FAILURE_ACTIONS, SERVICE_CONTROL_INTERROGATE,
        SERVICE_CONTROL_SESSIONCHANGE, SERVICE_CONTROL_SHUTDOWN, SERVICE_CONTROL_STOP,
        SERVICE_DESCRIPTIONW, SERVICE_ERROR_NORMAL, SERVICE_FAILURE_ACTIONSW,
        SERVICE_QUERY_STATUS, SERVICE_RUNNING, SERVICE_START_PENDING, SERVICE_STATUS,
        SERVICE_STATUS_HANDLE, SERVICE_STATUS_PROCESS, SERVICE_STOP, SERVICE_STOPPED,
        SERVICE_STOP_PENDING, SERVICE_TABLE_ENTRYW, SERVICE_WIN32_OWN_PROCESS,
    };
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, GetThreadDesktop, GetUserObjectInformationW, OpenInputDesktop,
        SetThreadDesktop, DESKTOP_ACCESS_FLAGS, HDESK, UOI_NAME,
    };
    use windows::Win32::System::SystemInformation::GetSystemDirectoryW;
    use windows::Win32::System::Threading::{
        CreateEventW, CreateProcessAsUserW, GetCurrentProcess, GetCurrentThreadId, OpenProcess,
        OpenProcessToken, ResetEvent, SetEvent, TerminateProcess, WaitForMultipleObjects,
        WaitForSingleObject, CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, NORMAL_PRIORITY_CLASS,
        PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, STARTUPINFOW,
    };
    use windows::Win32::UI::Shell::{
        FOLDERID_Desktop, FOLDERID_Profile, FOLDERID_ProgramData, FOLDERID_ProgramFiles,
        SHGetKnownFolderPath, ShellExecuteW, KF_FLAG_DEFAULT,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, SW_HIDE,
    };

    const NO_CONSOLE_SESSION: u32 = 0xFFFF_FFFF;
    const SDDL_DATA_DIR: PCWSTR = w!("O:SYG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
    const SDDL_BIN_DIR: PCWSTR = w!("O:BAG:SYD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;GXGR;;;BU)");

    fn to_wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn known_folder(id: &GUID, token: Option<HANDLE>) -> Option<PathBuf> {
        unsafe {
            let pwstr = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, token).ok()?;
            let s = pwstr.to_string().ok();
            CoTaskMemFree(Some(pwstr.0 as *const c_void));
            s.filter(|p| !p.trim().is_empty()).map(PathBuf::from)
        }
    }

    pub fn known_program_files_dir() -> PathBuf {
        known_folder(&FOLDERID_ProgramFiles, None)
            .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
    }

    pub fn known_program_data_dir() -> PathBuf {
        known_folder(&FOLDERID_ProgramData, None)
            .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
    }

    fn system32_dir() -> PathBuf {
        unsafe {
            let mut buf = [0u16; 260];
            let n = GetSystemDirectoryW(Some(&mut buf)) as usize;
            if n > 0 && n < buf.len() {
                return PathBuf::from(String::from_utf16_lossy(&buf[..n]));
            }
        }
        PathBuf::from(r"C:\Windows\System32")
    }

    fn enable_current_token_privilege(priv_name: PCWSTR) -> bool {
        unsafe {
            let mut tok = HANDLE::default();
            if OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &mut tok,
            )
            .is_err()
            {
                return false;
            }
            let mut luid = LUID::default();
            let ok = if LookupPrivilegeValueW(PCWSTR::null(), priv_name, &mut luid).is_ok() {
                let tp = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: SE_PRIVILEGE_ENABLED,
                    }],
                };
                AdjustTokenPrivileges(tok, false, Some(&tp), 0, None, None).is_ok()
            } else {
                false
            };
            let _ = CloseHandle(tok);
            ok
        }
    }

    fn check_well_known_sid_on_token(
        token: Option<HANDLE>,
        sid_type: windows::Win32::Security::WELL_KNOWN_SID_TYPE,
    ) -> bool {
        unsafe {
            // 4-byte aligned SID storage (`SECURITY_MAX_SID_SIZE == 68`).
            let mut sid_buf = [0u32; 17];
            let mut sid_len = (sid_buf.len() * 4) as u32;
            let psid = PSID(sid_buf.as_mut_ptr() as *mut c_void);
            if CreateWellKnownSid(sid_type, None, Some(psid), &mut sid_len).is_err() {
                return false;
            }
            let mut is_member = windows::core::BOOL(0);
            if CheckTokenMembership(token, psid, &mut is_member).is_err() {
                return false;
            }
            is_member.as_bool()
        }
    }

    pub fn is_running_as_system() -> bool {
        static CACHED: OnceLock<bool> = OnceLock::new();
        *CACHED.get_or_init(|| check_well_known_sid_on_token(None, WinLocalSystemSid))
    }

    pub fn is_running_as_admin() -> bool {
        static CACHED: OnceLock<bool> = OnceLock::new();
        *CACHED.get_or_init(|| {
            is_running_as_system()
                || check_well_known_sid_on_token(None, WinBuiltinAdministratorsSid)
        })
    }

    /// Returns `true` when the active console user is a member of `BUILTIN\Administrators`
    /// (checking both the active token and UAC-linked admin token). Always returns `true` in
    /// per-user mode because the host already runs as the signed-in user.
    pub fn is_console_user_admin() -> bool {
        if !is_running_as_system() {
            return true;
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
            let mut imp_tok = HANDLE::default();
            let dup_ok = DuplicateTokenEx(
                user_tok,
                TOKEN_QUERY | TOKEN_IMPERSONATE,
                None,
                SecurityImpersonation,
                windows::Win32::Security::TokenImpersonation,
                &mut imp_tok,
            )
            .is_ok();
            let mut is_admin = dup_ok
                && check_well_known_sid_on_token(Some(imp_tok), WinBuiltinAdministratorsSid);
            if dup_ok {
                let _ = CloseHandle(imp_tok);
            }

            // Under UAC split-token, a logged-in Administrator's explorer token has
            // `TokenElevationTypeLimited`; inspect its linked elevated token.
            if !is_admin {
                let mut elev_type = TOKEN_ELEVATION_TYPE(0);
                let mut ret_len = 0u32;
                if GetTokenInformation(
                    user_tok,
                    TokenElevationType,
                    Some((&mut elev_type as *mut TOKEN_ELEVATION_TYPE) as *mut c_void),
                    std::mem::size_of::<TOKEN_ELEVATION_TYPE>() as u32,
                    &mut ret_len,
                )
                .is_ok()
                    && elev_type == TokenElevationTypeLimited
                {
                    let mut linked = TOKEN_LINKED_TOKEN::default();
                    let mut l_len = 0u32;
                    if GetTokenInformation(
                        user_tok,
                        TokenLinkedToken,
                        Some((&mut linked as *mut TOKEN_LINKED_TOKEN) as *mut c_void),
                        std::mem::size_of::<TOKEN_LINKED_TOKEN>() as u32,
                        &mut l_len,
                    )
                    .is_ok()
                        && !linked.LinkedToken.is_invalid()
                    {
                        let mut linked_imp = HANDLE::default();
                        if DuplicateTokenEx(
                            linked.LinkedToken,
                            TOKEN_QUERY | TOKEN_IMPERSONATE,
                            None,
                            SecurityImpersonation,
                            windows::Win32::Security::TokenImpersonation,
                            &mut linked_imp,
                        )
                        .is_ok()
                        {
                            is_admin = check_well_known_sid_on_token(
                                Some(linked_imp),
                                WinBuiltinAdministratorsSid,
                            );
                            let _ = CloseHandle(linked_imp);
                        }
                        let _ = CloseHandle(linked.LinkedToken);
                    }
                }
            }
            let _ = CloseHandle(user_tok);
            is_admin
        }
    }

    pub fn impersonate_active_console_user() -> Result<(), ()> {
        unsafe {
            let sid = WTSGetActiveConsoleSessionId();
            if sid == NO_CONSOLE_SESSION {
                return Err(());
            }
            let mut user_tok = HANDLE::default();
            if WTSQueryUserToken(sid, &mut user_tok).is_err() {
                return Err(());
            }
            let res = ImpersonateLoggedOnUser(user_tok);
            let _ = CloseHandle(user_tok);
            res.map_err(|_| ())
        }
    }

    pub fn revert_impersonation() {
        unsafe {
            let _ = RevertToSelf();
        }
    }

    fn final_path_for_handle(h: HANDLE) -> Result<String, String> {
        unsafe {
            let mut buf = vec![0u16; 512];
            let mut n = GetFinalPathNameByHandleW(h, &mut buf, FILE_NAME_NORMALIZED) as usize;
            if n == 0 {
                return Err("GetFinalPathNameByHandleW failed".into());
            }
            if n >= buf.len() {
                buf.resize(n + 1, 0);
                n = GetFinalPathNameByHandleW(h, &mut buf, FILE_NAME_NORMALIZED) as usize;
                if n == 0 || n >= buf.len() {
                    return Err("GetFinalPathNameByHandleW resized failed".into());
                }
            }
            Ok(String::from_utf16_lossy(&buf[..n]))
        }
    }

    pub fn canonical_non_reparse_dir(path: &Path) -> Result<String, String> {
        let wpath = to_wide(&path.to_string_lossy());
        unsafe {
            let h = CreateFileW(
                PCWSTR(wpath.as_ptr()),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .map_err(|e| format!("open dir {}: {e}", path.display()))?;
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            let valid = GetFileInformationByHandle(h, &mut info).is_ok()
                && (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) == 0
                && (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0;
            let res = if valid {
                final_path_for_handle(h)
            } else {
                Err(format!(
                    "{} is not a real directory (possible reparse point/junction)",
                    path.display()
                ))
            };
            let _ = CloseHandle(h);
            res
        }
    }

    /// Opens a file with `FILE_FLAG_OPEN_REPARSE_POINT`, rejects symlinks/reparse points and
    /// non-disk files, optionally verifies `GetFinalPathNameByHandleW` stays under `expected_parent`
    /// (defeating parent-directory junction swaps), and reads directly from that validated handle.
    pub fn read_regular_file_no_reparse_under(
        expected_parent: Option<&str>,
        path: &Path,
        max_bytes: u64,
    ) -> Result<Vec<u8>, String> {
        let wpath = to_wide(&path.to_string_lossy());
        unsafe {
            let h = CreateFileW(
                PCWSTR(wpath.as_ptr()),
                FILE_GENERIC_READ.0,
                FILE_SHARE_READ | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .map_err(|e| format!("open {}: {e}", path.display()))?;

            if GetFileType(h) != FILE_TYPE_DISK {
                let _ = CloseHandle(h);
                return Err(format!("{} is not a regular disk file", path.display()));
            }
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            if GetFileInformationByHandle(h, &mut info).is_err() {
                let _ = CloseHandle(h);
                return Err(format!("stat {}: GetFileInformationByHandle failed", path.display()));
            }
            if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
                || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0
            {
                let _ = CloseHandle(h);
                return Err(format!(
                    "{} is a directory or reparse point (refused)",
                    path.display()
                ));
            }
            if let Some(parent) = expected_parent {
                let actual = match final_path_for_handle(h) {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = CloseHandle(h);
                        return Err(e);
                    }
                };
                if !is_path_strictly_under(&actual, parent) {
                    let _ = CloseHandle(h);
                    return Err(format!(
                        "{} resolved outside validated parent directory (refused)",
                        path.display()
                    ));
                }
            }
            let size = ((info.nFileSizeHigh as u64) << 32) | (info.nFileSizeLow as u64);
            if size > max_bytes {
                let _ = CloseHandle(h);
                return Err(format!(
                    "{} exceeds maximum allowed size ({max_bytes} bytes)",
                    path.display()
                ));
            }
            let file = fs::File::from_raw_handle(h.0);
            let mut buf = Vec::with_capacity(size as usize);
            file.take(max_bytes + 1)
                .read_to_end(&mut buf)
                .map_err(|e| format!("read {}: {e}", path.display()))?;
            if (buf.len() as u64) > max_bytes {
                return Err(format!(
                    "{} grew past maximum allowed size ({max_bytes} bytes)",
                    path.display()
                ));
            }
            Ok(buf)
        }
    }

    pub fn read_regular_file_no_reparse(path: &Path, max_bytes: u64) -> Result<Vec<u8>, String> {
        read_regular_file_no_reparse_under(None, path, max_bytes)
    }

    pub fn delete_regular_file_no_reparse_under(
        expected_parent: &str,
        path: &Path,
    ) -> Result<(), String> {
        const DELETE_ACCESS: u32 = 0x0001_0000;
        let wpath = to_wide(&path.to_string_lossy());
        unsafe {
            let h = CreateFileW(
                PCWSTR(wpath.as_ptr()),
                DELETE_ACCESS | FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .map_err(|e| format!("open for delete {}: {e}", path.display()))?;
            let res = (|| -> Result<(), String> {
                if GetFileType(h) != FILE_TYPE_DISK {
                    return Err(format!("{} is not a regular disk file", path.display()));
                }
                let mut info = BY_HANDLE_FILE_INFORMATION::default();
                GetFileInformationByHandle(h, &mut info)
                    .map_err(|e| format!("stat {}: {e}", path.display()))?;
                if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
                    || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) != 0
                {
                    return Err(format!(
                        "{} is a directory or reparse point (refused)",
                        path.display()
                    ));
                }
                let actual = final_path_for_handle(h)?;
                if !is_path_strictly_under(&actual, expected_parent) {
                    return Err(format!(
                        "{} resolved outside validated parent directory (refused)",
                        path.display()
                    ));
                }
                let disp = FILE_DISPOSITION_INFO { DeleteFile: true };
                SetFileInformationByHandle(
                    h,
                    FileDispositionInfo,
                    (&disp as *const FILE_DISPOSITION_INFO) as *const c_void,
                    std::mem::size_of::<FILE_DISPOSITION_INFO>() as u32,
                )
                .map_err(|e| format!("delete {}: {e}", path.display()))
            })();
            let _ = CloseHandle(h);
            res
        }
    }

    fn verify_handle_owned_by_system_or_admin(h: HANDLE, path: &Path) -> Result<(), String> {
        unsafe {
            let mut owner_sid = PSID::default();
            let mut sd = PSECURITY_DESCRIPTOR::default();
            let err = GetSecurityInfo(
                h,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION,
                Some(&mut owner_sid),
                None,
                None,
                None,
                Some(&mut sd),
            );
            if err != ERROR_SUCCESS {
                return Err(format!("GetSecurityInfo({}): {err:?}", path.display()));
            }
            let trusted = !owner_sid.0.is_null()
                && (IsWellKnownSid(owner_sid, WinLocalSystemSid).as_bool()
                    || IsWellKnownSid(owner_sid, WinBuiltinAdministratorsSid).as_bool());
            if !sd.0.is_null() {
                let _ = LocalFree(Some(HLOCAL(sd.0)));
            }
            if !trusted {
                return Err(format!(
                    "refusing pre-existing {} not owned by SYSTEM or Administrators",
                    path.display()
                ));
            }
            Ok(())
        }
    }

    /// Rejects reparse points AND verifies any pre-existing file/dir inside `%ProgramData%\Darpan`
    /// is owned by `SYSTEM` or `Administrators` and locked with `SDDL_DATA_DIR`, preventing a
    /// standard user from pre-planting `host-auth.json` or `tailnet\tailscaled.state`.
    fn verify_and_lock_service_child_if_exists(path: &Path) -> Result<(), String> {
        let wpath = to_wide(&path.to_string_lossy());
        unsafe {
            let Ok(h) = CreateFileW(
                PCWSTR(wpath.as_ptr()),
                FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0 | WRITE_DAC.0 | WRITE_OWNER.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            ) else {
                return Ok(());
            };
            let res = (|| -> Result<(), String> {
                let mut info = BY_HANDLE_FILE_INFORMATION::default();
                GetFileInformationByHandle(h, &mut info)
                    .map_err(|e| format!("stat {}: {e}", path.display()))?;
                if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
                    return Err(format!("refusing reparse point/junction at {}", path.display()));
                }
                verify_handle_owned_by_system_or_admin(h, path)?;
                apply_sddl_to_handle(h, path, SDDL_DATA_DIR)
            })();
            let _ = CloseHandle(h);
            res
        }
    }

    fn apply_sddl_to_handle(h: HANDLE, path: &Path, sddl: PCWSTR) -> Result<(), String> {
        unsafe {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, SDDL_REVISION_1, &mut sd, None)
                .map_err(|e| format!("ConvertStringSecurityDescriptor: {e}"))?;
            struct SdGuard(PSECURITY_DESCRIPTOR);
            impl Drop for SdGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = LocalFree(Some(HLOCAL(self.0 .0)));
                    }
                }
            }
            let _sd_guard = SdGuard(sd);

            let mut owner_sid = PSID::default();
            let mut owner_defaulted = windows::core::BOOL(0);
            GetSecurityDescriptorOwner(sd, &mut owner_sid, &mut owner_defaulted)
                .map_err(|e| format!("GetSecurityDescriptorOwner: {e}"))?;

            let mut group_sid = PSID::default();
            let mut group_defaulted = windows::core::BOOL(0);
            GetSecurityDescriptorGroup(sd, &mut group_sid, &mut group_defaulted)
                .map_err(|e| format!("GetSecurityDescriptorGroup: {e}"))?;

            let mut dacl_present = windows::core::BOOL(0);
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut dacl_defaulted = windows::core::BOOL(0);
            GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted)
                .map_err(|e| format!("GetSecurityDescriptorDacl: {e}"))?;
            if !dacl_present.as_bool() || dacl.is_null() {
                return Err("SDDL did not produce a non-null DACL".into());
            }

            let err = SetSecurityInfo(
                h,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION
                    | GROUP_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                Some(owner_sid),
                Some(group_sid),
                Some(dacl),
                None,
            );
            if err != ERROR_SUCCESS {
                return Err(format!("SetSecurityInfo({}): {err:?}", path.display()));
            }
            Ok(())
        }
    }

    fn verify_service_data_tree(svc_data: &Path) -> Result<(), String> {
        ensure_secure_dir(svc_data, SDDL_DATA_DIR)?;
        for child in ["host-auth.json", "host.log", "host-ctl.json", "tailnet"] {
            verify_and_lock_service_child_if_exists(&svc_data.join(child))?;
        }
        let tn = svc_data.join("tailnet");
        for tn_child in ["tailscaled.state", "prefs.json", "serve.json", "runtime.json"] {
            verify_and_lock_service_child_if_exists(&tn.join(tn_child))?;
        }
        Ok(())
    }

    fn reject_if_reparse_point(path: &Path) -> Result<(), String> {
        let wpath = to_wide(&path.to_string_lossy());
        unsafe {
            let Ok(h) = CreateFileW(
                PCWSTR(wpath.as_ptr()),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            ) else {
                return Ok(());
            };
            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            let is_reparse = GetFileInformationByHandle(h, &mut info).is_ok()
                && (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0;
            let _ = CloseHandle(h);
            if is_reparse {
                return Err(format!("refusing reparse point/junction at {}", path.display()));
            }
            Ok(())
        }
    }

    /// Creates or validates `path` (rejecting junctions/reparse points) and atomically applies
    /// owner, group, and protected DACL from `sddl` via handle-based `SetSecurityInfo`.
    fn ensure_secure_dir(path: &Path, sddl: PCWSTR) -> Result<(), String> {
        let _ = enable_current_token_privilege(w!("SeTakeOwnershipPrivilege"));
        let _ = enable_current_token_privilege(w!("SeRestorePrivilege"));

        unsafe {
            let mut sd = PSECURITY_DESCRIPTOR::default();
            ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl, SDDL_REVISION_1, &mut sd, None)
                .map_err(|e| format!("ConvertStringSecurityDescriptor: {e}"))?;

            struct SdGuard(PSECURITY_DESCRIPTOR);
            impl Drop for SdGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = LocalFree(Some(HLOCAL(self.0 .0)));
                    }
                }
            }
            let _sd_guard = SdGuard(sd);

            let mut owner_sid = PSID::default();
            let mut owner_defaulted = windows::core::BOOL(0);
            GetSecurityDescriptorOwner(sd, &mut owner_sid, &mut owner_defaulted)
                .map_err(|e| format!("GetSecurityDescriptorOwner: {e}"))?;

            let mut group_sid = PSID::default();
            let mut group_defaulted = windows::core::BOOL(0);
            GetSecurityDescriptorGroup(sd, &mut group_sid, &mut group_defaulted)
                .map_err(|e| format!("GetSecurityDescriptorGroup: {e}"))?;

            let mut dacl_present = windows::core::BOOL(0);
            let mut dacl: *mut ACL = std::ptr::null_mut();
            let mut dacl_defaulted = windows::core::BOOL(0);
            GetSecurityDescriptorDacl(sd, &mut dacl_present, &mut dacl, &mut dacl_defaulted)
                .map_err(|e| format!("GetSecurityDescriptorDacl: {e}"))?;
            if !dacl_present.as_bool() || dacl.is_null() {
                return Err("SDDL did not produce a non-null DACL".into());
            }

            let sa = SECURITY_ATTRIBUTES {
                nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: sd.0,
                bInheritHandle: windows::core::BOOL(0),
            };
            let wpath = to_wide(&path.to_string_lossy());
            let mut already_existed = false;
            if let Err(e) = CreateDirectoryW(PCWSTR(wpath.as_ptr()), Some(&sa)) {
                if e.code() == ERROR_ALREADY_EXISTS.to_hresult() {
                    already_existed = true;
                } else {
                    return Err(format!("CreateDirectoryW({}): {e}", path.display()));
                }
            }

            let h = CreateFileW(
                PCWSTR(wpath.as_ptr()),
                FILE_READ_ATTRIBUTES.0 | READ_CONTROL.0 | WRITE_DAC.0 | WRITE_OWNER.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
            .map_err(|e| format!("open dir {}: {e}", path.display()))?;

            let mut info = BY_HANDLE_FILE_INFORMATION::default();
            let info_res = GetFileInformationByHandle(h, &mut info);
            if info_res.is_err()
                || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT.0) != 0
                || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY.0) == 0
            {
                let _ = CloseHandle(h);
                return Err(format!(
                    "{} is not a real directory (possible reparse point/junction)",
                    path.display()
                ));
            }

            if already_existed {
                if let Err(e) = verify_handle_owned_by_system_or_admin(h, path) {
                    let _ = CloseHandle(h);
                    return Err(e);
                }
            }

            let err = SetSecurityInfo(
                h,
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION
                    | GROUP_SECURITY_INFORMATION
                    | DACL_SECURITY_INFORMATION
                    | PROTECTED_DACL_SECURITY_INFORMATION,
                Some(owner_sid),
                Some(group_sid),
                Some(dacl),
                None,
            );
            let _ = CloseHandle(h);
            if err != ERROR_SUCCESS {
                return Err(format!("SetSecurityInfo({}): {err:?}", path.display()));
            }
            Ok(())
        }
    }

    fn write_binary_atomic(dst_dir: &Path, filename: &str, bytes: &[u8]) -> Result<PathBuf, String> {
        let final_path = dst_dir.join(filename);
        reject_if_reparse_point(&final_path)?;
        let tmp_path = dst_dir.join(format!(
            ".{filename}.tmp-{}",
            crate::hex_encode(&crate::random_bytes::<6>())
        ));
        write_file_create_new(&tmp_path, bytes)?;
        let w_tmp = to_wide(&tmp_path.to_string_lossy());
        let w_dst = to_wide(&final_path.to_string_lossy());
        let ok = unsafe {
            MoveFileExW(
                PCWSTR(w_tmp.as_ptr()),
                PCWSTR(w_dst.as_ptr()),
                MOVEFILE_REPLACE_EXISTING,
            )
        };
        if let Err(e) = ok {
            let _ = fs::remove_file(&tmp_path);
            return Err(format!("install {}: {e}", final_path.display()));
        }
        Ok(final_path)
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

    pub fn is_service_starting_or_running() -> bool {
        matches!(
            query_service_state(),
            Some(s) if s == SERVICE_START_PENDING.0 || s == SERVICE_RUNNING.0
        )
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

    struct ThreadDesktopOwner {
        owned: Option<HDESK>,
        original: Option<HDESK>,
    }

    impl Drop for ThreadDesktopOwner {
        fn drop(&mut self) {
            unsafe {
                if let Some(orig) = self.original {
                    let _ = SetThreadDesktop(orig);
                }
                if let Some(h) = self.owned.take() {
                    let _ = CloseDesktop(h);
                }
            }
        }
    }

    thread_local! {
        static THREAD_DESK: RefCell<ThreadDesktopOwner> = const {
            RefCell::new(ThreadDesktopOwner {
                owned: None,
                original: None,
            })
        };
    }

    /// Opens the currently active input desktop with the highest available access rights
    /// (`MAXIMUM_ALLOWED`, falling back to full desktop rights and minimal switch/IO rights)
    /// so `SetThreadDesktop`, `BitBlt`, and `SendInput` work reliably on both `Default` and
    /// `Winlogon` (UAC / Lock Screen).
    unsafe fn open_active_input_desktop() -> Option<HDESK> {
        // MAXIMUM_ALLOWED (0x0200_0000), DESKTOP_ALL_ACCESS (0x000F_01FF), READ|WRITE|SWITCH (0x0181).
        for mask in [0x0200_0000u32, 0x000F_01FFu32, 0x0181u32] {
            if let Ok(h) = OpenInputDesktop(Default::default(), false, DESKTOP_ACCESS_FLAGS(mask)) {
                return Some(h);
            }
        }
        None
    }

    /// Read-only probe of the active Win32 input desktop (`Default` vs `Secure`/`Winlogon`).
    /// Does NOT call `SetThreadDesktop`, so it is safe to call from any thread (including
    /// threads owning DXGI / COM / Media Foundation encoder objects).
    pub fn query_input_desktop() -> InputDesktop {
        unsafe {
            let Some(h_in) = open_active_input_desktop() else {
                return InputDesktop::Unavailable;
            };
            let name = desktop_name(h_in).filter(|n| !n.is_empty());
            let _ = CloseDesktop(h_in);
            match name {
                Some(n) if n.eq_ignore_ascii_case("Default") => InputDesktop::Default,
                Some(_) => InputDesktop::Secure,
                None => InputDesktop::Unavailable,
            }
        }
    }

    /// Attaches the current windowless worker thread to the active Win32 input desktop
    /// (`Default` vs `Winlogon` for UAC / Lock Screen) without leaking `HDESK` handles.
    ///
    /// SAFETY: Must ONLY be called on dedicated worker threads that own zero HWNDs, hooks,
    /// or COM/D3D/Media Foundation objects (otherwise `SetThreadDesktop` fails with `ERROR_BUSY`).
    pub fn sync_thread_to_input_desktop() -> InputDesktop {
        unsafe {
            let Some(h_in) = open_active_input_desktop() else {
                return InputDesktop::Unavailable;
            };
            let Some(in_name) = desktop_name(h_in).filter(|n| !n.is_empty()) else {
                let _ = CloseDesktop(h_in);
                return InputDesktop::Unavailable;
            };
            let cur = GetThreadDesktop(GetCurrentThreadId()).ok();
            let cur_name = cur.and_then(desktop_name).unwrap_or_default();
            if in_name.eq_ignore_ascii_case(&cur_name) {
                let _ = CloseDesktop(h_in);
            } else if SetThreadDesktop(h_in).is_ok() {
                // Close previous owned handle only AFTER SetThreadDesktop switched away from it.
                THREAD_DESK.with(|cell| {
                    let mut st = cell.borrow_mut();
                    if st.original.is_none() {
                        st.original = cur;
                    }
                    if let Some(prev) = st.owned.replace(h_in) {
                        let _ = CloseDesktop(prev);
                    }
                });
            } else {
                let _ = CloseDesktop(h_in);
                return InputDesktop::Unavailable;
            }
            if in_name.eq_ignore_ascii_case("Default") {
                InputDesktop::Default
            } else {
                InputDesktop::Secure
            }
        }
    }

    fn active_console_user_known_folder(id: &GUID) -> Option<PathBuf> {
        unsafe {
            let sid = WTSGetActiveConsoleSessionId();
            if sid == NO_CONSOLE_SESSION {
                return None;
            }
            let mut tok = HANDLE::default();
            if WTSQueryUserToken(sid, &mut tok).is_err() {
                return None;
            }
            let out = known_folder(id, Some(tok));
            let _ = CloseHandle(tok);
            out
        }
    }

    /// Resolves the active console user's home profile directory when running as `SYSTEM`.
    pub fn active_console_user_home() -> Option<PathBuf> {
        active_console_user_known_folder(&FOLDERID_Profile)
    }

    /// Resolves the active console user's Desktop directory (including OneDrive redirection) when
    /// running as `SYSTEM`.
    pub fn active_console_user_desktop() -> Option<PathBuf> {
        active_console_user_known_folder(&FOLDERID_Desktop)
    }

    /// Opens an `https://` URL in the active console user's default browser using the user's
    /// non-elevated token and user environment block (never spawns a browser process as `SYSTEM`).
    pub fn open_url_as_console_user(url: &str) -> bool {
        if !is_safe_console_https_url(url) {
            return false;
        }
        let _ = enable_current_token_privilege(w!("SeAssignPrimaryTokenPrivilege"));
        let _ = enable_current_token_privilege(w!("SeIncreaseQuotaPrivilege"));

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

            let mut env_block: *mut c_void = std::ptr::null_mut();
            let has_env =
                CreateEnvironmentBlock(&mut env_block, Some(primary_tok), false).is_ok();
            let cwd_opt = known_folder(&FOLDERID_Profile, Some(primary_tok));
            let w_cwd = cwd_opt.as_ref().map(|p| to_wide(&p.to_string_lossy()));

            let rundll = system32_dir().join("rundll32.exe");
            let rundll_s = rundll.to_string_lossy();
            let app = to_wide(&rundll_s);
            let mut cmdline = to_wide(&format!(
                "\"{rundll_s}\" url.dll,FileProtocolHandler {url}"
            ));
            let mut desktop = to_wide(r"winsta0\default");
            let mut si = STARTUPINFOW::default();
            si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
            si.lpDesktop = PWSTR(desktop.as_mut_ptr());
            let mut pi = PROCESS_INFORMATION::default();
            let flags = if has_env {
                NORMAL_PRIORITY_CLASS | CREATE_UNICODE_ENVIRONMENT
            } else {
                NORMAL_PRIORITY_CLASS
            };
            let ok = CreateProcessAsUserW(
                Some(primary_tok),
                PCWSTR(app.as_ptr()),
                Some(PWSTR(cmdline.as_mut_ptr())),
                None,
                None,
                false,
                flags,
                if has_env { Some(env_block) } else { None },
                w_cwd
                    .as_ref()
                    .map(|v| PCWSTR(v.as_ptr()))
                    .unwrap_or(PCWSTR::null()),
                &si,
                &mut pi,
            )
            .is_ok();
            if has_env && !env_block.is_null() {
                let _ = DestroyEnvironmentBlock(env_block);
            }
            let _ = CloseHandle(primary_tok);
            if ok {
                let _ = CloseHandle(pi.hThread);
                let _ = CloseHandle(pi.hProcess);
            }
            ok
        }
    }

    /// Ensures `HKLM\SOFTWARE\Microsoft\Windows\CurrentVersion\Policies\System\SoftwareSASGeneration`
    /// allows services (bit 1) so `SendSAS(FALSE)` works for remote Ctrl+Alt+Del on the lock screen.
    fn enable_software_sas_policy() {
        unsafe {
            let subkey = w!("SOFTWARE\\Microsoft\\Windows\\CurrentVersion\\Policies\\System");
            let val_name = w!("SoftwareSASGeneration");
            let mut hkey = HKEY::default();
            if RegCreateKeyExW(
                HKEY_LOCAL_MACHINE,
                subkey,
                None,
                PCWSTR::null(),
                REG_OPTION_NON_VOLATILE,
                KEY_QUERY_VALUE | KEY_SET_VALUE,
                None,
                &mut hkey,
                None,
            ) != ERROR_SUCCESS
            {
                return;
            }
            let mut cur: u32 = 0;
            let mut size = std::mem::size_of::<u32>() as u32;
            let _ = RegGetValueW(
                hkey,
                PCWSTR::null(),
                val_name,
                RRF_RT_REG_DWORD,
                None,
                Some((&mut cur as *mut u32) as *mut c_void),
                Some(&mut size),
            );
            let next = cur | 1;
            if next != cur {
                let bytes = next.to_le_bytes();
                let _ = RegSetValueExW(hkey, val_name, None, REG_DWORD, Some(&bytes));
            }
            let _ = RegCloseKey(hkey);
        }
    }

    /// Invokes `sas.dll!SendSAS(FALSE)` when running as `SYSTEM` so a remote viewer sending
    /// Ctrl+Alt+Del can unlock a Windows sign-in screen. Loaded once from System32 only.
    pub fn send_sas_if_system() -> bool {
        if !is_running_as_system() {
            return false;
        }
        type SendSasFn = extern "system" fn(windows::core::BOOL);
        static SEND_SAS: OnceLock<Option<SendSasFn>> = OnceLock::new();
        let func = *SEND_SAS.get_or_init(|| unsafe {
            let hmod = LoadLibraryExW(w!("sas.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32).ok()?;
            let proc = GetProcAddress(hmod, windows::core::s!("SendSAS"))?;
            Some(std::mem::transmute::<_, SendSasFn>(proc))
        });
        if let Some(f) = func {
            f(windows::core::BOOL(0));
            true
        } else {
            false
        }
    }

    fn post_loopback_shutdown_from_json(json_path: &Path, endpoint: &str) {
        let Ok(bytes) = read_regular_file_no_reparse(json_path, 64 * 1024) else {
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
        if !crate::control::is_safe_bearer_token(tok) {
            return;
        }
        let Some(host_port) = crate::control::parse_loopback_host_port(ctl) else {
            return;
        };
        if let Ok(mut s) = std::net::TcpStream::connect(&host_port) {
            let _ = s.set_write_timeout(Some(Duration::from_secs(1)));
            let _ = s.set_read_timeout(Some(Duration::from_secs(1)));
            let req = format!(
                "POST {endpoint} HTTP/1.1\r\nHost: {host_port}\r\nAuthorization: Bearer {tok}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
            );
            let _ = s.write_all(req.as_bytes());
            let _ = s.flush();
            std::thread::sleep(Duration::from_millis(400));
        }
    }

    fn shutdown_existing_host_via_ctl(dir: &Path) {
        post_loopback_shutdown_from_json(&dir.join("host-ctl.json"), "/ctl/shutdown");
    }

    fn shutdown_sidecar_via_runtime(dir: &Path) {
        post_loopback_shutdown_from_json(
            &dir.join("tailnet").join("runtime.json"),
            "/shutdown",
        );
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

    fn shell_execute_runas(params: &str) -> Result<(), String> {
        if is_running_as_system() {
            return Err("ShellExecuteW must not be called as LocalSystem".into());
        }
        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let w_exe = to_wide(&exe.to_string_lossy());
        let w_params = to_wide(params);
        unsafe {
            let com = CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE);
            let h = ShellExecuteW(
                None,
                w!("runas"),
                PCWSTR(w_exe.as_ptr()),
                PCWSTR(w_params.as_ptr()),
                PCWSTR::null(),
                SW_HIDE,
            );
            if com.is_ok() {
                CoUninitialize();
            }
            if (h.0 as isize) <= 32 {
                return Err(format!(
                    "UAC elevation cancelled or failed (code {})",
                    h.0 as isize
                ));
            }
        }
        Ok(())
    }

    pub fn request_elevated_service_install(migrate_from: &Path) -> Result<(), String> {
        let clean = migrate_from
            .to_string_lossy()
            .replace('"', "")
            .trim_end_matches('\\')
            .to_string();
        let params = format!("--install-service --migrate-from \"{clean}\"");
        shell_execute_runas(&params)
    }

    pub fn request_elevated_service_uninstall() -> Result<(), String> {
        shell_execute_runas("--uninstall-service")
    }

    fn remove_file_or_schedule_reboot(path: &Path) {
        if fs::remove_file(path).is_err() && path.exists() {
            let w_path = to_wide(&path.to_string_lossy());
            unsafe {
                let _ = MoveFileExW(
                    PCWSTR(w_path.as_ptr()),
                    PCWSTR::null(),
                    MOVEFILE_DELAY_UNTIL_REBOOT,
                );
            }
        }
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

        // 2) Validate & atomically install binaries into ACL-locked %ProgramFiles%\Darpan\service\.
        let current_exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        let src_dir = current_exe
            .parent()
            .ok_or("cannot determine darpan-host.exe directory")?;
        let full_app_present = src_dir.join("Darpan.exe").is_file();

        let pf_darpan = known_program_files_dir().join("Darpan");
        ensure_secure_dir(&pf_darpan, SDDL_BIN_DIR)?;
        let dst_dir = service_install_dir();
        ensure_secure_dir(&dst_dir, SDDL_BIN_DIR)?;

        const MAX_BIN_BYTES: u64 = 96 * 1024 * 1024;
        let dst_host = dst_dir.join("darpan-host.exe");
        if current_exe != dst_host {
            let host_bytes = read_regular_file_no_reparse(&current_exe, MAX_BIN_BYTES)?;
            if host_bytes.len() < 64 || &host_bytes[..2] != b"MZ" {
                return Err("darpan-host.exe is not a valid Windows PE binary".into());
            }
            write_binary_atomic(&dst_dir, "darpan-host.exe", &host_bytes)?;
        }

        let src_net = src_dir.join("darpan-net.exe");
        let dst_net = dst_dir.join("darpan-net.exe");
        if src_net != dst_net && src_net.exists() {
            let net_bytes = read_regular_file_no_reparse(&src_net, MAX_BIN_BYTES)?;
            verify_net_binary_bytes(&net_bytes, EXPECTED_NET_SHA256)?;
            write_binary_atomic(&dst_dir, "darpan-net.exe", &net_bytes)?;
        }

        // 3) Create/lock %ProgramData%\Darpan (owner=SYSTEM, protected DACL SYSTEM+Administrators),
        //    verifying any pre-existing directory & children are already SYSTEM/Admin-owned, and
        //    migrate host-auth.json (+ tailnet state ONLY on Host-Only installs).
        let svc_data = service_data_dir();
        verify_service_data_tree(&svc_data)?;
        if let Some(src) = migrate_from {
            let migrate_tailnet = !full_app_present;
            if migrate_tailnet {
                shutdown_sidecar_via_runtime(src);
            }
            let _ = migrate_user_state_if_needed(src, &svc_data, migrate_tailnet)?;
            verify_service_data_tree(&svc_data)?;
        }

        // 4) Enable SoftwareSASGeneration policy bit 1 so SendSAS(FALSE) works for remote Ctrl+Alt+Del.
        enable_software_sas_policy();

        // 5) Remove per-user HKCU autostart so user-mode doesn't collide with the boot service.
        let _ = crate::control::set_autostart(false);

        // 6) Register or update DarpanHost SCM service as LocalSystem + auto-restart recovery.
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
                w!("LocalSystem"),
                PCWSTR::null(),
            ) {
                Ok(h) => h,
                Err(e) if e.code() == ERROR_SERVICE_EXISTS.to_hresult() => {
                    let h = OpenServiceW(scm, PCWSTR(w_name.as_ptr()), SERVICE_ALL_ACCESS)
                        .map_err(|e2| {
                            let _ = CloseServiceHandle(scm);
                            format!("OpenServiceW existing: {e2}")
                        })?;
                    if let Err(e2) = ChangeServiceConfigW(
                        h,
                        SERVICE_WIN32_OWN_PROCESS,
                        SERVICE_AUTO_START,
                        SERVICE_ERROR_NORMAL,
                        PCWSTR(w_bin.as_ptr()),
                        PCWSTR::null(),
                        None,
                        PCWSTR::null(),
                        w!("LocalSystem"),
                        PCWSTR::null(),
                        PCWSTR(w_disp.as_ptr()),
                    ) {
                        let _ = CloseServiceHandle(h);
                        let _ = CloseServiceHandle(scm);
                        return Err(format!("ChangeServiceConfigW: {e2}"));
                    }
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
        let self_is_service = is_running_as_system();
        let dir = service_install_dir();
        unsafe {
            let scm = OpenSCManagerW(PCWSTR::null(), PCWSTR::null(), SC_MANAGER_ALL_ACCESS)
                .map_err(|e| format!("OpenSCManagerW: {e}"))?;
            let w_name = to_wide(SERVICE_NAME);
            let res = match OpenServiceW(scm, PCWSTR(w_name.as_ptr()), SERVICE_ALL_ACCESS) {
                Ok(svc) => {
                    // Mark service deleted FIRST when invoked from inside the running service
                    // worker so SCM removes it even if stopping terminates this process.
                    if self_is_service {
                        let del = DeleteService(svc).map_err(|e| format!("DeleteService: {e}"));
                        remove_file_or_schedule_reboot(&dir.join("darpan-host.exe"));
                        remove_file_or_schedule_reboot(&dir.join("darpan-net.exe"));
                        let mut st = SERVICE_STATUS::default();
                        let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
                        let _ = CloseServiceHandle(svc);
                        del
                    } else {
                        let mut st = SERVICE_STATUS::default();
                        let _ = ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
                        wait_service_stopped(svc, Duration::from_secs(10));
                        let del = DeleteService(svc).map_err(|e| format!("DeleteService: {e}"));
                        let _ = CloseServiceHandle(svc);
                        del
                    }
                }
                Err(e) if e.code() == ERROR_SERVICE_DOES_NOT_EXIST.to_hresult() => Ok(()),
                Err(e) => Err(format!("OpenServiceW: {e}")),
            };
            let _ = CloseServiceHandle(scm);
            res?;
        }
        if !self_is_service {
            remove_file_or_schedule_reboot(&dir.join("darpan-host.exe"));
            remove_file_or_schedule_reboot(&dir.join("darpan-net.exe"));
        }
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

    fn report_status_direct(
        status_handle: SERVICE_STATUS_HANDLE,
        state: u32,
        exit_code: u32,
        wait_hint_ms: u32,
        checkpoint: u32,
    ) {
        let controls = if state == SERVICE_RUNNING.0 {
            SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN | SERVICE_ACCEPT_SESSIONCHANGE
        } else {
            0
        };
        let st = SERVICE_STATUS {
            dwServiceType: SERVICE_WIN32_OWN_PROCESS,
            dwCurrentState: windows::Win32::System::Services::SERVICE_STATUS_CURRENT_STATE(state),
            dwControlsAccepted: controls,
            dwWin32ExitCode: exit_code,
            dwServiceSpecificExitCode: 0,
            dwCheckPoint: checkpoint,
            dwWaitHint: wait_hint_ms,
        };
        unsafe {
            let _ = SetServiceStatus(status_handle, &st);
        }
    }

    fn report_status(state: u32, exit_code: u32, wait_hint_ms: u32) {
        let guard = SVC_RT.lock().unwrap();
        let Some(rt) = guard.as_ref() else { return };
        let cp = if state == SERVICE_RUNNING.0 || state == SERVICE_STOPPED.0 {
            0
        } else {
            rt.checkpoint.fetch_add(1, Ordering::AcqRel) + 1
        };
        report_status_direct(rt.status_handle, state, exit_code, wait_hint_ms, cp);
    }

    unsafe extern "system" fn service_ctrl_handler(
        ctrl: u32,
        _event_type: u32,
        _event_data: *mut c_void,
        _context: *mut c_void,
    ) -> u32 {
        match ctrl {
            SERVICE_CONTROL_STOP | SERVICE_CONTROL_SHUTDOWN => {
                // Report SERVICE_STOP_PENDING BEFORE signaling stop_event so service_main cannot
                // race ahead and report SERVICE_STOPPED before SERVICE_STOP_PENDING.
                report_status(SERVICE_STOP_PENDING.0, 0, 8_000);
                if let Some(rt) = SVC_RT.lock().unwrap().as_ref() {
                    rt.stopping.store(true, Ordering::Release);
                    let _ = SetEvent(rt.stop_event);
                }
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

    fn create_kill_on_close_job() -> Option<HANDLE> {
        unsafe {
            let job = CreateJobObjectW(None, PCWSTR::null()).ok()?;
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            if SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&info as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION) as *const c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
            .is_err()
            {
                let _ = CloseHandle(job);
                return None;
            }
            Some(job)
        }
    }

    /// Spawns `--service-worker` in the target active console session with a duplicated
    /// `LocalSystem` token + `TokenUIAccess = 1` inside the supervisor's kill-on-close Job Object.
    fn spawn_console_worker(
        session_id: u32,
        data_dir: &Path,
        job: Option<HANDLE>,
    ) -> Result<HANDLE, String> {
        let _ = enable_current_token_privilege(w!("SeAssignPrimaryTokenPrivilege"));
        let _ = enable_current_token_privilege(w!("SeIncreaseQuotaPrivilege"));

        let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
        unsafe {
            let mut self_tok = HANDLE::default();
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ALL_ACCESS,
                &mut self_tok,
            )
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
            if let Some(j) = job {
                let _ = AssignProcessToJobObject(j, pi.hProcess);
            }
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
            report_status_direct(sh, SERVICE_STOPPED.0, 1, 0, 0);
            return;
        };
        let Ok(sess_ev) = CreateEventW(None, true, false, PCWSTR::null()) else {
            let _ = CloseHandle(stop_ev);
            report_status_direct(sh, SERVICE_STOPPED.0, 1, 0, 0);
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
        // Security: fail closed if %ProgramData%\Darpan or any pre-existing child is untrusted.
        if verify_service_data_tree(&data_dir).is_err() {
            report_status(SERVICE_STOPPED.0, ERROR_ACCESS_DENIED.0, 0);
            let _ = SVC_RT.lock().unwrap().take();
            let _ = CloseHandle(sess_ev);
            let _ = CloseHandle(stop_ev);
            return;
        }
        let job = create_kill_on_close_job();
        crate::control::append_host_log(
            &data_dir,
            "Windows Service supervisor started (LocalSystem)",
        );
        report_status(SERVICE_RUNNING.0, 0, 0);

        let mut active_child: Option<(u32, HANDLE, Instant)> = None;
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
            if let Some((child_sid, h_child, _)) = active_child {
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
                match spawn_console_worker(console_sid, &data_dir, job) {
                    Ok(h_child) => {
                        crate::control::append_host_log(
                            &data_dir,
                            &format!("service supervisor: spawned elevated worker in session {console_sid}"),
                        );
                        active_child = Some((console_sid, h_child, Instant::now()));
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
                        if wr == WAIT_FAILED {
                            std::thread::sleep(Duration::from_secs(1));
                        }
                        continue;
                    }
                }
            }

            // Zero-idle wait until STOP, SESSIONCHANGE, or worker exit.
            if let Some((_, h_child, started)) = active_child {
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
                    if w2 == WAIT_FAILED {
                        std::thread::sleep(Duration::from_secs(1));
                    }
                } else if wr == WAIT_FAILED {
                    std::thread::sleep(Duration::from_secs(1));
                }
            } else {
                // No active console session yet; block at 0% CPU until SESSIONCHANGE or STOP.
                let handles = [stop_ev, sess_ev];
                let wr = WaitForMultipleObjects(&handles, false, 0xFFFF_FFFF);
                if wr == WAIT_OBJECT_0 {
                    break;
                }
                if wr == WAIT_FAILED {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
        }

        if let Some((_, h_child, _)) = active_child.take() {
            stop_worker_gracefully(h_child, &data_dir);
        }
        if let Some(j) = job {
            let _ = CloseHandle(j);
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
    active_console_user_desktop, active_console_user_home, install_service,
    is_console_user_admin, is_foreground_window_elevated, is_running_as_admin,
    is_running_as_system, is_service_installed, is_service_running,
    is_service_starting_or_running, open_url_as_console_user, query_input_desktop,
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
    fn migration_allowlist_only_permits_known_persistent_files() {
        assert!(is_safe_migration_tailnet_file("tailscaled.state"));
        assert!(is_safe_migration_tailnet_file("prefs.json"));
        assert!(is_safe_migration_tailnet_file("serve.json"));
        assert!(!is_safe_migration_tailnet_file("runtime.json"));
        assert!(!is_safe_migration_tailnet_file("tailnet.lock"));
        assert!(!is_safe_migration_tailnet_file("state.tmp"));
        assert!(!is_safe_migration_tailnet_file("unknown.bin"));
        assert!(!is_safe_migration_tailnet_file(".."));
        assert!(!is_safe_migration_tailnet_file("a/b"));
        assert!(!is_safe_migration_tailnet_file("a\\b"));
    }

    #[test]
    fn verify_net_binary_rejects_non_pe_and_hash_mismatch() {
        assert!(verify_net_binary_bytes(b"not-a-pe", None).is_err());
        let mut fake_pe = vec![0u8; 128];
        fake_pe[0] = b'M';
        fake_pe[1] = b'Z';
        assert!(verify_net_binary_bytes(&fake_pe, None).is_ok());
        let good_hash = crate::hex_encode(&Sha256::digest(&fake_pe));
        assert!(verify_net_binary_bytes(&fake_pe, Some(&good_hash)).is_ok());
        assert!(verify_net_binary_bytes(&fake_pe, Some(&"0".repeat(64))).is_err());
    }

    #[test]
    fn console_https_url_validation() {
        assert!(is_safe_console_https_url("https://login.tailscale.com/a/1234"));
        assert!(!is_safe_console_https_url("http://login.tailscale.com/a/1234"));
        assert!(!is_safe_console_https_url("file:///C:/Windows/cmd.exe"));
        assert!(!is_safe_console_https_url("https://example.com/?a=1&b=2"));
        assert!(!is_safe_console_https_url("https://example.com/a b"));
    }

    #[test]
    fn migrate_user_state_moves_tailnet_for_host_only_and_skips_for_full_app() {
        let base = std::env::temp_dir().join(format!(
            "darpan-svc-migrate-test-{}",
            crate::hex_encode(&crate::random_bytes::<6>())
        ));
        // 1) Host-only install migrates auth + moves tailscaled.state so node key isn't duplicated.
        let src = base.join("user-hostonly");
        let dst = base.join("programdata-hostonly");
        fs::create_dir_all(src.join("tailnet")).unwrap();
        let auth_json = r#"{"salt":"AAAA","iter":200000,"key":"BBBB","set":1}"#;
        fs::write(src.join("host-auth.json"), auth_json).unwrap();
        fs::write(src.join("tailnet").join("tailscaled.state"), b"state1").unwrap();
        fs::write(src.join("tailnet").join("runtime.json"), b"ephemeral").unwrap();
        fs::write(src.join("tailnet").join("random.dat"), b"ignored").unwrap();

        let copied = migrate_user_state_if_needed(&src, &dst, true).unwrap();
        assert!(copied);
        assert!(dst.join("host-auth.json").is_file());
        assert_eq!(
            fs::read_to_string(dst.join("tailnet").join("tailscaled.state")).unwrap(),
            "state1"
        );
        // Source tailscaled.state removed after moving ownership; ephemeral/unknown files skipped.
        assert!(!src.join("tailnet").join("tailscaled.state").exists());
        assert!(!dst.join("tailnet").join("runtime.json").exists());
        assert!(!dst.join("tailnet").join("random.dat").exists());

        // Second run must not clobber existing migrated files.
        fs::write(src.join("host-auth.json"), b"{\"salt\":\"CCCC\",\"iter\":1,\"key\":\"DDDD\",\"set\":2}").unwrap();
        assert!(!migrate_user_state_if_needed(&src, &dst, true).unwrap());

        // 2) Full-App install migrates ONLY host-auth.json so Darpan.exe keeps its own tailnet node.
        let src2 = base.join("user-full");
        let dst2 = base.join("programdata-full");
        fs::create_dir_all(src2.join("tailnet")).unwrap();
        fs::write(src2.join("host-auth.json"), auth_json).unwrap();
        fs::write(src2.join("tailnet").join("tailscaled.state"), b"shared-node").unwrap();

        assert!(migrate_user_state_if_needed(&src2, &dst2, false).unwrap());
        assert!(dst2.join("host-auth.json").is_file());
        assert!(!dst2.join("tailnet").join("tailscaled.state").exists());
        assert!(src2.join("tailnet").join("tailscaled.state").is_file());

        let _ = fs::remove_dir_all(&base);
    }
}
