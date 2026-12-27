//! `store()`/`load()` 的目录锁（主接缝黑盒）：同一会话里并行的 run_code 是不同的 Node 进程，共用一个暂存目录。
//!
//! 每个并发用例都把一方停在指定的位置（包装 `fs` 的同步方法，用文件闸门放行），再让另一方去抢，
//! 不靠同时起跑碰运气。锁内的位置用这些调用识别：写 `.t-*`（store 提交前）、`fstatSync`（load 读文件时）。
use crate::common;

use std::path::Path;
use std::time::Duration;

use common::{Case, Handshake, names_in, set_age};

/// store 在锁内、已过配额检查、写临时文件之前停住：写 `<n>.in`，等 `<n>.go`。
fn hold_store(n: &str) -> String {
    format!(
        r#"hook("writeFileSync", (orig, p, ...a) => {{
          if (path.basename(String(p)).startsWith(".t-")) {{ mark("{n}.in"); until("{n}.go"); }}
          return orig(p, ...a);
        }});"#
    )
}

fn lock_owner(c: &Case) -> String {
    std::fs::read_to_string(c.stash_dir().join(r".dir.lock\owner")).unwrap_or_default()
}

fn keys_in(dir: &Path) -> usize {
    names_in(dir).iter().filter(|n| n.starts_with("k-")).count()
}

