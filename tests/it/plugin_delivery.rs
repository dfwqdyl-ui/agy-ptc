//! ticket 14：插件交付的静态检查（清单字段、路由规则）和工具描述（经 tools/list 黑盒取得）。
use crate::common;

use std::path::PathBuf;
use std::process::Command;

use serde_json::Value;

use common::{Client, Handshake};

fn plugin_dir() -> PathBuf {
    common::repo_root().join("plugin")
}

fn read_json(name: &str) -> Value {
    let p = plugin_dir().join(name);
    serde_json::from_str(&std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))).unwrap()
}

/// `plugin.json` 只用宿主文档列出的字段，且若声明了 `logo`，必须指向插件目录内存在的有效图片文件。
#[test]
fn plugin_json_uses_only_host_fields() {
    const ALLOWED: &[&str] = &[
        "name",
        "displayName",
        "description",
        "version",
        "logo",
        "suggestedPrompts",
        "author",
        "homepage",
        "repository",
        "disabled",
    ];
    let v = read_json("plugin.json");
    for k in v.as_object().unwrap().keys() {
        assert!(ALLOWED.contains(&k.as_str()), "plugin.json 含宿主不支持的字段 {k}");
    }
    assert_eq!(v["name"], "agy-ptc");
    if let Some(logo) = v.get("logo") {
        let rel = logo.as_str().expect("logo 必须是字符串");
        assert!(!rel.starts_with('/') && !rel.contains("://"), "logo 必须是相对插件目录的路径：{rel}");
        assert!(
            [".png", ".svg", ".jpg", ".jpeg", ".webp"].iter().any(|ext| rel.ends_with(ext)),
            "logo 扩展名不受支持：{rel}"
        );
        assert!(plugin_dir().join(rel).is_file(), "logo 文件不存在：{rel}");
    }
}

/// 两个工具必须声明 eager：lazy 时模型要经 call_mcp_tool 间接调用，实测使用率会明显下降。
#[test]
fn mcp_config_declares_both_tools_eager() {
    let cfg = read_json("mcp_config.json");
    let tools = &cfg["mcpServers"]["ptc"]["tools"];
    for name in ["run_code", "run"] {
        assert_eq!(tools[name]["eager"], true, "工具 {name} 必须声明 eager: true");
    }
}

/// `mcp_config.json`：顶层只有 mcpServers；每个服务只用宿主认的字段；command 是相对插件根目录的路径；服务键不是 vm。
#[test]
fn mcp_config_uses_only_host_fields_and_relative_command() {
    // tools：按工具声明 eager（2026-12-12 实测宿主识别，重启后工具直接成为原生工具）。
    const ALLOWED: &[&str] = &["command", "args", "env", "cwd", "url", "headers", "disabled", "variables", "tools"];
    let cfg = read_json("mcp_config.json");
    let top: Vec<&String> = cfg.as_object().unwrap().keys().collect();
    assert_eq!(top, ["mcpServers"], "顶层字段");
    let servers = cfg["mcpServers"].as_object().unwrap();
    assert!(!servers.is_empty());
    for (key, srv) in servers {
        assert!(!key.eq_ignore_ascii_case("vm"), "服务键不能用 vm（与旧的同名插件 Aliothmoon/agy-ptc 冲突）");
        for k in srv.as_object().unwrap().keys() {
            assert!(ALLOWED.contains(&k.as_str()), "服务 {key} 含宿主不支持的字段 {k}");
        }
        let cmd = srv["command"].as_str().expect("command 必须是字符串");
        assert!(cmd.starts_with("./"), "command 必须是相对插件根目录的路径：{cmd}");
        assert!(!cmd.contains("${"), "宿主不替换 command 里的变量：{cmd}");
        assert!(plugin_dir().join(&cmd[2..]).parent().unwrap().is_dir(), "command 所在目录不存在：{cmd}");
    }
}

/// 路由规则全文。
fn routing_rules() -> String {
    let p = plugin_dir().join("rules").join("AGENTS.md");
    std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()))
}

