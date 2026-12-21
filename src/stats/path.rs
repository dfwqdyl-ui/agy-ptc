//! 本机路径安全校验、不跟随重解析点打开句柄与跨进程排他文件锁（Windows）。

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path, PathBuf, Prefix};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND, GetLastError, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    BY_HANDLE_FILE_INFORMATION, CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL,
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
    FILE_GENERIC_WRITE, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TYPE_DISK,
    GetDriveTypeW, GetFileAttributesW, GetFileInformationByHandle, GetFileType, INVALID_FILE_ATTRIBUTES,
    LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, OPEN_ALWAYS, OPEN_EXISTING, UnlockFileEx,
};
use windows_sys::Win32::System::IO::OVERLAPPED;

use crate::config::{ResolvedStatsDir, StatsDirOrigin};

const DRIVE_UNKNOWN: u32 = 0;
const DRIVE_NO_ROOT_DIR: u32 = 1;
const DRIVE_REMOTE: u32 = 4;

/// CLI 读取阶段对统计目录的校验结果。
#[derive(Debug)]
pub enum DirReadState {
    /// 目录本身不存在（且所有已存在祖先均安全合法），视为 0 条记录。
    Missing,
    /// 目录存在且通过全部本机卷与重解析点安全校验。
    Ready(PathBuf),
    /// 路径不安全（UNC、远程盘、重解析点、普通文件）或无法访问。
    UnsafeOrUnreadable(String),
}

fn wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn matches_unc_namespace(lower: &str, prefix: &str) -> bool {
    lower.strip_prefix(prefix).is_some_and(|rest| rest.is_empty() || rest.starts_with('\\') || rest.starts_with('/'))
}

pub(super) fn looks_like_unc(raw: &Path) -> bool {
    let s = raw.to_string_lossy();
    let lower = s.to_ascii_lowercase();
    if matches_unc_namespace(&lower, r"\\?\unc")
        || matches_unc_namespace(&lower, r"\\.\unc")
        || matches_unc_namespace(&lower, r"\??\unc")
    {
        return true;
    }
    // 放行 \\?\ 与 \\.\ 扩展/设备前缀（如 \\?\C:\...），由后续 Prefix 校验仅允许本机盘符卷
    if s.starts_with(r"\\?\") || s.starts_with(r"\\.\") {
        return false;
    }
    s.starts_with(r"\\") || s.starts_with("//")
}

/// 解析为规范绝对路径（不跟随符号链接/重解析点），并校验位于本机非远程盘符卷上。
fn resolve_local_drive_path(raw: &Path) -> io::Result<(PathBuf, u8)> {
    if looks_like_unc(raw) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "拒绝 UNC 网络路径"));
    }
    let abs = std::path::absolute(raw)?;
    let drive = match abs.components().next() {
        Some(Component::Prefix(p)) => match p.kind() {
            Prefix::Disk(d) | Prefix::VerbatimDisk(d) => d.to_ascii_uppercase(),
            _ => {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "统计目录必须位于本机盘符卷上"));
            }
        },
        _ => {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "统计目录缺少有效本机盘符"));
        }
    };
    let root = format!("{}:\\", drive as char);
    let drive_type = unsafe { GetDriveTypeW(wide_null(OsStr::new(&root)).as_ptr()) };
    if matches!(drive_type, DRIVE_REMOTE | DRIVE_UNKNOWN | DRIVE_NO_ROOT_DIR) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("拒绝非本机或远程网络卷：{root}（drive_type={drive_type}）"),
        ));
    }
    Ok((abs, drive))
}

fn path_attributes(path: &Path) -> io::Result<Option<u32>> {
    let attrs = unsafe { GetFileAttributesW(wide_null(path.as_os_str()).as_ptr()) };
    if attrs == INVALID_FILE_ATTRIBUTES {
        let err = unsafe { GetLastError() };
        if err == ERROR_FILE_NOT_FOUND || err == ERROR_PATH_NOT_FOUND {
            return Ok(None);
        }
        return Err(io::Error::from_raw_os_error(err as i32));
    }
    Ok(Some(attrs))
}

/// 不跟随重解析点打开目录句柄并二次核验其为普通目录且非重解析点。
fn verify_dir_handle_safe(path: &Path) -> io::Result<()> {
    let w = wide_null(path.as_os_str());
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(h, &mut info) };
    let err = io::Error::last_os_error();
    unsafe { CloseHandle(h) };
    if ok == 0 {
        return Err(err);
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "拒绝重解析点目录"));
    }
    if (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) == 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "统计路径目标不是目录"));
    }
    Ok(())
}

/// 计算逐级需要校验的目录路径列表：
/// - 默认目录：视 `%LOCALAPPDATA%` 为受信任前缀，校验其下的 `agy-ptc` 与 `stats`；
/// - 自定义目录：从卷根起逐级校验所有路径组件直到目标目录自身。
fn dir_check_chain(resolved: &ResolvedStatsDir) -> io::Result<(PathBuf, Vec<PathBuf>)> {
    match &resolved.origin {
        StatsDirOrigin::Default { trusted_prefix } => {
            let (base, _) = resolve_local_drive_path(trusted_prefix)?;
            let parent = base.join("agy-ptc");
            let leaf = parent.join("stats");
            Ok((leaf.clone(), vec![parent, leaf]))
        }
        StatsDirOrigin::Custom => {
            let (abs, _) = resolve_local_drive_path(&resolved.path)?;
            let mut cur = PathBuf::new();
            let mut chain = Vec::new();
            for comp in abs.components() {
                match comp {
                    Component::Prefix(p) => cur.push(p.as_os_str()),
                    Component::RootDir => cur.push(comp.as_os_str()),
                    Component::Normal(seg) => {
                        cur.push(seg);
                        chain.push(cur.clone());
                    }
                    Component::CurDir | Component::ParentDir => {}
                }
            }
            if chain.is_empty() {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "统计目录不能直接是卷根目录"));
            }
            Ok((abs, chain))
        }
    }
}

