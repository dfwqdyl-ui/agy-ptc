//! 执行监管模块（spec 实现决策 1.2）。
//!
//! - `job`：Job 守卫（创建、终止、干净放行）
//! - `process`：CreateProcessW 与管道
//! - `node`：定位 Node 与运行时单文件
//! - `payload`：任务负载与结果文件
//! - `pump`：管道 I/O（写负载、读管道、超时收尾时打断阻塞读）
//! - `finish`：按元数据判定结束方式（干净放行或终止 Job）
//! - `stash`：`store()`/`load()` 暂存目录的会话归属与 cwd 身份
//!
//! 结构约定：Job 守卫由 `Supervisor::execute` 的 future 持有，阻塞线程里只做管道 I/O 和等待退出。
//! future 被丢弃（取消、宿主关闭连接）时 Job 守卫析构 → 终止整个 Job → 管道写端全部关闭 → 阻塞线程随之返回。

mod finish;
mod job;
pub(crate) mod node;
mod payload;
mod process;
mod pump;
mod stash;

use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::config;
use crate::output::{Collector, Execution, Fault, FaultKind, FaultStage, Outcome};
use finish::finish;
use job::JobGuard;
use node::LocateError;
use payload::RunDir;
use process::{SpawnStep, Spawned};
use pump::{PumpIo, pump, wind_down};
pub use stash::{OWNER_LOCK, SessionStashOwner};

/// 一次执行的请求：只装监管层要用的东西（执行什么、超时、工作目录、环境）。
/// 新增影响执行的参数时在这里加字段；只影响渲染的参数（如返回文本的预算）留在 MCP 层，不进这里。
#[derive(Debug)]
pub struct Request {
    pub task: Task,
    /// 整段超时（已钳位），从收到 `tools/call` 起算。
    pub timeout_ms: u64,
    /// Node 进程的工作目录（字面量路径，必须存在）；None 时用服务进程的 cwd。
    pub cwd: Option<PathBuf>,
    /// 环境变量覆写（不区分大小写合并），值为 None 表示删除。
    pub env: Vec<(String, Option<String>)>,
}

/// 执行什么。
#[derive(Debug)]
pub enum Task {
    /// `run_code` 工具：一段 JavaScript 异步函数体。
    Code(String),
    /// `run` 工具：要直启的命令（可执行文件加参数）。
    Argv(Vec<String>),
}

pub struct Supervisor {
    /// 本进程内的执行序号，从 1 起（测试专用命名 Job 用它区分）。
    seq: AtomicU64,
    /// 并发槽位：同时运行的程序数上限（spec 1.2"计时"），超出的请求在这里排队。
    slots: tokio::sync::Semaphore,
    /// 暂存会话；只有 MCP 服务有，`doctor` 没有。
    stash: Option<Arc<SessionStashOwner>>,
}

/// 已在 Job 里启动的一次执行。
struct Started {
    job: JobGuard,
    run: RunDir,
    runtime: PathBuf,
    child: Spawned,
    node_options: Option<String>,
    stash_dir: Option<PathBuf>,
}

impl Supervisor {
    pub fn new() -> Self {
        Supervisor {
            seq: AtomicU64::new(0),
            slots: tokio::sync::Semaphore::new(config::max_concurrency()),
            stash: None,
        }
    }

    /// 带暂存会话：`run_code` 里可以用 `store()`/`load()`。
    pub fn with_stash(stash: Arc<SessionStashOwner>) -> Self {
        Supervisor { stash: Some(stash), ..Self::new() }
    }

