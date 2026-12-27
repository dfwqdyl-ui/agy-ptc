//! 工具定义与参数解析。新增参数时：inputSchema 的 properties 一行一项，解析逻辑放进对应的 `parse_*`。
//! 影响执行的参数（如 `timeout_ms`、`cwd`）进 `supervisor::Request`，改这里和 `supervisor`；
//! 只影响渲染的参数（如 `max_output_bytes`）进 `Parsed`，只改这里和 `output`。

use std::sync::Arc;

use rmcp::model::{JsonObject, Tool};
use serde_json::{Value, json};

use crate::config;
use crate::output;
use crate::supervisor::{Request, Task};

pub const RUN_CODE: &str = "run_code";
pub const RUN: &str = "run";

/// `run_code` 的描述：里面的命令并发数取自 `DEFAULT_HELPER_CONCURRENCY`（写默认值，不读环境变量，描述不随环境变）。
fn run_code_desc() -> String {
    format!(
        "Run a JavaScript (not TypeScript) async function body in a new Node process. \
For one command without JS filtering or branching, prefer `run`. \
Narrow output with native command flags (rg -l/-c, git diff --stat); over-budget output keeps head and tail \
(trailing summaries/errors survive) plus the full output path, so no Select-Object/head/tail pipes just to fit. \
`await` works. Only console.* output and the `return` value come back (strings as-is, others as \
one-line JSON). Print output with console.log (cleans ANSI and \\r progress, unlike `return`) or \
return a string; never put stdout/stderr in a returned object (one unreadable line with literal \\n, even spilled). \
Example: `const [s, t] = await Promise.all([run('git', ['status', '--short']), run('rg', ['-c', 'TODO', 'src'])]); if (s.code !== 0 || s.truncated) {{ console.error(s.stderr || 'status failed/truncated'); return; }} console.log(s.stdout.trim() || 'clean'); if (t.stdout) console.log(t.stdout.trim());`. \
Globals: `run(file, args?, opts?)` launches via argv (no shell; .cmd/.bat use PATHEXT, no line breaks in \
args, 8191-char limit, %VAR% may re-expand); `pwsh(script, opts?)` is PowerShell 7 (no leading \
`param()`/`using`); `bash(script, opts?)` is Git Bash. \
All resolve to {{ code, stdout, stderr, timedOut, truncated }} (non-zero exits don't throw; stderr is separate: no \
2>$null); opts: {{ cwd?, env?, timeoutMs? }} (timeoutMs kills only that command's tree; set it if hang-prone, check \
timedOut). Log milestones in slow scripts for timeout recovery. \
`require` and `import()` load Node builtins and cwd modules. \
Use Promise.all (not serial await loops) for lightweight independent commands: by default {} run at once, the rest queue; batch heavy builds/tests. \
Sync `store(key, val)` / `load(key)` keep JSON across calls in one MCP session and cwd (undefined deletes; a \
miss loads undefined): store big data, print a summary. \
Use run() only for commands that finish; those not awaited are killed on exit; never spawn `detached`.",
        config::DEFAULT_HELPER_CONCURRENCY
    )
}

/// `run` 的描述：里面的秒数取自 `timeout_ms` 的上限 `TIMEOUT_MS`。
fn run_desc() -> String {
    format!(
        "Run one command directly with an argv array (no shell) and return its stdout and stderr \
merged in arrival order. Prefer this for any single executable command that needs no JS filtering or branching, \
regardless of output size: narrow output with native command flags (git diff --stat, git log -n, rg -l/-c/-m) when possible, and output over the budget \
automatically keeps its head and tail inline plus the path of the full output. \
Example: `{{ \"argv\": [\"rg\", \"-l\", \"TODO\", \"src\"], \"cwd\": \"<abs path>\" }}`; `cwd` is required and must be an existing absolute path (pass it instead of `cd X; cmd`). \
Same launch rules as run() inside run_code: .cmd/.bat such as npm, pnpm or npx are resolved via PATHEXT (their args \
must not contain line breaks, the command line is limited to 8191 chars and %VAR% may be expanded again inside the \
script), stdin is empty, no window. A non-zero exit appends `[exit N]` and is not an error. Shell built-ins such as \
dir or echo are not programs. Use run_code for multiple commands, JS filtering/aggregation, separate stdout/stderr, \
exit-code branching, or pwsh/bash; use the native run_command for anything over {} s, servers, watchers or \
interactive commands.",
        TIMEOUT_MS.2 / 1000
    )
}

fn schema(v: Value) -> Arc<JsonObject> {
    Arc::new(v.as_object().expect("schema must be an object").clone())
}

pub fn list() -> Vec<Tool> {
    let run_code = run_code_tool();
    let run = Tool::new(RUN, run_desc(), run_schema(&run_code.input_schema));
    vec![run_code, run]
}

