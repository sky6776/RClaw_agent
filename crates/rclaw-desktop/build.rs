// C2 配置判定（CSP 指令 map 语义、生效配置事实）与运行期共用同一份实现。
mod c2_guard {
    include!("src/c2_guard.rs");
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    capture_build_info();

    // 目标平台必须读 CARGO_CFG_TARGET_OS：build script 里的 cfg!/#[cfg] 评估的是
    // 构建宿主（Windows 上交叉编译 aarch64-linux-android 时两者相反）。
    let target_is_android = std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android");
    let apk_host = std::env::var_os("CARGO_FEATURE_APK_HOST").is_some();
    if target_is_android && !apk_host {
        // Termux：目标为 android 且未开 apk-host，不跑 tauri-build。
        return;
    }
    // C2 构建期门：生效配置不满足信任不变式即编译失败（阶段 0 起对所有目标生效）。
    let config = c2_config_gate();
    if target_is_android && apk_host {
        // tauri CLI 在 android 构建时设置该路径：tauri-build 据此把 tauri-android
        // 与各插件的 Android 工程挂进 gen/android（缺了会 ClassNotFound 插件类）。
        let project_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("gen/android");
        std::env::set_var("TAURI_ANDROID_PROJECT_PATH", &project_path);
    }
    tauri_build::build();
    // 能力面用 tauri-build **实际写出**的 capability 产物判定（与 codegen 同一输入，
    // R4 P1-06）：配置里的 capability 选择也由同一 `get_capabilities` 生效。
    c2_capability_gate(&config);
}

/// C2 构建期门（fail the build）：配置里没有预建窗口、入口是内嵌打包资产、CSP
/// 禁止子帧。用与 `tauri-build`/`tauri-codegen` 相同的解析器读三层合并后的
/// **生效配置**，并把生效配置事实写入 `OUT_DIR` 供运行期比对（设计 v20 §5.1）。
fn c2_config_gate() -> tauri_utils::config::Config {
    use std::path::PathBuf;
    use tauri_utils::config::Config;

    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let triple = std::env::var("TARGET").expect("C2：缺少 TARGET");
    let target = tauri_utils::platform::Target::from_triple(&triple);
    let (mut config, paths) =
        tauri_utils::config::parse::read_from(target, &manifest).expect("C2：读取 tauri 配置失败");
    let mut json_sources: Vec<(std::path::PathBuf, String)> = Vec::new();
    for path in &paths {
        println!("cargo:rerun-if-changed={}", path.display());
        if let Some(dir) = path.parent() {
            // 目录级：新增/删除平台配置文件同样触发重跑。
            println!("cargo:rerun-if-changed={}", dir.display());
        }
        // 设计 v20 §5.1/§5.2：各层配置转 Value 之前检查原始对象——serde_json 会
        // 静默合并重复键，而浏览器对重复 CSP 指令取第一条，不能让它成为边界差异。
        if path.extension().and_then(|ext| ext.to_str()) == Some("json") {
            let raw = std::fs::read_to_string(path)
                .unwrap_or_else(|error| panic!("C2：读取 {} 失败：{error}", path.display()));
            assert_no_duplicate_keys(&raw, &path.display().to_string());
            json_sources.push((path.clone(), raw));
        }
    }
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rerun-if-env-changed=TAURI_CONFIG");
    if let Ok(raw) = std::env::var("TAURI_CONFIG") {
        assert_no_duplicate_keys(&raw, "TAURI_CONFIG");
        let merge: serde_json::Value =
            serde_json::from_str(&raw).expect("C2：TAURI_CONFIG 不是合法 JSON");
        merge_patch(&mut config, &merge);
    }
    // 原始文件的二次合并必须与 read_from 的生效结果一致：否则「检查的原始内容」
    // 和「实际参与编译的配置」不是同一份（读取期间被改写/格式回退）。
    if json_sources.len() == paths.len() && !json_sources.is_empty() {
        let mut rebuilt: Option<serde_json::Value> = None;
        for (path, raw) in &json_sources {
            let parsed: serde_json::Value = serde_json::from_str(raw)
                .unwrap_or_else(|error| panic!("C2：{} 不是合法 JSON：{error}", path.display()));
            match rebuilt.as_mut() {
                Some(base) => merge_patch(base, &parsed),
                None => rebuilt = Some(parsed),
            }
        }
        if let Some(mut rebuilt) = rebuilt {
            if let Ok(raw) = std::env::var("TAURI_CONFIG") {
                let merge: serde_json::Value =
                    serde_json::from_str(&raw).expect("C2：TAURI_CONFIG 不是合法 JSON");
                merge_patch(&mut rebuilt, &merge);
            }
            if rebuilt != config {
                panic!("C2：tauri 配置在读取期间发生变化（原始文件与生效配置不一致）");
            }
        }
    }
    let config: Config =
        serde_json::from_value(config).expect("C2：tauri 配置结构无效（与 tauri-build 同口径）");

    // 与运行期同一 dev 口径：`tauri::is_dev()` 由 tauri 的 custom-protocol feature
    // 决定；DEP_TAURI_DEV 是 tauri 构建脚本导出的同一事实（feature 统一后一致）。
    // dev 口径直接用框架事实（tauri 以 links="Tauri" 导出 cargo:dev，tauri-build
    // 的 is_dev 读的正是它；与运行期 `tauri::is_dev()` 同位）。按 PROFILE 猜会在
    // 自定义 profile 下与运行期不一致（R2 P2-04）。
    let dev = tauri_build::is_dev();
    // 发布口径与运行期 `!cfg!(debug_assertions)` 同轴（R4 P2-03）：Cargo 只在
    // debug-assertions 开启时导出该 cfg（存在且为空）；MSRV Cargo 也可能不导出，
    // 此时回退 PROFILE。真正兜底是 c2_entry 里的编译期常量断言。
    let release_like = match std::env::var_os("CARGO_CFG_DEBUG_ASSERTIONS") {
        Some(_) => false,
        None => std::env::var("PROFILE").as_deref() == Ok("release"),
    };
    if release_like && dev {
        panic!(
            "C2：release 构建必须启用 --features tauri/custom-protocol（否则入口永远按 unsupported 关闭）"
        );
    }
    c2_assert_config(&config, dev, &manifest);

    // R8 P1-03：让 codegen 消费**已验证的生效配置**。`tauri-codegen` 在宏展开点
    // 会重新 `read_from` 再合并 `TAURI_CONFIG`；这里把三层合并后的完整配置作为
    // rustc-env 注入本次 crate 编译，宏的二次读取会被这份值覆盖——已知键的生效
    // 值不再取决于两次读取之间的文件变化（后加的新键仍会被合并，见已知缺口）。
    let effective = serde_json::to_value(&config).expect("C2：序列化生效配置失败");
    println!(
        "cargo:rustc-env=TAURI_CONFIG={}",
        serde_json::to_string(&effective).expect("C2：序列化生效配置失败")
    );

    // 生效配置事实 → OUT_DIR，运行期与 Context::config() 逐字节比对。两次独立读取
    // （tauri-codegen 宏展开点 vs 本构建脚本）之间若配置发生变化，启动同步退出。
    let facts = c2_guard::config_facts(&config);
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("C2：缺少 OUT_DIR"));
    std::fs::write(
        out_dir.join("c2_config_facts.rs"),
        format!("pub const C2_CONFIG_FACTS: &str = {facts:?};\n"),
    )
    .expect("C2：写入构建期配置事实失败");

    config
}