    /// 取消由调用方丢弃本 future 完成：排队中的请求随之出队；已在运行的，Job 守卫析构终止整个 Job。
    pub async fn execute(&self, req: Request) -> Execution {
        let entered = tokio::time::Instant::now();
        let timeout = Duration::from_millis(req.timeout_ms);
        let deadline = entered + timeout;
        // 排队时间计入截止时间；槽位持有到本次执行（包括超时收尾）结束
        let _slot = tokio::select! {
            s = self.slots.acquire() => s.expect("semaphore is never closed"),
            _ = tokio::time::sleep_until(deadline) => {
                let mut exec = Execution::new(Collector::default(), None, Outcome::QueueTimedOut(timeout));
                exec.queue_ms = entered.elapsed().as_millis() as u64;
                exec.fault = Some(Fault::new(FaultKind::QueueTimeout, FaultStage::Queue));
                return exec;
            }
        };
        let acquired = tokio::time::Instant::now();
        let queue_ms = acquired.saturating_duration_since(entered).as_millis() as u64;
        let finish_timing = |mut exec: Execution| -> Execution {
            exec.queue_ms = queue_ms;
            exec.exec_ms = Some(acquired.elapsed().as_millis() as u64);
            exec
        };
        // 版本探测可能很慢（首次调用）：同样受截止时间约束，取消时随本 future 一起被丢弃
        let probe_timed_out = || {
            let mut exec = Execution::new(Collector::default(), None, Outcome::TimedOut(timeout));
            exec.fault = Some(Fault::new(FaultKind::Timeout, FaultStage::NodeProbe));
            finish_timing(exec)
        };
        let node = tokio::select! {
            r = node::locate_node() => match r {
                Ok(n) => n,
                Err(e) => return finish_timing(Execution::failed_with(e.message, e.fault)),
            },
            _ = tokio::time::sleep_until(deadline) => return probe_timed_out(),
        };
        if tokio::time::Instant::now() >= deadline {
            return probe_timed_out();
        }
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let Started { job, run, runtime, child, node_options, stash_dir } =
            match start(seq, &req, &node, self.stash.as_deref()) {
                Ok(s) => s,
                Err(e) => return finish_timing(Execution::failed_with(e.message, e.fault)),
            };
        let payload = payload::payload(&req.task, &run, node_options.as_deref(), stash_dir.as_deref());
        let io = PumpIo::new(child);
        let pipes = io.read_pipes();
        let stop = io.stop.clone();
        let console = io.console.clone();
        let mut pumping = tokio::task::spawn_blocking(move || pump(io, payload));
        let exec = tokio::select! {
            r = &mut pumping => match r {
                Ok(p) => finish(job, &run, &runtime, p),
                Err(e) => Execution::failed_with(
                    format!("internal error: {e}"),
                    Fault::new(FaultKind::PumpThreadPanic, FaultStage::Pump),
                ), // job 析构 → 终止
            },
            _ = tokio::time::sleep_until(deadline) => {
                job.terminate();
                let mut console = match wind_down(&mut pumping, &pipes, &stop).await {
                    Some(p) => p.console,
                    // 管道线程还没结束：取走截至此刻已采集的部分
                    None => std::mem::take(&mut *console.lock().unwrap_or_else(|e| e.into_inner())),
                };
                // 强杀可能切在字符中间：末尾残缺的 UTF-8 不作为编码判定的依据
                console.mark_cut();
                drop(job);
                let mut exec = Execution::new(console, None, Outcome::TimedOut(timeout));
                exec.fault = Some(Fault::new(FaultKind::Timeout, FaultStage::Pump));
                exec
            }
        };
        finish_timing(exec)
    }
}

/// 定位运行时，建结果目录和 Job，在 Job 里启动 Node（`node` 已通过版本检查）。
fn start(
    seq: u64,
    req: &Request,
    node: &std::path::Path,
    stash: Option<&SessionStashOwner>,
) -> Result<Started, LocateError> {
    let runtime = node::locate_runtime()?;
    let cwd = node::working_dir(req.cwd.as_deref())?;
    // `run` 工具用不到暂存，不为它建会话目录
    let stash_dir = match (&req.task, stash) {
        (Task::Code(_), Some(owner)) => owner.dir_for(&cwd),
        _ => None,
    };
    let env = process::node_env(&req.env);
    let run = RunDir::create().map_err(|e| LocateError {
        message: format!("cannot create result directory: {e}"),
        fault: Fault::new(FaultKind::RunDirCreateFailed, FaultStage::Spawn)
            .with_os_error(e.raw_os_error().map(|c| c as u32)),
    })?;
    let job_name = config::test_job_name_prefix().map(|p| format!("Local\\{p}-{seq}"));
    let job = JobGuard::new(job_name.as_deref()).map_err(|e| LocateError {
        message: format!("cannot create Job Object: {e}"),
        fault: Fault::new(FaultKind::JobCreateFailed, FaultStage::Spawn)
            .with_os_error(e.raw_os_error().map(|c| c as u32)),
    })?;
    let args: [&OsStr; 2] = [node.as_os_str(), runtime.as_os_str()];
    let child = process::spawn_in_job(node, &args, &cwd, Some(&env.block), &job).map_err(|e| {
        let kind = match e.step {
            SpawnStep::Pipe => FaultKind::PipeCreateFailed,
            SpawnStep::ProcAttr => FaultKind::ProcAttrFailed,
            SpawnStep::CreateProcess => FaultKind::NodeSpawnFailed,
        };
        LocateError {
            message: format!("cannot start node ({}): {e}", node.display()),
            fault: Fault::new(kind, FaultStage::Spawn).with_os_error(e.os_error()),
        }
    })?;
    Ok(Started { job, run, runtime, child, node_options: env.node_options, stash_dir })
}
