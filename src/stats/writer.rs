//! 有界内存队列、单后台写入线程、独立 `.write.lock`（短超时有限重试）、残尾补换行与 90 天月桶清理。

use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::path::{
    DirReadState, ensure_safe_stats_dir, lock_file_exclusive_try, open_data_file_safe_rw, open_lock_file_safe,
    remove_data_file_safe, unlock_file, validate_stats_dir_for_read,
};
use super::record::CallRecord;
use super::time::{UtcTimestamp, is_month_expired, month_file_name_from_ts, parse_month_file_name};
use crate::config::{self, ResolvedStatsDir};

/// 后台写入队列容量（满时非阻塞直接丢弃，绝不拖慢 MCP 响应或取消）。
pub const QUEUE_CAPACITY: usize = 256;
/// MCP 正常退出时的有界排空上限（500 ms）。
pub const SHUTDOWN_DRAIN_TIMEOUT: Duration = Duration::from_millis(500);
/// 获取 `.write.lock` 排他锁的总等待预算（≤ 20 ms）。
const LOCK_WAIT_BUDGET: Duration = Duration::from_millis(20);
const LOCK_RETRY_STEP: Duration = Duration::from_millis(2);
const LOCK_FILE_NAME: &str = ".write.lock";

type ClockFn = Arc<dyn Fn() -> UtcTimestamp + Send + Sync>;

struct WriteLockGuard {
    file: File,
}

impl Drop for WriteLockGuard {
    fn drop(&mut self) {
        unlock_file(&self.file);
    }
}

/// 尝试以短超时有限重试获取目录的 `.write.lock` 排他锁；超时返回 `Ok(None)`。
fn acquire_write_lock(safe_dir: &Path) -> io::Result<Option<WriteLockGuard>> {
    let lock_path = safe_dir.join(LOCK_FILE_NAME);
    let lock_file = open_lock_file_safe(&lock_path)?;
    let deadline = Instant::now() + LOCK_WAIT_BUDGET;
    loop {
        if lock_file_exclusive_try(&lock_file) {
            return Ok(Some(WriteLockGuard { file: lock_file }));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Ok(None);
        }
        thread::sleep(left.min(LOCK_RETRY_STEP));
    }
}

/// MCP 请求处理路径持有的非阻塞统计提交句柄。
#[derive(Clone, Default)]
pub struct StatsWriter {
    tx: Arc<Mutex<Option<SyncSender<CallRecord>>>>,
}

impl StatsWriter {
    /// 非阻塞提交一条统计记录；未启用、已关闭或队列已满时静默丢弃。
    pub fn try_send(&self, record: CallRecord) {
        let Ok(guard) = self.tx.lock() else { return };
        if let Some(tx) = guard.as_ref() {
            let _ = tx.try_send(record);
        }
    }
}

/// 服务端主入口持有的后台写入线程排空句柄。
pub struct StatsDrain {
    tx: Arc<Mutex<Option<SyncSender<CallRecord>>>>,
    done: Arc<(Mutex<bool>, Condvar)>,
    handle: Option<JoinHandle<()>>,
}

impl StatsDrain {
    /// 关闭提交通道并在 `timeout` 内等待后台写入线程排空已入队记录。
    /// 返回 `true` 表示后台线程在期限内完成排空并退出；返回 `false` 表示超时放弃等待（不阻塞进程退出）。
    pub fn drain(mut self, timeout: Duration) -> bool {
        if let Ok(mut guard) = self.tx.lock() {
            guard.take();
        }
        let Some(handle) = self.handle.take() else {
            return true;
        };
        let (lock, cv) = &*self.done;
        let deadline = Instant::now() + timeout;
        let finished = if let Ok(mut finished) = lock.lock() {
            while !*finished {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                let Ok((g, res)) = cv.wait_timeout(finished, left) else {
                    return false;
                };
                finished = g;
                if res.timed_out() && !*finished {
                    break;
                }
            }
            *finished
        } else {
            false
        };
        if finished {
            let _ = handle.join();
        }
        finished
    }
}

/// MCP 服务端启动时执行一次 90 天旧月桶清理（与写盘共用同一开关/目录优先级；失败或锁竞争静默跳过）。
pub fn cleanup_expired_on_startup() {
    let Some(dir) = config::stats_write_dir() else { return };
    let _ = cleanup_expired_in(&dir, UtcTimestamp::now());
}

/// 校验目录安全性并在 `.write.lock` 排他锁保护下删除月末距今超 90 天的 `calls-YYYY-MM.jsonl`。
/// 目录不存在或无过期文件时不创建目录/锁文件；锁竞争超时返回 `Ok(0)`。
pub fn cleanup_expired_in(dir: &ResolvedStatsDir, now: UtcTimestamp) -> io::Result<usize> {
    let safe_dir = match validate_stats_dir_for_read(dir) {
        DirReadState::Missing => return Ok(0),
        DirReadState::Ready(p) => p,
        DirReadState::UnsafeOrUnreadable(msg) => {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, msg));
        }
    };
    let today_day = now.utc_day_index();
    if !has_expired_month_files(&safe_dir, today_day)? {
        return Ok(0);
    }
    let Some(_guard) = acquire_write_lock(&safe_dir)? else {
        return Ok(0);
    };
    cleanup_expired_locked(&safe_dir, today_day)
}

