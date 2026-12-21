//! 编译期构建版本标识的受控格式校验与组装（同时被 `build.rs` 与 `stats` 复用，纯 `std` 无外部依赖）。

/// 构建版本标识最大 UTF-8/ASCII 字节长度。
pub const MAX_BUILD_ID_BYTES: usize = 64;

/// 校验构建版本标识：非空、长度 ≤ 64 字节，且仅含 ASCII 字母、数字、`.`、`+`、`-`、`_`。
pub fn is_valid_build_id(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= MAX_BUILD_ID_BYTES
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'+' | b'-' | b'_'))
}

/// 将 Cargo 版本号、git 短 hash 与脏状态拼装为 `<pkg_version>+<short_hash>[-dirty]`。
/// 若短 hash 为空、含非法字符或拼装结果不满足受控格式/64 字节上限，返回 `None` 以便调用方降级。
pub fn format_git_build_id(pkg_version: &str, short_hash: &str, dirty: bool) -> Option<String> {
    if short_hash.is_empty() {
        return None;
    }
    let candidate =
        if dirty { format!("{pkg_version}+{short_hash}-dirty") } else { format!("{pkg_version}+{short_hash}") };
    is_valid_build_id(&candidate).then_some(candidate)
}
