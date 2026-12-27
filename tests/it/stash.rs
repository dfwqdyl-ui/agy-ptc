//! `store()`/`load()`：接口、配额、归因、目录身份、会话目录的建立与清理（主接缝黑盒）。并发与锁见 stash_lock.rs。
use crate::common;

use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use common::{Case, Client, Handshake, connect_in, names_in, run_json, set_age, subdirs, wait_until};

const IO_ERROR: &str = "the stash directory is not accessible";

/// 跨调用读写：值原样返回，未命中和删除后都是 undefined，删除不存在的键不报错。
#[test]
fn values_survive_across_calls_and_can_be_deleted() {
    for h in Handshake::ALL {
        let mut c = Case::stash(h, "stash-basic", &[]);
        // 第一次 store 之前：读和删都成功，且不建目录
        let v = c.json(r#"return [load("k") === undefined, store("k", undefined) === undefined];"#);
        assert_eq!(v, json!([true, true]), "{h:?}");
        assert!(subdirs(&c.sessions()[0]).is_empty(), "{h:?}: 只读和删除不应建立暂存目录");

        c.ok(r#"store("k", { a: [1, "中文\n", null], b: { c: 0.5 } }); store("zero", 0); store("nul", null);"#);
        let v = c.json(r#"return [load("k"), load("zero"), load("nul"), load("missing") === undefined];"#);
        assert_eq!(v, json!([{ "a": [1, "中文\n", null], "b": { "c": 0.5 } }, 0, null, true]), "{h:?}");
        let v = c.json(
            r#"store("k", undefined); store("k", undefined);
            return [load("k") === undefined, load("zero")];"#,
        );
        assert_eq!(v, json!([true, 0]), "{h:?}");
    }
}

/// 键区分大小写，Windows 保留名可用；非法键一律拒绝。
#[test]
fn keys_are_case_sensitive_and_validated() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-keys", &[]);
        c.ok(
            r#"for (const k of ["Foo", "foo", "NUL", "nul", "CON", "COM1", "a..b", "-", "_x.json", "x".repeat(64)]) store(k, k);"#,
        );
        let v = c.json(
            r#"const same = ["Foo", "foo", "NUL", "nul", "CON", "COM1", "a..b", "-", "_x.json", "x".repeat(64)].filter((k) => load(k) === k);
            const bad = ["", ".", ".a", "x".repeat(65), "a/b", "a\\b", "a b", "é", "a\n", "a:b", 1, null, undefined, {}];
            const rejected = (f) => { try { f(); return false; } catch (e) { return e instanceof TypeError && e.message.includes("key must be"); } };
            return [same.length, bad.filter((k) => rejected(() => store(k, 1)) && rejected(() => store(k)) && rejected(() => load(k))).length, bad.length];"#,
        );
        assert_eq!(v, json!([10, 14, 14]), "{h:?}");
    }
}

/// `toJSON()` 在锁外执行：里面再 store/load、或耗时很久，都不会死锁。
#[test]
fn to_json_may_be_slow_and_reenter_the_stash() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-tojson", &[]);
        let v = c.json(
            r#"store("inner", 0);
            store("outer", { toJSON() { store("inner", 1); pause(700); return { inner: load("inner") }; } });
            return [load("outer"), load("inner")];"#,
        );
        assert_eq!(v, json!([{ "inner": 1 }, 1]), "{h:?}");
    }
}

