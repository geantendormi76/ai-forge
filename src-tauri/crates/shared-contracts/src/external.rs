//! 外部二进制与动态库的统一寻址（`ffmpeg` / `ffprobe` / `pdfium`）。
//!
//! 为什么放在 `shared-contracts`：ASR 音频解码、视频字幕压轨、PDF 渲染三条链路都要
//! 找同一批外部程序，此前三份实现各写各的开发机绝对路径，换机器必崩。这里收成一份。
//!
//! 探测顺序（高 → 低）：
//! 1. 专用环境变量（`FFMPEG_PATH` / `FFPROBE_PATH` / `PDFIUM_PATH`）；
//! 2. 便携模式 `./Data/bin/<file>`；
//! 3. 可执行文件目录及其 `bin/`、`resources/` 子目录；
//! 4. `%LOCALAPPDATA%\紫电AI\Data\bin\<file>`。
//!
//! 全部未命中时返回 `None`，由调用方决定「落回系统 `PATH`」还是「报可读错误」。

use core_security::PortableEngine;
use std::path::{Path, PathBuf};

pub const FFMPEG_ENV: &str = "FFMPEG_PATH";
pub const FFPROBE_ENV: &str = "FFPROBE_PATH";
pub const PDFIUM_ENV: &str = "PDFIUM_PATH";
pub const TRANSLATE_WORKER_ENV: &str = "AI_FORGE_TRANSLATE_WORKER_PATH";

/// 本客户端只发行 Windows 构建（Tauri Windows 目标），故沿用 `.exe` / `.dll` 文件名。
pub const FFMPEG_FILE: &str = "ffmpeg.exe";
pub const FFPROBE_FILE: &str = "ffprobe.exe";
pub const PDFIUM_FILE: &str = "pdfium.dll";
/// 进程隔离的 Hy-MT2 翻译 Worker（消除 llama-cpp 链接期符号冲突）。
pub const TRANSLATE_WORKER_FILE: &str = "ai-forge-translate-worker.exe";

/// 按固定顺序列出 [`resolve_external_binary`] 会探测的全部候选路径（含探测条件）。
///
/// 独立出来是为了让报错文案与单测都能断言「探测了哪些位置」，而不必真的去碰磁盘。
pub fn external_binary_candidates(env_key: &str, file_name: &str) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::with_capacity(8);

    if let Ok(raw) = std::env::var(env_key) {
        if !raw.trim().is_empty() {
            candidates.push(PathBuf::from(raw.trim()));
        }
    }

    if let Some(portable_bin) = PortableEngine::resolve_data_path("bin") {
        candidates.push(portable_bin.join(file_name));
    }

    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            candidates.push(exe_dir.join(file_name));
            candidates.push(exe_dir.join("bin").join(file_name));
            candidates.push(exe_dir.join("resources").join(file_name));
        }
    }

    if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
        candidates.push(
            PathBuf::from(local_appdata)
                .join("紫电AI")
                .join("Data")
                .join("bin")
                .join(file_name),
        );
    }

    candidates
}

/// 探测磁盘上真实存在的外部程序/动态库；一个都没有时返回 `None`。
pub fn resolve_external_binary(env_key: &str, file_name: &str) -> Option<PathBuf> {
    external_binary_candidates(env_key, file_name)
        .into_iter()
        .find(|candidate| candidate.is_file())
}

pub fn resolve_ffmpeg_binary() -> Option<PathBuf> {
    resolve_external_binary(FFMPEG_ENV, FFMPEG_FILE)
}

pub fn resolve_ffprobe_binary() -> Option<PathBuf> {
    resolve_external_binary(FFPROBE_ENV, FFPROBE_FILE)
}

pub fn resolve_pdfium_dll() -> Option<PathBuf> {
    resolve_external_binary(PDFIUM_ENV, PDFIUM_FILE)
}

/// 翻译 Worker 寻址：候选链已覆盖 `exe_dir/`、`exe_dir/bin/`、便携 `Data/bin/` 与 LOCALAPPDATA。
pub fn resolve_translate_worker_binary() -> Option<PathBuf> {
    resolve_external_binary(TRANSLATE_WORKER_ENV, TRANSLATE_WORKER_FILE)
}

