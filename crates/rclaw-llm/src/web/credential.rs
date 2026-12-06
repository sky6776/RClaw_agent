//! 网页登录凭据的存储抽象。
//!
//! 设计稿 §14.2 / §15.2 / §16.2：凭据不进入通用 SQLite/WAL/备份；平台应使用
//! 系统保护的存储（Windows DPAPI、Android Keystore）；做不到持久化的平台只允许
//! 进程内存，并向 UI 返回 `EphemeralOnly`。
//!
//! `rclaw-llm` 只定义 trait 与内存实现；具体平台后端在宿主 crate 里注入。

use std::collections::HashMap;
use std::sync::Mutex;

use crate::error::{LlmError, Result};

use super::{WebCredential, WebVendor};

/// 该平台的凭据持久化能力（供 UI 显示）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialPersistence {
    /// 已落到系统保护的存储，重启可复用。
    Persistent,
    /// 仅进程内存，重启需重新登录。
    EphemeralOnly,
    /// 该平台/该厂商不允许保存。
    Unavailable,
}

/// 凭据存储。
pub trait WebCredentialStore: Send + Sync {
    fn load(&self, vendor: WebVendor) -> Result<Option<WebCredential>>;
    fn save(&self, vendor: WebVendor, credential: &WebCredential) -> Result<()>;
    fn clear(&self, vendor: WebVendor) -> Result<()>;
    fn status(&self, vendor: WebVendor) -> CredentialPersistence;
}

/// 进程内存实现（测试 / 无安全存储的平台）。
pub struct MemoryWebCredentialStore {
    inner: Mutex<HashMap<String, WebCredential>>,
    persistence: CredentialPersistence,
}

impl Default for MemoryWebCredentialStore {
    fn default() -> Self {
        Self::ephemeral()
    }
}

impl MemoryWebCredentialStore {
    pub fn ephemeral() -> Self {
        MemoryWebCredentialStore {
            inner: Mutex::new(HashMap::new()),
            persistence: CredentialPersistence::EphemeralOnly,
        }
    }

    /// 测试/宿主自管持久化时标记为 Persistent（本实现本身不落盘）。
    pub fn with_persistence(persistence: CredentialPersistence) -> Self {
        MemoryWebCredentialStore {
            inner: Mutex::new(HashMap::new()),
            persistence,
        }
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, HashMap<String, WebCredential>>> {
        self.inner
            .lock()
            .map_err(|_| LlmError::Config("网页凭据存储锁被 poisoned".to_string()))
    }
}

impl WebCredentialStore for MemoryWebCredentialStore {
    fn load(&self, vendor: WebVendor) -> Result<Option<WebCredential>> {
        let guard = self.lock()?;
        match guard.get(vendor.id()) {
            Some(credential) => {
                credential.validate()?;
                Ok(Some(credential.clone()))
            }
            None => Ok(None),
        }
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
        let mut guard = self.lock()?;
        let mut credential = credential.clone();
        credential.updated_at = now_secs();
        guard.insert(vendor.id().to_string(), credential);
        Ok(())
    }

    fn clear(&self, vendor: WebVendor) -> Result<()> {
        self.lock()?.remove(vendor.id());
        Ok(())
    }

    fn status(&self, _vendor: WebVendor) -> CredentialPersistence {
        self.persistence
    }
}

fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn credential(vendor: WebVendor) -> WebCredential {
        let mut fields = BTreeMap::new();
        for field in vendor
            .credential_fields()
            .iter()
            .filter(|field| field.required)
        {
            fields.insert(field.key.to_string(), "x".to_string());
        }
        WebCredential::new(vendor, fields)
    }

    #[test]
    fn round_trip_and_clear() {
        let store = MemoryWebCredentialStore::ephemeral();
        assert!(store.load(WebVendor::Zai).unwrap().is_none());
        store
            .save(WebVendor::Zai, &credential(WebVendor::Zai))
            .unwrap();
        let loaded = store.load(WebVendor::Zai).unwrap().unwrap();
        assert_eq!(loaded.get("token"), Some("x"));
        assert!(loaded.updated_at > 0);
        store.clear(WebVendor::Zai).unwrap();
        assert!(store.load(WebVendor::Zai).unwrap().is_none());
    }

    #[test]
    fn vendor_mismatch_is_rejected() {
        let store = MemoryWebCredentialStore::ephemeral();
        let error = store
            .save(WebVendor::Kimi, &credential(WebVendor::Zai))
            .unwrap_err();
        assert!(format!("{error}").contains("不匹配"));
    }

    #[test]
    fn debug_is_redacted() {
        // 用可辨识的密文标记断言「值不出现在 Debug」，不能用 'x' 这类单字符：
        // Debug 里的字段名 `expires_at` 本身就含 'x'。
        let mut fields = BTreeMap::new();
        for field in WebVendor::DeepSeek
            .credential_fields()
            .iter()
            .filter(|field| field.required)
        {
            fields.insert(field.key.to_string(), "super-secret-token".to_string());
        }
        let credential = WebCredential::new(WebVendor::DeepSeek, fields);
        let text = format!("{credential:?}");
        assert!(text.contains("redacted"));
        assert!(!text.contains("super-secret-token"));
    }
}
