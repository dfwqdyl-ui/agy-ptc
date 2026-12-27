//! ticket 13：`agy-ptc doctor` 自检子命令（主接缝：直接运行子命令，断言输出、退出码和总耗时）。
//!
//! 输出每项一行，形如 `<项目>: <状态> ...`，状态为 `ok` / `MISSING` / `FAIL` / `SKIPPED`（延迟一行另有 `partial`）。
//! 缺少运行时用覆写变量模拟（指向不存在的文件），不改动本机安装。
//! 并发跑测时放宽防卡死上限以消除冷启调度抖动；设置 `AGY_PTC_TEST_PERF=1` 时仍严格强制 6s / 2s 门槛。
use crate::common;

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use common::{pwsh7, require};

fn perf_strict() -> bool {
    std::env::var_os("AGY_PTC_TEST_PERF").is_some_and(|v| v == "1")
}

/// 完整自检（及缺 PowerShell）耗时上限：默认并发态放宽至 20s，PERF 严格模式保持 6s。
fn doctor_limit() -> Duration {
    if perf_strict() { Duration::from_secs(6) } else { Duration::from_secs(20) }
}

/// 缺 Node 提前退出耗时上限：默认并发态放宽至 5s，PERF 严格模式保持 2s。
fn missing_node_limit() -> Duration {
    if perf_strict() { Duration::from_secs(2) } else { Duration::from_secs(5) }
}

struct Report {
    out: String,
    code: i32,
    elapsed: Duration,
}

impl Report {
    /// 以 `<label>:` 开头的那一行。
    fn line(&self, label: &str) -> &str {
        let prefix = format!("{label}:");
        self.out
            .lines()
            .find(|l| l.starts_with(&prefix))
            .unwrap_or_else(|| panic!("no `{label}` line in:\n{}", self.out))
    }

    fn status(&self, label: &str) -> &str {
        self.line(label)[label.len() + 1..].split_whitespace().next().unwrap_or("")
    }
}

fn doctor(envs: &[(&str, String)]) -> Report {
    let temp = common::test_temp_dir("doctor");
    let _reaper = common::Reaper(temp.clone());
    let mut cmd = Command::new(common::exe_path());
    cmd.arg("doctor")
        .env("AGY_PTC_RUNTIME", common::runtime_path())
        .env("AGY_PTC_TEST_TEMP_DIR", &temp)
        .env_remove("AGY_PTC_NODE")
        .env_remove("AGY_PTC_PWSH")
        .env_remove("AGY_PTC_BASH");
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let t0 = Instant::now();
    let o = cmd.output().expect("run agy-ptc doctor");
    let elapsed = t0.elapsed();
    let out = String::from_utf8_lossy(&o.stdout).into_owned();
    eprintln!("--- doctor ({elapsed:?}, exit {:?}) ---\n{out}{}", o.status.code(), String::from_utf8_lossy(&o.stderr));
    Report { out, code: o.status.code().unwrap_or(-1), elapsed }
}

fn git_bash() -> Option<PathBuf> {
    let found = std::env::var_os("ProgramFiles")
        .map(|p| PathBuf::from(p).join(r"Git\bin\bash.exe"))
        .filter(|p| p.is_file() && p.with_file_name("..").join("git-bash.exe").is_file());
    require("Git for Windows", found)
}

fn missing(tag: &str) -> String {
    common::test_temp_dir(tag).join("does-not-exist.exe").to_string_lossy().into_owned()
}

/// 本机运行时齐全：每一项都有结果、都正常，退出码 0，几秒内完成。
#[test]
fn reports_every_item_on_a_complete_machine() {
    if pwsh7().is_none() || git_bash().is_none() {
        return;
    }
    let r = doctor(&[]);
    for label in ["Node.js", "Runtime", "PowerShell 7", "Git Bash", "Job Object", "Orphan pipes"] {
        assert_eq!(r.status(label), "ok", "{label}:\n{}", r.out);
    }
    assert!(r.line("Node.js").contains("v2"), "{}", r.out);
    assert!(r.line("Node.js").contains("node.exe"), "{}", r.out);
    assert!(r.line("PowerShell 7").contains("pwsh.exe") && r.line("PowerShell 7").contains(" 7."), "{}", r.out);
    assert!(r.line("Git Bash").contains("bash.exe"), "{}", r.out);
    // 延迟对比：argv 直启与经冷启 pwsh 各有一个毫秒数
    assert_eq!(r.status("Latency"), "ok", "{}", r.out);
    let latency = r.line("Latency");
    assert!(latency.contains("argv") && latency.contains("pwsh"), "{latency}");
    assert!(latency.matches(" ms").count() >= 2, "{latency}");
    assert_eq!(r.code, 0, "{}", r.out);
    assert!(r.elapsed < doctor_limit(), "doctor took {:?}", r.elapsed);
}

