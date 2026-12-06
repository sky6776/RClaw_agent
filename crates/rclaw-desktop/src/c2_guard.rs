// C2 配置判定：构建期（build.rs）与运行期（c2_entry）共用同一份实现。
//
// build.rs 用 `include!("src/c2_guard.rs")` 引入，因此本文件不能引用 crate 内其它
// 模块，只能依赖 std 与 `tauri_utils::config` 的配置类型。文件内不用 `//!` 内层
// 文档注释——`include!` 进 module 时内层属性不允许出现在该位置。
//
// 设计 v20 §5.1/§5.2：CSP 按 **map 语义**判定（指令名 ASCII 小写后重复即拒绝），
// frame-src/object-src 精确 `'none'`、child-src 缺省或 `'none'`；构建期把生效配置
// 事实写入 `OUT_DIR`，运行期与 `Context::config()` 比对，不一致同步退出。

use tauri_utils::config::{Config, Csp, CspDirectiveSources, FrontendDist};
use url::Url;

/// CSP 指令集合：指令名已 ASCII 小写、按名称排序（map 语义与确定性），值保持原样。
///
/// 重复指令按 map 语义拒绝：浏览器对重复指令取第一条，若构建/运行对「哪条生效」
/// 判断不一致，CSP 就不能作为安全边界。
///
/// map 形态还要校验语法（Tauri 会把键值原样拼成响应头策略）：指令名只能是
/// `[A-Za-z0-9-]`，源项不能包含 `;`（否则一个值就能注入新指令），也不能为空。
pub fn csp_directives(csp: &Csp) -> Result<Vec<(String, Vec<String>)>, String> {
    let mut directives: Vec<(String, Vec<String>)> = match csp {
        Csp::Policy(policy) => {
            // Tauri 把策略串转 map 时按 ASCII 空格分词；非 ASCII 空白/控制字符会
            // 造成「C2 认为有 frame-src 禁令、浏览器实际没有」的分歧（R3 P1-09）。
            for ch in policy.chars() {
                if (ch.is_whitespace() && ch != ' ') || ch.is_control() {
                    return Err(
                        "CSP 策略只允许 ASCII 空格作为分隔符（拒绝非 ASCII 空白/控制字符）".into(),
                    );
                }
            }
            policy
                .split(';')
                .filter_map(|part| {
                    let mut words = part.split_whitespace();
                    let name = words.next()?;
                    Some((
                        name.to_ascii_lowercase(),
                        words.map(str::to_string).collect(),
                    ))
                })
                .collect()
        }
        Csp::DirectiveMap(map) => {
            let mut out = Vec::with_capacity(map.len());
            for (name, sources) in map {
                let name = name.to_ascii_lowercase();
                if name.is_empty()
                    || !name
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                {
                    return Err(format!("CSP 指令名非法（{name:?}）"));
                }
                let values = match sources {
                    CspDirectiveSources::Inline(text) => {
                        text.split_whitespace().map(str::to_string).collect()
                    }
                    CspDirectiveSources::List(list) => list.clone(),
                };
                for value in &values {
                    if value.contains(';') {
                        return Err(format!("CSP 指令 {name} 的源项不能包含 ';'"));
                    }
                }
                out.push((name, values));
            }
            out
        }
    };
    // HashMap 迭代顺序不固定：排序后两侧（build.rs/运行期）事实才能逐字节比较。
    directives.sort_by(|left, right| left.0.cmp(&right.0));
    let mut duplicate: Option<&str> = None;
    for pair in directives.windows(2) {
        if pair[0].0 == pair[1].0 {
            duplicate = Some(pair[0].0.as_str());
            break;
        }
    }
    if let Some(name) = duplicate {
        return Err(format!("CSP 指令重复（{name}）"));
    }
    Ok(directives)
}

/// 必需指令：frame-src/object-src 精确 `'none'`，child-src 缺省或 `'none'`。
pub fn assert_entry_csp(csp: Option<&Csp>) -> Result<(), String> {
    let Some(csp) = csp else {
        return Err("CSP 缺失（必须禁止子帧/对象）".into());
    };
    let directives = csp_directives(csp)?;
    let value = |name: &str| {
        directives
            .iter()
            .find(|(directive, _)| directive == name)
            .map(|(_, values)| values.as_slice())
    };
    let is_none = |name: &str| match value(name) {
        Some(values) => values.len() == 1 && values[0] == "'none'",
        None => false,
    };
    if !is_none("frame-src") {
        return Err("CSP frame-src 必须精确 'none'".into());
    }
    if !is_none("object-src") {
        return Err("CSP object-src 必须精确 'none'".into());
    }
    if let Some(values) = value("child-src") {
        if !(values.len() == 1 && values[0] == "'none'") {
            return Err("CSP child-src 缺省或必须为 'none'".into());
        }
    }
    Ok(())
}

/// 生效 CSP：dev 优先 `dev_csp`，回落 `csp`；发布只认 `csp`（与 tauri-codegen 同步）。
pub fn entry_csp(config: &Config, dev: bool) -> Option<&Csp> {
    if dev {
        config
            .app
            .security
            .dev_csp
            .as_ref()
            .or(config.app.security.csp.as_ref())
    } else {
        config.app.security.csp.as_ref()
    }
}

fn directives_fact(csp: Option<&Csp>) -> serde_json::Value {
    match csp {
        None => serde_json::Value::Null,
        Some(csp) => match csp_directives(csp) {
            Err(error) => serde_json::json!({ "error": error }),
            // 元组序列化成数组：字段/元素边界由 JSON 保留，不受分隔符影响。
            Ok(directives) => serde_json::to_value(directives).unwrap_or(serde_json::Value::Null),
        },
    }
}