/// 写入/清理前校验本机卷与逐级非重解析点，并安全创建所需目录层级。
pub fn ensure_safe_stats_dir(resolved: &ResolvedStatsDir) -> io::Result<PathBuf> {
    let (target, chain) = dir_check_chain(resolved)?;
    for step in &chain {
        match path_attributes(step)? {
            Some(attrs) => {
                if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("路径包含重解析点：{}", step.display()),
                    ));
                }
                if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::PermissionDenied,
                        format!("路径组件不是目录：{}", step.display()),
                    ));
                }
                verify_dir_handle_safe(step)?;
            }
            None => {
                match fs::create_dir(step) {
                    Ok(()) => {}
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(e) => return Err(e),
                }
                verify_dir_handle_safe(step)?;
            }
        }
    }
    Ok(target)
}

/// CLI 读取前校验目录安全性：
/// - 任何已存在祖先若为重解析点/非目录，或卷为 UNC/远程盘 → `UnsafeOrUnreadable`（退出码 1）；
/// - 全部已存在祖先合法但目标目录不存在 → `Missing`（退出码 0）；
/// - 目标目录存在且句柄二次核验安全 → `Ready`。
pub fn validate_stats_dir_for_read(resolved: &ResolvedStatsDir) -> DirReadState {
    let (target, chain) = match dir_check_chain(resolved) {
        Ok(v) => v,
        Err(e) => return DirReadState::UnsafeOrUnreadable(e.to_string()),
    };
    for step in &chain {
        match path_attributes(step) {
            Ok(Some(attrs)) => {
                if (attrs & FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
                    return DirReadState::UnsafeOrUnreadable(format!("路径包含重解析点：{}", step.display()));
                }
                if (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0 {
                    return DirReadState::UnsafeOrUnreadable(format!("路径不是目录：{}", step.display()));
                }
                if let Err(e) = verify_dir_handle_safe(step) {
                    return DirReadState::UnsafeOrUnreadable(format!("无法验证目录 {}：{e}", step.display()));
                }
            }
            Ok(None) => return DirReadState::Missing,
            Err(e) => {
                return DirReadState::UnsafeOrUnreadable(format!("无法访问目录 {}：{e}", step.display()));
            }
        }
    }
    DirReadState::Ready(target)
}

/// 以 `FILE_FLAG_OPEN_REPARSE_POINT` 不跟随重解析点打开普通磁盘文件，并在句柄上二次核验。
fn open_file_safe(path: &Path, access: u32, creation: u32) -> io::Result<File> {
    let w = wide_null(path.as_os_str());
    let h = unsafe {
        CreateFileW(
            w.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            creation,
            FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let ftype = unsafe { GetFileType(h) };
    let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
    let ok = unsafe { GetFileInformationByHandle(h, &mut info) };
    if ok == 0 {
        let err = io::Error::last_os_error();
        unsafe { CloseHandle(h) };
        return Err(err);
    }
    let bad = ftype != FILE_TYPE_DISK
        || (info.dwFileAttributes & FILE_ATTRIBUTE_REPARSE_POINT) != 0
        || (info.dwFileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
    if bad {
        unsafe { CloseHandle(h) };
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("拒绝非普通本机文件或重解析点：{}", path.display()),
        ));
    }
    Ok(unsafe { File::from_raw_handle(h as _) })
}

/// 安全打开（或创建）独立锁文件 `.write.lock`（读写模式，不跟随重解析点）。
pub fn open_lock_file_safe(path: &Path) -> io::Result<File> {
    open_file_safe(path, FILE_GENERIC_READ | FILE_GENERIC_WRITE, OPEN_ALWAYS)
}

/// 安全打开（或创建）月度日志文件 `calls-YYYY-MM.jsonl`（读写模式，不跟随重解析点）。
pub fn open_data_file_safe_rw(path: &Path) -> io::Result<File> {
    open_file_safe(path, FILE_GENERIC_READ | FILE_GENERIC_WRITE, OPEN_ALWAYS)
}

/// 安全只读打开已存在的月度日志文件（不跟随重解析点 + 句柄二次核验）。
pub fn open_file_safe_read(path: &Path) -> io::Result<File> {
    open_file_safe(path, FILE_GENERIC_READ, OPEN_EXISTING)
}

/// 在不跟随重解析点的前提下验证目标为普通本机文件后再删除；若是重解析点或目录则拒绝并返回错误。
pub fn remove_data_file_safe(path: &Path) -> io::Result<()> {
    let file = open_file_safe_read(path)?;
    drop(file);
    fs::remove_file(path)
}

/// 非阻塞尝试获取整个锁文件的跨进程排他锁。
pub fn lock_file_exclusive_try(file: &File) -> bool {
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        LockFileEx(
            file.as_raw_handle() as _,
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            u32::MAX,
            u32::MAX,
            &mut ov,
        )
    };
    ok != 0
}

/// 释放排他锁。
pub fn unlock_file(file: &File) {
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    unsafe {
        UnlockFileEx(file.as_raw_handle() as _, 0, u32::MAX, u32::MAX, &mut ov);
    }
}