/// `rules/AGENTS.md` 不超过 30 行、2500 字节，覆盖四类路由、通用命令中 `run` 优先于 `run_code`、源头裁剪与异常降级。
/// 详细用法与限制留在工具描述里（由下面的描述测试守护）；仅对实测单靠描述不够的高频行为
/// （输出不放进对象、独立命令并发、暂存摘要与高频限流参数）保留精炼提醒。
#[test]
fn routing_rules_fit_30_lines_and_cover_four_routes() {
    let text = routing_rules();
    let lines = text.lines().count();
    assert!(lines <= 30, "路由规则 {lines} 行，超过 30 行");
    // 规则随每次请求进上下文；只限行数挡不住长行，曾在 30 行内涨到 4929 字节
    assert!(text.len() <= 2500, "路由规则 {} 字节，超过 2500；用法、示例和限制应写进工具描述", text.len());
    for needle in [
        "`run_code`",
        "`run`",
        "`run_command`",
        "read_file",
        "write_file",
        "edit_file",
        "120",
        "170",
        "call_mcp_tool",
        "cwd",
        "绝对路径",
        "不要拼 `cd`",
        "timeout_ms",
        "摘要参数",
        "截尾管道",
        "给了落盘路径", // 落盘可能失败，不能写成一定有路径
        "pwsh(",
        "bash(",
        "stdout/stderr",
        "退出码",
    ] {
        assert!(text.contains(needle), "路由规则没有提到 {needle}");
    }
    // 用户故事 7：批量处理或要解析、汇总文件时，在程序里用 Node 标准库读写文件，不能一概禁止
    assert!(text.contains("require('fs')"), "路由规则没有提到在 run_code 里用 Node 标准库读写文件");
    assert!(!text.contains("不要用命令或程序读写文件"), "路由规则不能一概禁止在程序里读写文件");

    // 按编号切分路由项，跳过文件路由与原生 run_command 路由，校验通用命令段落中 `run` 优先于 `run_code`
    // （不以全文首次出现位置判断，避免第 1 条多文件批处理提前提到 `run_code` 导致误判）
    let mut items: Vec<String> = Vec::new();
    for line in text.lines() {
        let is_numbered = line
            .split_once(". ")
            .is_some_and(|(prefix, _)| !prefix.is_empty() && prefix.chars().all(|c| c.is_ascii_digit()));
        if is_numbered {
            items.push(line.to_string());
        } else if line.trim().is_empty() {
            if !items.is_empty() {
                break;
            }
        } else if let Some(last) = items.last_mut() {
            last.push('\n');
            last.push_str(line);
        }
    }
    assert!(items.len() >= 4, "路由规则编号项不足 4 条：{items:?}");
    let general_cmd_items: Vec<&String> =
        items.iter().filter(|item| !item.contains("read_file") && !item.contains("`run_command`")).collect();
    assert!(general_cmd_items.len() >= 2, "通用命令路由项不足 2 条：{general_cmd_items:?}");

    let first_head = general_cmd_items[0].lines().next().unwrap_or("");
    let second_head = general_cmd_items[1].lines().next().unwrap_or("");
    let first_run = first_head.find("`run`");
    let first_run_code = first_head.find("`run_code`");
    assert!(
        first_run.is_some() && first_run_code.is_none_or(|rc| first_run.unwrap() < rc),
        "通用命令路由首条应优先推荐 `run`（位于 `run_code` 之前），实际：{first_head}"
    );
    assert!(
        second_head.contains("`run_code`") && !second_head.contains("`run`"),
        "通用命令路由次条应为 `run_code` 路由并说明其合法边界，实际：{second_head}"
    );
    assert!(
        (text.contains("异常降级") || text.contains("回退")) && text.contains("run_command"),
        "路由规则缺少异常降级或 run_command 回退指引"
    );
}

/// 路由规则：第 4 条要求命令输出用 `console.log` 原样打印，不放进对象。
/// 这句与 `run_code` 描述重复，但不能删：2026-12-25 用 gemini-helium-high 实测，只写在描述里时 9 次有 4 次
/// 把 stdout/stderr 放进 `JSON.stringify` 对象（换行变字面 `\n`），规则里也写时 21 次都没有。
#[test]
fn routing_rules_keep_command_output_out_of_objects() {
    let text = routing_rules();
    let item: Vec<&str> = text.lines().skip_while(|l| !l.starts_with("4. ")).take_while(|l| !l.is_empty()).collect();
    let line = item.iter().find(|l| l.contains("`JSON.stringify`")).unwrap_or(&"");
    for needle in ["stdout", "stderr", "`console.log` 原样打印", "不要放进返回对象", "字面 `\\n`"] {
        assert!(line.contains(needle), "第 4 条没有完整说明输出不要放进对象，缺 {needle}：{item:?}");
    }
}