/// 三种配额都是按提交后的 UTF-8 字节数和键数算，边界值允许；超限报错且旧值完好；删除能腾出额度。
#[test]
fn quotas_reject_without_touching_old_values() {
    let env = [
        ("AGY_PTC_TEST_STASH_KEY_CAP_BYTES", "50"),
        ("AGY_PTC_TEST_STASH_DIR_CAP_BYTES", "100"),
        ("AGY_PTC_TEST_STASH_MAX_KEYS", "3"),
    ];
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-quota", &env);
        // text(n)：JSON 正好 n 字节的字符串
        let v = c.json(
            r#"const text = (n) => "x".repeat(n - 2);
            const over = (f) => { try { f(); return false; } catch (e) { return e instanceof RangeError && e.message.includes("quota exceeded"); } };
            const out = [];
            store("a", text(50)); out.push(over(() => store("a", text(51))), over(() => store("a", "中".repeat(17))), load("a") === text(50));
            store("b", text(40)); store("b", text(50));
            out.push(over(() => store("c", 1)));
            store("b", text(10)); store("c", text(40));
            out.push(over(() => store("b", text(11))), load("b") === text(10));
            store("a", 1); out.push(over(() => store("d", 1)), load("d") === undefined);
            store("a", 2); store("b", undefined); store("d", 3); out.push(load("d"));
            return out;"#,
        );
        assert_eq!(v, json!([true, true, true, true, true, true, true, true, 3]), "{h:?}");

        // 磁盘上的文件超过单键上限：不读进来
        let big = c.stash_dir().join("k-64.json");
        std::fs::write(&big, "1".repeat(51)).unwrap();
        let (text, is_error) = c.run(r#"return load("d");"#);
        assert!(is_error && text.contains("RangeError") && text.contains("quota exceeded"), "{h:?}: {text}");
    }
}

