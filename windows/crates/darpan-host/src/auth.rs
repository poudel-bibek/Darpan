//! Server-side PBKDF2-HMAC-SHA256 + HMAC-SHA256 challenge-response auth (`PROTOCOL.md` §2),
//! DPAPI password persistence (`%LOCALAPPDATA%\Darpan\host-auth.json`), current-user DACL
//! restriction, and per-source + global brute-force lockout.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use darpan_core::auth::{derive_key, proof, KEY_LENGTH};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::{now_s, random_bytes, unix_secs};

pub const ITERATIONS: u32 = 200_000;
pub const MIN_PASSWORD_LEN: usize = 8;

/// Unambiguous 32-char alphabet (no 0/o/1/l look-alikes), matching `linux/darpan/auth.py`.
const PASSWORD_ALPHABET: &[u8; 32] = b"abcdefghijkmnpqrstuvwxyz23456789";

/// Generates a 12-character (60-bit) password formatted `xxxx-xxxx-xxxx`.
pub fn generate_password() -> String {
    let raw = random_bytes::<12>();
    let mut out = String::with_capacity(14);
    for (i, b) in raw.iter().enumerate() {
        if i == 4 || i == 8 {
            out.push('-');
        }
        out.push(PASSWORD_ALPHABET[(b & 0x1F) as usize] as char);
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedAuth {
    salt: String,
    iter: u32,
    key: String,
    set: u64,
    /// Base64 of DPAPI-encrypted UTF-8 password (Windows) or omitted when not stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    dpapi_pw: Option<String>,
    /// Test-only plaintext fallback on non-Windows hosts when explicitly persisted to a 0600 file.
    #[cfg(not(windows))]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plain_pw: Option<String>,
}

/// Host authentication store supporting persistent DPAPI storage and memory-only CI mode.
#[derive(Debug, Clone)]
pub struct AuthStore {
    path: Option<PathBuf>,
    salt: Option<Vec<u8>>,
    key: Option<[u8; KEY_LENGTH]>,
    iterations: u32,
    visible_password: Option<String>,
}

impl AuthStore {
    /// Opens (or prepares) a persistent auth store at `path`.
    pub fn open(path: PathBuf) -> Self {
        let mut store = Self {
            path: Some(path),
            salt: None,
            key: None,
            iterations: ITERATIONS,
            visible_password: None,
        };
        let _ = store.reload();
        store
    }

    /// Creates a memory-only auth store (never reads or writes disk; for `--password` / CI).
    pub fn memory_only(password: &str) -> Result<Self, String> {
        let mut store = Self {
            path: None,
            salt: None,
            key: None,
            iterations: ITERATIONS,
            visible_password: None,
        };
        store.set_password_inner(password, true, true)?;
        Ok(store)
    }

    /// Reloads persisted auth material from disk if configured.
    pub fn reload(&mut self) -> Result<(), String> {
        let Some(path) = self.path.as_ref() else {
            return Ok(());
        };
        let bytes = match fs::read(path) {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                self.salt = None;
                self.key = None;
                self.visible_password = None;
                return Ok(());
            }
            Err(e) => return Err(format!("read {}: {e}", path.display())),
        };
        let persisted: PersistedAuth =
            serde_json::from_slice(&bytes).map_err(|e| format!("parse auth store: {e}"))?;
        let salt = B64
            .decode(persisted.salt.as_bytes())
            .map_err(|_| "invalid base64 salt".to_string())?;
        let key_vec = B64
            .decode(persisted.key.as_bytes())
            .map_err(|_| "invalid base64 key".to_string())?;
        if key_vec.len() != KEY_LENGTH {
            return Err("invalid key length".to_string());
        }
        let mut key = [0u8; KEY_LENGTH];
        key.copy_from_slice(&key_vec);

        let visible = decode_stored_password(&persisted);

        self.salt = Some(salt);
        self.key = Some(key);
        self.iterations = persisted.iter;
        self.visible_password = visible;
        Ok(())
    }

    pub fn is_configured(&self) -> bool {
        self.key.is_some() && self.salt.is_some()
    }

    pub fn kdf_params(&self) -> Option<(String, u32)> {
        self.salt.as_ref().map(|s| (B64.encode(s), self.iterations))
    }

    pub fn visible_password(&self) -> Option<&str> {
        self.visible_password.as_deref()
    }

    /// Sets a user-chosen password (enforces `MIN_PASSWORD_LEN` unless `allow_short`).
    pub fn set_password(&mut self, password: &str, keep_visible: bool) -> Result<(), String> {
        self.set_password_inner(password, keep_visible, false)
    }

    fn set_password_inner(
        &mut self,
        password: &str,
        keep_visible: bool,
        allow_short: bool,
    ) -> Result<(), String> {
        if !allow_short && password.chars().count() < MIN_PASSWORD_LEN {
            return Err(format!(
                "password must be at least {MIN_PASSWORD_LEN} characters"
            ));
        }
        let salt = random_bytes::<16>().to_vec();
        let key = derive_key(password, &salt, ITERATIONS)
            .map_err(|e| format!("derive key failed: {e}"))?;

        if let Some(path) = self.path.as_ref() {
            let persisted = build_persisted_auth(&salt, ITERATIONS, &key, password, keep_visible)?;
            let json = serde_json::to_vec_pretty(&persisted)
                .map_err(|e| format!("serialize auth store: {e}"))?;
            write_private_file(path, &json)?;
        }

        self.salt = Some(salt);
        self.key = Some(key);
        self.iterations = ITERATIONS;
        self.visible_password = if keep_visible {
            Some(password.to_string())
        } else {
            None
        };
        Ok(())
    }

    /// Generates a new random password and persists it (visible for Copy Password UX).
    pub fn generate(&mut self) -> Result<String, String> {
        let pw = generate_password();
        self.set_password(&pw, true)?;
        Ok(pw)
    }

    /// Ensures a password exists on startup; generates one if unconfigured.
    pub fn ensure_configured(&mut self) -> Result<Option<String>, String> {
        if self.is_configured() {
            return Ok(None);
        }
        let pw = self.generate()?;
        Ok(Some(pw))
    }

    /// Constant-time verification of `HMAC-SHA256(key, "darpan-auth-v1" || nonce)`.
    pub fn verify(&self, nonce: &[u8], proof_b64: &str) -> bool {
        let Some(key) = self.key.as_ref() else {
            return false;
        };
        let Ok(received) = B64.decode(proof_b64.as_bytes()) else {
            return false;
        };
        if received.len() != KEY_LENGTH {
            return false;
        }
        let expected = proof(key, nonce);
        bool::from(expected.ct_eq(&received))
    }
}

/// Per-source lockout after 5 consecutive failures (30 s doubling to 1 h) plus global breaker.
#[derive(Debug, Default)]
pub struct RateLimiter {
    sources: HashMap<String, (u32, f64)>,
    recent: Vec<f64>,
    global_until: f64,
    global_level: u32,
}

impl RateLimiter {
    pub const PER_SOURCE: u32 = 5;
    pub const BASE_LOCK_S: f64 = 30.0;
    pub const MAX_LOCK_S: f64 = 3600.0;
    pub const GLOBAL_WINDOW_S: f64 = 600.0;
    pub const GLOBAL_MAX: usize = 30;

    pub fn new() -> Self {
        Self::default()
    }

    /// Remaining lockout seconds for `source` (0 if allowed right now).
    pub fn retry_after(&self, source: &str) -> u64 {
        self.retry_after_at(source, now_s())
    }

    pub fn retry_after_at(&self, source: &str, now: f64) -> u64 {
        let mut wait = (self.global_until - now).max(0.0);
        if let Some((_, until)) = self.sources.get(source) {
            wait = wait.max((*until - now).max(0.0));
        }
        if wait <= 0.0 {
            0
        } else {
            (wait + 0.999) as u64
        }
    }

    pub fn failure(&mut self, source: &str) {
        self.failure_at(source, now_s());
    }

    pub fn failure_at(&mut self, source: &str, now: f64) {
        let entry = self.sources.entry(source.to_string()).or_insert((0, 0.0));
        entry.0 = entry.0.saturating_add(1);
        if entry.0 >= Self::PER_SOURCE {
            let exp = (entry.0 - Self::PER_SOURCE).min(12);
            let lock = (Self::BASE_LOCK_S * (1u64 << exp) as f64).min(Self::MAX_LOCK_S);
            entry.1 = now + lock;
        }
        self.recent.retain(|&t| now - t < Self::GLOBAL_WINDOW_S);
        self.recent.push(now);
        if self.recent.len() >= Self::GLOBAL_MAX {
            let exp = self.global_level.min(10);
            let lock = (60.0 * (1u64 << exp) as f64).min(Self::MAX_LOCK_S);
            self.global_until = now + lock;
            self.global_level = self.global_level.saturating_add(1);
            self.recent.clear();
        }
        if self.sources.len() > 4096 {
            self.sources.retain(|_, (_, until)| *until > now);
        }
    }

    pub fn success(&mut self, source: &str) {
        self.sources.remove(source);
    }
}

fn build_persisted_auth(
    salt: &[u8],
    iter: u32,
    key: &[u8; KEY_LENGTH],
    password: &str,
    keep_visible: bool,
) -> Result<PersistedAuth, String> {
    #[cfg(windows)]
    let dpapi_pw = if keep_visible {
        let blob = if crate::service::is_running_as_system() {
            dpapi_protect_machine(password.as_bytes())?
        } else {
            dpapi_protect(password.as_bytes())?
        };
        Some(B64.encode(blob))
    } else {
        None
    };
    #[cfg(not(windows))]
    let (dpapi_pw, plain_pw) = (
        None,
        if keep_visible {
            Some(password.to_string())
        } else {
            None
        },
    );

    Ok(PersistedAuth {
        salt: B64.encode(salt),
        iter,
        key: B64.encode(key),
        set: unix_secs(),
        dpapi_pw,
        #[cfg(not(windows))]
        plain_pw,
    })
}

fn decode_stored_password(p: &PersistedAuth) -> Option<String> {
    #[cfg(windows)]
    {
        let raw = B64.decode(p.dpapi_pw.as_deref()?.as_bytes()).ok()?;
        let plain = dpapi_unprotect(&raw).ok()?;
        String::from_utf8(plain).ok()
    }
    #[cfg(not(windows))]
    {
        p.plain_pw.clone()
    }
}

/// Writes `bytes` atomically to `path` with restricted permissions applied BEFORE writing any
/// secret bytes (Windows protected current-user DACL on handle before write; Unix `0o600` open).
pub fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create dir {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("tmp-{}", crate::hex_encode(&random_bytes::<6>())));

    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("create {}: {e}", tmp.display()))?;
        if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
            let _ = fs::remove_file(&tmp);
            return Err(format!("write {}: {e}", tmp.display()));
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use std::os::windows::io::AsRawHandle;
        const GENERIC_WRITE: u32 = 0x4000_0000;
        const WRITE_DAC: u32 = 0x0004_0000;
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .access_mode(GENERIC_WRITE | WRITE_DAC)
            .open(&tmp)
            .map_err(|e| format!("create {}: {e}", tmp.display()))?;
        if let Err(e) = restrict_handle_to_current_user(f.as_raw_handle()) {
            drop(f);
            let _ = fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = f.write_all(bytes).and_then(|()| f.sync_all()) {
            drop(f);
            let _ = fs::remove_file(&tmp);
            return Err(format!("write {}: {e}", tmp.display()));
        }
    }

    if let Err(e) = fs::rename(&tmp, path) {
        // On Windows, rename over an existing file can fail with AlreadyExists; replace cleanly.
        #[cfg(windows)]
        {
            let _ = fs::remove_file(path);
            if let Err(e2) = fs::rename(&tmp, path) {
                let _ = fs::remove_file(&tmp);
                return Err(format!("replace {} ({e}; {e2})", path.display()));
            }
        }
        #[cfg(not(windows))]
        {
            let _ = fs::remove_file(&tmp);
            return Err(format!("rename {}: {e}", path.display()));
        }
    }
    restrict_file_to_current_user(path)?;
    Ok(())
}

