//! 凭据的磁盘持久化后端（设计稿 §20.3 / §21.3）。
//!
//! - Windows：DPAPI（`CryptProtectData`，当前用户范围 + app-specific entropy）；
//! - Android：由宿主注入 Android Keystore AES-GCM 的 [`CredentialCipher`]；
//! - 其它平台：不提供文件后端，退回进程内存（`EphemeralOnly`）。
//!
//! 文件布局：`<dir>/<vendor>.bin`（密文，原子替换）。明文只存在于进程内存，
//! 绝不进入 SQLite / 日志 / 备份。

use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::error::{LlmError, Result};

use super::credential::{CredentialPersistence, WebCredentialStore};
use super::{WebCredential, WebVendor};

/// 平台加密原语。实现必须保证同一用户/应用可解密自己的密文。
pub trait CredentialCipher: Send + Sync {
    fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>>;
    fn decrypt(&self, ciphertext: &[u8]) -> Result<Vec<u8>>;
}

/// 加密文件凭据库。
pub struct FileCredentialStore {
    dir: PathBuf,
    cipher: Arc<dyn CredentialCipher>,
    persistence: CredentialPersistence,
}

impl FileCredentialStore {
    pub fn new(
        dir: impl Into<PathBuf>,
        cipher: Arc<dyn CredentialCipher>,
        persistence: CredentialPersistence,
    ) -> Self {
        FileCredentialStore {
            dir: dir.into(),
            cipher,
            persistence,
        }
    }

    fn path(&self, vendor: WebVendor) -> PathBuf {
        self.dir.join(format!("{}.bin", vendor.id()))
    }
}

impl WebCredentialStore for FileCredentialStore {
    fn load(&self, vendor: WebVendor) -> Result<Option<WebCredential>> {
        let path = self.path(vendor);
        let ciphertext = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => {
                return Err(LlmError::Config(format!(
                    "读取 {} 凭据文件失败（{}）",
                    vendor.label(),
                    error.kind()
                )))
            }
        };
        let plaintext = self.cipher.decrypt(&ciphertext)?;
        let credential: WebCredential = serde_json::from_slice(&plaintext).map_err(|_| {
            LlmError::Config(format!("{} 凭据文件已损坏，请重新登录", vendor.label()))
        })?;
        if credential.vendor()?.id() != vendor.id() {
            return Err(LlmError::Config(format!(
                "{} 凭据文件与厂商不匹配",
                vendor.label()
            )));
        }
        credential.validate()?;
        Ok(Some(credential))
    }

    fn save(&self, vendor: WebVendor, credential: &WebCredential) -> Result<()> {
        if credential.vendor()?.id() != vendor.id() {
            return Err(LlmError::Config(format!(
                "凭据厂商「{}」与目标厂商「{}」不匹配",
                credential.vendor,
                vendor.id()
            )));
        }
        credential.validate()?;
        std::fs::create_dir_all(&self.dir)
            .map_err(|error| LlmError::Config(format!("创建凭据目录失败（{}）", error.kind())))?;
        let mut credential = credential.clone();
        if credential.updated_at == 0 {
            credential.updated_at = now_secs();
        }
        let plaintext = serde_json::to_vec(&credential)?;
        let ciphertext = self.cipher.encrypt(&plaintext)?;
        let path = self.path(vendor);
        let temp = path.with_extension("tmp");
        write_private(&temp, &ciphertext)?;
        std::fs::rename(&temp, &path).map_err(|error| {
            let _ = std::fs::remove_file(&temp);
            LlmError::Config(format!(
                "写入 {} 凭据失败（{}）",
                vendor.label(),
                error.kind()
            ))
        })?;
        Ok(())
    }

    fn clear(&self, vendor: WebVendor) -> Result<()> {
        let path = self.path(vendor);
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(LlmError::Config(format!(
                "清除 {} 凭据失败（{}）",
                vendor.label(),
                error.kind()
            ))),
        }
    }

    fn status(&self, _vendor: WebVendor) -> CredentialPersistence {
        self.persistence
    }
}

/// 写临时文件：先限制权限（Unix 0600），再落盘。
fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)
            .map_err(|error| {
                LlmError::Config(format!("创建凭据临时文件失败（{}）", error.kind()))
            })?;
        file.write_all(bytes).map_err(|error| {
            LlmError::Config(format!("写入凭据临时文件失败（{}）", error.kind()))
        })?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes).map_err(|error| {
            LlmError::Config(format!("写入凭据临时文件失败（{}）", error.kind()))
        })?;
    }
    Ok(())
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Windows DPAPI
// ---------------------------------------------------------------------------

/// DPAPI 附加熵：区分 RClaw 的凭据与同用户其它应用的密文。
#[cfg(windows)]
const ENTROPY: &[u8] = b"rclaw-web-credentials-v1";