/// 五个错误码从三个出口（程序拒绝、未捕获异常、未处理拒绝）抛出，归因都一样；不建议改用 run_command，也不泄漏路径和内容。
#[test]
fn stash_errors_are_attributed_on_every_exit() {
    // 每种错误：触发语句、统计里的归因、消息特征
    let cases = [
        (r#"store("../x", 1)"#, "stash_invalid_key", "caller_misuse", None, "key must be"),
        (r#"store("k", () => 1)"#, "stash_not_serializable", "caller_misuse", None, "not JSON-serializable"),
        (r#"store("k", { a: 1n })"#, "stash_not_serializable", "caller_misuse", None, "not JSON-serializable"),
        (r#"store("k", "x".repeat(200))"#, "stash_quota_exceeded", "caller_misuse", None, "quota exceeded"),
        (r#"load("dir")"#, "stash_io_error", "env_setup", None, IO_ERROR),
        (r#"load("bad")"#, "stash_corrupt", "plugin_defect", Some("suspect"), "corrupt"),
    ];
    let exits = [
        "@;",
        "setTimeout(() => { @; }, 0); await new Promise(() => setTimeout(() => {}, 20000));",
        "(async () => { @; })(); await new Promise(() => setTimeout(() => {}, 20000));",
    ];
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-attr", &[("AGY_PTC_TEST_STASH_KEY_CAP_BYTES", "100")]);
        c.ok(r#"store("ok", 1);"#);
        let dir = c.stash_dir();
        std::fs::write(dir.join("k-626164.json"), r#"{"secret": "s3cr3t"#).unwrap();
        std::fs::create_dir(dir.join("k-646972.json")).unwrap();
        let mut n = 1;
        for (stmt, code, blame, confidence, message) in cases {
            for exit in exits {
                let ctx = format!("{h:?} {stmt} via {exit}");
                let (text, is_error) = c.run(&exit.replace('@', stmt));
                assert!(is_error && text.contains(message), "{ctx}: {text}");
                assert!(!text.contains("run_command") && !text.contains("s3cr3t"), "{ctx}: {text}");
                assert!(!text.contains("stash\\") && !text.contains("k-"), "{ctx}: 泄漏路径 {text}");
                n += 1;
                let r = c.records(n).pop().unwrap();
                assert_eq!(
                    (&r["error_code"], &r["blame"], &r["stage"], r["confidence"].as_str()),
                    (&json!(code), &json!(blame), &json!("runtime_helper"), confidence),
                    "{ctx}: {r}"
                );
            }
        }
        // 普通错误自带同名字段：不会冒充
        c.run(r#"throw Object.assign(new Error("x"), { code: "stash_corrupt", errorCode: "stash_corrupt" });"#);
        assert_eq!(c.records(n + 1).pop().unwrap()["error_code"], "user_runtime_error", "{h:?}");
    }
}

/// 每一步底层文件错误都换成同一句固定文案，旧值和目录都不受影响；改名遇到短暂占用会重试。
#[test]
fn file_errors_are_redacted_and_keep_old_values() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-io", &[]);
        let v = c.json(
            r#"store("k", "old");
            const fail = (name, when, op, code = "EIO", times = Infinity) => {
              const orig = fs[name];
              let left = times, hit = 0;
              fs[name] = (...a) => {
                if (when(String(a[0])) && left-- > 0) { hit++; throw Object.assign(new Error(code + ": failed '" + a[0] + "' s3cr3t"), { code, path: String(a[0]) }); }
                return orig(...a);
              };
              let msg = "no error";
              try { op(); } catch (e) { msg = Object.keys(e).length === 0 && e.cause === undefined ? e.name + ": " + e.message : "leaks fields"; }
              fs[name] = orig;
              return [name, hit > 0, msg, load("k")];
            };
            const any = () => true, tmp = (p) => path.basename(p).startsWith(".t-");
            const put = () => store("k", "new"), get = () => load("k"), del = () => store("k", undefined);
            const bad = [
              fail("mkdirSync", any, put), fail("openSync", any, put), fail("writeSync", any, put), fail("readdirSync", any, put),
              fail("statSync", (p) => p.endsWith(".json"), () => store("other", 1)), fail("writeFileSync", any, put), fail("renameSync", tmp, put),
              fail("renameSync", tmp, put, "EPERM"),
              fail("statSync", any, get), fail("openSync", (p) => p.endsWith(".json"), get), fail("fstatSync", any, get), fail("readSync", any, get),
              fail("statSync", any, del), fail("unlinkSync", any, del),
            ];
            const retried = fail("renameSync", tmp, put, "EBUSY", 3);
            return { bad, retried };"#,
        );
        let bad = v["bad"].as_array().unwrap();
        assert_eq!(bad.len(), 14);
        for row in bad {
            let message = row[2].as_str().unwrap();
            // 去掉函数名后是同一句固定文案
            let fixed = "the stash directory is not accessible; regenerate the intermediate result without it";
            let rest = message.trim_start_matches("Error: store: ").trim_start_matches("Error: load: ");
            assert_eq!((&row[1], rest), (&json!(true), fixed), "{h:?}: 没有脱敏 {row}");
            assert_eq!(row[3], "old", "{h:?}: 旧值应完好 {row}");
        }
        assert_eq!(v["retried"], json!(["renameSync", true, "no error", "new"]), "{h:?}");
        let names = names_in(&c.stash_dir());
        assert!(names.iter().all(|n| !n.starts_with(".t-")), "{h:?}: 失败的临时文件没清掉 {names:?}");
    }
}

/// 会话目录建不起来（`stash` 被一个普通文件占着）：run_code 照常执行，只有 store/load 报错。
#[test]
fn unusable_stash_only_fails_store_and_load() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-null", &[]);
        std::fs::write(c.temp.join("stash"), "x").unwrap();
        let v = c.json(
            r#"const message = (f) => { try { f(); return "ok"; } catch (e) { return e.name + ": " + e.message; } };
            return [1 + 1, message(() => store("k", 1)), message(() => store("k", undefined)), message(() => load("k")), message(() => load(".bad"))];"#,
        );
        assert_eq!(v[0], 2, "{h:?}");
        for i in 1..=3 {
            assert!(v[i].as_str().unwrap().contains(IO_ERROR), "{h:?}: {v}");
        }
        assert!(v[4].as_str().unwrap().starts_with("TypeError: load: key must be"), "{h:?}: {v}");
        let (text, is_error) = c.run(r#"load("k")"#);
        assert!(is_error && !text.contains("run_command"), "{h:?}: {text}");
        assert_eq!(c.records(2)[1]["error_code"], "stash_io_error", "{h:?}");
    }
}

/// 暂存目录的位置上是个普通文件：不当作"没有这个键"，三种操作都报 I/O 错误。
#[test]
fn stash_path_occupied_by_a_file_is_an_io_error() {
    let mut c = Case::stash(Handshake::Discover, "stash-file", &[]);
    c.ok(r#"store("k", 1);"#);
    let dir = c.stash_dir();
    std::fs::remove_dir_all(&dir).unwrap();
    std::fs::write(&dir, "x").unwrap();
    for op in [r#"store("k", 1)"#, r#"store("k", undefined)"#, r#"load("k")"#] {
        let (text, is_error) = c.run(op);
        assert!(is_error && text.contains(IO_ERROR), "{op}: {text}");
    }
}

/// meta.json 顶层的 `stash` 只有四个计数，只计成功的操作；没用过时不写。
#[test]
fn meta_reports_counts_only() {
    let copy = r#"process.on("exit", () => {
        const runs = path.join(TEMP, "runs");
        for (const d of fs.readdirSync(runs)) fs.copyFileSync(path.join(runs, d, "meta.json"), path.join(DIR, "meta.json"));
    });"#;
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-meta", &[]);
        let meta = |c: &mut Case, body: &str| -> Value {
            c.ok(&format!("{copy} {body}"));
            serde_json::from_slice(&std::fs::read(c.dir.join("meta.json")).unwrap()).unwrap()
        };
        let m = meta(
            &mut c,
            r#"const quiet = (f) => { try { f(); } catch {} };
            load("secret-key"); store("secret-key", undefined);
            store("secret-key", 1); store("secret-key", 2); load("secret-key"); load("none");
            const [bad] = fs.readdirSync(path.join(TEMP, "stash"), { recursive: true }).filter((f) => f.endsWith(".json"));
            quiet(() => store(".x", 1)); quiet(() => store("f", () => 1));
            fs.writeFileSync(path.join(TEMP, "stash", bad), "{"); quiet(() => load("secret-key"));"#,
        );
        assert_eq!(m["stash"], json!({ "writes": 2, "reads": 3, "hits": 1, "deletes": 1 }), "{h:?}: {m}");
        assert!(!m.to_string().contains("secret-key"), "{h:?}: {m}");
        let m = meta(&mut c, "return 1;");
        assert!(m.get("stats").is_some() && m.get("stash").is_none(), "{h:?}: {m}");
    }
}

/// 不调用 store/load 的 run_code 只留下会话目录和所有者锁；`run` 工具和 `doctor` 完全不建 `stash`。
#[test]
fn unused_stash_leaves_no_trace() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-unused", &[]);
        let r = c.client.call_text(
            "run",
            json!({ "argv": [common::node_exe().to_string_lossy(), "-e", "0"], "cwd": c.dir.to_string_lossy() }),
        );
        assert!(!r.1, "{h:?}: {r:?}");
        assert!(!c.temp.join("stash").exists(), "{h:?}: run 不应建 stash");
        c.ok("return 1;");
        c.ok("return 2;");
        let sessions = c.sessions();
        assert_eq!(sessions.len(), 1, "{h:?}");
        assert_eq!(names_in(&sessions[0]), [".owner.lock"], "{h:?}");
        let name = sessions[0].file_name().unwrap().to_str().unwrap().to_string();
        let rand = name.strip_prefix(&format!("{}-", c.client.pid())).unwrap_or_else(|| panic!("{h:?}: {name}"));
        assert!(rand.len() == 16 && rand.bytes().all(|b| b.is_ascii_hexdigit()), "{h:?}: {name}");
    }
    let temp = common::temp_root("stash-doctor");
    let out = Command::new(common::exe_path())
        .arg("doctor")
        .env("AGY_PTC_RUNTIME", common::runtime_path())
        .env("AGY_PTC_TEST_TEMP_DIR", &*temp)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("Node.js: ok"));
    assert!(temp.join("runs").exists() && !temp.join("stash").exists(), "doctor 不应建 stash");
}

