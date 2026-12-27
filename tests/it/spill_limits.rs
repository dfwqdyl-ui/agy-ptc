//! ticket 11：落盘、硬上限与启动清理（主接缝黑盒）。
//!
//! 另含长临时根下落盘路径保留、启动清理过期结果目录、返回值硬上限截断注明的用例。
use crate::common;

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde_json::json;

use common::{Client, Handshake, connect_in, count_lines};

fn spill_dir(temp: &Path) -> PathBuf {
    temp.join("spill")
}

fn files_in(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir).map(|r| r.map(|e| e.unwrap().path()).collect()).unwrap_or_default()
}

#[test]
fn over_budget_spills_full_raw_stream_to_a_new_file() {
    for &h in Handshake::matrix() {
        let temp = common::temp_root("spill");
        let mut c = connect_in(h, &temp, &[]);
        let code = r#"for (let i = 0; i < 3000; i++) console.log(`\x1b[32mline ${i}\x1b[0m`); return {done: true};"#;
        let (text, is_error) = c.call_text(
            "run_code",
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "max_output_bytes": 1000 }),
        );
        assert!(!is_error && text.len() <= 1000, "{h:?}: {text}");
        let t = common::expect_truncated(&text);
        assert_eq!(t.path().parent(), Some(spill_dir(&temp).as_path()), "{h:?}: {text}");
        let raw = std::fs::read(t.path()).unwrap();
        let expected: String =
            (0..3000).map(|i| format!("\x1b[32mline {i}\x1b[0m\n")).chain(["{\"done\":true}".into()]).collect();
        assert!(raw == expected.as_bytes(), "{h:?}: 落盘文件应是原始、未清洗的完整输出流（含返回值）");
        assert_eq!((t.total, t.lines), (raw.len() as u64, count_lines(&raw)), "{h:?}");
        assert!(t.notes.is_empty(), "{h:?}: {text}");
        // 第二次调用换一个新文件
        let (text2, _) = c.call_text(
            "run_code",
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "max_output_bytes": 1000 }),
        );
        assert_ne!(common::expect_truncated(&text2).path(), t.path(), "{h:?}");
        assert_eq!(files_in(&spill_dir(&temp)).len(), 2, "{h:?}");
    }
}

#[test]
fn output_that_fits_after_cleaning_is_inline_without_spill_file() {
    for &h in Handshake::matrix() {
        let temp = common::temp_root("spill");
        let mut c = connect_in(h, &temp, &[]);
        // 原始约 30 KB（超过任何预算，已开始流式落盘），清洗后只剩几个字节
        let code = r#"
            for (let i = 0; i <= 1500; i++) process.stdout.write(`\x1b[32m${(i / 15).toFixed(1)}%\x1b[0m\r`);
            console.log("done");
            return "ok";
        "#;
        let (text, is_error) =
            c.call_text("run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert_eq!((text.as_str(), is_error), ("done\nok", false), "{h:?}");
        assert!(files_in(&spill_dir(&temp)).is_empty(), "{h:?}: {:?}", files_in(&spill_dir(&temp)));
    }
}

#[test]
fn gbk_output_that_grows_when_decoded_is_spilled_at_the_end() {
    for &h in Handshake::matrix() {
        let temp = common::temp_root("spill");
        let mut c = connect_in(h, &temp, &[]);
        // 900 字节 GBK（450 个“中”）不超过预算 1000，解码成 UTF-8 后 1350 字节
        let code = r#"process.stdout.write(Buffer.from([0xD6, 0xD0]).toString("latin1").repeat(450), "latin1");"#;
        let (text, _) = c.call_text(
            "run_code",
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "max_output_bytes": 1000 }),
        );
        assert!(text.len() <= 1000 && !text.contains('\u{FFFD}'), "{h:?}: {text}");
        let t = common::expect_truncated(&text);
        let raw = std::fs::read(t.path()).unwrap();
        assert!(raw == [0xD6, 0xD0].repeat(450), "{h:?}");
        assert_eq!((t.total, t.lines), (900, 1), "{h:?}");
    }
}