/// 路由规则：第 4 条提醒独立命令并发、批量/跨步结果用 `store`/`load` 暂存摘要，且不出现 `read_file`/`run_command`；
/// 源头裁剪条附高频命令参数示例。
#[test]
fn routing_rules_guide_parallel_stash_and_narrowing() {
    let text = routing_rules();
    let item4: Vec<&str> = text.lines().skip_while(|l| !l.starts_with("4. ")).take_while(|l| !l.is_empty()).collect();
    assert!(!item4.is_empty(), "路由规则缺少第 4 条");
    let item4_text = item4.join("\n");
    for needle in ["`Promise.all`", "勿串行循环", "`store`/`load`", "暂存", "仅打印摘要"] {
        assert!(item4_text.contains(needle), "第 4 条缺少 {needle}：{item4:?}");
    }
    for forbidden in ["read_file", "`run_command`"] {
        assert!(!item4_text.contains(forbidden), "第 4 条不应出现 {forbidden}：{item4:?}");
    }
    let narrow = text.lines().find(|l| l.starts_with("- 优先用命令自身的早停或摘要参数")).unwrap_or("");
    for needle in ["`git diff --stat`", "`rg -l/-c`"] {
        assert!(narrow.contains(needle), "源头裁剪条缺少 {needle}：{narrow}");
    }
}

/// 路由规则：要分开看 stdout/stderr 的单条命令走 `run_code`。`run` 会把两个流合并，合并后无法再分开。
#[test]
fn routing_rules_send_split_streams_to_run_code() {
    let text = routing_rules();
    for (item, needle) in [("3. ", "无需 JS 处理、区分 stdout/stderr"), ("4. ", "分别处理 stdout/stderr")] {
        let head = text.lines().find(|l| l.starts_with(item)).unwrap_or("");
        assert!(head.contains(needle), "第 {item}条没有写明 {needle}：{head}");
    }
}

/// 路由规则：store/load 暂存出错是回退原生工具的例外。
#[test]
fn routing_rules_except_stash_errors_from_fallback() {
    let text = routing_rules();
    let fallback = text.lines().find(|l| l.starts_with("- 异常降级")).unwrap_or("");
    let exception = fallback.split_once("例外").map_or("", |(_, rest)| rest);
    for needle in ["`store`/`load`", "损坏", "配额", "重新生成"] {
        assert!(exception.contains(needle), "异常降级条目的暂存例外没有提到 {needle}：{fallback}");
    }
}

/// 插件目录内有安装说明，写明安装位置并提醒旧的同名插件。
#[test]
fn install_notes_mention_location_and_name_clash() {
    let p = plugin_dir().join("INSTALL.md");
    let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    for needle in [".agents\\plugins\\agy-ptc", ".gemini\\config\\plugins\\agy-ptc", "Aliothmoon/agy-ptc", "doctor"] {
        assert!(text.contains(needle), "安装说明没有提到 {needle}");
    }
}

/// `package.ps1` 与 `install.ps1` 的安装清单（`$installFiles` 数组，每行一项、单引号、路径相对 `plugin\`）等于
/// `git ls-files plugin` 去掉 `plugin/` 前缀，再加上构建产物 `bin/agy-ptc.exe`：新增插件文件忘了加进清单、
/// 或清单里的文件已被删掉，这里变红。没有 git 时按 `common::require` 的约定跳过。
#[test]
fn install_list_matches_tracked_plugin_files() {
    let parse_install_files = |name: &str| -> Vec<String> {
        let script = common::repo_root().join(name);
        let text = std::fs::read_to_string(&script).unwrap_or_else(|e| panic!("{}: {e}", script.display()));
        let mut listed: Vec<String> = text
            .trim_start_matches('\u{feff}')
            .lines()
            .skip_while(|l| l.trim() != "$installFiles = @(")
            .skip(1)
            .take_while(|l| l.trim() != ")")
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.trim_matches('\'').replace('\\', "/"))
            .collect();
        assert!(!listed.is_empty(), "{name} 里没有找到 `$installFiles = @(` 数组");
        listed.sort();
        listed
    };

    let Some(out) = common::require(
        "git",
        Command::new("git")
            .args(["ls-files", "-z", "--", "plugin"])
            .current_dir(common::repo_root())
            .output()
            .ok()
            .filter(|o| o.status.success()),
    ) else {
        return;
    };
    let mut want: Vec<String> = String::from_utf8(out.stdout)
        .unwrap()
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(|p| {
            p.strip_prefix("plugin/").unwrap_or_else(|| panic!("git ls-files 给出 plugin/ 之外的路径：{p}")).to_string()
        })
        .collect();
    want.push("bin/agy-ptc.exe".to_string());
    want.sort();
    for name in ["package.ps1", "install.ps1"] {
        let listed = parse_install_files(name);
        assert_eq!(listed, want, "{name} 的安装清单与 plugin/ 已跟踪文件（加 bin/agy-ptc.exe）不一致");
    }
}