/// `run` 的 schema：`run_code` 的共用参数（cwd、env、timeout_ms、max_output_bytes）原样沿用，`code` 换成 `argv`。
fn run_schema(run_code: &JsonObject) -> Arc<JsonObject> {
    let mut props = run_code["properties"].as_object().expect("run_code properties").clone();
    props.remove("code");
    props.insert(
        "argv".into(),
        json!({
            "type": "array",
            "items": { "type": "string" },
            "description": "Executable followed by its arguments; must not be empty and the executable must not be an empty string"
        }),
    );
    schema(json!({ "type": "object", "properties": props, "required": ["argv", "cwd"] }))
}

fn run_code_tool() -> Tool {
    Tool::new(
        RUN_CODE,
        run_code_desc(),
        schema(json!({
            "type": "object",
            "properties": {
                "code": { "type": "string", "description": "JavaScript async function body" },
                "timeout_ms": {
                    "type": "number",
                    "description": format!(
                        "Whole-program timeout in ms, counted from when the call is received (default {}, clamped to {}-{}; raise explicitly when a task approaches the default)",
                        TIMEOUT_MS.0, TIMEOUT_MS.1, TIMEOUT_MS.2
                    )
                },
                "cwd": { "type": "string", "description": "Working directory of the Node process and its commands; required absolute literal path, must exist" },
                "env": {
                    "type": "object",
                    "additionalProperties": { "type": ["string", "null"] },
                    "description": "Environment overrides, merged case-insensitively; null deletes a variable"
                },
                "max_output_bytes": {
                    "type": "number",
                    "description": format!(
                        "Total size budget of the returned text in UTF-8 bytes, markers included (default {}, clamped to {}-{}). \
                         Longer output keeps its head and tail",
                        BUDGET.0, BUDGET.1, BUDGET.2
                    )
                }
            },
            "required": ["code", "cwd"]
        })),
    )
}

/// 解析后的一次工具调用：交给监管层的请求，加上只用于渲染的参数。
#[derive(Debug)]
pub struct Parsed {
    pub request: Request,
    /// 被钳位的参数，每项形如 `timeout_ms=170000`，渲染成 `[clamped: ...]`。
    pub clamped: Vec<String>,
    /// 返回文本的总预算（UTF-8 字节，已钳位）。
    pub budget: usize,
}

/// 解析 `run_code` 的参数；失败时返回给代理看的错误消息。
pub fn parse_run_code(args: &JsonObject) -> Result<Parsed, String> {
    let code = match args.get("code") {
        Some(Value::String(s)) => s.clone(),
        Some(_) => return Err("code must be a string".into()),
        None => return Err("missing required parameter: code".into()),
    };
    parse_common(args, Task::Code(code))
}

/// 解析 `run` 的参数：`argv` 加与 `run_code` 相同的共用参数。
pub fn parse_run(args: &JsonObject) -> Result<Parsed, String> {
    let argv = match args.get("argv") {
        None | Some(Value::Null) => return Err("missing required parameter: argv".into()),
        Some(Value::Array(a)) => a.iter().map(|v| v.as_str().map(str::to_string)).collect::<Option<Vec<_>>>(),
        Some(_) => None,
    }
    .ok_or("argv must be an array of strings")?;
    match argv.first() {
        None => return Err("argv must not be empty".into()),
        Some(f) if f.is_empty() => return Err("argv[0] (the executable) must not be an empty string".into()),
        Some(_) => {}
    }
    parse_common(args, Task::Argv(argv))
}

/// 两个工具共用的参数：`cwd` 必填且须为绝对路径，其余可选。
fn parse_common(args: &JsonObject, task: Task) -> Result<Parsed, String> {
    let cwd = match args.get("cwd") {
        None | Some(Value::Null) => {
            return Err(
                "missing required parameter: cwd (pass an existing absolute workspace or worktree directory)".into()
            );
        }
        Some(Value::String(s)) if !s.is_empty() => {
            let path = std::path::PathBuf::from(s);
            if !path.is_absolute() {
                return Err("cwd must be an absolute path".into());
            }
            Some(path)
        }
        Some(_) => return Err("cwd must be a non-empty string".into()),
    };
    let mut clamped = Vec::new();
    let timeout_ms = clamped_number(args, "timeout_ms", TIMEOUT_MS, &mut clamped)?;
    let env = parse_env(args.get("env"))?;
    let budget = clamped_number(args, "max_output_bytes", BUDGET, &mut clamped)? as usize;
    Ok(Parsed { request: Request { task, timeout_ms, cwd, env }, clamped, budget })
}

/// 参数错误时渲染错误消息用的预算：`max_output_bytes` 本身有效就按它（钳位后），否则用默认值。
pub fn error_budget(args: &JsonObject) -> usize {
    clamped_number(args, "max_output_bytes", BUDGET, &mut vec![]).map_or(output::BUDGET_DEFAULT, |n| n as usize)
}

/// `max_output_bytes` 的（缺省值, 下限, 上限）。工具描述里的数字也取自这里。
const BUDGET: (u64, u64, u64) = (output::BUDGET_DEFAULT as u64, output::BUDGET_MIN as u64, output::BUDGET_MAX as u64);