/// 生效配置事实（构建期写入 OUT_DIR，运行期比对）。
///
/// 只含入口信任不变式涉及的字段；用 JSON 结构化编码（不是分隔符拼接），不同
/// 字段/数组元素划分不会因 `;`/`,`/`=` 等字符产生碰撞。两侧解析同一份配置，
/// 字符串必须逐字节一致。
pub fn config_facts(config: &Config) -> String {
    let dist = match config.build.frontend_dist.as_ref() {
        Some(FrontendDist::Directory(path)) => {
            serde_json::json!({ "kind": "dir", "path": path.to_string_lossy() })
        }
        Some(FrontendDist::Files(files)) => serde_json::json!({
            "kind": "files",
            "paths": files
                .iter()
                .map(|path| path.to_string_lossy().into_owned())
                .collect::<Vec<_>>(),
        }),
        Some(FrontendDist::Url(url)) => {
            serde_json::json!({ "kind": "url", "url": url.to_string() })
        }
        Some(_) => serde_json::json!({ "kind": "other" }),
        None => serde_json::Value::Null,
    };
    serde_json::json!({
        "windows": config.app.windows.len(),
        "dist": dist,
        "devUrl": config
            .build
            .dev_url
            .as_ref()
            .map(|url| url.to_string())
            .unwrap_or_default(),
        "asset": config.app.security.asset_protocol.enable,
        // R5 P1-03：codegen 用这份选择决定生效 ACL；它必须同样进入构建期
        // 事实与运行期比对，否则「两次读取之间有效选择变化」不会被发现。
        "capabilities": serde_json::to_value(&config.app.security.capabilities)
            .unwrap_or(serde_json::Value::Null),
        "csp": directives_fact(config.app.security.csp.as_ref()),
        "devCsp": directives_fact(config.app.security.dev_csp.as_ref()),
    })
    .to_string()
}

/// devUrl 只允许开发服务器（http/https）；发布构建不允许存在。
pub fn check_dev_url(dev_url: &Url) -> Result<(), String> {
    if !matches!(dev_url.scheme(), "http" | "https") {
        return Err("C2：devUrl 只允许 http/https 开发服务器".into());
    }
    if dev_url.host_str().is_none() {
        return Err("C2：devUrl 缺少主机名".into());
    }
    // userinfo 与导航同源判定不一致（导航侧拒绝 userinfo）：配置预检提前拒绝，
    // 两个入口不能对同一个 devUrl 得出不同结论（R3 P2-05）。
    if !dev_url.username().is_empty() || dev_url.password().is_some() {
        return Err("C2：devUrl 不允许携带 userinfo".into());
    }
    if dev_url.host_str() == Some("tauri.localhost") {
        return Err("C2：devUrl 不能指向打包入口域名".into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(value: &str) -> Csp {
        Csp::Policy(value.to_string())
    }

    #[test]
    fn entry_csp_accepts_exact_directives_only() {
        assert!(assert_entry_csp(Some(&policy(
            "default-src 'self'; frame-src 'none'; object-src 'none'"
        )))
        .is_ok());
        assert!(assert_entry_csp(Some(&policy(
            "frame-src 'none'; child-src 'none'; object-src 'none'"
        )))
        .is_ok());
        assert!(assert_entry_csp(None).is_err());
        assert!(assert_entry_csp(Some(&policy("object-src 'none'"))).is_err());
        assert!(assert_entry_csp(Some(&policy("frame-src 'self'; object-src 'none'"))).is_err());
        assert!(assert_entry_csp(Some(&policy(
            "frame-src 'none'; object-src 'none'; child-src 'self'"
        )))
        .is_err());
    }

    #[test]
    fn duplicate_directives_are_rejected_with_map_semantics() {
        // 指令名大小写不敏感：重复即拒绝，不能按「第一条生效」放行。
        assert!(assert_entry_csp(Some(&policy(
            "frame-src 'none'; object-src 'none'; FRAME-SRC *"
        )))
        .is_err());
        // 值大小写不影响指令名查重。
        assert!(csp_directives(&policy("frame-src 'none'; frame-src 'none'")).is_err());
    }

    #[test]
    fn directive_map_is_supported_and_validated() {
        use std::collections::HashMap;
        let mut map = HashMap::new();
        map.insert(
            "frame-src".to_string(),
            CspDirectiveSources::List(vec!["'none'".to_string()]),
        );
        map.insert(
            "object-src".to_string(),
            CspDirectiveSources::Inline("'none'".to_string()),
        );
        map.insert(
            "child-src".to_string(),
            CspDirectiveSources::List(vec!["'none'".to_string()]),
        );
        assert!(assert_entry_csp(Some(&Csp::DirectiveMap(map))).is_ok());

        // 源项里出现 ';'：Tauri 把 map 原样拼进响应头策略，等于注入新指令。
        let mut injected = HashMap::new();
        injected.insert(
            "frame-src".to_string(),
            CspDirectiveSources::Inline("'none'; script-src *".to_string()),
        );
        injected.insert(
            "object-src".to_string(),
            CspDirectiveSources::Inline("'none'".to_string()),
        );
        assert!(assert_entry_csp(Some(&Csp::DirectiveMap(injected))).is_err());

        // 指令名大小写不同但归一后重复：按 map 语义拒绝。
        let mut duplicate = HashMap::new();
        duplicate.insert(
            "frame-src".to_string(),
            CspDirectiveSources::List(vec!["'none'".to_string()]),
        );
        duplicate.insert(
            "FRAME-SRC".to_string(),
            CspDirectiveSources::List(vec!["*".to_string()]),
        );
        duplicate.insert(
            "object-src".to_string(),
            CspDirectiveSources::List(vec!["'none'".to_string()]),
        );
        assert!(assert_entry_csp(Some(&Csp::DirectiveMap(duplicate))).is_err());
    }
}
