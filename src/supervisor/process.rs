//! 在 Job 里创建 Node 进程：CreateProcessW + JOB_LIST + HANDLE_LIST + CREATE_NO_WINDOW，三根同步匿名管道。
//!
//! mcp 模式下不要用 std/tokio 的 Command：它们默认继承全部可继承句柄且不用 HANDLE_LIST，
//! 并发执行时会把别的调用的管道子端带走，导致收不到 EOF。

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString, c_void};
use std::fs::File;
use std::mem::{size_of, size_of_val, zeroed};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HANDLE, HANDLE_FLAG_INHERIT, SetHandleInformation, TRUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Globalization::{CSTR_EQUAL, CSTR_GREATER_THAN, CSTR_LESS_THAN, CompareStringOrdinal};
use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
use windows_sys::Win32::System::Pipes::CreatePipe;
use windows_sys::Win32::System::Threading::{
    CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, DeleteProcThreadAttributeList,
    EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList,
    LPPROC_THREAD_ATTRIBUTE_LIST, PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST,
    PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, STARTUPINFOW, UpdateProcThreadAttribute,
    WaitForSingleObject,
};

use super::job::JobGuard;

pub struct Spawned {
    pub process: OwnedHandle,
    pub stdin: File,
    pub stdout: File,
    pub stderr: File,
}

/// `spawn_in_job` 的失败阶段，供监管层细分管道、属性列表与 CreateProcessW 故障。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpawnStep {
    Pipe,
    ProcAttr,
    CreateProcess,
}

#[derive(Debug)]
pub struct SpawnError {
    pub step: SpawnStep,
    pub io: std::io::Error,
}

impl SpawnError {
    pub fn os_error(&self) -> Option<u32> {
        self.io.raw_os_error().map(|c| c as u32)
    }
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.io, f)
    }
}

fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn os_err(code: u32) -> std::io::Error {
    std::io::Error::from_raw_os_error(code as i32)
}