/// tools/list 的完整输出（名称、描述、inputSchema）与快照 `tests/snapshots/tools_list.json` 一致。
/// 工具描述是面向模型的文本（按历史命令回放数据调过），改动 `src/mcp/tools.rs` 的生成方式时靠它保证逐字节不变；
/// 确实要改措辞时，先经人确认，再同步更新快照。
#[test]
fn tools_list_matches_snapshot() {
    let p = common::repo_root().join("tests").join("snapshots").join("tools_list.json");
    let text = std::fs::read_to_string(&p).unwrap_or_else(|e| panic!("{}: {e}", p.display()));
    let want: Value = serde_json::from_str(&text).unwrap();
    for h in Handshake::ALL {
        let mut c = Client::connect(h);
        let r = c.list();
        let got = r["result"]["tools"].clone();
        assert!(got.is_array(), "{h:?}: tools/list 没有返回工具列表：{r}");
        if let Some(d) = first_diff(&got, &want, "tools") {
            panic!("{h:?}: tools/list 与快照 {} 不一致：{d}", p.display());
        }
    }
}

/// 第一处不同的 JSON 路径与两侧的值；完全相同时为 None。字符串给出第一个不同字符起的片段。
fn first_diff(got: &Value, want: &Value, path: &str) -> Option<String> {
    match (got, want) {
        (Value::Object(a), Value::Object(b)) => {
            let keys: std::collections::BTreeSet<&String> = a.keys().chain(b.keys()).collect();
            keys.into_iter().find_map(|k| match (a.get(k), b.get(k)) {
                (Some(x), Some(y)) => first_diff(x, y, &format!("{path}.{k}")),
                (x, y) => Some(format!("{path}.{k}：实际 {x:?}，快照 {y:?}")),
            })
        }
        (Value::Array(a), Value::Array(b)) if a.len() != b.len() => {
            Some(format!("{path}：实际 {} 项，快照 {} 项", a.len(), b.len()))
        }
        (Value::Array(a), Value::Array(b)) => {
            a.iter().zip(b).enumerate().find_map(|(i, (x, y))| first_diff(x, y, &format!("{path}[{i}]")))
        }
        (Value::String(a), Value::String(b)) if a != b => {
            let n = a.chars().zip(b.chars()).take_while(|(x, y)| x == y).count();
            let rest = |s: &str| s.chars().skip(n).take(80).collect::<String>();
            Some(format!("{path}：第 {n} 个字符起不同，实际 {:?}，快照 {:?}", rest(a), rest(b)))
        }
        _ if got == want => None,
        _ => Some(format!("{path}：实际 {got}，快照 {want}")),
    }
}

fn descriptions() -> Vec<(String, String)> {
    let mut out = Vec::new();
    for h in Handshake::ALL {
        let mut c = Client::connect(h);
        let r = c.list();
        let tools = r["result"]["tools"].as_array().unwrap_or_else(|| panic!("{h:?}: {r}"));
        for t in tools {
            out.push((t["name"].as_str().unwrap().to_string(), t["description"].as_str().unwrap_or("").to_string()));
        }
    }
    out
}

