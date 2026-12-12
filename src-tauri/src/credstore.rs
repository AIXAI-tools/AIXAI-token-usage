//! Google refresh token 唯一持久化位置：Windows 認證管理員。
pub const TARGET: &str = "AItoken/google-billing";
const MANUS_PREFIX: &str = "AItoken/manus/";

pub fn read() -> Result<Option<String>, String> { platform::read(TARGET) }
pub fn write(secret: &str) -> Result<(), String> { platform::write(TARGET, secret) }
pub fn delete() -> Result<(), String> { platform::delete(TARGET) }

fn check_manus_target(t: &str) -> Result<(), String> {
    if !t.starts_with(MANUS_PREFIX) || t.len() == MANUS_PREFIX.len() {
        return Err("credential_target".into());
    }
    Ok(())
}

pub fn read_target(t: &str) -> Result<Option<String>, String> {
    check_manus_target(t)?;
    platform::read(t)
}

pub fn write_target(t: &str, s: &str) -> Result<(), String> {
    check_manus_target(t)?;
    platform::write(t, s)
}

pub fn delete_target(t: &str) -> Result<(), String> {
    check_manus_target(t)?;
    platform::delete(t)
}

#[cfg(windows)]
mod platform {
    use windows_sys::Win32::Foundation::{GetLastError, ERROR_NOT_FOUND};
    use windows_sys::Win32::Security::Credentials::*;

    fn wide(target: &str) -> Result<Vec<u16>, String> {
        if target.contains('\0') { return Err("credential_target".into()); }
        Ok(target.encode_utf16().chain(Some(0)).collect())
    }

    pub(super) fn read(target: &str) -> Result<Option<String>, String> {
        let target = wide(target)?;
        let mut ptr = std::ptr::null_mut();
        // SAFETY: target 以 NUL 結尾，ptr 由系統配置並由 CredFree 釋放。
        unsafe {
            if CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut ptr) == 0 {
                return if GetLastError() == ERROR_NOT_FOUND { Ok(None) }
                    else { Err("credential_read".into()) };
            }
            let credential = &*ptr;
            let result = if credential.CredentialBlobSize == 0 {
                Err("credential_empty".into())
            } else {
                let bytes = std::slice::from_raw_parts(credential.CredentialBlob, credential.CredentialBlobSize as usize);
                String::from_utf8(bytes.to_vec()).map(Some).map_err(|_| "credential_encoding".into())
            };
            CredFree(ptr.cast());
            result
        }
    }

    pub(super) fn write(target: &str, secret: &str) -> Result<(), String> {
        if secret.is_empty() || secret.len() > CRED_MAX_CREDENTIAL_BLOB_SIZE as usize {
            return Err("credential_size".into());
        }
        let mut target = wide(target)?;
        let mut credential: CREDENTIALW = unsafe { std::mem::zeroed() };
        credential.Type = CRED_TYPE_GENERIC;
        credential.TargetName = target.as_mut_ptr();
        credential.CredentialBlobSize = secret.len() as u32;
        credential.CredentialBlob = secret.as_ptr() as *mut u8;
        credential.Persist = CRED_PERSIST_LOCAL_MACHINE;
        // SAFETY: 所有指標在呼叫期間有效；CredWriteW 只讀傳入資料並複製。
        if unsafe { CredWriteW(&credential, 0) } == 0 { Err("credential_write".into()) } else { Ok(()) }
    }

    pub(super) fn delete(target: &str) -> Result<(), String> {
        let target = wide(target)?;
        // SAFETY: target 是有效的 NUL 結尾 UTF-16。
        if unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) } != 0
            || unsafe { GetLastError() } == ERROR_NOT_FOUND { Ok(()) }
        else { Err("credential_delete".into()) }
    }
}

#[cfg(not(windows))]
mod platform {
    pub(super) fn read(_: &str) -> Result<Option<String>, String> { Err("此平台不支援 Windows 認證管理員".into()) }
    pub(super) fn write(_: &str, _: &str) -> Result<(), String> { Err("此平台不支援 Windows 認證管理員".into()) }
    pub(super) fn delete(_: &str) -> Result<(), String> { Err("此平台不支援 Windows 認證管理員".into()) }
}

#[cfg(all(test, windows))]
mod tests {
    use super::platform;
    #[test]
    fn credential_round_trip_and_cleanup() {
        let mut random = [0u8; 16];
        getrandom::getrandom(&mut random).unwrap();
        let target = format!("AItoken/test-{:032x}", u128::from_le_bytes(random));
        struct Cleanup(String);
        impl Drop for Cleanup {
            fn drop(&mut self) { platform::delete(&self.0).expect("清除測試憑證"); }
        }
        let _cleanup = Cleanup(target.clone());
        assert_eq!(platform::read(&target).unwrap(), None);
        platform::write(&target, "fake-refresh-value").unwrap();
        assert_eq!(platform::read(&target).unwrap().as_deref(), Some("fake-refresh-value"));
        platform::delete(&target).unwrap();
        assert_eq!(platform::read(&target).unwrap(), None);
        platform::delete(&target).unwrap();
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;

    #[test]
    fn target_rejects_non_manus_prefix() {
        for bad in ["", "AItoken/google-billing", "AItoken/manus", "AItoken/manus/", "other/manus/ist7"] {
            assert_eq!(read_target(bad).unwrap_err(), "credential_target", "read {bad}");
            assert_eq!(write_target(bad, "secret").unwrap_err(), "credential_target", "write {bad}");
            assert_eq!(delete_target(bad).unwrap_err(), "credential_target", "delete {bad}");
        }
    }
}