#[test]
fn large_return_value_with_small_console_is_spilled_with_the_return_value() {
    for &h in Handshake::matrix() {
        let temp = common::temp_root("spill");
        let mut c = connect_in(h, &temp, &[]);
        let code = r#"console.log("start"); return "x".repeat(50000) + "END";"#;
        let (text, _) = c.call_text("run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert!(text.len() <= 8800 && text.starts_with("start\nxxx") && text.contains("xxxEND"), "{h:?}");
        let t = common::expect_truncated(&text);
        let raw = std::fs::read(t.path()).unwrap();
        let expected = format!("start\n{}END", "x".repeat(50000));
        assert!(raw == expected.as_bytes(), "{h:?}");
        assert_eq!((t.total, t.lines), (raw.len() as u64, 2), "{h:?}");
        assert!(t.notes.is_empty(), "{h:?}: {:?}", t.notes);
    }
}

#[test]
fn spill_stops_at_hard_cap_but_preview_keeps_the_true_end() {
    for &h in Handshake::matrix() {
        let temp = common::temp_root("spill");
        let mut c = connect_in(h, &temp, &[("AGY_PTC_TEST_SPILL_CAP_BYTES", "100000")]);
        let code = r#"for (let i = 0; i < 30000; i++) console.log(`line ${i}`); process.stdout.write("THE END");"#;
        let (text, _) = c.call_text("run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert!(text.len() <= 8800 && text.ends_with("line 29999\nTHE END"), "{h:?}");
        let expected: String = (0..30000).map(|i| format!("line {i}\n")).chain(["THE END".into()]).collect();
        let t = common::expect_truncated(&text);
        assert_eq!((t.total, t.lines), (expected.len() as u64, 30001), "{h:?}");
        assert_eq!(t.notes, ["spill truncated at 32 MiB，落盘文件 100000 字节"], "{h:?}");
        let raw = std::fs::read(t.path()).unwrap();
        assert!(raw == expected.as_bytes()[..100000], "{h:?}: 落盘文件应是原始流的前 100000 字节");
    }
}

/// 上限只经 `run_code` 的 `env` 传给 Node 进程（监管进程读取用默认 32 MiB），截断附注只能来自 Node 侧和元数据。
#[test]
fn huge_return_value_is_truncated_in_node() {
    let cases = [
        // 90000 字节的 UTF-8，在 50000 以内的字符边界上截断：16666 个“中”
        (r#"return "中".repeat(30000);"#, "中".repeat(16666)),
        // 按码元预截短时末尾会切开代理对，不能留下替换字符
        (r#"return "😀".repeat(30000);"#, "😀".repeat(12500)),
    ];
    for &h in Handshake::matrix() {
        let temp = common::temp_root("spill");
        let mut c = connect_in(h, &temp, &[]);
        for (code, expected) in &cases {
            let env = json!({ "AGY_PTC_TEST_RETURN_CAP_BYTES": "50000" });
            let (text, is_error) = c.call_text(
                "run_code",
                json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "env": env }),
            );
            assert!(!is_error && text.len() <= 8800 && !text.contains('\u{FFFD}'), "{h:?}: {text}");
            let t = common::expect_truncated(&text);
            assert!(t.notes.is_empty() && text.ends_with("\n[return value truncated at 32 MiB]"), "{h:?}: {text}");
            let raw = std::fs::read(t.path()).unwrap();
            assert!(raw == expected.as_bytes(), "{h:?}: {}", raw.len());
            assert_eq!(t.total, expected.len() as u64, "{h:?}");
        }
    }
}

/// 死循环狂吐直到整段超时：落盘停在硬上限，监管进程内存有界。
#[test]
fn endless_output_until_timeout_stays_within_hard_cap() {
    let code = r#"
        const chunk = Buffer.from("spam spam spam spam\n".repeat(3000));
        for (;;) {
            if (!process.stdout.write(chunk)) await new Promise((r) => process.stdout.once("drain", r));
        }
    "#;
    for &h in Handshake::matrix() {
        let temp = common::temp_root("spill");
        let mut c = connect_in(h, &temp, &[("AGY_PTC_TEST_SPILL_CAP_BYTES", "200000")]);
        let (text, is_error) = c.call_text(
            "run_code",
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "timeout_ms": 2000 }),
        );
        assert!(is_error && text.ends_with("[timeout after 2s]"), "{h:?}: {text}");
        let t = common::expect_truncated(&text);
        assert!(t.total > 1_000_000, "{h:?}: {}", t.total);
        assert_eq!(t.notes, ["spill truncated at 32 MiB，落盘文件 200000 字节"], "{h:?}");
        let raw = std::fs::read(t.path()).unwrap();
        assert!(raw.len() == 200000 && raw.starts_with(b"spam spam spam spam\n"), "{h:?}: {}", raw.len());
        let peak = common::mem::peak_working_set(c.pid());
        assert!(peak < 80 * 1024 * 1024, "{h:?}: peak working set {} MB", peak / 1024 / 1024);
    }
}

