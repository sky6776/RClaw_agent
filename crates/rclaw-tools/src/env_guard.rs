//! 子进程环境过滤。
//!
//! 宿主（Windows 桌面）把 gbrain 凭据等敏感值注入**进程环境**（内嵌引擎从
//! `std::env` 读取，见 `rclaw-gbrain`），而 stdio MCP / shell / 浏览器等子进程
//! 会默认继承整个环境。宿主调用 [`set_child_env_denylist`] 登记这些变量名后，
//! 外部命令启动前经 [`scrub_std_command`] / [`scrub_tokio_command`] 剔除；
//! server 自己显式声明的 env 在剔除之后应用，仍然生效。
//!
//! 默认名单为空：CLI / APK / Termux 不受影响。

use std::sync::Mutex;

static DENYLIST: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// 登记不传给子进程的环境变量名（整体替换；传空表即清空）。
pub fn set_child_env_denylist(names: Vec<String>) {
    if let Ok(mut guard) = DENYLIST.lock() {
        *guard = names;
    }
}

/// 当前名单（快照）。
pub fn child_env_denylist() -> Vec<String> {
    DENYLIST
        .lock()
        .map(|guard| guard.clone())
        .unwrap_or_default()
}

/// 从 `std::process::Command` 的继承环境里剔除名单内的变量。
pub fn scrub_std_command(cmd: &mut std::process::Command) {
    for name in child_env_denylist() {
        cmd.env_remove(name);
    }
}

/// 从 `tokio::process::Command` 的继承环境里剔除名单内的变量。
pub fn scrub_tokio_command(cmd: &mut tokio::process::Command) {
    for name in child_env_denylist() {
        cmd.env_remove(name);
    }
}

#[cfg(test)]
mod tests {
    use super::{child_env_denylist, scrub_std_command, set_child_env_denylist};

    /// 实启子进程回显探针变量；`scrub` 决定是否应用过滤。
    fn run_probe(scrub: bool) -> String {
        std::env::set_var("RCLAW_TEST_DENY", "secret");
        #[cfg(windows)]
        let mut cmd = std::process::Command::new("cmd");
        #[cfg(not(windows))]
        let mut cmd = std::process::Command::new("sh");
        #[cfg(windows)]
        cmd.arg("/C").arg("echo %RCLAW_TEST_DENY%");
        #[cfg(not(windows))]
        cmd.arg("-c").arg("echo $RCLAW_TEST_DENY");
        if scrub {
            scrub_std_command(&mut cmd);
        }
        let output = cmd.output().expect("spawn probe");
        assert!(output.status.success(), "probe failed: {:?}", output.status);
        String::from_utf8_lossy(&output.stdout).into_owned()
    }

    #[test]
    fn denylist_round_trips_and_scrubs() {
        set_child_env_denylist(vec!["RCLAW_TEST_DENY".into()]);
        assert_eq!(child_env_denylist(), vec!["RCLAW_TEST_DENY".to_string()]);

        // 基线：未过滤时子进程能看到值——证明探针本身有效（防止过滤代码根本没生效
        // 也能「通过」的假阳性）。
        let baseline = run_probe(false);
        assert!(
            baseline.contains("secret"),
            "probe baseline missing value: {baseline}"
        );

        // 过滤后子进程读不到值。
        let filtered = run_probe(true);
        assert!(
            !filtered.contains("secret"),
            "denylisted env leaked: {filtered}"
        );

        std::env::remove_var("RCLAW_TEST_DENY");
        set_child_env_denylist(Vec::new());
    }

    #[tokio::test]
    async fn tokio_scrub_keeps_explicitly_redeclared_env() {
        use super::scrub_tokio_command;
        set_child_env_denylist(vec!["RCLAW_TEST_DENY".into()]);
        std::env::set_var("RCLAW_TEST_DENY", "secret");

        #[cfg(windows)]
        let mut cmd = tokio::process::Command::new("cmd");
        #[cfg(not(windows))]
        let mut cmd = tokio::process::Command::new("sh");
        #[cfg(windows)]
        cmd.args(["/C", "echo %RCLAW_TEST_DENY%"]);
        #[cfg(not(windows))]
        cmd.args(["-c", "echo $RCLAW_TEST_DENY"]);
        scrub_tokio_command(&mut cmd);
        // 显式声明在剔除之后应用：仍然生效（技能/工作流依赖这条语义）。
        cmd.env("RCLAW_TEST_DENY", "explicit");

        let output = cmd.output().await.expect("spawn probe");
        assert!(output.status.success(), "probe failed: {:?}", output.status);
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("explicit"), "explicit env lost: {text}");

        std::env::remove_var("RCLAW_TEST_DENY");
        set_child_env_denylist(Vec::new());
    }
}