/// run_code 的描述：并发多命令精简摘要示例、单命令优先 run、源头裁剪、轻重并发区分、阶段日志与全部既有局限，且 ≤ 2000 字节。
#[test]
fn run_code_description_has_example_and_all_caveats() {
    for (name, d) in descriptions().into_iter().filter(|(n, _)| n == "run_code") {
        for needle in [
            "JavaScript",
            "not TypeScript",
            "Example",
            "return",
            "await Promise.all([run(",
            "prefer `run`",
            "native command flags",
            "no Select-Object/head/tail pipes",
            "console.log",
            "pwsh(",
            "bash(",
            "require",
            "import()",
            "s.code !== 0",
            "s.truncated",
            "console.error(s.stderr",
            "not serial await loops",
            "timeoutMs",
            "timedOut",
            "lightweight independent",
            "batch heavy builds/tests",
            "Log milestones",
            "param()",
            "using",
            "8191",
            "%VAR%",
            "not awaited",
            "killed",
            "detached",
            "only for commands that finish",
            "cleans ANSI",
            "never put stdout/stderr in a returned object",
            "literal \\n",
            "stderr is separate",
            "2>$null",
            ".cmd/.bat",
        ] {
            assert!(d.contains(needle), "{name} 描述缺少 {needle:?}：{d}");
        }
        assert!(!d.contains("const r = await run('git'"), "{name} 描述不应保留单命令透传旧示例：{d}");
        assert!(!d.contains("throw new Error"), "{name} 描述示例不应示范 throw new Error：{d}");
        assert!(d.len() <= 2000, "{name} 描述 {} 字节，太长", d.len());
    }
}

/// run_code 的描述：多条命令自动排队，以及同步 store/load 的用途、作用域、未命中与删除方式。
#[test]
fn run_code_description_covers_queue_and_stash() {
    for (name, d) in descriptions().into_iter().filter(|(n, _)| n == "run_code") {
        for needle in [
            "queue",
            "`store(key, val)`",
            "`load(key)`",
            "Sync",
            "JSON",
            "MCP session and cwd",
            "undefined",
            "print a summary",
        ] {
            assert!(d.contains(needle), "{name} 描述缺少 {needle:?}：{d}");
        }
    }
}

/// run 的描述：明确单命令无论输出大小均可直用、与 run() 同一套启动规则、.cmd 的两个局限，以及何时改用 run_code / run_command，且 ≤ 1200 字节。
#[test]
fn run_description_mentions_limits_and_alternatives() {
    for (name, d) in descriptions().into_iter().filter(|(n, _)| n == "run") {
        for needle in [
            "argv",
            "merged in arrival order",
            "regardless of output size",
            "native command flags",
            "git diff --stat",
            "git log -n",
            "rg -l/-c/-m",
            "head and tail",
            "instead of `cd X; cmd`",
            ".cmd/.bat",
            "8191",
            "%VAR%",
            "[exit N]",
            "separate stdout/stderr",
            "run_code",
            "run_command",
            "Example",
            "\"cwd\"",
            "required",
            "absolute",
        ] {
            assert!(d.contains(needle), "{name} 描述缺少 {needle:?}：{d}");
        }
        assert!(
            !d.contains("output you only need part of"),
            "{name} 描述不应保留诱导大输出绕道 run_code 的旧措辞：{d}"
        );
        assert!(d.len() <= 1200, "{name} 描述 {} 字节，太长", d.len());
    }
}

/// 两个工具的 `timeout_ms` 参数描述动态包含默认值与范围，并提示接近默认时限时显式上调。
#[test]
fn timeout_ms_schema_mentions_default_bounds_and_raise_hint() {
    for h in Handshake::ALL {
        let mut c = Client::connect(h);
        let r = c.list();
        let tools = r["result"]["tools"].as_array().unwrap_or_else(|| panic!("{h:?}: {r}"));
        for t in tools {
            let name = t["name"].as_str().unwrap();
            let desc = t["inputSchema"]["properties"]["timeout_ms"]["description"].as_str().unwrap_or("");
            for needle in ["default 120000", "1000-170000", "raise"] {
                assert!(desc.contains(needle), "{h:?} {name}.timeout_ms 描述缺少 {needle:?}：{desc}");
            }
        }
    }
}

#[test]
fn plugin_json_has_name() {
    assert_eq!(read_json("plugin.json")["name"], "agy-ptc");
}

#[test]
fn mcp_config_uses_relative_command_and_mcp_arg() {
    let cfg = read_json("mcp_config.json");
    let servers = cfg["mcpServers"].as_object().unwrap();
    assert_eq!(servers.len(), 1);
    let (key, srv) = servers.iter().next().unwrap();
    assert_ne!(key, "vm", "服务键不能用 vm（与旧的同名插件冲突）");
    assert_eq!(srv["command"], "./bin/agy-ptc.exe");
    assert_eq!(srv["args"], serde_json::json!(["mcp"]));
    assert!(srv.get("cwd").is_none());
    // command 相对插件根目录解析：运行时单文件与 exe 同目录
    assert!(common::repo_root().join("plugin").join("bin").join("agy-ptc-runtime.cjs").is_file());
}
