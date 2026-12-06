package ai.rclaw.app;

import android.content.Context;
import android.content.SharedPreferences;

import java.io.File;
import java.io.IOException;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.util.HashMap;
import java.util.Map;

import org.json.JSONObject;

/**
 * v2 轻量配置壳：配置内容回归 filesDir/rclaw.toml（桌面 GUI 向导/设置页编辑，
 * 旧版 SharedPreferences 逐项配置层已随 v0.2.0 UI 一起删除）。这里只保留：
 * - 保活链路的本地偏好（should_run / watchdog 退避状态，与 rclaw.toml 解耦）；
 * - nativeStart 所需的 AndroidConfig 启动 JSON 组装（读固定路径，缺配置即待配置态）。
 */
public final class AppConfig {
    private AppConfig() {}

    public static SharedPreferences preferences(Context context) {
        return context.getSharedPreferences("rclaw_service", Context.MODE_PRIVATE);
    }

    /** 首次运行向导是否已经落盘配置（filesDir/rclaw.toml）。待配置态下原生运行时不装配，
     *  看门狗不能把「没有心跳」当成故障。 */
    public static boolean hasConfig(Context context) {
        return new File(context.getFilesDir(), "rclaw.toml").isFile();
    }

    /** C2 §8.15 首迁见证：PackageManager 的安装代际（lastUpdateTime/firstInstallTime）
     *  与 base.apk 路径写进 **filesDir 根**（与工作区无关的固定私有位置），Rust
     *  首迁门禁据此核对「本次启动来自真实安装的包」。绝不能先创建 filesDir/agent：
     *  旧版升级时 agent/ 不存在是「把 filesDir/rclaw 整体搬过来」的前提，提前建根
     *  会让旧会话被当成全新安装（R18 P0-03）。best effort：写失败只会让门禁
     *  fail closed（带明确报错），不会放过。 */
    public static void recordApkInstallIdentity(Context context) {
        try {
            android.content.pm.PackageManager pm = context.getPackageManager();
            android.content.pm.PackageInfo info = pm.getPackageInfo(context.getPackageName(), 0);
            String sourceDir = context.getApplicationInfo().sourceDir;
            File root = context.getFilesDir();
            if (root == null) {
                return;
            }
            JSONObject json = new JSONObject();
            json.put("last_update_time_ms", info.lastUpdateTime);
            json.put("first_install_time_ms", info.firstInstallTime);
            json.put("source_dir", sourceDir == null ? "" : sourceDir);
            json.put("package", context.getPackageName());
            File tmp = new File(root, "state.apk_install.json.tmp");
            File target = new File(root, "state.apk_install.json");
            try (java.io.FileOutputStream out = new java.io.FileOutputStream(tmp)) {
                out.write(json.toString().getBytes(StandardCharsets.UTF_8));
                out.getFD().sync();
            }
            // 原子替换（NIO move）：先删后改名会让见证出现「缺席窗口」，启动竞速
            // 时读到缺失会 fail closed（R18 P1-09）。
            try {
                java.nio.file.Files.move(
                        tmp.toPath(),
                        target.toPath(),
                        java.nio.file.StandardCopyOption.REPLACE_EXISTING,
                        java.nio.file.StandardCopyOption.ATOMIC_MOVE);
            } catch (Throwable atomicError) {
                java.nio.file.Files.move(
                        tmp.toPath(),
                        target.toPath(),
                        java.nio.file.StandardCopyOption.REPLACE_EXISTING);
            }
        } catch (Throwable error) {
            trace(context, "apk-install-identity failed: " + error);
        }
    }

    /** 取证失败时的最小启动 JSON（R23 P2-04）：只含 files_dir 与事实版本。
     *  版本字段让 Rust 区分「现代宿主但本次取证失败（Invalid）」与「旧宿主
     *  不支持事实（Absent）」；前者不回退到可能陈旧的落盘见证。 */
    public static String minimalJson(Context context, File filesDir) {
        JSONObject json = new JSONObject();
        try {
            json.put("files_dir", filesDir.getAbsolutePath());
            json.put("apk_facts_version", 1);
        } catch (org.json.JSONException error) {
            throw new IllegalStateException("minimal launch config", error);
        }
        return json.toString();
    }

    /** 生命周期取证：vivo 裁剪 logcat，杀进程/健康检查的判定只能落盘才可回溯
     *  （files/lifecycle_trace.txt，run-as 读取）。追加写，单行一条；超过
     *  256KB 直接清空重来（取证日志可丢弃，防无限增长占满 files）。 */
    public static void trace(Context context, String message) {
        try {
            File file = new File(context.getFilesDir(), "lifecycle_trace.txt");
            if (file.length() > 256 * 1024L) {
                file.delete();
            }
            String line = String.format("%1$tF %1$tT.%1$tL pid=%2$d %3$s%n",
                    System.currentTimeMillis(), android.os.Process.myPid(), message);
            Files.write(file.toPath(),
                    line.getBytes(StandardCharsets.UTF_8),
                    java.nio.file.StandardOpenOption.CREATE,
                    java.nio.file.StandardOpenOption.APPEND);
        } catch (IOException ignored) {
        }
    }