/// C2 能力面静态断言（设计 v20 §5.1）：生效集合恰好一个本地 `default`、范围 `main`、
/// 无 remote、权限仅 `core:default`。
///
/// 读取 tauri-build **实际写出**的 `OUT_DIR/capabilities.json`，再用与 codegen 相同的
/// `get_capabilities` 应用配置里的 capability 选择（R4 P1-06：不能只查磁盘候选）。
fn c2_capability_gate(config: &tauri_utils::config::Config) {
    use tauri_utils::acl::capability::Capability;

    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    println!(
        "cargo:rerun-if-changed={}",
        manifest.join("capabilities").display()
    );
    let out_dir = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("C2：缺少 OUT_DIR"));
    let capabilities_path = out_dir.join(tauri_utils::acl::CAPABILITIES_FILE_NAME);
    let from_files: std::collections::BTreeMap<String, Capability> = serde_json::from_str(
        &std::fs::read_to_string(&capabilities_path).unwrap_or_else(|error| {
            panic!(
                "C2：读取 tauri-build 生成的 {} 失败：{error}",
                capabilities_path.display()
            )
        }),
    )
    .expect("C2：解析 capabilities.json 失败");
    let selected = tauri_utils::acl::get_capabilities(config, from_files, None)
        .expect("C2：应用配置中的 capability 选择失败");
    let triple = std::env::var("TARGET").expect("C2：缺少 TARGET");
    let android = triple.contains("android");
    let target = tauri_utils::platform::Target::from_triple(&triple);
    let active = selected
        .iter()
        .filter(|(_, capability)| capability.is_active(&target))
        .collect::<Vec<_>>();

    // 唯一集合：每个目标只生效一个本地 default（Android 用独立能力文件覆盖
    // 重建标签；额外的 capability 都会扩大权限面，v20 §5.1）。
    let expected_identifier = if android {
        "default-android"
    } else {
        "default"
    };
    if active.len() != 1 || active[0].0.as_str() != expected_identifier {
        panic!(
            "C2：生效 capability 必须恰好是本地 {expected_identifier}（当前 {:?}）",
            active
                .iter()
                .map(|(identifier, _)| identifier.as_str())
                .collect::<Vec<_>>()
        );
    }
    for (identifier, capability) in active {
        // 任何 remote 定义都拒绝（`remote: { urls: [] }` 同样不是「纯本地」）。
        if capability.remote.is_some() {
            panic!("C2：capability {identifier} 不允许 remote 来源");
        }
        if !capability.local {
            panic!("C2：capability {identifier} 必须是本地能力（local=true）");
        }
        // Android 的入口主窗每次重建都用唯一标签（`main`、`main-N`）：能力必须
        // 同时覆盖首窗与重建标签；桌面只允许 `main`（Windows 不会重建）。
        let windows_ok = if android {
            capability.windows.len() == 2
                && capability.windows.iter().any(|window| window == "main")
                && capability.windows.iter().any(|window| window == "main-*")
        } else {
            capability.windows.len() == 1 && capability.windows[0] == "main"
        };
        if !windows_ok || capability.webviews.iter().any(|webview| webview != "main") {
            panic!("C2：capability {identifier} 的作用域必须限定 main 窗口/主 WebView");
        }
        // 权限集只允许已核查的 core:default：它包含的窗口/WebView 默认集不含
        // create；其它权限（含带 scope 的扩展项）一律拒绝，避免通过权限集间接
        // 传递建窗/远端能力（R3/R4）。R5 P1-03：断言**恰好**是一项 core:default，
        // 空列表不算通过（否则「没有权限」会被当成满足约束）。
        use tauri_utils::acl::capability::PermissionEntry;
        let exact_default = capability.permissions.len() == 1
            && matches!(
                &capability.permissions[0],
                PermissionEntry::PermissionRef(permission_id)
                    if permission_id.as_ref() == "core:default"
            );
        if !exact_default {
            panic!(
                "C2：capability {identifier} 的权限必须恰好是 core:default（当前 {:?}）",
                capability.permissions
            );
        }
    }
}