/// 缺 PowerShell 7：只有它报 MISSING（原因里带覆写的路径），延迟一行只剩 argv 一侧，其余照常，退出码仍为 0。
#[test]
fn missing_pwsh_only_affects_its_own_items() {
    if git_bash().is_none() {
        return;
    }
    let bad = missing("doctor-no-pwsh");
    let r = doctor(&[("AGY_PTC_PWSH", bad.clone())]);
    assert_eq!(r.status("PowerShell 7"), "MISSING", "{}", r.out);
    assert!(r.line("PowerShell 7").contains(&bad), "{}", r.out);
    assert_eq!(r.status("Latency"), "partial", "{}", r.out);
    assert!(r.line("Latency").contains("argv") && r.line("Latency").contains(" ms"), "{}", r.out);
    for label in ["Node.js", "Runtime", "Git Bash", "Job Object", "Orphan pipes"] {
        assert_eq!(r.status(label), "ok", "{label}:\n{}", r.out);
    }
    assert_eq!(r.code, 0, "{}", r.out);
    assert!(r.elapsed < doctor_limit(), "doctor took {:?}", r.elapsed);
}

/// 缺 Git Bash：只有它报 MISSING，其余照常。
#[test]
fn missing_git_bash_only_affects_its_own_item() {
    if pwsh7().is_none() {
        return;
    }
    let bad = missing("doctor-no-bash");
    let r = doctor(&[("AGY_PTC_BASH", bad.clone())]);
    assert_eq!(r.status("Git Bash"), "MISSING", "{}", r.out);
    assert!(r.line("Git Bash").contains(&bad), "{}", r.out);
    for label in ["Node.js", "Runtime", "PowerShell 7", "Latency", "Job Object", "Orphan pipes"] {
        assert_eq!(r.status(label), "ok", "{label}:\n{}", r.out);
    }
    assert_eq!(r.code, 0, "{}", r.out);
}

/// 缺 Node：Node 一行报 MISSING 并给出原因；其余各项都依赖 Node 执行探测程序，逐行标 SKIPPED，不中止、很快返回，退出码 1。
#[test]
fn missing_node_is_reported_and_dependent_items_are_skipped() {
    let bad = missing("doctor-no-node");
    let r = doctor(&[("AGY_PTC_NODE", bad.clone())]);
    assert_eq!(r.status("Node.js"), "MISSING", "{}", r.out);
    assert!(r.line("Node.js").contains(&bad) && r.line("Node.js").contains("AGY_PTC_NODE"), "{}", r.out);
    for label in ["PowerShell 7", "Git Bash", "Latency", "Job Object", "Orphan pipes"] {
        assert_eq!(r.status(label), "SKIPPED", "{label}:\n{}", r.out);
    }
    assert_eq!(r.code, 1, "{}", r.out);
    assert!(r.elapsed < missing_node_limit(), "doctor took {:?}", r.elapsed);
}

/// Git Bash 覆写直接指向 `usr\bin\bash.exe`（不经 `bin\bash.exe` 启动器、PATH 上没有 /usr/bin）：照样探测出这个路径。
#[test]
fn git_bash_override_without_the_launcher_is_reported() {
    let Some(bash) = git_bash() else { return };
    let direct = bash.parent().unwrap().join(r"..\usr\bin\bash.exe");
    let r = doctor(&[("AGY_PTC_BASH", direct.to_string_lossy().into_owned())]);
    let line = r.line("Git Bash").to_lowercase();
    assert!(line.starts_with("git bash: ok") && line.contains(r"\usr\bin\bash.exe"), "{}", r.out);
}

/// 用环境变量指定的路径生效：输出里是指定的路径，并注明来自哪个变量。
#[test]
fn override_paths_take_effect() {
    let (Some(pwsh), Some(bash)) = (pwsh7(), git_bash()) else { return };
    let node = common::node_exe();
    let r = doctor(&[
        ("AGY_PTC_NODE", node.to_string_lossy().into_owned()),
        ("AGY_PTC_PWSH", pwsh.to_string_lossy().into_owned()),
        ("AGY_PTC_BASH", bash.to_string_lossy().into_owned()),
    ]);
    let has = |label: &str, p: &Path, var: &str| {
        let line = r.line(label).to_lowercase();
        assert!(line.starts_with(&format!("{}: ok", label.to_lowercase())), "{}", r.out);
        assert!(line.contains(&p.to_string_lossy().to_lowercase()) && line.contains(&var.to_lowercase()), "{}", r.out);
    };
    has("Node.js", &node, "AGY_PTC_NODE");
    has("PowerShell 7", &pwsh, "AGY_PTC_PWSH");
    has("Git Bash", &bash, "AGY_PTC_BASH");
}