    /** 组装 Rust AndroidConfig 启动 JSON；rclaw.toml 缺失时 toml_config 为 null（待配置态）。 */
    public static String toJson(Context context) {
        File filesDir = context.getFilesDir();
        File noBackup = new File(filesDir.getParentFile(), "no_backup");
        File skillConfigsDir = new File(noBackup, "rclaw-skill-configs");
        JSONObject json = new JSONObject();
        try {
            json.put("files_dir", filesDir.getAbsolutePath());
            json.put("workspace_dir", new File(filesDir, "rclaw").getAbsolutePath());
            json.put("bundled_skills_dir",
                    new File(filesDir, "runtime/bundled-skills").getAbsolutePath());
            // 版本握手：Rust 只在 marker 等于该值时才认为解包完成（防止与原地
            // 重解包并发遍历同一棵树）。读不到版本号不写字段（Rust 退旧语义）。
            String bundledSkillsVersion = RuntimeAssets.currentVersion(context);
            if (bundledSkillsVersion != null) {
                json.put("bundled_skills_version", bundledSkillsVersion);
            }
            json.put("skill_configs_dir", skillConfigsDir.getAbsolutePath());
            // C2 首迁：PackageManager 的安装事实随启动 JSON 下发，Rust 用进程
            // 私有环境变量交给 bootstrap（不依赖可被陈旧文件遮蔽的落盘见证）。
            // 事实版本与取证成败分开（R22 P2-04）：新宿主恒带此字段；取证失败时
            // 四个安装字段缺席 = Invalid（不回退落盘见证），旧宿主完全无此字段。
            json.put("apk_facts_version", 1);
            try {
                android.content.pm.PackageInfo apkInfo =
                        context.getPackageManager().getPackageInfo(context.getPackageName(), 0);
                json.put("apk_last_update_time_ms", apkInfo.lastUpdateTime);
                json.put("apk_first_install_time_ms", apkInfo.firstInstallTime);
                json.put("apk_source_dir", context.getApplicationInfo().sourceDir);
                json.put("apk_package", context.getPackageName());
                // filesDir 是一个明确位置（R20 P1-03）：首迁见证只从这里读。
                json.put("apk_files_dir", filesDir.getAbsolutePath());
            } catch (Throwable ignored) {
            }
            File tomlFile = new File(filesDir, "rclaw.toml");
            if (tomlFile.isFile()) {
                String toml = new String(
                        Files.readAllBytes(tomlFile.toPath()), StandardCharsets.UTF_8);
                json.put("toml_config", toml);
            }
            JSONObject configs = new JSONObject();
            for (Map.Entry<String, String> entry : readSkillConfigs(skillConfigsDir).entrySet()) {
                configs.put(entry.getKey(), entry.getValue());
            }
            json.put("skill_configs", configs);
            // 审批表由 Rust 侧（rclaw-skill-approvals.json）持久化，无需经启动 JSON 传递。
            json.put("approved_skill_scripts", new JSONObject());
        } catch (org.json.JSONException | IOException error) {
            throw new IllegalStateException("Unable to assemble launch config", error);
        }
        return json.toString();
    }

    /** 兼容旧 instrumentation 的读取入口（与 readSkillConfigs 同义）。 */
    public static Map<String, String> loadSkillConfigs(Context context) {
        File skillConfigsDir = new File(
                new File(context.getFilesDir().getParentFile(), "no_backup"),
                "rclaw-skill-configs");
        return readSkillConfigs(skillConfigsDir);
    }

    private static Map<String, String> readSkillConfigs(File root) {
        Map<String, String> result = new HashMap<>();
        File[] entries = root.listFiles();
        if (entries == null) {
            return result;
        }
        for (File entry : entries) {
            if (entry.isFile() && entry.getName().endsWith(".toml")) {
                try {
                    result.put(entry.getName(),
                            new String(Files.readAllBytes(entry.toPath()), StandardCharsets.UTF_8));
                } catch (IOException ignored) {
                    // 单个配置读失败跳过；Rust 侧对未知键有校验。
                }
            } else if (entry.isDirectory()) {
                for (File inner : entry.listFiles() == null ? new File[0] : entry.listFiles()) {
                    if (inner.isFile() && inner.getName().endsWith(".toml")) {
                        try {
                            result.put(entry.getName() + "/" + inner.getName(),
                                    new String(Files.readAllBytes(inner.toPath()),
                                            StandardCharsets.UTF_8));
                        } catch (IOException ignored) {
                        }
                    }
                }
            }
        }
        return result;
    }
}