/// `timeout_ms` 的（缺省值, 下限, 上限）。工具描述里的数字也取自这里。
const TIMEOUT_MS: (u64, u64, u64) = (120_000, 1_000, 170_000);
// `run` 的描述按整秒写上限
const _: () = assert!(TIMEOUT_MS.2.is_multiple_of(1000));

/// 数值参数：缺省或 null 取缺省值，钳位到 [下限, 上限]，小数截断；钳位时在 `clamped` 里记下 `名称=实际值`。
fn clamped_number(
    args: &JsonObject,
    key: &str,
    (default, min, max): (u64, u64, u64),
    clamped: &mut Vec<String>,
) -> Result<u64, String> {
    let v = match args.get(key) {
        None | Some(Value::Null) => return Ok(default),
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::MAX),
        Some(_) => return Err(format!("{key} must be a number")),
    };
    let n = if v < min as f64 {
        min
    } else if v > max as f64 {
        max
    } else {
        return Ok(v as u64);
    };
    clamped.push(format!("{key}={n}"));
    Ok(n)
}

/// `env`：对象，值为字符串或 null（表示删除）。键不能为空、不能含 `=` 或 NUL，值不能含 NUL（否则环境块会畸形）。
fn parse_env(v: Option<&Value>) -> Result<Vec<(String, Option<String>)>, String> {
    let obj = match v {
        None | Some(Value::Null) => return Ok(vec![]),
        Some(Value::Object(o)) => o,
        Some(_) => return Err("env must be an object of strings or nulls".into()),
    };
    let mut out = Vec::with_capacity(obj.len());
    for (k, v) in obj {
        if k.is_empty() || k.contains('=') || k.contains('\0') {
            return Err(format!("env: invalid variable name {k:?}"));
        }
        let v = match v {
            Value::Null => None,
            Value::String(s) if !s.contains('\0') => Some(s.clone()),
            Value::String(_) => return Err(format!("env: value of {k} contains NUL")),
            _ => return Err(format!("env: value of {k} must be a string or null")),
        };
        out.push((k.clone(), v));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use crate::config::DEFAULT_HELPER_CONCURRENCY;
    use crate::config::doc_facts::{assert_labeled_number, assert_number, has_labeled_number};

    /// 两个工具的描述都进模型上下文，长度有上限；`run_code` 描述里的命令并发数与 `DEFAULT_HELPER_CONCURRENCY` 一致。
    #[test]
    fn descriptions_fit_and_state_helper_concurrency() {
        let desc = |name: &str| {
            let tool = super::list().into_iter().find(|t| t.name == name).unwrap();
            tool.description.unwrap().into_owned()
        };
        let (run_code, run) = (desc(super::RUN_CODE), desc(super::RUN));
        for (name, d, max) in [("run_code", &run_code, 2000), ("run", &run, 1200)] {
            assert!(d.len() <= max, "{name} 描述 {} 字节，超过 {max}", d.len());
        }
        assert!(
            has_labeled_number(&run_code, "by default", &DEFAULT_HELPER_CONCURRENCY.to_string(), "run at once"),
            "run_code 描述里的默认并发数应取自 config::DEFAULT_HELPER_CONCURRENCY：{run_code}"
        );
    }

    /// README 和面向模型的 `plugin/rules/AGENTS.md` 里写的默认超时、硬上限必须与 `TIMEOUT_MS` 语义配对一致。
    #[test]
    fn docs_timeout_seconds_match_constant() {
        let (default, _min, max) = super::TIMEOUT_MS;
        let default_s = (default / 1000).to_string();
        let max_s = (max / 1000).to_string();
        for doc in ["README.zh-CN.md", "plugin/rules/AGENTS.md"] {
            assert_number(doc, "mcp::tools::TIMEOUT_MS 的默认值 (src/mcp/tools.rs)", &default_s, "秒");
            assert_number(doc, "mcp::tools::TIMEOUT_MS 的硬上限 (src/mcp/tools.rs)", &max_s, "秒");
            assert_labeled_number(doc, "mcp::tools::TIMEOUT_MS 的默认值 (src/mcp/tools.rs)", "默认", &default_s, "秒");
            assert_labeled_number(doc, "mcp::tools::TIMEOUT_MS 的硬上限 (src/mcp/tools.rs)", "上限", &max_s, "秒");
        }
        assert_number("README.md", "mcp::tools::TIMEOUT_MS 的默认值 (src/mcp/tools.rs)", &default_s, "seconds");
        assert_number("README.md", "mcp::tools::TIMEOUT_MS 的硬上限 (src/mcp/tools.rs)", &max_s, "seconds");
        assert_labeled_number(
            "README.md",
            "mcp::tools::TIMEOUT_MS 的默认值 (src/mcp/tools.rs)",
            "default",
            &default_s,
            "seconds",
        );
        assert_labeled_number(
            "README.md",
            "mcp::tools::TIMEOUT_MS 的硬上限 (src/mcp/tools.rs)",
            "cap",
            &max_s,
            "seconds",
        );
    }
}
