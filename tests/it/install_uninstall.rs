//! `install.ps1` 与 `uninstall.ps1` 的隔离集成测试。
use crate::common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const MANIFEST_FILES: &[&str] = &[
    "plugin.json",
    "mcp_config.json",
    "INSTALL.md",
    r"rules\AGENTS.md",
    r"assets\logo.svg",
    r"bin\agy-ptc.exe",
    r"bin\agy-ptc-runtime.cjs",
];

fn stage_plugin(root: &Path) -> PathBuf {
    let staged = root.join("staged-plugin");
    let src_plugin = common::repo_root().join("plugin");
    for rel in MANIFEST_FILES {
        let dst = staged.join(rel);
        fs::create_dir_all(dst.parent().unwrap()).unwrap();
        let src = if *rel == r"bin\agy-ptc.exe" { common::exe_path() } else { src_plugin.join(rel) };
        fs::copy(&src, &dst).unwrap_or_else(|e| panic!("复制 {} -> {} 失败：{e}", src.display(), dst.display()));
    }
    staged
}

fn setup_fake_host(root: &Path) -> (PathBuf, PathBuf, PathBuf, Vec<u8>, Vec<u8>) {
    let home = root.join("home");
    let global_cfg = home.join(r".gemini\antigravity\mcp_config.json");
    fs::create_dir_all(global_cfg.parent().unwrap()).unwrap();
    let global_bytes = br#"{"mcpServers":{"keep":{"command":"existing"}}}"#.to_vec();
    fs::write(&global_cfg, &global_bytes).unwrap();

    let plugins_dir = root.join("plugins");
    let other_meta = plugins_dir.join(r"other-plugin\plugin.json");
    fs::create_dir_all(other_meta.parent().unwrap()).unwrap();
    let other_bytes = br#"{"name":"other-plugin"}"#.to_vec();
    fs::write(&other_meta, &other_bytes).unwrap();

    (home, plugins_dir, global_cfg, global_bytes, other_bytes)
}

fn run_script(pwsh: &Path, script: &str, home: &Path, local_app_data: &Path, args: &[String]) -> Output {
    let mut cmd = Command::new(pwsh);
    cmd.arg("-NoProfile").arg("-File").arg(common::repo_root().join(script)).args(args);
    cmd.env("USERPROFILE", home);
    common::isolate_stats_env(&mut cmd, local_app_data);
    cmd.output().unwrap_or_else(|e| panic!("执行 {script} 失败：{e}"))
}

