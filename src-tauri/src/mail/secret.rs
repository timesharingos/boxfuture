//! Local protection for the mailbox password / app-specific token.
//!
//! Windows DPAPI (current-user scope) encrypts the secret before it is written to
//! `<data-dir>/mail_secret.dat`. The secret never enters SQLite settings, the backup
//! snapshot, or the frontend; `mail_status` only exposes whether a secret is stored.

use crate::domain::{AppError, Res};
use std::path::{Path, PathBuf};

const SECRET_FILE: &str = "mail_secret.dat";
const MAGIC: &[u8] = b"BFMAIL1\0";

pub fn secret_path(data_dir: &Path) -> PathBuf {
    data_dir.join(SECRET_FILE)
}

pub fn exists(data_dir: &Path) -> bool {
    secret_path(data_dir).is_file()
}

/// Encrypt and store the password. An empty password is rejected here; callers use
/// `load_password` / keep the old value when the form leaves the field blank.
pub fn save_password(data_dir: &Path, password: &str) -> Res<()> {
    if password.is_empty() {
        return Err(AppError::validation("邮箱密码/授权码不能为空"));
    }
    let cipher = protect(password.as_bytes())?;
    let mut blob = Vec::with_capacity(MAGIC.len() + cipher.len());
    blob.extend_from_slice(MAGIC);
    blob.extend_from_slice(&cipher);
    std::fs::create_dir_all(data_dir)?;
    std::fs::write(secret_path(data_dir), blob)
        .map_err(|e| AppError::internal(format!("保存邮箱凭据失败：{e}")))?;
    Ok(())
}

pub fn load_password(data_dir: &Path) -> Res<Option<String>> {
    let path = secret_path(data_dir);
    let blob = match std::fs::read(&path) {
        Ok(v) => v,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(AppError::internal(format!("读取邮箱凭据失败：{e}"))),
    };
    if !blob.starts_with(MAGIC) {
        return Err(AppError::internal(
            "邮箱凭据文件格式无法识别；请在设置页重新填写授权码",
        ));
    }
    let plain = unprotect(&blob[MAGIC.len()..])?;
    String::from_utf8(plain)
        .map(Some)
        .map_err(|_| AppError::internal("邮箱凭据解码失败；请在设置页重新填写授权码"))
}

pub fn clear_password(data_dir: &Path) -> Res<()> {
    match std::fs::remove_file(secret_path(data_dir)) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(AppError::internal(format!("清除邮箱凭据失败：{e}"))),
    }
}

#[cfg(windows)]
fn protect(plain: &[u8]) -> Res<Vec<u8>> {
    use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CryptProtectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let mut input = CRYPT_INTEGER_BLOB {
        cbData: plain.len() as u32,
        pbData: plain.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptProtectData(
            &mut input,
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        let code = unsafe { GetLastError() };
        return Err(AppError::internal(format!(
            "Windows 凭据加密失败（错误码 {code}）"
        )));
    }
    let bytes =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    let _ = unsafe { LocalFree(output.pbData as _) };
    Ok(bytes)
}

#[cfg(windows)]
fn unprotect(cipher: &[u8]) -> Res<Vec<u8>> {
    use windows_sys::Win32::Foundation::{GetLastError, LocalFree};
    use windows_sys::Win32::Security::Cryptography::{
        CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
    };

    let mut input = CRYPT_INTEGER_BLOB {
        cbData: cipher.len() as u32,
        pbData: cipher.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: std::ptr::null_mut(),
    };
    let ok = unsafe {
        CryptUnprotectData(
            &mut input,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    };
    if ok == 0 {
        let code = unsafe { GetLastError() };
        return Err(AppError::internal(format!(
            "Windows 凭据解密失败（错误码 {code}）；请在设置页重新填写邮箱授权码"
        )));
    }
    let bytes =
        unsafe { std::slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    let _ = unsafe { LocalFree(output.pbData as _) };
    Ok(bytes)
}

#[cfg(not(windows))]
fn protect(_plain: &[u8]) -> Res<Vec<u8>> {
    Err(AppError::internal("邮箱凭据加密目前仅支持 Windows"))
}

#[cfg(not(windows))]
fn unprotect(_cipher: &[u8]) -> Res<Vec<u8>> {
    Err(AppError::internal("邮箱凭据解密目前仅支持 Windows"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "boxfuture-secret-test-{tag}-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn roundtrip_and_clear_password() {
        let dir = temp_dir("roundtrip");
        assert!(!exists(&dir));
        assert!(load_password(&dir).unwrap().is_none());
        save_password(&dir, "p@ss\"w\\rd-授权码").unwrap();
        assert!(exists(&dir));
        assert_eq!(
            load_password(&dir).unwrap().as_deref(),
            Some("p@ss\"w\\rd-授权码")
        );
        // The on-disk blob must not contain the plaintext.
        let raw = std::fs::read(secret_path(&dir)).unwrap();
        assert!(!raw.windows(6).any(|w| w == b"p@ss\"w"));
        clear_password(&dir).unwrap();
        assert!(!exists(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn empty_password_is_rejected() {
        let dir = temp_dir("empty");
        assert!(save_password(&dir, "").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
