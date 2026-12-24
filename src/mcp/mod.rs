//! MCP 协议模块：`agy-ptc mcp` 的 stdio JSON-RPC 服务（rmcp 3.13）。
//!
//! - `server`：ServerHandler（握手信息、tools/list、tools/call 分发）
//! - `tools`：工具定义（名称、描述、inputSchema）与参数解析
//! - `cleanup`：启动时清理旧的落盘文件、临时脚本和暂存会话

mod cleanup;
mod server;
mod tools;

use std::sync::Arc;
use std::time::Duration;

use rmcp::ServiceExt;

use crate::{stats, supervisor};

/// 退出时等在途请求和阻塞线程结束的上限。
const RUNTIME_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(3);

/// `agy-ptc mcp` 入口。
pub fn run() {
    // 启动工作要放在 serve() 之前：serve() 要等到第一个合法请求才返回。
    make_std_handles_uninheritable();
    cleanup::remove_stale_files();
    stats::cleanup_expired_on_startup();
    let (stats_writer, stats_drain) = stats::start_writer();
    let stash = Arc::new(supervisor::SessionStashOwner::default());
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    rt.block_on(async {
        match server::Ptc::new(stats_writer, stash.clone()).serve(rmcp::transport::stdio()).await {
            Ok(running) => {
                let _ = running.waiting().await;
            }
            Err(e) => eprintln!("agy-ptc: serve error: {e:?}"),
        }
    });
    // 先结束运行时，让在途的 Node 随 Job 一起终止，再删会话目录。输出管道先断而 stdin 仍开着时，
    // 直接析构可能一直等 stdin 的阻塞读，所以限时；超时后仍尽力清理。
    rt.shutdown_timeout(RUNTIME_SHUTDOWN_TIMEOUT);
    stash.close();
    stats_drain.drain(stats::SHUTDOWN_DRAIN_TIMEOUT);
}

/// 把自身标准句柄设为不可继承（spec 1.1）：子进程只能经 HANDLE_LIST 拿到各自的三根管道。
fn make_std_handles_uninheritable() {
    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE, SetHandleInformation};
    use windows_sys::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
    for id in [STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
        let h = unsafe { GetStdHandle(id) };
        if !h.is_null() && h != INVALID_HANDLE_VALUE {
            unsafe { SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) };
        }
    }
}
