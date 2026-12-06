//! 子进程环境过滤。
//!
//! 宿主（Windows 桌面）把 gbrain 凭据等敏感值注入**进程环境**（内嵌引擎从
//! `std::env` 读取，见 `rclaw-gbrain`），而 stdio MCP / shell / 浏览器等子进程
//! 会默认继承整个环境。宿主调用 [`set_child_env_denylist`] 登记这些变量名后，
//! 外部命令启动前经 [`scrub_std_command`] / [`scrub_tokio_command`] 剔除；
//! server 自己显式声明的 env 在剔除之后应用，仍然生效。
//!
//! 默认名单为空：CLI / APK / Termux 不受影响。

use std::sync::{Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

static DENYLIST: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// 环境变量写入与子进程「scrub → spawn」互斥：写侧（宿主注入凭据）取写锁，
/// 子进程侧从 scrub 起持有读锁直到 `spawn()` 返回——防止「scrub 时还没登记、
/// spawn 时新值已写入」的窗口继承明文。
static ENV_RW: RwLock<()> = RwLock::new(());

/// 宿主修改敏感环境变量时持有（与 [`spawn_read_guard`] 互斥）。
pub fn env_write_guard() -> RwLockWriteGuard<'static, ()> {
    ENV_RW
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 子进程侧：从 scrub 到 `spawn()` 完成期间持有。
pub fn spawn_read_guard() -> RwLockReadGuard<'static, ()> {
    ENV_RW
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 同 [`spawn_read_guard`]，但等待受预算约束（R34-07）：写侧持有锁时按剩余
/// 时间 try 轮询，超时返回 `None`——调用方按未确认处理，绝不无界阻塞在
/// 环境写侧之后。锁损坏按可恢复处理（与其它入口一致）。
pub fn spawn_read_guard_bounded(
    budget: std::time::Duration,
) -> Option<RwLockReadGuard<'static, ()>> {
    let deadline = std::time::Instant::now() + budget;
    loop {
        match ENV_RW.try_read() {
            Ok(guard) => return Some(guard),
            Err(std::sync::TryLockError::WouldBlock) => {
                let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                if remaining.is_zero() {
                    return None;
                }
                // 睡眠按剩余时长截断（R35-07）。
                std::thread::sleep(std::time::Duration::from_millis(5).min(remaining));
            }
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                return Some(poisoned.into_inner());
            }
        }
    }
}

/// 登记不传给子进程的环境变量名（整体替换；传空表即清空）。
pub fn set_child_env_denylist(names: Vec<String>) {
    // 中毒（持锁线程 panic）也恢复：登记失败会让密钥漏给子进程，不能静默。
    let mut guard = DENYLIST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *guard = names;
}

/// 当前名单（快照）。
pub fn child_env_denylist() -> Vec<String> {
    DENYLIST
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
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

    /// 两个用例共用进程级 denylist 与探针变量，串行执行避免互相清理。
    static TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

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
        let _serial = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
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

    #[test]
    fn tokio_scrub_keeps_explicitly_redeclared_env() {
        use super::scrub_tokio_command;
        let _serial = TEST_LOCK.lock().unwrap_or_else(|p| p.into_inner());
        set_child_env_denylist(vec!["RCLAW_TEST_DENY".into()]);
        std::env::set_var("RCLAW_TEST_DENY", "secret");

        // 当前线程 runtime + block_on：守卫不跨 async 等待点（避免 await_holding_lock）。
        let run = |readd: bool| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("build runtime");
            runtime.block_on(async move {
                #[cfg(windows)]
                let mut cmd = tokio::process::Command::new("cmd");
                #[cfg(not(windows))]
                let mut cmd = tokio::process::Command::new("sh");
                #[cfg(windows)]
                cmd.args(["/C", "echo %RCLAW_TEST_DENY%"]);
                #[cfg(not(windows))]
                cmd.args(["-c", "echo $RCLAW_TEST_DENY"]);
                scrub_tokio_command(&mut cmd);
                if readd {
                    // 显式声明在剔除之后应用：仍然生效（技能/工作流依赖这条语义）。
                    cmd.env("RCLAW_TEST_DENY", "explicit");
                }
                cmd.output().await.expect("spawn probe")
            })
        };

        // 先证明剔除生效（继承的 secret 读不到），再证明显式重加可用。
        let filtered = run(false);
        assert!(
            filtered.status.success(),
            "probe failed: {:?}",
            filtered.status
        );
        let text = String::from_utf8_lossy(&filtered.stdout);
        assert!(!text.contains("secret"), "denylisted env leaked: {text}");

        let readded = run(true);
        assert!(
            readded.status.success(),
            "probe failed: {:?}",
            readded.status
        );
        let text = String::from_utf8_lossy(&readded.stdout);
        assert!(text.contains("explicit"), "explicit env lost: {text}");

        std::env::remove_var("RCLAW_TEST_DENY");
        set_child_env_denylist(Vec::new());
    }
}