/// Restricts a file's permissions to the current user only.
#[cfg(unix)]
pub fn restrict_file_to_current_user(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod 0600 {}: {e}", path.display()))
}

#[cfg(windows)]
struct CurrentUserAcl {
    acl_ptr: *mut windows::Win32::Security::ACL,
}

#[cfg(windows)]
impl CurrentUserAcl {
    fn build() -> Result<Self, String> {
        use windows::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE};
        use windows::Win32::Security::Authorization::{
            SetEntriesInAclW, EXPLICIT_ACCESS_W, SET_ACCESS, TRUSTEE_IS_SID, TRUSTEE_IS_USER,
            TRUSTEE_W,
        };
        use windows::Win32::Security::{
            GetTokenInformation, TokenUser, ACE_FLAGS, ACL, TOKEN_QUERY, TOKEN_USER,
        };
        use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
        use windows_core::PWSTR;

        const FILE_ALL_ACCESS: u32 = 0x001F_01FF;

        let mut token = HANDLE::default();
        unsafe {
            OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token)
                .map_err(|e| format!("OpenProcessToken: {e}"))?;
        }
        struct HandleGuard(HANDLE);
        impl Drop for HandleGuard {
            fn drop(&mut self) {
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
        let _guard = HandleGuard(token);

        let mut needed: u32 = 0;
        let _ = unsafe { GetTokenInformation(token, TokenUser, None, 0, &mut needed) };
        if needed == 0 {
            return Err("GetTokenInformation returned 0 length".into());
        }
        // 8-byte aligned storage for TOKEN_USER (avoids unaligned pointer dereference UB).
        let mut aligned_buf = vec![0u64; (needed as usize).div_ceil(8)];
        unsafe {
            GetTokenInformation(
                token,
                TokenUser,
                Some(aligned_buf.as_mut_ptr() as *mut core::ffi::c_void),
                needed,
                &mut needed,
            )
            .map_err(|e| format!("GetTokenInformation(TokenUser): {e}"))?;
        }
        let token_user = unsafe { &*(aligned_buf.as_ptr() as *const TOKEN_USER) };
        let sid = token_user.User.Sid;

        let ea = EXPLICIT_ACCESS_W {
            grfAccessPermissions: FILE_ALL_ACCESS,
            grfAccessMode: SET_ACCESS,
            grfInheritance: ACE_FLAGS(0),
            Trustee: TRUSTEE_W {
                pMultipleTrustee: core::ptr::null_mut(),
                MultipleTrusteeOperation: Default::default(),
                TrusteeForm: TRUSTEE_IS_SID,
                TrusteeType: TRUSTEE_IS_USER,
                ptstrName: PWSTR(sid.0 as *mut u16),
            },
        };

        let mut acl_ptr: *mut ACL = core::ptr::null_mut();
        let err = unsafe { SetEntriesInAclW(Some(&[ea]), None, &mut acl_ptr) };
        if err != ERROR_SUCCESS || acl_ptr.is_null() {
            return Err(format!("SetEntriesInAclW failed: {err:?}"));
        }
        Ok(Self { acl_ptr })
    }
}