/// 以 `cwd` 为工作目录执行一段不带前导的程序。
fn at(c: &mut Client, cwd: &str, code: &str) -> Value {
    run_json(c, json!({ "code": code, "cwd": cwd }))
}

/// 从 `writer` 写、从 `reader` 读，看两种 cwd 写法是不是同一个暂存。
fn shares(c: &mut Client, writer: &str, reader: &str) -> bool {
    at(c, writer, "store('id', process.hrtime.bigint().toString()); return 1;");
    let v = at(c, writer, "return load('id');");
    at(c, reader, "return load('id') ?? null;") == v
}

/// 同一个目录不管 cwd 怎么写都是同一份暂存；不同目录各自独立。
#[test]
fn one_directory_has_one_stash_however_cwd_is_spelled() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-cwd", &[]);
        let real = c.dir.join("RealDir");
        std::fs::create_dir(&real).unwrap();
        std::fs::create_dir(c.dir.join("Other")).unwrap();
        let real = real.to_str().unwrap().to_string();
        let (drive, rest) = real.split_at(1);
        let junction = c.dir.join("junction").to_str().unwrap().to_string();
        let mk = Command::new("cmd").args(["/C", "mklink", "/J", &junction, &real]).output().unwrap();
        assert!(mk.status.success(), "mklink /J failed");
        let mut same = vec![
            format!("{}{rest}", drive.to_lowercase()),
            format!("{}{rest}", drive.to_uppercase()),
            format!("{real}\\"),
            real.replace('\\', "/"),
            real.to_uppercase(),
            format!(r"{real}\..\Other\..\realdir"),
            junction,
        ];
        let symlink = c.dir.join("symlink");
        match std::os::windows::fs::symlink_dir(&real, &symlink) {
            Ok(()) => same.push(symlink.to_str().unwrap().into()),
            Err(e) => eprintln!("SKIPPED: symlink cwd (cannot create symlink: {e})"),
        }
        for s in &same {
            assert!(shares(&mut c.client, &real, s), "{h:?}: {s} 应与 {real} 共用暂存");
        }
        let other = c.dir.join("Other").to_str().unwrap().to_string();
        assert!(!shares(&mut c.client, &real, &other), "{h:?}: 不同目录不应共用暂存");
    }
}