/// 在测试临时根下预置一个文件，修改时间设为 `age` 之前。
fn aged(path: &Path, age: Duration) -> PathBuf {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, b"old").unwrap();
    let f = std::fs::File::options().write(true).open(path).unwrap();
    f.set_modified(std::time::SystemTime::now() - age).unwrap();
    path.to_path_buf()
}

#[test]
fn startup_removes_stale_spill_files_and_temp_scripts() {
    const H: u64 = 3600;
    // 默认阈值 24 小时；调小的测试阈值 1 小时
    for (extra, old, young) in [(vec![], 25 * H, 23 * H), (vec![("AGY_PTC_TEST_CLEANUP_AGE_SECS", "3600")], 2 * H, 600)]
    {
        for &h in Handshake::matrix() {
            let temp = common::temp_root("cleanup");
            let at = |p: &str, secs: u64| aged(&temp.join(p), Duration::from_secs(secs));
            let gone = [at("spill/old.txt", old), at("bash-scripts/123-1-deadbeef.sh", old)];
            let kept = [
                at("spill/young.txt", young),
                at("bash-scripts/young.sh", young),
                at("other/old.txt", old),
                at("spill/sub/old.txt", old),
            ];
            let mut c = connect_in(h, &temp, &extra);
            assert_eq!(
                c.call_text("run_code", json!({ "code": "return 1", "cwd": common::repo_root().to_string_lossy() })),
                ("1".to_string(), false)
            );
            for p in &gone {
                assert!(!p.exists(), "{h:?} {extra:?}: {} should be removed", p.display());
            }
            for p in &kept {
                assert!(p.exists(), "{h:?} {extra:?}: {} should be kept", p.display());
            }
        }
    }
}

/// Node 的 stderr 狂吐时监管进程内存有界，崩溃诊断仍保留 stderr 开头。
#[test]
fn flooded_stderr_keeps_supervisor_memory_bounded() {
    let code = r#"
        process.stderr.write("STDERR-HEAD\n");
        const chunk = "e".repeat(1 << 20);
        for (let i = 0; i < 150; i++) process.stderr.write(chunk);
        process.kill(process.pid);
    "#;
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let (text, is_error) =
            c.call_text("run_code", json!({ "code": code, "cwd": common::repo_root().to_string_lossy() }));
        assert!(is_error && text.contains("node exited without completing") && text.contains("STDERR-HEAD"), "{h:?}");
        assert!(text.len() <= 8800, "{h:?}");
        let peak = common::mem::peak_working_set(c.pid());
        assert!(peak < 80 * 1024 * 1024, "{h:?}: peak working set {} MB", peak / 1024 / 1024);
    }
}

/// 监管进程读取返回值文件也有上限：假运行时写出超限的返回值文件，读取时截断并标记。
#[test]
fn supervisor_reads_at_most_the_cap_of_return_file() {
    let dir = common::test_temp_dir("fakert");
    let fake = dir.join("fake-runtime.cjs");
    let js = format!(
        "let d = ''; process.stdin.on('data', (c) => (d += c)).on('end', () => {{ const p = JSON.parse(d); const fs = require('node:fs');\n\
         fs.writeFileSync(p.returnPath, 'b'.repeat(20000));\n\
         fs.writeFileSync(p.metaPath, JSON.stringify({{ status: 'completed', runtimeVersion: {}, hasReturn: true }})); }});",
        common::js_str(env!("CARGO_PKG_VERSION"))
    );
    std::fs::write(&fake, js).unwrap();
    for &h in Handshake::matrix() {
        let temp = common::temp_root("spill");
        let fake = fake.to_string_lossy();
        let mut c = connect_in(h, &temp, &[("AGY_PTC_RUNTIME", &fake), ("AGY_PTC_TEST_RETURN_CAP_BYTES", "15000")]);
        let (text, is_error) =
            c.call_text("run_code", json!({ "code": "1", "cwd": common::repo_root().to_string_lossy() }));
        assert!(!is_error, "{h:?}: {text}");
        let t = common::expect_truncated(&text);
        assert!(t.notes.is_empty() && text.ends_with("\n[return value truncated at 32 MiB]"), "{h:?}: {text}");
        assert_eq!((t.total, std::fs::read(t.path()).unwrap()), (15000, vec![b'b'; 15000]), "{h:?}");
    }
}

