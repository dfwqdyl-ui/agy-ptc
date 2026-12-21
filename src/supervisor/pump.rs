//! 管道 I/O：写负载、读管道、Node 退出后排空孤儿管道、超时收尾时打断阻塞读。

use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED;

use super::process::{self, Spawned};
use crate::output::{Collector, FaultKind};

/// 整段超时后终止 Job，等管道自然 EOF 的时间；之后改为打断阻塞 I/O，再等最多 `CANCEL_IO_GRACE`。
/// 两段合计 2 秒（spec 1.2"最多再等 2 秒收尾"）。
pub(super) const EOF_GRACE: Duration = Duration::from_millis(1500);
pub(super) const CANCEL_IO_GRACE: Duration = Duration::from_millis(500);

/// Node 退出后的孤儿管道排空（spec 1.2"输出流"）：stdout/stderr 静默 `ORPHAN_QUIET` 即断开读端（收到数据重新计时），
/// 退出后最多再等 `ORPHAN_MAX`。防止程序派生的进程继承并占着 Node 的管道，让调用一直等到整段超时。
const ORPHAN_QUIET: Duration = Duration::from_millis(150);
const ORPHAN_MAX: Duration = Duration::from_millis(1000);

/// Node 的 stderr 只用于致命诊断、附在错误结果里（之后还要按预算截断），只保留开头这么多字节。
const STDERR_CAP: usize = 64 * 1024;

/// 管道泵真实异常（已排除正常 EOF 与预期 `CancelIoEx`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct PumpError {
    pub(super) kind: FaultKind,
    pub(super) os_error: Option<u32>,
}

/// 管道 I/O 的结果。
pub(super) struct Pumped {
    pub(super) console: Collector,
    pub(super) stderr: Vec<u8>,
    pub(super) exit_code: Option<u32>,
    pub(super) pump_error: Option<PumpError>,
}

/// 管道 I/O 的共享部分：读线程把 stdout 喂给有界采集器 `console`，超时时异步侧直接取走已采集的部分。
/// 两根读管道以 `Arc<File>` 共享，异步侧持有一份，保证 `CancelIoEx` 时句柄值不会被复用。
/// stdin 只归写线程所有：写完就要关闭，Node 靠 EOF 结束读负载。
pub(super) struct PumpIo {
    process: std::os::windows::io::OwnedHandle,
    stdin: std::fs::File,
    stdout: Arc<std::fs::File>,
    stderr: Arc<std::fs::File>,
    pub(super) stop: Arc<AtomicBool>,
    pub(super) console: Arc<Mutex<Collector>>,
}

impl PumpIo {
    pub(super) fn new(child: Spawned) -> Self {
        let Spawned { process, stdin, stdout, stderr } = child;
        PumpIo {
            process,
            stdin,
            stdout: Arc::new(stdout),
            stderr: Arc::new(stderr),
            stop: Arc::new(AtomicBool::new(false)),
            console: Arc::new(Mutex::new(Collector::spilling())),
        }
    }

    pub(super) fn read_pipes(&self) -> [Arc<std::fs::File>; 2] {
        [self.stdout.clone(), self.stderr.clone()]
    }
}