/// 给用户看的「该把文件放到哪」提示（不含任何开发机私有路径）。
pub fn expected_placement_hint(file_name: &str) -> String {
    let mut lines = Vec::new();
    if let Some(portable_bin) = PortableEngine::resolve_data_path("bin") {
        lines.push(portable_bin.join(file_name).to_string_lossy().into_owned());
    }
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            lines.push(exe_dir.join(file_name).to_string_lossy().into_owned());
        }
    }
    if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
        lines.push(
            PathBuf::from(local_appdata)
                .join("紫电AI")
                .join("Data")
                .join("bin")
                .join(file_name)
                .to_string_lossy()
                .into_owned(),
        );
    }

    if lines.is_empty() {
        format!("未找到 {file_name}，且无法推断预期放置目录")
    } else {
        format!(
            "未找到 {file_name}，预期放置路径（任选其一）:\n  - {}",
            lines.join("\n  - ")
        )
    }
}

/// 子进程启动失败时的人话报错：`NotFound` 给出预期放置路径与环境变量指引，
/// 其它失败原样透出（不吞掉真实原因）。
pub fn spawn_failure_message(file_name: &str, err: &std::io::Error) -> String {
    if err.kind() != std::io::ErrorKind::NotFound {
        return format!("无法启动 {file_name}: {err}");
    }

    let hint = expected_placement_hint(file_name);
    match env_key_for(file_name) {
        Some(env_key) => format!(
            "无法启动 {file_name}: 文件未找到。{hint}\n也可设置环境变量 {env_key} 指向其绝对路径，或将其加入系统 PATH。"
        ),
        None => format!("无法启动 {file_name}: 文件未找到。{hint}"),
    }
}

fn env_key_for(file_name: &str) -> Option<&'static str> {
    match file_name {
        FFMPEG_FILE => Some(FFMPEG_ENV),
        FFPROBE_FILE => Some(FFPROBE_ENV),
        PDFIUM_FILE => Some(PDFIUM_ENV),
        TRANSLATE_WORKER_FILE => Some(TRANSLATE_WORKER_ENV),
        _ => None,
    }
}

/// 供调用方在拿到 `None` 时落回系统 `PATH` 的裸命令名（去掉 `.exe` 亦可被 Windows 解析）。
pub fn path_fallback_command(file_name: &str) -> PathBuf {
    Path::new(file_name).to_path_buf()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_override_wins_when_file_exists() {
        // 用唯一 env key，避免与并行单测互相污染全局环境变量
        let env_key = "AI_FORGE_TEST_EXTERNAL_BIN_WO3";
        let tmp = std::env::temp_dir().join("ai-forge-external-test-wo3.exe");
        std::fs::write(&tmp, b"not really a binary").unwrap();

        std::env::set_var(env_key, &tmp);
        let resolved = resolve_external_binary(env_key, "ai-forge-external-test-wo3.exe");
        std::env::remove_var(env_key);

        assert_eq!(resolved, Some(tmp.clone()));
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn env_override_pointing_nowhere_is_skipped() {
        let env_key = "AI_FORGE_TEST_EXTERNAL_BIN_MISSING";
        std::env::set_var(env_key, "Z:\\no-such-dir-7c1e\\ffmpeg.exe");

        let candidates = external_binary_candidates(env_key, "ffmpeg.exe");
        // 首个候选是被显式配置的坏路径，但绝不因为它存在与否而中断后续探测
        assert_eq!(candidates[0], PathBuf::from("Z:\\no-such-dir-7c1e\\ffmpeg.exe"));
        assert!(candidates.len() >= 2, "必须继续探测便携/exe/LOCALAPPDATA 位置");

        std::env::remove_var(env_key);
    }

    #[test]
    fn standard_binaries_probe_the_documented_chain() {
        for (file, env_key) in [
            (FFMPEG_FILE, FFMPEG_ENV),
            (FFPROBE_FILE, FFPROBE_ENV),
            (PDFIUM_FILE, PDFIUM_ENV),
        ] {
            let candidates = external_binary_candidates(env_key, file);
            // 关键回归：旧 ffprobe 寻址会把 ffmpeg.exe 当兜底，导致探针拿到错的程序
            assert!(
                candidates.iter().all(|p| p.ends_with(file)),
                "候选路径必须只针对 {file}"
            );
            assert!(
                candidates.windows(2).all(|w| w[0] != w[1]),
                "候选路径不得重复（重复探测只会拖慢启动）"
            );
        }
    }

    #[test]
    fn missing_binary_message_names_the_file_and_the_hint() {
        let err = std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "program not found: ffmpeg.exe",
        );
        let msg = spawn_failure_message(FFMPEG_FILE, &err);
        assert!(msg.contains(FFMPEG_FILE));
        assert!(msg.contains(FFMPEG_ENV));
        assert!(msg.contains("预期放置路径") || msg.contains("无法推断预期放置目录"));
    }
}