/// A4：预算很小、临时根很长时，截断标记里的落盘路径完整保留（先压缩其他附注和正文），且总长不超预算。
/// 路径长度取在"路径加落盘截断附注放不下、路径单独放得下"的区间里（约 405 字节）。
#[test]
fn spill_path_survives_a_tiny_budget_with_a_long_temp_root() {
    for &h in Handshake::matrix() {
        let base = common::temp_root("longroot");
        // 临时根凑到 362 字节：中文每字 3 字节、只占 1 个 UTF-16 单元，路径总长仍在 MAX_PATH 以内
        let fill = 362 - base.to_string_lossy().len() - 1;
        let name = format!("{}{}", "长".repeat(fill / 3), "x".repeat(fill % 3));
        let temp = base.join(name);
        assert_eq!(temp.to_string_lossy().len(), 362);
        let mut c = connect_in(h, &temp, &[("AGY_PTC_TEST_SPILL_CAP_BYTES", "20000")]);
        let code = "for (let i = 0; i < 1000; i++) console.log('x'.repeat(98));";
        let (text, is_error) = c.call_text(
            "run_code",
            json!({ "code": code, "cwd": common::repo_root().to_string_lossy(), "max_output_bytes": 512 }),
        );
        assert!(!is_error && text.len() <= 512, "{h:?}: {} bytes: {text}", text.len());
        let files: Vec<_> = std::fs::read_dir(temp.join("spill")).unwrap().map(|e| e.unwrap().path()).collect();
        assert_eq!(files.len(), 1, "{h:?}");
        assert!(text.contains(&*files[0].to_string_lossy()), "{h:?}: spill path missing: {text}");
    }
}

/// 建一个带文件的目录，目录的修改时间设为 `age` 之前。
fn aged_dir(dir: &Path, age: Duration) {
    use std::os::windows::fs::OpenOptionsExt;
    std::fs::create_dir_all(dir).unwrap();
    std::fs::write(dir.join("meta.json"), "{}").unwrap();
    // FILE_WRITE_ATTRIBUTES；打开目录要 FILE_FLAG_BACKUP_SEMANTICS
    let f = std::fs::OpenOptions::new().access_mode(0x100).custom_flags(0x0200_0000).open(dir).unwrap();
    f.set_modified(std::time::SystemTime::now() - age).unwrap();
}

/// A8：启动清理按同一阈值删除 runs\ 下过期的结果目录（监管进程崩溃留下的），新的保留。
#[test]
fn startup_removes_stale_result_dirs() {
    const H: u64 = 3600;
    for &h in Handshake::matrix() {
        let temp = common::temp_root("cleanup-runs");
        let (old, young) = (temp.join(r"runs\999999-0"), temp.join(r"runs\999999-1"));
        aged_dir(&old, Duration::from_secs(25 * H));
        aged_dir(&young, Duration::from_secs(23 * H));
        let mut c = connect_in(h, &temp, &[]);
        assert_eq!(c.run_code("return 1"), ("1".to_string(), false), "{h:?}");
        assert!(!old.exists(), "{h:?}: stale result dir kept");
        assert!(young.join("meta.json").exists(), "{h:?}: young result dir removed");
    }
}

/// D8：返回值被硬上限截断时一定注明（与预览是否裁剪无关），标记计入预算。
#[test]
fn truncated_return_value_is_always_noted() {
    for &h in Handshake::matrix() {
        let mut c = Client::connect(h);
        let env = json!({ "AGY_PTC_TEST_RETURN_CAP_BYTES": "3" });
        let (text, is_error) = c.call_text(
            "run_code",
            json!({ "code": "return 'quack';", "cwd": common::repo_root().to_string_lossy(), "env": env }),
        );
        assert_eq!((text.as_str(), is_error), ("qua\n[return value truncated at 32 MiB]", false), "{h:?}");
    }
}