/// 返回 (父端, 子端)。子端可继承，父端不可继承。`child_reads` 为真表示 stdin。
fn make_pipe(child_reads: bool) -> std::io::Result<(OwnedHandle, OwnedHandle)> {
    let sa = SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: null_mut(),
        bInheritHandle: TRUE,
    };
    let (mut r, mut w): (HANDLE, HANDLE) = (null_mut(), null_mut());
    if unsafe { CreatePipe(&mut r, &mut w, &sa, 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let (r, w) = unsafe { (OwnedHandle::from_raw_handle(r), OwnedHandle::from_raw_handle(w)) };
    let (parent, child) = if child_reads { (w, r) } else { (r, w) };
    if unsafe { SetHandleInformation(parent.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok((parent, child))
}

/// 与 Rust std 相同的 MSVCRT 参数转义规则。
fn append_arg(cmd: &mut Vec<u16>, arg: &OsStr) {
    let s: Vec<u16> = arg.encode_wide().collect();
    let quote = s.is_empty() || s.iter().any(|&c| c == ' ' as u16 || c == '\t' as u16);
    if quote {
        cmd.push('"' as u16);
    }
    let mut bs = 0usize;
    for &x in &s {
        if x == '\\' as u16 {
            bs += 1;
        } else {
            if x == '"' as u16 {
                cmd.extend(std::iter::repeat_n('\\' as u16, bs + 1));
            }
            bs = 0;
        }
        cmd.push(x);
    }
    if quote {
        cmd.extend(std::iter::repeat_n('\\' as u16, bs));
        cmd.push('"' as u16);
    }
}

fn make_cmdline(args: &[&OsStr]) -> Vec<u16> {
    let mut c = Vec::new();
    for (i, a) in args.iter().enumerate() {
        if i > 0 {
            c.push(' ' as u16);
        }
        append_arg(&mut c, a);
    }
    c.push(0);
    c
}

/// 在 `job` 里原子地创建进程。`args[0]` 应是 `app` 本身。`env_block` 为 None 时继承当前环境。
pub fn spawn_in_job(
    app: &Path,
    args: &[&OsStr],
    cwd: &Path,
    env_block: Option<&[u16]>,
    job: &JobGuard,
) -> Result<Spawned, SpawnError> {
    let pipe_err = |io| SpawnError { step: SpawnStep::Pipe, io };
    let (in_parent, in_child) = make_pipe(true).map_err(pipe_err)?;
    let (out_parent, out_child) = make_pipe(false).map_err(pipe_err)?;
    let (err_parent, err_child) = make_pipe(false).map_err(pipe_err)?;

    let mut size = 0usize;
    unsafe { InitializeProcThreadAttributeList(null_mut(), 2, 0, &mut size) }; // 预期失败，只为取大小
    let mut attr_buf = vec![0usize; size.div_ceil(size_of::<usize>())]; // usize 缓冲保证对齐
    let list = attr_buf.as_mut_ptr() as LPPROC_THREAD_ATTRIBUTE_LIST;
    if unsafe { InitializeProcThreadAttributeList(list, 2, 0, &mut size) } == 0 {
        return Err(SpawnError { step: SpawnStep::ProcAttr, io: std::io::Error::last_os_error() });
    }
    // 两个数组要活到 CreateProcessW 返回之后：UpdateProcThreadAttribute 只保存指针
    let jobs: [HANDLE; 1] = [job.raw()];
    let handles: [HANDLE; 3] = [in_child.as_raw_handle(), out_child.as_raw_handle(), err_child.as_raw_handle()];
    let res = (|| unsafe {
        if UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
            jobs.as_ptr() as *const c_void,
            size_of_val(&jobs),
            null_mut(),
            null(),
        ) == 0
        {
            return Err(SpawnError { step: SpawnStep::ProcAttr, io: os_err(GetLastError()) });
        }
        if UpdateProcThreadAttribute(
            list,
            0,
            PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
            handles.as_ptr() as *const c_void,
            size_of_val(&handles),
            null_mut(),
            null(),
        ) == 0
        {
            return Err(SpawnError { step: SpawnStep::ProcAttr, io: os_err(GetLastError()) });
        }
        let mut si: STARTUPINFOEXW = zeroed();
        si.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        si.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        si.StartupInfo.hStdInput = handles[0];
        si.StartupInfo.hStdOutput = handles[1];
        si.StartupInfo.hStdError = handles[2];
        si.lpAttributeList = list;
        let app_w = wide(app.as_os_str());
        let mut cmd = make_cmdline(args);
        let cwd_w = wide(cwd.as_os_str());
        let mut pi: PROCESS_INFORMATION = zeroed();
        let ok = CreateProcessW(
            app_w.as_ptr(),
            cmd.as_mut_ptr(),
            null(),
            null(),
            TRUE, // HANDLE_LIST 生效的前提
            EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW | CREATE_UNICODE_ENVIRONMENT,
            env_block.map_or(null(), |b| b.as_ptr() as *const c_void),
            cwd_w.as_ptr(),
            &si as *const STARTUPINFOEXW as *const STARTUPINFOW,
            &mut pi,
        );
        if ok == 0 {
            return Err(SpawnError { step: SpawnStep::CreateProcess, io: os_err(GetLastError()) });
        }
        CloseHandle(pi.hThread);
        Ok(OwnedHandle::from_raw_handle(pi.hProcess))
    })();
    unsafe { DeleteProcThreadAttributeList(list) };
    drop(attr_buf);
    // 父进程里必须立即关闭子端，否则读端永远等不到 EOF
    drop((in_child, out_child, err_child));
    let process = res?;
    Ok(Spawned {
        process,
        stdin: File::from(in_parent),
        stdout: File::from(out_parent),
        stderr: File::from(err_parent),
    })
}

/// 默认注入的环境变量（spec 1.4），优先级高于继承值、低于单次覆写。
pub const DEFAULT_ENV: [(&str, &str); 4] =
    [("NO_COLOR", "1"), ("PAGER", "cat"), ("GIT_PAGER", "cat"), ("GIT_TERMINAL_PROMPT", "0")];

/// 监管进程从 Node 进程环境里移除的变量：预加载代码会在引导脚本之前运行。原值经负载交给 helper。
const NODE_OPTIONS: &str = "NODE_OPTIONS";

/// 环境变量键：按 Windows 规则不区分大小写比较（与 Rust std 相同，用 CompareStringOrdinal），排序也按它。
struct EnvKey(Vec<u16>);

impl Ord for EnvKey {
    fn cmp(&self, o: &Self) -> Ordering {
        let r =
            unsafe { CompareStringOrdinal(self.0.as_ptr(), self.0.len() as i32, o.0.as_ptr(), o.0.len() as i32, 1) };
        match r {
            CSTR_LESS_THAN => Ordering::Less,
            CSTR_EQUAL => Ordering::Equal,
            CSTR_GREATER_THAN => Ordering::Greater,
            // CompareStringOrdinal 失败（返回 0）时回退字典序，维持 Ord 严格弱序
            _ => self.0.cmp(&o.0),
        }
    }
}
impl PartialOrd for EnvKey {
    fn partial_cmp(&self, o: &Self) -> Option<Ordering> {
        Some(self.cmp(o))
    }
}
impl PartialEq for EnvKey {
    fn eq(&self, o: &Self) -> bool {
        self.cmp(o) == Ordering::Equal
    }
}
impl Eq for EnvKey {}

/// Node 进程的环境。
pub struct NodeEnv {
    /// CREATE_UNICODE_ENVIRONMENT 格式的环境块。
    pub block: Vec<u16>,
    /// 合并后 `NODE_OPTIONS` 的值（已从环境块里移除），交给 helper 还给它启动的命令。
    pub node_options: Option<String>,
}

/// 合并顺序：继承值 → 默认值 → 单次覆写（None 表示删除），键不区分大小写；最后移除 `NODE_OPTIONS`。
/// 后写入的键名大小写生效（插入前先移除同名键）。
pub fn node_env(overrides: &[(String, Option<String>)]) -> NodeEnv {
    let mut m: BTreeMap<EnvKey, (Vec<u16>, Vec<u16>)> = BTreeMap::new();
    let enc = |s: &OsStr| -> Vec<u16> { s.encode_wide().collect() };
    let set = |m: &mut BTreeMap<EnvKey, (Vec<u16>, Vec<u16>)>, k: Vec<u16>, v: Option<Vec<u16>>| {
        m.remove(&EnvKey(k.clone()));
        if let Some(v) = v {
            m.insert(EnvKey(k.clone()), (k, v));
        }
    };
    for (k, v) in std::env::vars_os() {
        set(&mut m, enc(&k), Some(enc(&v)));
    }
    for (k, v) in DEFAULT_ENV {
        set(&mut m, enc(OsStr::new(k)), Some(enc(OsStr::new(v))));
    }
    for (k, v) in overrides {
        set(&mut m, enc(OsStr::new(k)), v.as_deref().map(|v| enc(OsStr::new(v))));
    }
    let node_options = m
        .remove(&EnvKey(enc(OsStr::new(NODE_OPTIONS))))
        .map(|(_, v)| OsString::from_wide(&v).to_string_lossy().into_owned());
    let mut block = Vec::new();
    for (k, v) in m.values() {
        block.extend_from_slice(k);
        block.push('=' as u16);
        block.extend_from_slice(v);
        block.push(0);
    }
    if block.is_empty() {
        block.push(0);
    }
    block.push(0);
    NodeEnv { block, node_options }
}

/// 阻塞等待进程退出，返回退出码；等待或取退出码失败返回原始 OS 错误。
pub fn wait_exit(process: &OwnedHandle) -> std::io::Result<u32> {
    unsafe {
        if WaitForSingleObject(process.as_raw_handle(), INFINITE) != WAIT_OBJECT_0 {
            return Err(std::io::Error::last_os_error());
        }
        let mut code = 0u32;
        if GetExitCodeProcess(process.as_raw_handle(), &mut code) == 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(code)
        }
    }
}