/// 读到 EOF、出错（包括被 `CancelIoEx` 打断）或 `stop` 置位为止，每块交给 `sink`。
/// 占用者持续输出时读线程很少阻塞在 `ReadFile` 里，`CancelIoEx` 未必打得中，所以每读完一块也检查 `stop`。
/// 区分正常 EOF、预期 `CancelIoEx`（`stop` 已置位且 `ERROR_OPERATION_ABORTED`）与真实管道读错误。
fn read_into(mut f: &std::fs::File, stop: &AtomicBool, mut sink: impl FnMut(&[u8])) -> Result<(), std::io::Error> {
    let mut chunk = vec![0u8; 64 * 1024];
    while !stop.load(Ordering::SeqCst) {
        match f.read(&mut chunk) {
            Ok(0) => return Ok(()),
            Ok(n) => sink(&chunk[..n]),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) if stop.load(Ordering::SeqCst) && e.raw_os_error() == Some(ERROR_OPERATION_ABORTED as i32) => {
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// 阻塞：写负载后关闭 stdin，读 stdout/stderr，等 Node 退出后按孤儿管道规则排空。
/// 写 stdin、读 stdout、读 stderr 各用一个线程，本线程等退出并判定何时断开读端。
pub(super) fn pump(io: PumpIo, payload: Vec<u8>) -> Pumped {
    let PumpIo { process, mut stdin, stdout, stderr, stop, console } = io;
    let pipes = [stdout.clone(), stderr.clone()];
    let last_data = Arc::new(Mutex::new(Instant::now()));
    let touch = |last: &Mutex<Instant>| *last.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    let writer = std::thread::spawn(move || {
        stdin.write_all(&payload)
        // 离开作用域即关闭 stdin
    });
    let err_reader = std::thread::spawn({
        let (stop, last) = (stop.clone(), last_data.clone());
        move || {
            let mut buf = Vec::new();
            let res = read_into(&stderr, &stop, |b| {
                touch(&last);
                // 超过上限的部分照常读走（不堵 Node），只是丢弃
                let room = STDERR_CAP.saturating_sub(buf.len());
                buf.extend_from_slice(&b[..room.min(b.len())])
            });
            (buf, res.err())
        }
    });
    let out_reader = std::thread::spawn({
        let (stop, last, console) = (stop.clone(), last_data.clone(), console.clone());
        move || {
            read_into(&stdout, &stop, |b| {
                touch(&last);
                console.lock().unwrap_or_else(|e| e.into_inner()).push(b)
            })
            .err()
        }
    });
    let wait_res = process::wait_exit(&process);
    let (exit_code, wait_err) = match wait_res {
        Ok(code) => (Some(code), None),
        Err(e) => (None, Some(e)),
    };
    let exited = Instant::now();
    let finished = || out_reader.is_finished() && err_reader.is_finished();
    // 排空：两路都读到 EOF 就结束；否则静默够久或到了最长等待，就断开读端
    while !finished() {
        let last = *last_data.lock().unwrap_or_else(|e| e.into_inner());
        let due = (last.max(exited) + ORPHAN_QUIET).min(exited + ORPHAN_MAX);
        let now = Instant::now();
        if now >= due {
            stop.store(true, Ordering::SeqCst);
            cancel_reads(&pipes, finished);
            break;
        }
        std::thread::sleep((due - now).min(Duration::from_millis(10)));
    }

    let mut panicked = false;
    let out_err = match out_reader.join() {
        Ok(err) => err,
        Err(_) => {
            panicked = true;
            None
        }
    };
    let write_err = match writer.join() {
        Ok(res) => res.err(),
        Err(_) => {
            panicked = true;
            None
        }
    };
    let (stderr, err_read_err) = match err_reader.join() {
        Ok(pair) => pair,
        Err(_) => {
            panicked = true;
            (Vec::new(), None)
        }
    };
    let raw_os = |e: &std::io::Error| e.raw_os_error().map(|c| c as u32);
    let pump_error = if panicked {
        Some(PumpError { kind: FaultKind::PumpThreadPanic, os_error: None })
    } else if let Some(e) = wait_err {
        Some(PumpError { kind: FaultKind::PumpWaitFailed, os_error: raw_os(&e) })
    } else if let Some(e) = out_err.or(err_read_err) {
        Some(PumpError { kind: FaultKind::PumpPipeReadFailed, os_error: raw_os(&e) })
    } else {
        write_err.map(|e| PumpError { kind: FaultKind::PumpStdinWriteFailed, os_error: raw_os(&e) })
    };

    let console = std::mem::take(&mut *console.lock().unwrap_or_else(|e| e.into_inner()));
    Pumped { console, stderr, exit_code, pump_error }
}

/// 循环 `CancelIoEx` 打断阻塞读，直到 `done()` 为真。发出取消时读线程可能还没进入 `ReadFile`，所以要反复取消；
/// 读线程每块之间也检查 `stop`，所以持续有数据时同样会结束。
fn cancel_reads(pipes: &[Arc<std::fs::File>], done: impl Fn() -> bool) {
    while !done() {
        cancel_io(pipes);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// 对每根读管道发一次 `CancelIoEx`，打断正阻塞在上面的读。
fn cancel_io(pipes: &[Arc<std::fs::File>]) {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::System::IO::CancelIoEx;
    for p in pipes {
        unsafe { CancelIoEx(p.as_raw_handle(), std::ptr::null()) };
    }
}

/// 超时收尾：Job 已终止。先等管道自然 EOF；写端被逃出 Job 的进程占着时，循环 `CancelIoEx` 打断阻塞读，
/// 直到管道线程结束或收尾时间用完（用完就放弃等待，返回 None）。
pub(super) async fn wind_down(
    pumping: &mut tokio::task::JoinHandle<Pumped>,
    pipes: &[Arc<std::fs::File>],
    stop: &AtomicBool,
) -> Option<Pumped> {
    if let Ok(r) = tokio::time::timeout(EOF_GRACE, &mut *pumping).await {
        return r.ok();
    }
    stop.store(true, Ordering::SeqCst);
    let end = tokio::time::Instant::now() + CANCEL_IO_GRACE;
    while tokio::time::Instant::now() < end {
        cancel_io(pipes);
        if let Ok(r) = tokio::time::timeout(Duration::from_millis(20), &mut *pumping).await {
            return r.ok();
        }
    }
    None
}
