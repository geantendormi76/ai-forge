use shared_contracts::{
    external::{path_fallback_command, resolve_ffmpeg_binary, spawn_failure_message, FFMPEG_FILE},
    expected_placement_hint,
};
use std::path::{Path, PathBuf};
use std::process::Command;

/// FFmpeg 物理路径寻址（全仓唯一规则，真身在 `shared_contracts::external`）。
///
/// 优先级：环境变量 `FFMPEG_PATH` → 便携 `./Data/bin` → exe 目录 `{,bin/,resources/}`
/// → `%LOCALAPPDATA%\紫电AI\Data\bin`；全部未命中时落回系统 `PATH` 中的裸 `ffmpeg.exe`，
/// 由 [`execute_ffmpeg_command`] 在启动失败时给出带预期放置路径的可读报错。
pub fn resolve_ffmpeg_path() -> PathBuf {
    resolve_ffmpeg_binary().unwrap_or_else(|| path_fallback_command(FFMPEG_FILE))
}

/// 仅在需要向用户解释「该把 ffmpeg.exe 放哪」时使用（诊断面板/错误提示）。
pub fn ffmpeg_placement_hint() -> String {
    expected_placement_hint(FFMPEG_FILE)
}

pub fn is_heic_buffer(header_12b: &[u8]) -> bool {
    if header_12b.len() < 12 {
        return false;
    }
    let box_type = &header_12b[4..8];
    if box_type != b"ftyp" {
        return false;
    }
    let brand = &header_12b[8..12];
    matches!(
        brand,
        b"heic" | b"heif" | b"mif1" | b"heix" | b"heim" | b"HEIC" | b"HEIF"
    )
}

pub fn build_image_to_video_args<'a>(
    input_path: &'a str,
    output_path: &'a str,
    is_gif: bool,
    target_format: &'a str,
) -> Vec<&'a str> {
    let mut args = vec!["-hide_banner", "-y"];
    if is_gif {
        args.extend_from_slice(&["-i", input_path]);
    } else {
        args.extend_from_slice(&["-loop", "1", "-i", input_path, "-t", "3"]);
    }

    args.extend_from_slice(&["-vf", "scale=trunc(iw/2)*2:trunc(ih/2)*2", "-an"]);

    if target_format == "mp4" {
        args.extend_from_slice(&[
            "-codec:v", "libx264", "-preset", "medium", "-crf", "23",
            "-pix_fmt", "yuv420p", "-movflags", "+faststart",
        ]);
    } else {
        args.extend_from_slice(&[
            "-codec:v", "libvpx-vp9", "-crf", "30", "-b:v", "0",
            "-pix_fmt", "yuv420p",
        ]);
    }

    args.push(output_path);
    args
}

pub fn execute_ffmpeg_command(ffmpeg_bin: &Path, args: &[&str]) -> Result<(), String> {
    let mut cmd = Command::new(ffmpeg_bin);
    cmd.args(args);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }

    let output = cmd.output().map_err(|e| spawn_failure_message(FFMPEG_FILE, &e))?;
    if !output.status.success() {
        let err_msg = String::from_utf8_lossy(&output.stderr);
        return Err(format!("FFmpeg 执行失败: {}", err_msg));
    }

    Ok(())
}

/// 🌟 2026 SOTA 内存管道：通过 FFmpeg stdout pipe 将任意图像转为 JPEG 字节流
pub fn convert_image_to_jpeg_bytes(ffmpeg_bin: &Path, input_path: &Path) -> Result<Vec<u8>, String> {
    let mut cmd = Command::new(ffmpeg_bin);
    let in_str = input_path.to_str().ok_or("输入文件路径包含非法字符")?;
    cmd.args([
        "-y",
        "-hide_banner",
        "-i",
        in_str,
        "-f",
        "image2",
        "-c:v",
        "mjpeg",
        "pipe:1",
    ]);

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }

    let output = cmd.output().map_err(|e| spawn_failure_message(FFMPEG_FILE, &e))?;
    if !output.status.success() || output.stdout.is_empty() {
        let err_msg = String::from_utf8_lossy(&output.stderr);
        return Err(format!("图像转码失败: {}", err_msg));
    }

    Ok(output.stdout)
}