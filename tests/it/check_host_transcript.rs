//! ticket 02：宿主会话验收脚本 `scripts/check-host-transcript.ps1` 黑盒回归测试。
use crate::common;

use std::process::Command;

use serde_json::json;

use common::{pwsh7, repo_root, test_temp_dir};

/// 运行 `scripts/check-host-transcript.ps1 -Path <fixture>`，返回严格解码且无 BOM 的 UTF-8 stdout。
fn run_script(fixture: &std::path::Path) -> String {
    let pwsh = pwsh7().expect("需要 PowerShell 7");
    let script = repo_root().join("scripts").join("check-host-transcript.ps1");
    let out = Command::new(pwsh)
        .args(["-NoLogo", "-NoProfile", "-File"])
        .arg(&script)
        .arg("-Path")
        .arg(fixture)
        .output()
        .expect("启动 pwsh 失败");

    assert!(
        out.status.success(),
        "脚本退出非零 ({:?})\nstderr: {}\nstdout: {}",
        out.status,
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout),
    );
    assert!(!out.stdout.starts_with(&[0xEF, 0xBB, 0xBF]), "stdout 不得包含 UTF-8 BOM");
    String::from_utf8(out.stdout).expect("stdout 必须是合法 UTF-8")
}

#[test]
fn mixed_batch_eager_legacy_markers_and_corrupt_lines() {
    if pwsh7().is_none() {
        return;
    }

    let dir = test_temp_dir("transcript-check");
    let fixture = dir.join("transcript_full.jsonl");

    // 构造覆盖全部边界的合成 transcript：
    // Batch 1: eager run（字符串化参数）+ 非 agy-ptc 占位 + eager 旧插件 + eager 错误大小写 + 下划线服务名 eager run_code（含大小写重复 env 键与空键）
    let batch1_planner = json!({
        "step_index": 1,
        "type": "PLANNER_RESPONSE",
        "tool_calls": [
            {
                "name": "mcp_agy-ptc_ptc_run",
                "args": r#"{"argv":["git","status","--short"],"cwd":"E:\\repo","timeout_ms":5000,"max_output_bytes":4096}"#,
            },
            {
                "name": "read_file",
                "args": { "Path": "E:\\repo\\README.md" },
            },
            {
                "name": "mcp_agy-ptc_vm_exec",
                "args": { "cmd": "should-be-ignored-eager" },
            },
            {
                "name": "mcp_agy-ptc_ptc_RUN",
                "args": { "argv": ["echo", "bad-case"] },
            },
            {
                "name": "mcp_agy-ptc_my_ptc_run_code",
                "args": {
                    "code": "return 42",
                    "cwd": r"E:\work",
                    "env": {
                        "PATH": r"C:\a",
                        "Path": r"C:\b",
                        "": "empty",
                    },
                },
            },
        ],
    });
    let batch1_results = [
        json!({
            "step_index": 2,
            "source": "MODEL",
            "status": "DONE",
            "content": "Created At: 2026-12-20T07:00:00Z\nCompleted At: 2026-12-20T07:00:03Z\nclean\n",
        }),
        json!({
            "step_index": 3,
            "source": "MODEL",
            "status": "DONE",
            "content": "Created At: 2026-12-20T07:00:03Z\nCompleted At: 2026-12-20T07:00:04Z\n[truncated: fake]\n",
        }),
        json!({
            "step_index": 4,
            "source": "MODEL",
            "status": "DONE",
            "content": "should-be-ignored-eager",
        }),
        json!({
            "step_index": 5,
            "source": "MODEL",
            "status": "DONE",
            "content": "bad-case",
        }),
        json!({
            "step_index": 6,
            "source": "MODEL",
            "status": "DONE",
            "content": "Created At: 2026-12-20T07:00:05Z\nCompleted At: 2026-12-20T07:00:06Z\n42",
        }),
    ];

    // Batch 2: 真实 GENERIC ERROR（非空 content + 字符串 error）、legacy 旧插件、legacy 错误大小写、
    // 空白 content 回退 error（含方括号路径与 spill truncated 附注）、
    // legacy call_mcp_tool（UNC 路径 + 结构化 error 对象）、legacy 预算不足无路径
    let batch2_planner = json!({
        "step_index": 10,
        "type": "PLANNER_RESPONSE",
        "tool_calls": [
            {
                "name": "mcp_agy-ptc_ptc_run_code",
                "args": { "code": "throw new Error('boom')", "cwd": r"E:\repo" },
            },
            {
                "name": "call_mcp_tool",
                "args": {
                    "ServerName": "agy-ptc_vm",
                    "ToolName": "exec",
                    "Arguments": { "cmd": "nope-legacy" },
                },
            },
            {
                "name": "call_mcp_tool",
                "args": {
                    "ServerName": "agy-ptc_ptc",
                    "ToolName": "RUN_CODE",
                    "Arguments": { "code": "return 'bad-case-legacy'" },
                },
            },
            {
                "name": "mcp_agy-ptc_ptc_run_code",
                "args": { "code": "return 'fallback'", "cwd": r"E:\repo" },
            },
            {
                "name": "call_mcp_tool",
                "args": {
                    "ServerName": "\"agy-ptc_ptc\"",
                    "ToolName": "\"run_code\"",
                    "Arguments": r#"{"code":"return 'unc'","cwd":"E:\\repo"}"#,
                },
            },
            {
                "name": "call_mcp_tool",
                "args": {
                    "ServerName": "agy-ptc_ptc",
                    "ToolName": "run_code",
                    "Arguments": { "code": "return 'nopath'" },
                },
            },
        ],
    });
    let batch2_results = [
        json!({
            "step_index": 11,
            "source": "MODEL",
            "status": "ERROR",
            "content": "Created At: 2026-12-20T07:01:00Z\nCompleted At: 2026-12-20T07:01:01Z\npartial output",
            "error": "tool failed: [exit 9]\nsecond line",
        }),
        json!({
            "step_index": 12,
            "source": "MODEL",
            "status": "DONE",
            "content": "nope-legacy",
        }),
        json!({
            "step_index": 13,
            "source": "MODEL",
            "status": "DONE",
            "content": "bad-case-legacy",
        }),
        json!({
            "step_index": 14,
            "source": "MODEL",
            "status": "ERROR",
            "content": "Created At: 2026-12-20T07:01:02Z\nCompleted At: 2026-12-20T07:01:04Z\n   \n",
            "error": "[queue timeout after 5s]\n[return value truncated at 32 MiB]\n[truncated: 省略 500 字节；完整输出 1000 字节 / 20 行：C:\\tmp\\dir [a] b\\spill.log；spill truncated at 32 MiB，落盘文件 100000 字节]",
        }),
        json!({
            "step_index": 15,
            "source": "MODEL",
            "status": "DONE",
            "content": "Created At: 2026-12-20T07:01:04Z\nCompleted At: 2026-12-20T07:01:05Z\n[truncated: 省略 12 字节；完整输出 120 字节 / 3 行：\\\\filesrv\\share\\ptc [1]\\out.txt；spill truncated at 32 MiB，落盘文件 999 字节]\n[exit 2]\n[error] oops\n[timeout after 1s]\n[clamped: timeout_ms]",
            "error": { "code": -32000, "message": "rpc detail" },
        }),
        json!({
            "step_index": 16,
            "source": "MODEL",
            "status": "DONE",
            "content": "Created At: 2026-12-20T07:01:05Z\nCompleted At: 2026-12-20T07:01:05Z\n[truncated: 省略 90 字节；完整输出 100 字节 / 2 行；spill truncated at 32 MiB，落盘文件 512 字节]\n[exit 0]",
        }),
    ];

    let mut lines = Vec::new();
    lines.push(serde_json::to_string(&batch1_planner).unwrap());
    for r in &batch1_results {
        lines.push(serde_json::to_string(r).unwrap());
    }
    // 文件中间损坏的 JSON 行（后面还有有效记录，必须计入诊断计数）
    lines.push("{not valid json".to_string());
    lines.push(serde_json::to_string(&batch2_planner).unwrap());
    for r in &batch2_results {
        lines.push(serde_json::to_string(r).unwrap());
    }
    // 文件末尾半写残行（会话进行中可能出现，不得计入中间损坏行）
    lines.push(r#"{"step_index":17,"source":"MO"#.to_string());

    std::fs::write(&fixture, lines.join("\n")).expect("写入 fixture 失败");

    let out = run_script(&fixture);
    let rows: Vec<&str> = out.lines().filter(|l| l.starts_with('#')).collect();
    assert_eq!(rows.len(), 6, "期望 6 条有效调用，实际输出:\n{out}");

    // #1 eager run（字符串化参数）
    assert!(
        rows[0].contains("#1 step=1 run |")
            && rows[0].contains(r#"["git","status","--short"]"#)
            && rows[0].contains("timeout_ms=5000")
            && rows[0].contains("max_output_bytes=4096")
            && rows[0].contains(r"cwd=E:\repo")
            && rows[0].contains("| DONE | 正文 6 B | 内联 | 耗时 3 s | 标记: 无"),
        "row #1 不符: {}",
        rows[0]
    );

    // #2 带下划线服务名 eager run_code（同批含重复大小写 env 键与空键）
    assert!(
        rows[1].contains("#2 step=1 run_code |")
            && rows[1].contains("return 42")
            && rows[1].contains(r"cwd=E:\work")
            && rows[1].contains("| DONE | 正文 2 B | 内联 | 耗时 1 s | 标记: 无"),
        "row #2 不符: {}",
        rows[1]
    );

    // #3 含非空白 content 与纯字符串 error 的 ERROR 记录：不回退扫描 error，error 不套多余 JSON 引号
    assert!(
        rows[2].contains("#3 step=10 run_code |")
            && rows[2].contains("| ERROR | 正文 14 B | 内联 | 耗时 1 s | 标记: 无")
            && rows[2].contains("error=tool failed: [exit 9] second line")
            && !rows[2].contains(r#"error=""#),
        "row #3 不符: {}",
        rows[2]
    );

    // #4 空白 content 仅 error 携带标记与含方括号路径 + spill truncated 附注：保留真实正文字节数，准确提取路径
    assert!(
        rows[3].contains("#4 step=10 run_code |")
            && rows[3].contains("| ERROR | 正文 4 B | 内联 | 耗时 2 s | 标记: ")
            && rows[3].contains("[truncated")
            && rows[3].contains("[queue timeout")
            && rows[3].contains("[return value truncated")
            && rows[3].contains(r"落盘=C:\tmp\dir [a] b\spill.log")
            && !rows[3].contains(r"spill.log；")
            && !rows[3].contains(r#"error=""#),
        "row #4 不符: {}",
        rows[3]
    );

    // #5 legacy call_mcp_tool：UNC 路径、全量标记与结构化 error 对象（紧凑 JSON）
    assert!(
        rows[4].contains("#5 step=10 run_code |")
            && rows[4].contains("return 'unc'")
            && rows[4].contains("| DONE |")
            && rows[4].contains("[truncated")
            && rows[4].contains("[timeout")
            && rows[4].contains("[exit")
            && rows[4].contains("[error]")
            && rows[4].contains("[clamped")
            && rows[4].contains(r"落盘=\\filesrv\share\ptc [1]\out.txt")
            && !rows[4].contains(r"out.txt；")
            && rows[4].contains(r#"error={"code":-32000,"message":"rpc detail"}"#),
        "row #5 不符: {}",
        rows[4]
    );

    // #6 legacy call_mcp_tool：预算不足未带路径时落盘为空
    assert!(
        rows[5].contains("#6 step=10 run_code |")
            && rows[5].contains("return 'nopath'")
            && rows[5].contains("| DONE |")
            && rows[5].contains("[truncated")
            && rows[5].contains("[exit")
            && !rows[5].contains("落盘="),
        "row #6 不符: {}",
        rows[5]
    );

    // 汇总与诊断
    assert!(out.contains("调用总数: 6"), "汇总调用总数不符:\n{out}");
    assert!(out.contains("状态计数: DONE=4, ERROR=2"), "汇总状态计数不符:\n{out}");
    assert!(out.contains("中间损坏行: 1"), "汇总中间损坏行诊断不符:\n{out}");

    // 旧同名插件与非 agy-ptc 调用不得混入
    for forbidden in ["vm_exec", "should-be-ignored-eager", "nope-legacy", "bad-case-legacy", "bad-case", "read_file"] {
        assert!(!out.contains(forbidden), "输出不应包含排除项 `{forbidden}`:\n{out}");
    }
}

#[test]
fn zero_calls_reports_updated_summary_and_no_bom() {
    if pwsh7().is_none() {
        return;
    }

    let dir = test_temp_dir("transcript-check-zero");
    let fixture = dir.join("transcript_full.jsonl");
    let content = [
        json!({
            "step_index": 1,
            "type": "PLANNER_RESPONSE",
            "tool_calls": [
                { "name": "mcp_agy-ptc_vm_exec", "args": { "cmd": "ignored" } },
                {
                    "name": "call_mcp_tool",
                    "args": { "ServerName": "agy-ptc_vm", "ToolName": "exec", "Arguments": {} },
                },
            ],
        })
        .to_string(),
        json!({ "step_index": 2, "source": "MODEL", "status": "DONE", "content": "ok" }).to_string(),
    ]
    .join("\n");
    std::fs::write(&fixture, content).expect("写入 fixture 失败");

    let out = run_script(&fixture);
    assert!(out.contains("0 次调用"), "应报告 0 次调用:\n{out}");
    assert!(out.contains("run / run_code"), "应更新 0 次调用文案:\n{out}");
    assert!(out.contains("中间损坏行: 0"), "应报告中间损坏行 0:\n{out}");
}

#[test]
fn array_fidelity_and_eof_corrupt_line_distinction() {
    if pwsh7().is_none() {
        return;
    }

    // 1. 数组保真：argv=["node"]、error=[]、error=["x"] 不得丢掉外层 `[]` 或变成空串
    let dir = test_temp_dir("transcript-check-array-eof");
    let array_fixture = dir.join("array.jsonl");
    let array_lines = [
        json!({
            "step_index": 1,
            "type": "PLANNER_RESPONSE",
            "tool_calls": [
                {
                    "name": "mcp_agy-ptc_ptc_run",
                    "args": { "argv": ["node"], "cwd": r"E:\repo" },
                },
                {
                    "name": "mcp_agy-ptc_ptc_run_code",
                    "args": { "code": "return 1", "cwd": r"E:\repo" },
                },
                {
                    "name": "call_mcp_tool",
                    "args": {
                        "ServerName": "agy-ptc_ptc",
                        "ToolName": "run",
                        "Arguments": r#"{"argv":"[\"node\"]","cwd":"E:\\repo"}"#,
                    },
                },
            ],
        })
        .to_string(),
        json!({
            "step_index": 2,
            "source": "MODEL",
            "status": "ERROR",
            "content": "Created At: 2026-12-20T07:02:00Z\nCompleted At: 2026-12-20T07:02:01Z\n",
            "error": [],
        })
        .to_string(),
        json!({
            "step_index": 3,
            "source": "MODEL",
            "status": "ERROR",
            "content": "Created At: 2026-12-20T07:02:01Z\nCompleted At: 2026-12-20T07:02:02Z\n",
            "error": ["x"],
        })
        .to_string(),
        json!({
            "step_index": 4,
            "source": "MODEL",
            "status": "DONE",
            "content": "Created At: 2026-12-20T07:02:02Z\nCompleted At: 2026-12-20T07:02:02Z\nok",
        })
        .to_string(),
    ];
    std::fs::write(&array_fixture, array_lines.join("\n")).expect("写入 array fixture 失败");
    let array_out = run_script(&array_fixture);
    let array_rows: Vec<&str> = array_out.lines().filter(|l| l.starts_with('#')).collect();
    assert_eq!(array_rows.len(), 3, "期望 3 条调用:\n{array_out}");
    assert!(
        array_rows[0].contains(r#"| ["node"]  {cwd=E:\repo} |"#) && array_rows[0].contains("error=[]"),
        "row #1 应保留单元素 argv 数组与空 error 数组: {}",
        array_rows[0]
    );
    assert!(array_rows[1].contains(r#"error=["x"]"#), "row #2 应保留单元素 error 数组: {}", array_rows[1]);
    assert!(
        array_rows[2].contains(r#"| ["node"]  {cwd=E:\repo} |"#),
        "row #3 字符串化单元素 argv 数组应保持 [\"node\"] 不双重包裹: {}",
        array_rows[2]
    );

    // 2. 末尾带换行符的损坏行（含其后有空行）必须计入损坏行
    let trailing_nl_fixture = dir.join("trailing_nl.jsonl");
    let ok = json!({ "step_index": 1, "source": "MODEL", "status": "DONE", "content": "ok" }).to_string();
    std::fs::write(&trailing_nl_fixture, format!("{ok}\n{{bad}}\n")).expect("写入 trailing_nl fixture 失败");
    let nl_out = run_script(&trailing_nl_fixture);
    assert!(nl_out.contains("中间损坏行: 1"), "末尾带换行的损坏行必须计入:\n{nl_out}");

    let trailing_blank_fixture = dir.join("trailing_blank.jsonl");
    std::fs::write(&trailing_blank_fixture, format!("{ok}\n{{bad}}\n\n")).expect("写入 trailing_blank fixture 失败");
    let blank_out = run_script(&trailing_blank_fixture);
    assert!(blank_out.contains("中间损坏行: 1"), "后跟空行的损坏行必须计入:\n{blank_out}");

    // 3. 末尾无换行的合法非对象 JSON（如 `[1,2]`）必须计入损坏行
    let non_dict_fixture = dir.join("non_dict.jsonl");
    std::fs::write(&non_dict_fixture, format!("{ok}\n[1,2]")).expect("写入 non_dict fixture 失败");
    let non_dict_out = run_script(&non_dict_fixture);
    assert!(non_dict_out.contains("中间损坏行: 1"), "末尾合法非对象 JSON 必须计入:\n{non_dict_out}");

    // 4. 末尾无换行的半写 JSON 残行依然被豁免
    let partial_fixture = dir.join("partial.jsonl");
    std::fs::write(&partial_fixture, format!("{ok}\n{{ \"step_index\": 99")).expect("写入 partial fixture 失败");
    let partial_out = run_script(&partial_fixture);
    assert!(partial_out.contains("中间损坏行: 0"), "末尾无换行半写残行应被豁免:\n{partial_out}");
}