/// RFC 7386 JSON Merge Patch（与 tauri-build 使用的 json_patch::merge 同语义）。
fn merge_patch(target: &mut serde_json::Value, patch: &serde_json::Value) {
    match patch {
        serde_json::Value::Object(map) => {
            if !target.is_object() {
                *target = serde_json::Value::Object(Default::default());
            }
            let target = target.as_object_mut().expect("object");
            for (key, value) in map {
                if value.is_null() {
                    target.remove(key);
                } else {
                    merge_patch(
                        target.entry(key.clone()).or_insert(serde_json::Value::Null),
                        value,
                    );
                }
            }
        }
        other => *target = other.clone(),
    }
}

/// 原始 JSON 的重复键检测（任意层级，含 TAURI_CONFIG）。
///
/// serde_json 的 Value 解析会保留最后一个重复键：配置文件里 `"csp": ..., "csp": ...`
/// 这种写法在构建脚本与 codegen 里都“一致地”只看最后一个，但那不是可证明的边界，
/// 构建期按设计直接失败。
fn assert_no_duplicate_keys(raw: &str, label: &str) {
    use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};

    struct NoDuplicate;
    struct NoDuplicateVisitor;

    impl<'de> DeserializeSeed<'de> for NoDuplicate {
        type Value = ();

        fn deserialize<D>(self, deserializer: D) -> Result<(), D::Error>
        where
            D: de::Deserializer<'de>,
        {
            deserializer.deserialize_any(NoDuplicateVisitor)
        }
    }

    impl<'de> Visitor<'de> for NoDuplicateVisitor {
        type Value = ();

        fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
            formatter.write_str("任意 JSON")
        }

        fn visit_map<A>(self, mut map: A) -> Result<(), A::Error>
        where
            A: MapAccess<'de>,
        {
            let mut seen = std::collections::HashSet::new();
            while let Some(key) = map.next_key::<String>()? {
                if !seen.insert(key.clone()) {
                    return Err(de::Error::custom(format!("重复键「{key}」")));
                }
                map.next_value_seed(NoDuplicate)?;
            }
            Ok(())
        }

        fn visit_seq<A>(self, mut seq: A) -> Result<(), A::Error>
        where
            A: SeqAccess<'de>,
        {
            while seq.next_element_seed(NoDuplicate)?.is_some() {}
            Ok(())
        }

        fn visit_bool<E>(self, _: bool) -> Result<(), E> {
            Ok(())
        }
        fn visit_i64<E>(self, _: i64) -> Result<(), E> {
            Ok(())
        }
        fn visit_u64<E>(self, _: u64) -> Result<(), E> {
            Ok(())
        }
        fn visit_f64<E>(self, _: f64) -> Result<(), E> {
            Ok(())
        }
        fn visit_str<E>(self, _: &str) -> Result<(), E> {
            Ok(())
        }
        fn visit_string<E>(self, _: String) -> Result<(), E> {
            Ok(())
        }
        fn visit_unit<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_none<E>(self) -> Result<(), E> {
            Ok(())
        }
        fn visit_some<D>(self, deserializer: D) -> Result<(), D::Error>
        where
            D: de::Deserializer<'de>,
        {
            deserializer.deserialize_any(NoDuplicateVisitor)
        }
    }

    let mut deserializer = serde_json::Deserializer::from_str(raw);
    NoDuplicate
        .deserialize(&mut deserializer)
        .unwrap_or_else(|error| panic!("C2：{label} 含非法 JSON 或重复键：{error}"));
    deserializer
        .end()
        .unwrap_or_else(|error| panic!("C2：{label} 尾部有多余内容：{error}"));
}