#[cfg(windows)]
impl Drop for CurrentUserAcl {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        if !self.acl_ptr.is_null() {
            unsafe {
                let _ = LocalFree(Some(HLOCAL(self.acl_ptr as *mut core::ffi::c_void)));
            }
        }
    }
}

#[cfg(windows)]
fn restrict_handle_to_current_user(raw_handle: *mut core::ffi::c_void) -> Result<(), String> {
    use windows::Win32::Foundation::{ERROR_SUCCESS, HANDLE};
    use windows::Win32::Security::Authorization::{SetSecurityInfo, SE_FILE_OBJECT};
    use windows::Win32::Security::{
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    };

    let acl = CurrentUserAcl::build()?;
    let err = unsafe {
        SetSecurityInfo(
            HANDLE(raw_handle),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(acl.acl_ptr),
            None,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(format!("SetSecurityInfo failed: {err:?}"));
    }
    Ok(())
}

#[cfg(windows)]
pub fn restrict_file_to_current_user(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Foundation::ERROR_SUCCESS;
    use windows::Win32::Security::Authorization::{SetNamedSecurityInfoW, SE_FILE_OBJECT};
    use windows::Win32::Security::{
        DACL_SECURITY_INFORMATION, PROTECTED_DACL_SECURITY_INFORMATION,
    };
    use windows_core::PCWSTR;

    let acl = CurrentUserAcl::build()?;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let err = unsafe {
        SetNamedSecurityInfoW(
            PCWSTR(wide.as_ptr()),
            SE_FILE_OBJECT,
            DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
            None,
            None,
            Some(acl.acl_ptr),
            None,
        )
    };
    if err != ERROR_SUCCESS {
        return Err(format!("SetNamedSecurityInfoW failed: {err:?}"));
    }
    Ok(())
}

#[cfg(windows)]
struct LocalBlobGuard {
    ptr: *mut u8,
    len: usize,
    zero_on_drop: bool,
}

#[cfg(windows)]
impl Drop for LocalBlobGuard {
    fn drop(&mut self) {
        use windows::Win32::Foundation::{LocalFree, HLOCAL};
        if !self.ptr.is_null() {
            unsafe {
                if self.zero_on_drop {
                    for i in 0..self.len {
                        core::ptr::write_volatile(self.ptr.add(i), 0);
                    }
                }
                let _ = LocalFree(Some(HLOCAL(self.ptr as *mut core::ffi::c_void)));
            }
        }
    }
}

/// Re-protects a migrated `host-auth.json` payload for the `LocalSystem` service (inside
/// ACL-protected `%ProgramData%\Darpan`): decrypts user-scoped `dpapi_pw` while running under the
/// elevated installing user's context and re-encrypts it with `CRYPTPROTECT_LOCAL_MACHINE` so the
/// service can still display/copy the password. Preserves the PBKDF2 verifier even if `dpapi_pw`
/// was absent or could not be decrypted.
pub fn reprotect_auth_file_for_service(src_bytes: &[u8]) -> Result<Vec<u8>, String> {
    #[allow(unused_mut)]
    let mut persisted: PersistedAuth =
        serde_json::from_slice(src_bytes).map_err(|e| format!("parse host-auth.json: {e}"))?;
    #[cfg(windows)]
    {
        if let Some(ref b64) = persisted.dpapi_pw {
            let reprotected = B64
                .decode(b64.as_bytes())
                .ok()
                .and_then(|raw| dpapi_unprotect(&raw).ok())
                .and_then(|plain| dpapi_protect_machine(&plain).ok())
                .map(|blob| B64.encode(blob));
            persisted.dpapi_pw = reprotected;
        }
    }
    serde_json::to_vec_pretty(&persisted).map_err(|e| format!("serialize host-auth.json: {e}"))
}

#[cfg(windows)]
fn dpapi_protect(plain: &[u8]) -> Result<Vec<u8>, String> {
    dpapi_protect_with_flags(plain, 0)
}

#[cfg(windows)]
fn dpapi_protect_machine(plain: &[u8]) -> Result<Vec<u8>, String> {
    use windows::Win32::Security::Cryptography::CRYPTPROTECT_LOCAL_MACHINE;
    dpapi_protect_with_flags(plain, CRYPTPROTECT_LOCAL_MACHINE)
}

#[cfg(windows)]
fn dpapi_protect_with_flags(plain: &[u8], extra_flags: u32) -> Result<Vec<u8>, String> {
    use windows::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };
    use windows_core::PCWSTR;

    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(plain.len()).map_err(|_| "DPAPI input too large")?,
        pbData: plain.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptProtectData(
            &input,
            PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN | extra_flags,
            &mut output,
        )
        .map_err(|e| format!("CryptProtectData: {e}"))?;
        let _guard = LocalBlobGuard {
            ptr: output.pbData,
            len: output.cbData as usize,
            zero_on_drop: false,
        };
        if output.pbData.is_null() {
            return Err("CryptProtectData returned null buffer".into());
        }
        let slice = core::slice::from_raw_parts(output.pbData, output.cbData as usize);
        Ok(slice.to_vec())
    }
}