/// UNC 路径：主机名和共享名不分大小写，`\\?\UNC\` 与普通写法相同。
#[test]
fn unc_spellings_share_one_stash() {
    let mut c = Case::stash(Handshake::Discover, "stash-unc", &[]);
    let local = c.dir.to_str().unwrap().to_string();
    let (drive, rest) = (local[..1].to_string(), local[2..].to_string());
    let unc = format!(r"\\localhost\{drive}${rest}");
    if !Path::new(&unc).is_dir() {
        eprintln!("SKIPPED: UNC cwd ({unc} is not accessible)");
        return;
    }
    let upper = format!(r"\\LOCALHOST\{}${rest}", drive.to_lowercase());
    assert!(shares(&mut c.client, &unc, &upper));
    assert!(shares(&mut c.client, &unc, &format!(r"\\?\UNC\LocalHost\{drive}${rest}")));
}

/// 大小写敏感目录里只差大小写的两个目录是两份暂存。
#[test]
fn case_sensitive_siblings_do_not_share() {
    let mut c = Case::stash(Handshake::Discover, "stash-cs", &[]);
    let parent = c.dir.join("cs");
    std::fs::create_dir(&parent).unwrap();
    // 打开该属性要"删除子文件夹和文件"权限，继承来的"修改"权限不含它：给测试自己的这个目录补上
    let user = std::env::var("USERNAME").unwrap_or_default();
    let _ = Command::new("icacls.exe").arg(&parent).args(["/grant", &format!("{user}:(OI)(CI)F")]).output();
    let set = Command::new("fsutil.exe").args(["file", "setCaseSensitiveInfo"]).arg(&parent).arg("enable").output();
    let made = set.is_ok_and(|o| o.status.success())
        && ["Repo", "repo"].iter().all(|n| std::fs::create_dir(parent.join(n)).is_ok());
    if !made {
        eprintln!("SKIPPED: case-sensitive cwd (fsutil setCaseSensitiveInfo is not available)");
        return;
    }
    let dir = |n: &str| parent.join(n).to_str().unwrap().to_string();
    assert!(shares(&mut c.client, &dir("Repo"), &dir("Repo")));
    assert!(!shares(&mut c.client, &dir("Repo"), &dir("repo")));
}