#[cfg(windows)]
pub struct DpapiCipher;

#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;

    #[repr(C)]
    pub struct DataBlob {
        pub cb_data: u32,
        pub pb_data: *mut u8,
    }

    #[link(name = "crypt32")]
    extern "system" {
        pub fn CryptProtectData(
            data_in: *const DataBlob,
            description: *const u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
        pub fn CryptUnprotectData(
            data_in: *const DataBlob,
            description: *mut *mut u16,
            entropy: *const DataBlob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            data_out: *mut DataBlob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        pub fn LocalFree(memory: *mut c_void) -> *mut c_void;
    }
}

#[cfg(windows)]
impl CredentialCipher for DpapiCipher {
    fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>> {
        dpapi_call(plaintext, true)
    }

    fn decrypt(&self, ciphertext: &[u8]) -> Result<Vec<u8>> {
        dpapi_call(ciphertext, false)
    }
}

#[cfg(windows)]
fn dpapi_call(input: &[u8], protect: bool) -> Result<Vec<u8>> {
    use dpapi::{CryptProtectData, CryptUnprotectData, DataBlob, LocalFree};
    use std::ptr;

    if input.is_empty() {
        return Err(LlmError::Config("空凭据不能加密".to_string()));
    }
    let input_blob = DataBlob {
        cb_data: input.len() as u32,
        pb_data: input.as_ptr() as *mut u8,
    };
    let entropy_blob = DataBlob {
        cb_data: ENTROPY.len() as u32,
        pb_data: ENTROPY.as_ptr() as *mut u8,
    };
    let mut output = DataBlob {
        cb_data: 0,
        pb_data: ptr::null_mut(),
    };
    // CRYPTPROTECT_UI_FORBIDDEN = 0x1
    let ok = unsafe {
        if protect {
            CryptProtectData(
                &input_blob,
                ptr::null(),
                &entropy_blob,
                ptr::null_mut(),
                ptr::null_mut(),
                0x1,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input_blob,
                ptr::null_mut(),
                &entropy_blob,
                ptr::null_mut(),
                ptr::null_mut(),
                0x1,
                &mut output,
            )
        }
    };
    if ok == 0 {
        return Err(LlmError::Config(
            "系统凭据保护（DPAPI）失败，请重新登录".to_string(),
        ));
    }
    let bytes = unsafe {
        let slice = std::slice::from_raw_parts(output.pb_data, output.cb_data as usize);
        let owned = slice.to_vec();
        LocalFree(output.pb_data as *mut std::ffi::c_void);
        owned
    };
    Ok(bytes)
}

/// 当前平台的默认安全存储目录（不含凭据本身）。
pub fn default_credential_dir(home: &Path) -> PathBuf {
    home.join("web-credentials")
}

/// 用与正式保存完全相同的「私有临时文件 + 同目录原子替换」做装配探测。
///
/// 只验证「能写文件」不够：有些设备允许创建但禁止替换已存在目标，正式保存会在
/// 用户完成外部登录后才失败（§21.3）。这里连续替换两次并读回第二份密文。
pub fn probe_replace_path(dir: &Path, cipher: &dyn CredentialCipher) -> bool {
    probe_replace_path_inner(dir, cipher, b"rclaw-probe-a", b"rclaw-probe-b")
}

fn probe_replace_path_inner(
    dir: &Path,
    cipher: &dyn CredentialCipher,
    first_plain: &[u8],
    second_plain: &[u8],
) -> bool {
    let Ok(first) = cipher.encrypt(first_plain) else {
        return false;
    };
    let Ok(second) = cipher.encrypt(second_plain) else {
        return false;
    };
    let suffix = format!("{}-{}", std::process::id(), rand::random::<u64>());
    let target = dir.join(format!(".probe-{suffix}"));
    let temp = dir.join(format!(".probe-{suffix}.tmp"));
    let replaced = write_private(&temp, &first).is_ok()
        && std::fs::rename(&temp, &target).is_ok()
        && write_private(&temp, &second).is_ok()
        && std::fs::rename(&temp, &target).is_ok();
    let read_back = if replaced {
        std::fs::read(&target)
            .ok()
            .and_then(|bytes| cipher.decrypt(&bytes).ok())
            .map(|plain| plain == second_plain)
            .unwrap_or(false)
    } else {
        false
    };
    let _ = std::fs::remove_file(&target);
    let _ = std::fs::remove_file(&temp);
    read_back
}

/// 当前平台默认可用的凭据存储。
///
/// - Windows：DPAPI 文件（当前用户范围）；
/// - Android：Keystore 由宿主注入（见 `install_platform_cipher`）；未注入时退回内存，
///   UI 会按 `EphemeralOnly` 明确提示「重启需重新登录」；
/// - 其它：内存。
pub fn platform_store(home: &Path) -> Arc<dyn WebCredentialStore> {
    #[cfg(windows)]
    {
        // 装配探测：DPAPI 加解密往返 + 私有目录可写；失败按 unavailable 公布，
        // 不让用户完成外部登录后才发现存不下凭据（§21.3）。
        let dir = default_credential_dir(home);
        let cipher = Arc::new(DpapiCipher);
        let mut ok = cipher.encrypt(b"rclaw-probe").is_ok()
            && cipher
                .decrypt(&cipher.encrypt(b"rclaw-probe").unwrap_or_default())
                .map(|plain| plain == b"rclaw-probe")
                .unwrap_or(false);
        ok = ok
            && std::fs::create_dir_all(&dir).is_ok()
            && probe_replace_path(&dir, cipher.as_ref());
        if ok {
            return Arc::new(FileCredentialStore::new(
                dir,
                cipher,
                CredentialPersistence::Persistent,
            ));
        }
        Arc::new(
            super::credential::MemoryWebCredentialStore::with_persistence(
                CredentialPersistence::Unavailable,
            ),
        )
    }
    #[cfg(target_os = "android")]
    {
        // §21.3：Android 必须持久化（Keystore），**没有内存降级**；加密后端不可用
        // 时该平台登录入口标记 unavailable（由 persistence() 驱动 login_state）。
        if let Some(cipher) = installed_cipher() {
            // 加密原语可用还要私有目录可写：装配时探测，失败按 unavailable 公布，
            // 避免用户完成登录后才发现存不下凭据（§21.3）。
            let dir = default_credential_dir(home);
            let writable =
                std::fs::create_dir_all(&dir).is_ok() && probe_replace_path(&dir, cipher.as_ref());
            if writable {
                return Arc::new(FileCredentialStore::new(
                    dir,
                    cipher,
                    CredentialPersistence::Persistent,
                ));
            }
        }
        let _ = home;
        Arc::new(
            super::credential::MemoryWebCredentialStore::with_persistence(
                CredentialPersistence::Unavailable,
            ),
        )
    }
    #[cfg(all(not(windows), not(target_os = "android")))]
    {
        if let Some(cipher) = installed_cipher() {
            return Arc::new(FileCredentialStore::new(
                default_credential_dir(home),
                cipher,
                CredentialPersistence::Persistent,
            ));
        }
        let _ = home;
        Arc::new(super::credential::MemoryWebCredentialStore::ephemeral())
    }
}

/// Android/macOS 等平台在启动早期注入系统加密原语。
static INSTALLED_CIPHER: std::sync::OnceLock<Arc<dyn CredentialCipher>> =
    std::sync::OnceLock::new();

pub fn install_platform_cipher(cipher: Arc<dyn CredentialCipher>) {
    let _ = INSTALLED_CIPHER.set(cipher);
}

#[cfg(target_os = "android")]
fn installed_cipher() -> Option<Arc<dyn CredentialCipher>> {
    INSTALLED_CIPHER.get().cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    struct XorCipher;

    impl CredentialCipher for XorCipher {
        fn encrypt(&self, plaintext: &[u8]) -> Result<Vec<u8>> {
            Ok(plaintext.iter().map(|byte| byte ^ 0x5a).collect())
        }

        fn decrypt(&self, ciphertext: &[u8]) -> Result<Vec<u8>> {
            Ok(ciphertext.iter().map(|byte| byte ^ 0x5a).collect())
        }
    }

    fn credential(vendor: WebVendor) -> WebCredential {
        let mut fields = BTreeMap::new();
        for field in vendor
            .credential_fields()
            .iter()
            .filter(|field| field.required)
        {
            fields.insert(field.key.to_string(), "secret".to_string());
        }
        WebCredential::new(vendor, fields)
    }

    #[test]
    fn round_trip_through_cipher_file() {
        let dir = std::env::temp_dir().join(format!("rclaw-webcred-{}", std::process::id()));
        let store =
            FileCredentialStore::new(&dir, Arc::new(XorCipher), CredentialPersistence::Persistent);
        store
            .save(WebVendor::DeepSeek, &credential(WebVendor::DeepSeek))
            .unwrap();
        // 落盘的是密文：直接读文件看不到 token。
        let raw = std::fs::read(dir.join("deepseek-web.bin")).unwrap();
        assert!(!raw.windows(6).any(|window| window == b"secret"));
        let loaded = store.load(WebVendor::DeepSeek).unwrap().unwrap();
        assert_eq!(loaded.get("token"), Some("secret"));
        store.clear(WebVendor::DeepSeek).unwrap();
        assert!(store.load(WebVendor::DeepSeek).unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