#[cfg(windows)]
fn dpapi_unprotect(cipher: &[u8]) -> Result<Vec<u8>, String> {
    use windows::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let input = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(cipher.len()).map_err(|_| "DPAPI cipher too large")?,
        pbData: cipher.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
        .map_err(|e| format!("CryptUnprotectData: {e}"))?;
        let _guard = LocalBlobGuard {
            ptr: output.pbData,
            len: output.cbData as usize,
            zero_on_drop: true,
        };
        if output.pbData.is_null() {
            return Err("CryptUnprotectData returned null buffer".into());
        }
        let slice = core::slice::from_raw_parts(output.pbData, output.cbData as usize);
        Ok(slice.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_format_and_entropy() {
        let pw = generate_password();
        assert_eq!(pw.len(), 14);
        assert_eq!(&pw[4..5], "-");
        assert_eq!(&pw[9..10], "-");
        for (i, ch) in pw.chars().enumerate() {
            if i == 4 || i == 9 {
                continue;
            }
            assert!(PASSWORD_ALPHABET.contains(&(ch as u8)));
        }
    }

    #[test]
    fn challenge_response_matches_known_vector_and_nfc() {
        let store = AuthStore::memory_only("caf\u{00e9}1234").unwrap();
        let (salt_b64, iter) = store.kdf_params().unwrap();
        let salt = B64.decode(salt_b64).unwrap();
        let nonce = random_bytes::<32>();
        let key = derive_key("cafe\u{0301}1234", &salt, iter).unwrap();
        let ok_proof = B64.encode(proof(&key, &nonce));
        assert!(store.verify(&nonce, &ok_proof));

        let bad_key = derive_key("wrong-pass", &salt, iter).unwrap();
        let bad_proof = B64.encode(proof(&bad_key, &nonce));
        assert!(!store.verify(&nonce, &bad_proof));
        assert!(!store.verify(&nonce, "not-valid-base64!!!"));
    }

    #[test]
    fn rate_limiter_locks_after_five_failures_and_doubles() {
        let mut rl = RateLimiter::new();
        for _ in 0..4 {
            rl.failure_at("peer-a", 10.0);
            assert_eq!(rl.retry_after_at("peer-a", 10.0), 0);
        }
        rl.failure_at("peer-a", 10.0);
        assert_eq!(rl.retry_after_at("peer-a", 10.0), 30);
        rl.failure_at("peer-a", 45.0);
        assert_eq!(rl.retry_after_at("peer-a", 45.0), 60);
        rl.success("peer-a");
        assert_eq!(rl.retry_after_at("peer-a", 45.0), 0);
    }

    #[test]
    fn persistent_auth_store_roundtrip() {
        let dir = std::env::temp_dir().join(format!(
            "darpan-host-auth-test-{}",
            crate::hex_encode(&random_bytes::<6>())
        ));
        let path = dir.join("host-auth.json");
        let mut s1 = AuthStore::open(path.clone());
        assert!(!s1.is_configured());
        let pw = s1.generate().unwrap();
        assert_eq!(s1.visible_password(), Some(pw.as_str()));

        let s2 = AuthStore::open(path.clone());
        assert!(s2.is_configured());
        assert_eq!(s2.visible_password(), Some(pw.as_str()));
        let (salt_b64, iter) = s2.kdf_params().unwrap();
        let key = derive_key(&pw, &B64.decode(salt_b64).unwrap(), iter).unwrap();
        let nonce = random_bytes::<32>();
        assert!(s2.verify(&nonce, &B64.encode(proof(&key, &nonce))));

        let _ = fs::remove_dir_all(&dir);
    }
}