/// 两个进程抢最后一个名额（第 64 个键、最后的字节额度）：先进锁的停在配额检查之后，后来的必须等它提交再检查，结果只有一个成功。
#[test]
fn only_one_of_two_processes_gets_the_last_quota_slot() {
    let fill_keys = r#"for (let i = 0; i < 63; i++) store("k" + i, i);"#;
    // 每个值连引号 62 字节，合计上限 100
    let value = r#""x".repeat(60)"#;
    for &h in Handshake::matrix() {
        for (what, env, prepare, committed) in
            [("键数", vec![], fill_keys, 64), ("字节", vec![("AGY_PTC_TEST_STASH_DIR_CAP_BYTES", "100")], "", 1)]
        {
            let ctx = format!("{h:?} {what}");
            let mut c = Case::stash(h, "stash-last", &env);
            c.ok(prepare);
            let a = c.start(&format!(r#"{} store("a", {value}); return "stored";"#, hold_store("a")));
            c.wait_mark("a.in");
            let b = c.start(&format!(r#"mark("b.start"); store("b", {value}); return "stored";"#));
            c.wait_mark("b.start");
            std::thread::sleep(Duration::from_millis(300));
            c.go("a.go");
            assert_eq!(c.finish(a), ("stored".into(), false), "{ctx}");
            let (text, is_error) = c.finish(b);
            assert!(is_error && text.contains("stash quota exceeded"), "{ctx}: {text}");
            assert_eq!(keys_in(&c.stash_dir()), committed, "{ctx}");
        }
    }
}

/// 写得再慢（远超 500 ms 的建锁宽限）也不会被夺锁：等待者一直等到它提交。
#[test]
fn slow_writer_keeps_its_lock() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-slow", &[]);
        let a = c.start(&format!(r#"{} store("k", "a"); return String(process.pid);"#, hold_store("a")));
        c.wait_mark("a.in");
        let b = c.start(r#"mark("b.start"); store("k", "b"); mark("b.done"); return load("k");"#);
        c.wait_mark("b.start");
        std::thread::sleep(Duration::from_millis(1500));
        assert!(!c.marked("b.done"), "{h:?}: 持锁者还在写，等待者却已提交");
        let owner = lock_owner(&c);
        c.go("a.go");
        assert_eq!(c.finish(a), (owner, false), "{h:?}: 锁应一直属于 a");
        assert_eq!(c.finish(b), ("b".into(), false), "{h:?}");
    }
}

/// load 正开着键文件时另一进程覆盖它：覆盖等 load 读完，两边都不报错。读句柄停留的时间超过 store 改名的全部重试。
#[test]
fn overwrite_waits_for_an_open_reader() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-reader", &[]);
        c.ok(r#"store("k", "old");"#);
        let a = c.start(
            r#"hook("fstatSync", (orig, ...a) => { mark("a.in"); until("a.go"); return orig(...a); });
            return load("k");"#,
        );
        c.wait_mark("a.in");
        let b = c.start(r#"mark("b.start"); store("k", "new"); return load("k");"#);
        c.wait_mark("b.start");
        std::thread::sleep(Duration::from_millis(1000));
        c.go("a.go");
        assert_eq!(c.finish(a), ("old".into(), false), "{h:?}");
        assert_eq!(c.finish(b), ("new".into(), false), "{h:?}");
    }
}

/// 放锁方停在关掉锁句柄之后，等别人接管并持有新锁再继续：它正常返回，且不影响新锁。
#[test]
fn releasing_never_touches_the_next_holders_lock() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-release", &[]);
        let a = c.start(
            r#"let lockFd = null;
            hook("openSync", (orig, p, ...a) => { const fd = orig(p, ...a); if (path.basename(String(p)) === "owner") lockFd = fd; return fd; });
            hook("closeSync", (orig, fd) => { orig(fd); if (fd === lockFd) { mark("a.closed"); until("a.go"); } });
            store("k", "a"); return "stored";"#,
        );
        c.wait_mark("a.closed");
        let b =
            c.start(&format!(r#"mark("b." + process.pid); {} store("k", "b"); return load("k");"#, hold_store("b")));
        c.wait_mark("b.in");
        let owner = lock_owner(&c);
        assert!(c.marked(&format!("b.{owner}")), "{h:?}: 锁应属于 b，实际 {owner}");
        c.go("a.go");
        assert_eq!(c.finish(a), ("stored".into(), false), "{h:?}");
        assert_eq!(lock_owner(&c), owner, "{h:?}: a 放锁动了 b 的锁");
        let lock = c.stash_dir().join(".dir.lock");
        assert!(std::fs::rename(&lock, lock.with_file_name("moved")).is_err(), "{h:?}: b 的锁句柄应仍然开着");
        c.go("b.go");
        assert_eq!(c.finish(b), ("b".into(), false), "{h:?}");
    }
}

/// 持锁进程被强杀。回收者 b 已判定锁可回收、停在改名之前；c 先回收并持有新锁；放行 b 后它不能夺走 c 的锁（ABA）。
#[test]
fn late_reclaimer_cannot_steal_the_new_lock() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-aba", &[]);
        c.ok(r#"store("k", "old");"#);
        crash_holding_lock(&mut c);
        let b = c.start(
            r#"let first = true;
            const stop = (orig, p, ...a) => {
              if (first && path.basename(String(p)) === ".dir.lock") { first = false; mark("b.at"); until("b.go"); }
              return orig(p, ...a);
            };
            hook("renameSync", stop); hook("rmSync", stop);
            store("k", "b"); mark("b.done"); return load("k");"#,
        );
        c.wait_mark("b.at");
        let other = c.start(&format!(r#"{} store("k", "c"); return String(process.pid);"#, hold_store("c")));
        c.wait_mark("c.in");
        c.go("b.go");
        std::thread::sleep(Duration::from_millis(700));
        assert!(!c.marked("b.done"), "{h:?}: b 夺走了 c 的锁");
        let owner = lock_owner(&c);
        c.go("c.go");
        assert_eq!(c.finish(other), (owner, false), "{h:?}: 锁应一直属于 c");
        assert_eq!(c.finish(b), ("b".into(), false), "{h:?}");
    }
}

/// 在锁内写了一半临时文件时强杀 Node。
fn crash_holding_lock(c: &mut Case) {
    let (text, is_error) = c.run(
        r#"hook("writeFileSync", (orig, p, buf, o) => { orig(p, buf.subarray(0, 1), o); process.kill(process.pid, "SIGKILL"); });
        store("k", "crashed"); return "unreachable";"#,
    );
    assert!(is_error && text.contains("node exited without completing"), "{text}");
    let names = names_in(&c.stash_dir());
    assert!(names.iter().any(|n| n == ".dir.lock") && names.iter().any(|n| n.starts_with(".t-")), "{names:?}");
}

/// 三个进程从一把强杀留下的死锁开始，反复争抢。放锁不删锁目录，所以每次取锁都是一次并发回收。
/// 进出临界区时排他创建、删除见证文件：同时有两个进程在锁内就会撞上。
#[test]
fn contending_reclaimers_never_enter_together() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-stress", &[]);
        c.ok(r#"store("k", "old");"#);
        crash_holding_lock(&mut c);
        let ids: Vec<i64> = (0..3)
            .map(|i| {
                c.start(&format!(
                    r#"let lockFd = null, clash = 0;
                    const inside = path.join(DIR, "inside");
                    hook("openSync", (orig, p, ...a) => {{
                      const fd = orig(p, ...a);
                      if (path.basename(String(p)) === "owner") {{
                        lockFd = fd;
                        try {{ real.closeSync(real.openSync(inside, "wx")); }} catch {{ clash++; }}
                      }}
                      return fd;
                    }});
                    hook("closeSync", (orig, fd) => {{ if (fd === lockFd) {{ lockFd = null; real.rmSync(inside, {{ force: true }}); }} orig(fd); }});
                    mark("ready{i}"); until("race");
                    for (let n = 0; n < 60; n++) {{ store("own{i}", n); if (load("own{i}") !== n) clash += 1000; }}
                    return clash;"#
                ))
            })
            .collect();
        (0..3).for_each(|i| c.wait_mark(&format!("ready{i}")));
        c.go("race");
        for id in ids {
            assert_eq!(c.finish(id), ("0".into(), false), "{h:?}: 有两个进程同时在锁内，或读回的值不对");
        }
    }
}

/// 建了锁目录、还没打开 owner 就死掉：500 ms 内当作别人正在建锁，之后可以回收。
#[test]
fn lock_without_owner_is_reclaimed_after_the_setup_window() {
    for &h in Handshake::matrix() {
        let mut c = Case::stash(h, "stash-noowner", &[]);
        c.ok(r#"store("k", 1);"#);
        let dir = common::path_js(&c.stash_dir());
        let waited = c.json(&format!(
            r#"const lock = path.join({dir}, ".dir.lock");
            fs.rmSync(lock, {{ recursive: true, force: true }}); fs.mkdirSync(lock);
            const t = Date.now(); store("k", 2); return Date.now() - t;"#
        ));
        let waited = waited.as_u64().unwrap();
        assert!((400..4000).contains(&waited), "{h:?}: {waited} ms");
    }
}

/// 一直拿不到锁：约 5 秒后报 stash_io_error，旧值完好。
#[test]
fn lock_wait_is_bounded_and_keeps_the_old_value() {
    let mut c = Case::stash(Handshake::Discover, "stash-locktimeout", &[]);
    c.ok(r#"store("k", "old");"#);
    let dir = common::path_js(&c.stash_dir());
    let v = c.json(&format!(
        r#"const lock = path.join({dir}, ".dir.lock");
        fs.rmSync(lock, {{ recursive: true, force: true }}); fs.mkdirSync(lock);
        const fd = fs.openSync(path.join(lock, "owner"), "wx");
        const t = Date.now(); let error = "";
        try {{ store("k", "new"); }} catch (e) {{ error = e.message; }}
        const waited = Date.now() - t;
        fs.closeSync(fd);
        return [error.startsWith("store: the stash directory is not accessible"), waited >= 4500 && waited < 9000, load("k"), waited];"#
    ));
    assert_eq!((&v[0], &v[1], &v[2]), (&true.into(), &true.into(), &"old".into()), "{v}");
}

/// 强杀残留的 `.t-*`、`.stale-*` 在 store 和删除时清理，只清超过 300 秒的。
#[test]
fn leftovers_of_killed_processes_are_swept() {
    for &h in Handshake::matrix() {
        for op in [r#"store("k", 2)"#, r#"store("k", undefined)"#] {
            let mut c = Case::stash(h, "stash-sweep", &[]);
            c.ok(r#"store("k", 1);"#);
            let dir = c.stash_dir();
            for (name, age) in [("old", 400), ("young", 200)] {
                let (tmp, stale) = (dir.join(format!(".t-{name}")), dir.join(format!(".stale-{name}")));
                std::fs::write(&tmp, "x").unwrap();
                std::fs::create_dir(&stale).unwrap();
                std::fs::write(stale.join("owner"), "1").unwrap();
                [tmp, stale].iter().for_each(|p| set_age(p, Duration::from_secs(age)));
            }
            c.ok(op);
            let left: Vec<String> = names_in(&dir).into_iter().filter(|n| !n.starts_with("k-")).collect();
            assert_eq!(left, [".dir.lock", ".stale-young", ".t-young"], "{h:?} {op}");
        }
    }
}