fn output_text(out: &Output) -> String {
    format!("stdout:\n{}\nstderr:\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

#[test]
fn install_copies_manifest_and_preserves_host_config_and_other_plugins() {
    let Some(pwsh) = common::pwsh7() else { return };
    let root = common::temp_root("install-copy");
    let staged = stage_plugin(&root);
    let (home, plugins_dir, global_cfg, global_bytes, other_bytes) = setup_fake_host(&root);
    let local_app_data = root.join("localappdata");
    let other_meta = plugins_dir.join(r"other-plugin\plugin.json");

    let args = vec![
        "-InstallTo".into(),
        plugins_dir.display().to_string(),
        "-SourceDir".into(),
        staged.display().to_string(),
        "-SkipDoctor".into(),
    ];
    let out = run_script(&pwsh, "install.ps1", &home, &local_app_data, &args);
    assert!(out.status.success(), "install.ps1 -SkipDoctor 失败：{}", output_text(&out));

    let dest = plugins_dir.join("agy-ptc");
    for rel in MANIFEST_FILES {
        let want = fs::read(staged.join(rel)).unwrap();
        let got = fs::read(dest.join(rel)).unwrap_or_else(|e| panic!("缺少安装文件 {rel}：{e}"));
        assert_eq!(got, want, "安装文件内容不一致：{rel}");
    }
    assert_eq!(fs::read(&global_cfg).unwrap(), global_bytes, "全局 mcp_config.json 不得被修改");
    assert_eq!(fs::read(&other_meta).unwrap(), other_bytes, "同级其他插件不得被修改");

    // 幂等重复安装。
    let repeat = run_script(&pwsh, "install.ps1", &home, &local_app_data, &args);
    assert!(repeat.status.success(), "重复安装失败：{}", output_text(&repeat));

    // 不带 -SkipDoctor 运行（验证安装后 doctor 自检链路）。
    let doctor_args =
        vec!["-InstallTo".into(), plugins_dir.display().to_string(), "-SourceDir".into(), staged.display().to_string()];
    let with_doctor = run_script(&pwsh, "install.ps1", &home, &local_app_data, &doctor_args);
    assert!(with_doctor.status.success(), "install.ps1（含 doctor）失败：{}", output_text(&with_doctor));
    let stdout = String::from_utf8_lossy(&with_doctor.stdout);
    assert!(stdout.contains("agy-ptc doctor"), "输出应包含 doctor 摘要：{stdout}");
}

#[test]
fn uninstall_removes_only_agy_ptc_and_is_idempotent() {
    let Some(pwsh) = common::pwsh7() else { return };
    let root = common::temp_root("uninstall-clean");
    let staged = stage_plugin(&root);
    let (home, plugins_dir, global_cfg, global_bytes, other_bytes) = setup_fake_host(&root);
    let local_app_data = root.join("localappdata");
    let other_meta = plugins_dir.join(r"other-plugin\plugin.json");

    let install_args = vec![
        "-InstallTo".into(),
        plugins_dir.display().to_string(),
        "-SourceDir".into(),
        staged.display().to_string(),
        "-SkipDoctor".into(),
    ];
    let inst = run_script(&pwsh, "install.ps1", &home, &local_app_data, &install_args);
    assert!(inst.status.success(), "安装失败：{}", output_text(&inst));

    let uninstall_args = vec!["-InstallTo".into(), plugins_dir.display().to_string()];
    let out = run_script(&pwsh, "uninstall.ps1", &home, &local_app_data, &uninstall_args);
    assert!(out.status.success(), "卸载失败：{}", output_text(&out));
    assert!(!plugins_dir.join("agy-ptc").exists(), "agy-ptc 目录应已删除");
    assert!(plugins_dir.is_dir(), "上层插件根目录应保留");
    assert_eq!(fs::read(&global_cfg).unwrap(), global_bytes, "全局 mcp_config.json 不得被修改");
    assert_eq!(fs::read(&other_meta).unwrap(), other_bytes, "同级其他插件不得被修改");

    // 幂等重复卸载。
    let repeat = run_script(&pwsh, "uninstall.ps1", &home, &local_app_data, &uninstall_args);
    assert!(repeat.status.success(), "重复卸载应幂等成功：{}", output_text(&repeat));
}

#[test]
fn uninstall_purge_data_cleans_only_agy_ptc_dirs() {
    let Some(pwsh) = common::pwsh7() else { return };
    let root = common::temp_root("uninstall-purge");
    let staged = stage_plugin(&root);
    let (home, plugins_dir, _, _, _) = setup_fake_host(&root);
    let local_app_data = root.join("localappdata");

    let tmp_parent = root.join("tmp");
    let tmp_target = tmp_parent.join("agy-ptc");
    let tmp_keep = tmp_parent.join("keep.txt");
    fs::create_dir_all(tmp_target.join("spill")).unwrap();
    fs::write(tmp_target.join(r"spill\a.txt"), "spill").unwrap();
    fs::write(&tmp_keep, "keep-tmp").unwrap();

    let data_parent = root.join("data");
    let data_target = data_parent.join("agy-ptc");
    let data_keep = data_parent.join("keep.txt");
    fs::create_dir_all(data_target.join("stats")).unwrap();
    fs::write(data_target.join(r"stats\calls.jsonl"), "{}\n").unwrap();
    fs::write(&data_keep, "keep-data").unwrap();

    let install_args = vec![
        "-InstallTo".into(),
        plugins_dir.display().to_string(),
        "-SourceDir".into(),
        staged.display().to_string(),
        "-SkipDoctor".into(),
    ];
    let inst = run_script(&pwsh, "install.ps1", &home, &local_app_data, &install_args);
    assert!(inst.status.success(), "安装失败：{}", output_text(&inst));

    let uninstall_args = vec![
        "-InstallTo".into(),
        plugins_dir.display().to_string(),
        "-PurgeData".into(),
        "-TempDir".into(),
        tmp_target.display().to_string(),
        "-DataDir".into(),
        data_target.display().to_string(),
    ];
    let out = run_script(&pwsh, "uninstall.ps1", &home, &local_app_data, &uninstall_args);
    assert!(out.status.success(), "PurgeData 卸载失败：{}", output_text(&out));
    assert!(!plugins_dir.join("agy-ptc").exists(), "agy-ptc 目录应已删除");
    assert!(!tmp_target.exists(), "临时 agy-ptc 目录应已清理");
    assert!(!data_target.exists(), "数据 agy-ptc 目录应已清理");
    assert_eq!(fs::read_to_string(&tmp_keep).unwrap(), "keep-tmp", "临时目录同级文件不得被删除");
    assert_eq!(fs::read_to_string(&data_keep).unwrap(), "keep-data", "数据目录同级文件不得被删除");
}

#[test]
fn uninstall_refuses_to_delete_unrecognized_plugin_dir() {
    let Some(pwsh) = common::pwsh7() else { return };
    let root = common::temp_root("uninstall-guard");
    let (home, plugins_dir, _, _, _) = setup_fake_host(&root);
    let local_app_data = root.join("localappdata");
    let dest = plugins_dir.join("agy-ptc");
    fs::create_dir_all(&dest).unwrap();

    // 情况 1：plugin.json 存在但 name 不是 agy-ptc。
    let meta = dest.join("plugin.json");
    fs::write(&meta, r#"{"name":"someone-else"}"#).unwrap();
    let args = vec!["-InstallTo".into(), plugins_dir.display().to_string()];
    let out = run_script(&pwsh, "uninstall.ps1", &home, &local_app_data, &args);
    assert!(!out.status.success(), "name 不匹配时应拒绝删除：{}", output_text(&out));
    assert!(meta.is_file(), "被拒绝删除的目录内容必须保留");

    // 情况 2：目录缺少 plugin.json。
    fs::remove_file(&meta).unwrap();
    let marker = dest.join("keep.txt");
    fs::write(&marker, "do-not-delete").unwrap();
    let out2 = run_script(&pwsh, "uninstall.ps1", &home, &local_app_data, &args);
    assert!(!out2.status.success(), "缺少 plugin.json 时应拒绝删除：{}", output_text(&out2));
    assert!(marker.is_file(), "缺少清单时目录内容必须保留");

    // 情况 3：-CleanTemp 传入非 agy-ptc 末段目录名时也必须拒绝删除。
    let bad_tmp = root.join("not-agy-ptc");
    fs::create_dir_all(&bad_tmp).unwrap();
    let bad_marker = bad_tmp.join("keep.txt");
    fs::write(&bad_marker, "safe").unwrap();
    let bad_args = vec![
        "-InstallTo".into(),
        plugins_dir.display().to_string(),
        "-CleanTemp".into(),
        "-TempDir".into(),
        bad_tmp.display().to_string(),
    ];
    let out3 = run_script(&pwsh, "uninstall.ps1", &home, &local_app_data, &bad_args);
    assert!(!out3.status.success(), "TempDir 末段名不是 agy-ptc 时应拒绝清理：{}", output_text(&out3));
    assert!(bad_marker.is_file(), "非 agy-ptc 临时目录必须保留");
}

#[test]
fn powershell_scripts_have_utf8_bom() {
    for name in ["install.ps1", "uninstall.ps1", "package.ps1"] {
        let path = common::repo_root().join(name);
        let bytes = fs::read(&path).unwrap_or_else(|e| panic!("读取 {} 失败：{e}", path.display()));
        assert!(
            bytes.starts_with(&[0xEF, 0xBB, 0xBF]),
            "{name} 必须以 UTF-8 BOM (EF BB BF) 开头以兼容 Windows PowerShell 5.1"
        );
    }
}

fn find_ps51() -> Option<PathBuf> {
    let windir = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
    let ps51 = PathBuf::from(windir).join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    if ps51.is_file() {
        return Some(ps51);
    }
    assert!(
        std::env::var_os("AGY_PTC_TEST_REQUIRE_ALL").is_none(),
        "Windows PowerShell 5.1 missing: {}",
        ps51.display()
    );
    eprintln!("SKIPPED: Windows PowerShell 5.1 missing: {}", ps51.display());
    None
}

/// 在单次 `powershell.exe` 进程内批量语法解析 `dir` 下的指定脚本。
/// 目录通过非 `AGY_PTC_TEST_*` 环境变量传入并用 `Join-Path` 拼接，避免路径中的空格与单引号被命令行转义破坏。
fn parse_scripts_with_ps51(ps51: &Path, dir: &Path, names: &[&str]) -> Output {
    let list = names.iter().map(|n| format!("'{}'", n.replace('\'', "''"))).collect::<Vec<_>>().join(", ");
    let parse_cmd = format!(
        "foreach ($name in @({list})) {{ \
            $tokens = $null; $errs = $null; \
            $path = Join-Path $env:PTC_PS51_PARSE_DIR $name; \
            try {{ \
                [System.Management.Automation.Language.Parser]::ParseFile($path, [ref]$tokens, [ref]$errs) | Out-Null \
            }} catch {{ \
                Write-Error \"$name : $_\"; exit 1 \
            }}; \
            if ($errs.Count -gt 0) {{ \
                Write-Error \"$name : 语法错误\"; \
                $errs | ForEach-Object {{ Write-Error \"$name : $_\" }}; \
                exit 1 \
            }} \
        }}"
    );
    Command::new(ps51)
        .args(["-NoProfile", "-Command", &parse_cmd])
        .env("PTC_PS51_PARSE_DIR", dir)
        .output()
        .unwrap_or_else(|e| panic!("调用 powershell.exe 批量解析 {:?} 失败：{e}", names))
}

#[test]
fn ps51_batch_parse_handles_spaces_quotes_and_reports_second_script_error() {
    let Some(ps51) = find_ps51() else { return };
    let root = common::temp_root("ps51-parse");
    let dir = root.join("dir 'a b'");
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("first.ps1"), "Write-Output 'ok'\n").unwrap();
    fs::write(dir.join("second.ps1"), "Write-Output 'ok2'\n").unwrap();

    let ok = parse_scripts_with_ps51(&ps51, &dir, &["first.ps1", "second.ps1"]);
    assert!(ok.status.success(), "含空格与单引号目录的合法脚本应解析通过：{}", output_text(&ok));

    fs::write(dir.join("second.ps1"), "function broken {\n").unwrap();
    let bad = parse_scripts_with_ps51(&ps51, &dir, &["first.ps1", "second.ps1"]);
    assert!(!bad.status.success(), "第二个脚本存在语法错误时应返回非零退出码：{}", output_text(&bad));
    let stderr = String::from_utf8_lossy(&bad.stderr);
    assert!(stderr.contains("second.ps1"), "stderr 应报告出错脚本名 second.ps1：{stderr}");
}

#[test]
fn windows_powershell_51_parses_and_runs_install_inplace_and_uninstall() {
    let Some(ps51) = find_ps51() else { return };

    // 1. 单次 PS 5.1 进程批量语法解析零错误
    let parse = parse_scripts_with_ps51(&ps51, &common::repo_root(), &["install.ps1", "uninstall.ps1"]);
    assert!(
        parse.status.success(),
        "Windows PowerShell 5.1 批量解析 install.ps1/uninstall.ps1 失败：{}",
        output_text(&parse)
    );

    // 2. 隔离临时目录跑通安装、原地重复安装（-SourceDir == <pluginsRoot>\agy-ptc）与卸载
    let root = common::temp_root("ps51-install");
    let staged = stage_plugin(&root);
    let (home, plugins_dir, global_cfg, global_bytes, other_bytes) = setup_fake_host(&root);
    let local_app_data = root.join("localappdata");
    let other_meta = plugins_dir.join(r"other-plugin\plugin.json");
    let dest = plugins_dir.join("agy-ptc");

    let run_ps51 = |script: &str, args: &[String]| -> Output {
        let mut cmd = Command::new(&ps51);
        cmd.arg("-NoProfile")
            .arg("-ExecutionPolicy")
            .arg("Bypass")
            .arg("-File")
            .arg(common::repo_root().join(script))
            .args(args);
        cmd.env("USERPROFILE", &home);
        common::isolate_stats_env(&mut cmd, &local_app_data);
        cmd.output().unwrap_or_else(|e| panic!("powershell.exe 执行 {script} 失败：{e}"))
    };

    let install_args = vec![
        "-InstallTo".into(),
        plugins_dir.display().to_string(),
        "-SourceDir".into(),
        staged.display().to_string(),
        "-SkipDoctor".into(),
    ];
    let inst = run_ps51("install.ps1", &install_args);
    assert!(inst.status.success(), "PS 5.1 install.ps1 失败：{}", output_text(&inst));
    assert!(dest.join(r"bin\agy-ptc.exe").is_file(), "PS 5.1 安装后应存在 agy-ptc.exe");

    // 原地重复安装（含 doctor）：源目录等于目标目录时不得因 Copy-Item 自覆盖报错
    let inplace_args =
        vec!["-InstallTo".into(), plugins_dir.display().to_string(), "-SourceDir".into(), dest.display().to_string()];
    let inplace = run_ps51("install.ps1", &inplace_args);
    assert!(inplace.status.success(), "PS 5.1 原地重复安装失败：{}", output_text(&inplace));

    let uninstall_args = vec!["-InstallTo".into(), plugins_dir.display().to_string()];
    let uninst = run_ps51("uninstall.ps1", &uninstall_args);
    assert!(uninst.status.success(), "PS 5.1 uninstall.ps1 失败：{}", output_text(&uninst));
    assert!(!dest.exists(), "PS 5.1 卸载后 agy-ptc 目录应已删除");
    assert_eq!(fs::read(&global_cfg).unwrap(), global_bytes, "全局 mcp_config.json 不得被修改");
    assert_eq!(fs::read(&other_meta).unwrap(), other_bytes, "同级其他插件不得被修改");
}
