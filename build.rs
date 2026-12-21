//! 编译期构建版本标识生成脚本：
//! 1. 优先校验并采用编译期环境变量 `AGY_PTC_BUILD_ID`（受控 ASCII 字符集且 ≤ 64 字节）；
//! 2. 否则尽力而为调用禁用可选锁的 git 查询（仅检已跟踪文件）生成 `<Cargo版本>+<短hash>[-dirty]`，
//!    并监听 `HEAD`、当前引用、`packed-refs` 与 `index`（兼容普通仓库、worktree gitfile、detached HEAD）；
//! 3. 任何查询失败或无 git 环境静默降级为 `<Cargo版本>`，不破坏 `--locked` 或离线构建。

#[path = "src/stats/build_meta.rs"]
mod build_meta;

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-env-changed=AGY_PTC_BUILD_ID");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/stats/build_meta.rs");

    let pkg_version = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "0.0.0".to_string());

    if let Ok(explicit) = env::var("AGY_PTC_BUILD_ID")
        && build_meta::is_valid_build_id(&explicit)
    {
        println!("cargo:rustc-env=PTC_BUILD_ID={explicit}");
        return;
    }

    let manifest_dir = env::var_os("CARGO_MANIFEST_DIR").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    register_git_rerun_hints(&manifest_dir);

    let build_id = detect_git_build_id(&manifest_dir, &pkg_version).unwrap_or(pkg_version);
    println!("cargo:rustc-env=PTC_BUILD_ID={build_id}");
}

/// 向上查找 `.git`（目录或 worktree gitfile），解析实际 `git_dir` 与 `common_dir`，
/// 并对存在的 `HEAD`、当前分支引用、`packed-refs` 与 `index` 注册 Cargo 变更监听。
fn register_git_rerun_hints(manifest_dir: &Path) {
    let Some((git_dir, common_dir, dot_git_file)) = locate_git_dirs(manifest_dir) else {
        return;
    };

    let mut seen = HashSet::new();
    let mut watch = |p: &Path| {
        if p.exists() && seen.insert(p.to_path_buf()) {
            println!("cargo:rerun-if-changed={}", p.display());
        }
    };

    if let Some(gitfile) = dot_git_file {
        watch(&gitfile);
    }

    let commondir_file = git_dir.join("commondir");
    watch(&commondir_file);

    let head_path = git_dir.join("HEAD");
    watch(&head_path);
    if let Ok(head_text) = fs::read_to_string(&head_path)
        && let Some(first_line) = head_text.lines().next()
        && let Some(ref_raw) = first_line.trim().strip_prefix("ref:")
    {
        let ref_rel = ref_raw.trim();
        if !ref_rel.is_empty() {
            watch(&git_dir.join(ref_rel));
            watch(&common_dir.join(ref_rel));
        }
    }

    watch(&common_dir.join("packed-refs"));
    watch(&git_dir.join("packed-refs"));
    watch(&git_dir.join("index"));
}

/// 返回 `(git_dir, common_dir, optional_gitfile_path)`。
fn locate_git_dirs(start: &Path) -> Option<(PathBuf, PathBuf, Option<PathBuf>)> {
    let mut cur = Some(start);
    while let Some(dir) = cur {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            let common = resolve_common_dir(&dot_git);
            return Some((dot_git, common, None));
        }
        if dot_git.is_file() {
            let text = fs::read_to_string(&dot_git).ok()?;
            let first = text.lines().next()?.trim();
            let raw = first.strip_prefix("gitdir:")?.trim();
            if raw.is_empty() {
                return None;
            }
            let p = Path::new(raw);
            let git_dir = if p.is_absolute() { p.to_path_buf() } else { dir.join(p) };
            let common = resolve_common_dir(&git_dir);
            return Some((git_dir, common, Some(dot_git)));
        }
        cur = dir.parent();
    }
    None
}

fn resolve_common_dir(git_dir: &Path) -> PathBuf {
    let commondir_file = git_dir.join("commondir");
    if let Ok(text) = fs::read_to_string(&commondir_file)
        && let Some(first) = text.lines().next()
    {
        let raw = first.trim();
        if !raw.is_empty() {
            let p = Path::new(raw);
            return if p.is_absolute() { p.to_path_buf() } else { git_dir.join(p) };
        }
    }
    git_dir.to_path_buf()
}

fn detect_git_build_id(manifest_dir: &Path, pkg_version: &str) -> Option<String> {
    let rev = Command::new("git")
        .args(["--no-optional-locks", "rev-parse", "--short", "HEAD"])
        .current_dir(manifest_dir)
        .output()
        .ok()?;
    if !rev.status.success() {
        return None;
    }
    let short_hash = String::from_utf8(rev.stdout).ok()?;
    let short_hash = short_hash.trim();
    if short_hash.is_empty() {
        return None;
    }

    let status = Command::new("git")
        .args(["--no-optional-locks", "status", "--porcelain", "-uno"])
        .current_dir(manifest_dir)
        .output()
        .ok()?;
    if !status.status.success() {
        return None;
    }
    let dirty = !status.stdout.iter().all(|b| b.is_ascii_whitespace());

    build_meta::format_git_build_id(pkg_version, short_hash, dirty)
}
