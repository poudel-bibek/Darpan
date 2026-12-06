//! Windows Credential Manager storage for Darpan derived `SavedKey`s.
//! Plaintext passwords are never written to disk or the credential store.

use std::ptr;

use darpan_core::auth::SavedKey;
use windows::core::{PCWSTR, PWSTR};
use windows::Win32::Security::Credentials::{
    CredDeleteW, CredEnumerateW, CredFree, CredReadW, CredWriteW, CREDENTIALW,
    CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
};

const TARGET_PREFIX: &str = "Darpan:";

fn wide_null(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn target_name(origin: &str) -> String {
    format!("{TARGET_PREFIX}{origin}")
}

pub fn save_key(origin: &str, key: &SavedKey) -> Result<(), String> {
    let blob = serde_json::to_vec(key).map_err(|e| format!("encode saved key: {e}"))?;
    let mut target = wide_null(&target_name(origin));
    let mut user = wide_null("darpan");
    let mut cred = CREDENTIALW {
        Flags: windows::Win32::Security::Credentials::CRED_FLAGS(0),
        Type: CRED_TYPE_GENERIC,
        TargetName: PWSTR(target.as_mut_ptr()),
        Comment: PWSTR::null(),
        LastWritten: Default::default(),
        CredentialBlobSize: blob.len() as u32,
        CredentialBlob: blob.as_ptr() as *mut u8,
        Persist: CRED_PERSIST_LOCAL_MACHINE,
        AttributeCount: 0,
        Attributes: ptr::null_mut(),
        TargetAlias: PWSTR::null(),
        UserName: PWSTR(user.as_mut_ptr()),
    };
    unsafe { CredWriteW(&mut cred, 0) }.map_err(|e| format!("CredWriteW failed: {e}"))
}

pub fn load_key(origin: &str) -> Option<SavedKey> {
    let target = wide_null(&target_name(origin));
    let mut raw: *mut CREDENTIALW = ptr::null_mut();
    let ok = unsafe { CredReadW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, Some(0), &mut raw) };
    if ok.is_err() || raw.is_null() {
        return None;
    }
    let result = unsafe {
        let cred = &*raw;
        if cred.CredentialBlob.is_null() || cred.CredentialBlobSize == 0 {
            None
        } else {
            let slice =
                std::slice::from_raw_parts(cred.CredentialBlob, cred.CredentialBlobSize as usize);
            serde_json::from_slice::<SavedKey>(slice).ok()
        }
    };
    unsafe { CredFree(raw.cast()) };
    result
}

pub fn has_saved_key(origin: &str) -> bool {
    load_key(origin).is_some()
}

pub fn delete_key(origin: &str) -> Result<(), String> {
    let target = wide_null(&target_name(origin));
    let res = unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, Some(0)) };
    match res {
        Ok(()) => Ok(()),
        Err(e) => Err(format!("CredDeleteW failed: {e}")),
    }
}

pub fn list_saved_origins() -> Vec<String> {
    let filter = wide_null("Darpan:*");
    let mut count: u32 = 0;
    let mut creds: *mut *mut CREDENTIALW = ptr::null_mut();
    let ok = unsafe {
        CredEnumerateW(
            PCWSTR(filter.as_ptr()),
            Some(windows::Win32::Security::Credentials::CRED_ENUMERATE_FLAGS(0)),
            &mut count,
            &mut creds,
        )
    };
    if ok.is_err() || creds.is_null() {
        return Vec::new();
    }
    let mut out = Vec::new();
    unsafe {
        let list = std::slice::from_raw_parts(creds, count as usize);
        for &ptr_cred in list {
            if ptr_cred.is_null() {
                continue;
            }
            let target_ptr = (*ptr_cred).TargetName;
            if let Ok(name) = target_ptr.to_string() {
                if let Some(origin) = name.strip_prefix(TARGET_PREFIX) {
                    out.push(origin.to_string());
                }
            }
        }
        CredFree(creds.cast());
    }
    out
}