/// 两个 MCP 进程共用临时根和 cwd，暂存互不可见；一个退出只清自己的会话目录。
#[test]
fn sessions_are_isolated_and_removed_on_exit() {
    for &h in Handshake::matrix() {
        let mut a = Case::stash(h, "stash-sessions", &[]);
        let mut b = connect_in(h, &a.temp, &[]);
        let cwd = a.dir.to_str().unwrap().to_string();
        a.ok(r#"store("k", "a");"#);
        assert_eq!(at(&mut b, &cwd, "const v = load('k') ?? null; store('k', 'b'); return v;"), Value::Null, "{h:?}");
        assert_eq!(a.sessions().len(), 2, "{h:?}");
        let pid = b.pid();
        assert!(b.shutdown_graceful(Duration::from_secs(20)).1, "{h:?}: 服务没有自然退出");
        let left = a.sessions();
        assert_eq!(left.len(), 1, "{h:?}: {left:?}");
        assert!(!left[0].file_name().unwrap().to_string_lossy().starts_with(&format!("{pid}-")), "{h:?}: {left:?}");
        assert_eq!(a.run(r#"return load("k");"#), ("a".into(), false), "{h:?}");
    }
}

/// 宿主断开 stdin 时还有程序在不停地写：服务自然退出，Node 已结束，会话目录被删掉。
#[test]
fn exit_waits_for_inflight_writers_before_removing_the_session() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-exit", &[]);
        c.start(
            r#"fs.writeFileSync(path.join(DIR, "node.pid"), String(process.pid));
            for (let i = 0; ; i++) { store("k" + (i % 8), "x".repeat(10000)); if (i === 8) mark("writing"); }"#,
        );
        c.wait_mark("writing");
        let node = common::proc::Tracked::open(common::pid_in(&c.dir.join("node.pid")).unwrap()).expect("node 在运行");
        assert_eq!(c.sessions().len(), 1, "{h:?}");
        let (client, temp) = c.into_client();
        assert!(client.shutdown_graceful(Duration::from_secs(20)).1, "{h:?}: 服务没有自然退出");
        assert!(!node.alive(), "{h:?}: 服务退出时 Node 仍在运行");
        assert_eq!(subdirs(&temp.join("stash")), Vec::<PathBuf>::new(), "{h:?}");
    }
}

/// stdout 先断、stdin 一直开着：服务在有限时间内退出，并清理会话目录。
#[test]
fn broken_stdout_with_open_stdin_still_exits_and_cleans_up() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-stdout", &[]);
        c.ok(r#"store("k", 1);"#);
        let t = Instant::now();
        c.client.break_stdout();
        // rmcp 忽略普通响应的写失败；要回错误的非法消息写不出去时才结束服务
        let gone = wait_until(Duration::from_secs(20), || {
            c.client.send_lossy("{\"jsonrpc\":\"2.0\",\"id\":7}\n");
            c.client.wait_exit(Duration::from_millis(200))
        });
        assert!(gone, "{h:?}: {:?} 后仍未退出", t.elapsed());
        assert_eq!(c.sessions(), Vec::<PathBuf>::new(), "{h:?}");
    }
}