fn has_expired_month_files(safe_dir: &Path, today_day: i64) -> io::Result<bool> {
    for entry in fs::read_dir(safe_dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        if let Some((y, m)) = parse_month_file_name(&name)
            && is_month_expired(y, m, today_day)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// 调用方已持有 `.write.lock` 且目录已通过安全校验：逐个安全校验后删除过期月文件。
fn cleanup_expired_locked(safe_dir: &Path, today_day: i64) -> io::Result<usize> {
    let mut removed = 0usize;
    for entry in fs::read_dir(safe_dir)? {
        let Ok(entry) = entry else { continue };
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some((y, m)) = parse_month_file_name(&name) else { continue };
        if !is_month_expired(y, m, today_day) {
            continue;
        }
        if remove_data_file_safe(&entry.path()).is_ok() {
            removed += 1;
        }
    }
    Ok(removed)
}

/// 按当前环境配置启动后台统计写入器（禁用时不创建后台线程）。
pub fn start_writer() -> (StatsWriter, StatsDrain) {
    start_writer_in(config::stats_write_dir())
}

/// 按指定解析目录启动后台统计写入器（供配置与单元测试复用）。
pub fn start_writer_in(dir: Option<ResolvedStatsDir>) -> (StatsWriter, StatsDrain) {
    start_writer_with_clock(dir, Arc::new(UtcTimestamp::now))
}

/// 使用可注入 UTC 时钟启动后台统计写入器（支持跨 UTC 日期切换清理的确定性测试）。
pub fn start_writer_with_clock(dir: Option<ResolvedStatsDir>, now_fn: ClockFn) -> (StatsWriter, StatsDrain) {
    let Some(dir) = dir else {
        let tx = Arc::new(Mutex::new(None));
        let done = Arc::new((Mutex::new(true), Condvar::new()));
        return (StatsWriter { tx: Arc::clone(&tx) }, StatsDrain { tx, done, handle: None });
    };

    let (sender, receiver) = mpsc::sync_channel::<CallRecord>(QUEUE_CAPACITY);
    let tx = Arc::new(Mutex::new(Some(sender)));
    let done = Arc::new((Mutex::new(false), Condvar::new()));
    let done_bg = Arc::clone(&done);
    let mut last_cleanup_day = now_fn().utc_day_index();

    let spawn = thread::Builder::new().name("agy-ptc-stats".into()).spawn(move || {
        for record in receiver {
            let _ = write_one_record(&dir, &record, &now_fn, &mut last_cleanup_day);
        }
        let (lock, cv) = &*done_bg;
        if let Ok(mut finished) = lock.lock() {
            *finished = true;
            cv.notify_all();
        }
    });

    match spawn {
        Ok(handle) => (StatsWriter { tx: Arc::clone(&tx) }, StatsDrain { tx, done, handle: Some(handle) }),
        Err(_) => {
            if let Ok(mut g) = tx.lock() {
                g.take();
            }
            if let Ok(mut f) = done.0.lock() {
                *f = true;
            }
            (StatsWriter { tx: Arc::clone(&tx) }, StatsDrain { tx, done, handle: None })
        }
    }
}

/// 获取 `.write.lock` 排他锁（短超时有限重试），检查并修补残尾换行后一次性写入单行 JSONL；
/// 若检测到当前 UTC 日期相比上次清理日期发生变化，在同一把写锁内顺手执行 90 天清理。
fn write_one_record(
    dir: &ResolvedStatsDir,
    record: &CallRecord,
    now_fn: &ClockFn,
    last_cleanup_day: &mut i64,
) -> io::Result<()> {
    let safe_dir = ensure_safe_stats_dir(dir)?;
    let file_name =
        month_file_name_from_ts(&record.ts).ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid ts"))?;
    let Some(_guard) = acquire_write_lock(&safe_dir)? else {
        return Ok(());
    };

    let write_res = append_locked(&safe_dir.join(file_name), record);
    let today_day = now_fn().utc_day_index();
    if today_day != *last_cleanup_day {
        let _ = cleanup_expired_locked(&safe_dir, today_day);
        *last_cleanup_day = today_day;
    }
    write_res
}

fn append_locked(data_path: &Path, record: &CallRecord) -> io::Result<()> {
    let mut file = open_data_file_safe_rw(data_path)?;
    let len = file.metadata()?.len();
    let mut need_leading_newline = false;
    if len > 0 {
        file.seek(SeekFrom::End(-1))?;
        let mut last = [0u8; 1];
        if file.read_exact(&mut last).is_ok() && last[0] != b'\n' {
            need_leading_newline = true;
        }
    }
    let line = record.serialize_line();
    let mut payload = Vec::with_capacity(line.len() + 2);
    if need_leading_newline {
        payload.push(b'\n');
    }
    payload.extend_from_slice(line.as_bytes());
    payload.push(b'\n');

    file.seek(SeekFrom::End(0))?;
    file.write_all(&payload)?;
    Ok(())
}