fn c2_assert_config(config: &tauri_utils::config::Config, dev: bool, manifest: &std::path::Path) {
    use tauri_utils::config::FrontendDist;

    if !config.app.windows.is_empty() {
        panic!("C2：tauri 配置不允许预建窗口（唯一主窗口必须由 setup 创建）");
    }
    if config.app.security.asset_protocol.enable {
        panic!("C2：不允许启用 assetProtocol");
    }
    match config.build.dev_url.as_ref() {
        Some(_) if !dev => panic!("C2：发布配置不允许 devUrl（入口必须是内嵌打包资产）"),
        Some(url) => c2_guard::check_dev_url(url).unwrap_or_else(|error| panic!("{error}")),
        None => {}
    }
    match config.build.frontend_dist.as_ref() {
        Some(FrontendDist::Directory(dir)) if !dir.as_os_str().is_empty() => {
            // dev+devUrl 不内嵌资产（tauri-codegen 同口径）；其余情形必须能读到入口。
            if !(dev && config.build.dev_url.is_some()) {
                let index = manifest.join(dir).join("index.html");
                if !index.is_file() {
                    panic!(
                        "C2：frontendDist 缺少入口 index.html（{}）",
                        index.display()
                    );
                }
            }
        }
        _ => panic!("C2：frontendDist 必须是目录（内嵌打包资产）"),
    }
    let csp = c2_guard::entry_csp(config, dev);
    c2_guard::assert_entry_csp(csp).unwrap_or_else(|error| panic!("C2：{error}"));
}

/// 捕获「关于」页版本信息（git 提交 / rustc / 构建时间 / 应用版本）。
/// 应用版本以 gen/android/app/tauri.properties 的 tauri.androidName 为准（安卓
/// versionName 的同一来源，改一处即可），缺失时回退 crate 版本。
fn capture_build_info() {
    let manifest = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"));

    // git 短提交：HEAD 变化（新提交/切分支）触发本 crate 重编译刷新。
    println!(
        "cargo:rerun-if-changed={}/../../.git/HEAD",
        manifest.display()
    );
    let git = std::process::Command::new("git")
        .args(["rev-parse", "--short", "HEAD"])
        .current_dir(&manifest)
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=RCLAW_GIT={git}");

    let rustc = std::process::Command::new(std::env::var("RUSTC").as_deref().unwrap_or("rustc"))
        .arg("--version")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into());
    println!("cargo:rustc-env=RCLAW_RUSTC={rustc}");

    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    println!("cargo:rustc-env=RCLAW_BUILD_TIME={secs}");

    // 应用版本：tauri.properties 里 tauri.androidName（key=value 行解析）。
    // 同时接受 tauri.android.versionName——tauri CLI 驱动构建时会重新生成该
    // 文件且只写后一种拼写，只认一种会在 CLI 构建后悄悄回退到 crate 版本。
    let props = manifest.join("gen/android/app/tauri.properties");
    println!("cargo:rerun-if-changed={}", props.display());
    let text = std::fs::read_to_string(&props).unwrap_or_default();
    let read_prop = |key: &str| -> Option<String> {
        text.lines().find_map(|line| {
            line.strip_prefix(key)
                .map(|v| v.strip_prefix('=').unwrap_or_default().trim().to_string())
        })
    };
    let app_version = read_prop("tauri.androidName")
        .filter(|s| !s.is_empty())
        .or_else(|| read_prop("tauri.android.versionName"))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    println!("cargo:rustc-env=RCLAW_APP_VERSION={app_version}");
}