/// 启动清理：只删没有所有者、且会话目录和各 cwd 目录都超过阈值的会话。
#[test]
fn startup_removes_only_abandoned_sessions() {
    const H: u64 = 3600;
    for &h in Handshake::matrix() {
        let mut live = Case::stash(h, "stash-startup", &[]);
        live.ok(r#"store("k", "live");"#);
        let (live_session, live_dir) = (live.sessions()[0].clone(), live.stash_dir());
        let stash = live.temp.join("stash");
        // 建一个会话目录：cwd 目录和会话目录自身的年龄分别给定
        let session = |name: &str, lock: bool, dir_age: u64, own_age: u64| {
            let s = stash.join(name);
            std::fs::create_dir_all(s.join("cwd")).unwrap();
            std::fs::write(s.join(r"cwd\k-61.json"), "1").unwrap();
            if lock {
                std::fs::write(s.join(".owner.lock"), "").unwrap();
            }
            set_age(&s.join("cwd"), Duration::from_secs(dir_age));
            set_age(&s, Duration::from_secs(own_age));
            s
        };
        let gone = [session("1-crashed", true, 25 * H, 25 * H), session("2-nolock", false, 25 * H, 25 * H)];
        let kept = [
            session("3-young", true, 23 * H, 23 * H),
            session("4-dir-in-use", true, H, 25 * H),
            session("5-new", true, 25 * H, H),
        ];
        // 指向外部的过期 junction：不跟随、不删除
        let outside = live.dir.join("outside");
        std::fs::create_dir_all(outside.join("cwd")).unwrap();
        std::fs::write(outside.join("keep"), "x").unwrap();
        let link = stash.join("6-junction");
        let mk = Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&outside).output().unwrap();
        assert!(mk.status.success());
        [outside.join("cwd"), outside.clone()].iter().for_each(|p| set_age(p, Duration::from_secs(25 * H)));
        // 所有者锁由测试进程持有的过期会话。子目录名排在 .owner.lock 之前：不先探测所有者就删的话，
        // 它会在撞上被占用的锁文件之前先被删掉
        let held = stash.join("7-held");
        std::fs::create_dir_all(held.join("-cwd")).unwrap();
        std::fs::write(held.join(r"-cwd\k-61.json"), "1").unwrap();
        let _lock = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(held.join(".owner.lock"))
            .unwrap();
        [held.join("-cwd"), held.clone()].iter().for_each(|p| set_age(p, Duration::from_secs(25 * H)));
        // 活会话同样早已过期
        [&live_dir, &live_session].iter().for_each(|p| set_age(p, Duration::from_secs(25 * H)));

        let mut other = connect_in(h, &live.temp, &[]);
        assert_eq!(other.run_code("return 1"), ("1".into(), false), "{h:?}");
        for p in &gone {
            assert!(!p.exists(), "{h:?}: {} 应被清理", p.display());
        }
        for p in &kept {
            assert!(p.join(r"cwd\k-61.json").exists(), "{h:?}: {} 应保留", p.display());
        }
        assert!(held.join(r"-cwd\k-61.json").exists(), "{h:?}: 有所有者的会话被清理");
        assert!(outside.join("keep").exists() && link.exists(), "{h:?}: 清理跟随了 junction");
        assert_eq!(names_in(&live_session).len(), 2, "{h:?}");
        assert_eq!(live.run(r#"return load("k");"#), ("live".into(), false), "{h:?}: 活会话被清理");
    }
}

/// `.owner.lock` 是符号链接：只看链接本身，目标被别的进程占用也不算有所有者；过期后只删链接，不碰目标。
#[test]
fn startup_does_not_follow_an_owner_lock_symlink() {
    for &h in Handshake::matrix() {
        let root = common::temp_root("stash-lock-link");
        let (temp, outside) = (root.join("temp"), root.join("outside.txt"));
        let session = temp.join("stash").join("1-crashed");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(&outside, "keep").unwrap();
        if let Err(e) = std::os::windows::fs::symlink_file(&outside, session.join(".owner.lock")) {
            eprintln!("SKIPPED: owner lock symlink (cannot create symlink: {e})");
            return;
        }
        set_age(&session, Duration::from_secs(48 * 3600));
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&outside).unwrap();
        let mut c = connect_in(h, &temp, &[]);
        assert!(!c.list().is_null());
        assert!(!session.exists(), "{h:?}: 过期会话没有清理");
        drop(held);
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep", "{h:?}: 清理碰了链接目标");
    }
}

/// `stash` 自身是 junction 时整个跳过。
#[test]
fn startup_does_not_follow_a_junction_root() {
    for &h in Handshake::matrix() {
        let root = common::temp_root("stash-junction");
        let (temp, outside) = (root.join("temp"), root.join("outside"));
        std::fs::create_dir_all(&temp).unwrap();
        std::fs::create_dir_all(outside.join("1-old")).unwrap();
        std::fs::write(outside.join(r"1-old\keep"), "x").unwrap();
        set_age(&outside.join("1-old"), Duration::from_secs(48 * 3600));
        let link = temp.join("stash");
        let mk = Command::new("cmd").args(["/C", "mklink", "/J"]).arg(&link).arg(&outside).output().unwrap();
        assert!(mk.status.success());
        let mut c = connect_in(h, &temp, &[]);
        assert!(!c.list().is_null());
        assert!(outside.join(r"1-old\keep").exists(), "{h:?}: 清理跟随了 junction 根");
    }
}

/// 总路径超过 270 字符：建目录、写、替换、读、删，以及退出清理和启动清理都正常。临时根的写法带 `/` 和 `..`。
#[test]
fn long_paths_work_end_to_end() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-long", &[]);
        let mut temp = c.temp.join("deep");
        while temp.as_os_str().len() < 230 {
            temp = temp.join("d".repeat(40));
        }
        std::fs::create_dir_all(&temp).unwrap();
        let spelled = format!("{}/x/../", temp.to_str().unwrap().replace('\\', "/"));
        // 崩溃残留：供启动清理删除
        let old = temp.join("stash").join("1-crashed");
        std::fs::create_dir_all(old.join("0".repeat(32))).unwrap();
        std::fs::write(old.join("0".repeat(32)).join(format!("k-{}.json", "61".repeat(64))), "1").unwrap();
        [old.join("0".repeat(32)), old.clone()].iter().for_each(|p| set_age(p, Duration::from_secs(48 * 3600)));

        c.client = connect_in(h, Path::new(&spelled), &[]);
        assert!(!c.client.list().is_null() && !old.exists(), "{h:?}: 长路径残留没有清理");
        c.ok(r#"const k = "K".repeat(64); store(k, 1); store(k, [2]);"#);
        let session = subdirs(&temp.join("stash"))[0].clone();
        let file = subdirs(&session)[0].join(format!("k-{}.json", "4b".repeat(64)));
        assert!(file.as_os_str().len() > 270 && file.exists(), "{h:?}: {}", file.display());
        assert_eq!(c.json(r#"return load("K".repeat(64));"#), json!([2]), "{h:?}");
        let v = c.json(r#"const k = "K".repeat(64); store(k, undefined); store("x", 1); return load(k) ?? null;"#);
        assert_eq!(v, Value::Null, "{h:?}");
        assert!(names_in(&subdirs(&session)[0]).iter().all(|n| !n.starts_with(".stale-")), "{h:?}");
        let (client, _root) = c.into_client();
        assert!(client.shutdown_graceful(Duration::from_secs(20)).1, "{h:?}");
        assert!(!session.exists(), "{h:?}: 退出时没有删掉长路径会话目录");
    }
}

/// 所有者锁在会话期间一直独占打开。
#[test]
fn owner_lock_is_held_for_the_whole_session() {
    let mut c = Case::stash(Handshake::Initialize, "stash-owner", &[]);
    c.ok(r#"store("k", 1);"#);
    let lock = c.sessions()[0].join(".owner.lock");
    let open = || std::fs::OpenOptions::new().read(true).share_mode(0).open(&lock);
    assert_eq!(open().unwrap_err().raw_os_error(), Some(32));
    c.client.kill();
    assert!(open().is_ok(), "服务死后句柄应由系统关闭");
}
