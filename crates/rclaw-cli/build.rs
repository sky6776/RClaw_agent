//! 注入产品版本号（`--version` 与同步引擎上报的版本）。
//!
//! 来源优先级：
//! 1. 构建期环境变量 `RCLAW_APP_VERSION`（发布 workflow 用 tag 注入）；
//! 2. `crates/rclaw-desktop/gen/android/app/tauri.properties` 的
//!    `tauri.androidName` / `tauri.android.versionName`（与桌面「关于」、
//!    APK versionName 同一来源）；
//! 3. crate 版本（`0.1.0`，仅本地脱离仓库构建时的兜底）。
//!
//! 不引入第三个版本文件：tag、桌面与安卓版本已由 release workflow 的
//! version-check 保证一致。

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-env-changed=RCLAW_APP_VERSION");

    let manifest = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let props = manifest.join("../rclaw-desktop/gen/android/app/tauri.properties");
    println!("cargo:rerun-if-changed={}", props.display());
    let text = std::fs::read_to_string(&props).unwrap_or_default();
    let read_prop = |key: &str| -> Option<String> {
        text.lines().find_map(|line| {
            line.strip_prefix(key)
                .map(|v| v.strip_prefix('=').unwrap_or_default().trim().to_string())
        })
    };

    let version = std::env::var("RCLAW_APP_VERSION")
        .ok()
        .filter(|v| !v.trim().is_empty())
        .map(|v| v.trim().to_string())
        .or_else(|| read_prop("tauri.androidName"))
        .filter(|v| !v.is_empty())
        .or_else(|| read_prop("tauri.android.versionName"))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());

    println!("cargo:rustc-env=RCLAW_APP_VERSION={version}");
}
