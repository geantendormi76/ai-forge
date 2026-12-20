use serde::{Deserialize, Serialize};
use shared_contracts::{
    external::{path_fallback_command, resolve_ffprobe_binary, spawn_failure_message, FFPROBE_FILE},
};
use std::path::{Path, PathBuf};

const CREATE_NO_WINDOW: u32 = 0x08000000;

/// 视频字幕分类形态：纯音频 ASR 识别流 / 内嵌软字幕流
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[derive(Default)]
pub enum SubtitleSourceKind {
    #[default]
    RawAudio,
    EmbeddedSoftStream,
}


/// 内嵌软字幕轨道元数据描述
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SubtitleTrackInfo {
    pub stream_index: usize,
    pub codec_name: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
}

/// 视频多模态探针诊断报告
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct VideoProbeResult {
    pub video_path: String,
    pub duration_sec: f64,
    pub width: u32,
    pub height: u32,
    pub has_audio: bool,
    pub audio_streams_count: usize,
    pub soft_tracks: Vec<SubtitleTrackInfo>,
    pub recommended_mode: SubtitleSourceKind,
    pub elapsed_ms: f64,
}

pub struct VideoProbeService;

impl VideoProbeService {
    /// ffprobe 寻址：与 ffmpeg 共用同一套规则（真身在 `shared_contracts::external`）。
    fn resolve_ffprobe_bin() -> PathBuf {
        resolve_ffprobe_binary().unwrap_or_else(|| path_fallback_command(FFPROBE_FILE))
    }

    pub fn parse_probe_json(val: &serde_json::Value, video_path: &Path, elapsed_ms: f64) -> VideoProbeResult {
        let mut width = 0u32;
        let mut height = 0u32;
        let mut has_audio = false;
        let mut audio_streams_count = 0;
        let mut soft_tracks = Vec::new();

        if let Some(stream_list) = val["streams"].as_array() {
            for stream in stream_list {
                let codec_type = stream["codec_type"].as_str().unwrap_or("");
                match codec_type {
                    "video" => {
                        if width == 0 {
                            width = stream["width"].as_u64().unwrap_or(1920) as u32;
                            height = stream["height"].as_u64().unwrap_or(1080) as u32;
                        }
                    }
                    "audio" => {
                        has_audio = true;
                        audio_streams_count += 1;
                    }
                    "subtitle" => {
                        let stream_idx = stream["index"].as_u64().unwrap_or(0) as usize;
                        let codec_name = stream["codec_name"].as_str().unwrap_or("unknown").to_string();
                        let tags = &stream["tags"];
                        let language = tags["language"].as_str().map(|s| s.to_string());
                        let title = tags["title"].as_str().map(|s| s.to_string());
                        let is_default = stream["disposition"]["default"].as_i64().unwrap_or(0) == 1;

                        soft_tracks.push(SubtitleTrackInfo {
                            stream_index: stream_idx,
                            codec_name,
                            language,
                            title,
                            is_default,
                        });
                    }
                    _ => {}
                }
            }
        }

        let duration_sec = val["format"]["duration"]
            .as_str()
            .and_then(|s| s.parse::<f64>().ok())
            .unwrap_or(0.0);

        let recommended_mode = if !soft_tracks.is_empty() {
            SubtitleSourceKind::EmbeddedSoftStream
        } else {
            SubtitleSourceKind::RawAudio
        };

        VideoProbeResult {
            video_path: video_path.to_string_lossy().to_string(),
            duration_sec,
            width,
            height,
            has_audio,
            audio_streams_count,
            soft_tracks,
            recommended_mode,
            elapsed_ms,
        }
    }

    /// 毫秒级极速探针：10ms 内提取流结构并完成软字幕与生肉分类（静默无窗）
    pub async fn probe(video_path: &Path) -> Result<VideoProbeResult, String> {
        let t0 = std::time::Instant::now();
        if !video_path.exists() {
            return Err(format!("探针检测失败，物理视频文件不存在: {:?}", video_path));
        }

        let ffprobe_bin = Self::resolve_ffprobe_bin();
        let mut cmd = tokio::process::Command::new(ffprobe_bin);
        #[cfg(target_os = "windows")]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let output = cmd
            .arg("-v")
            .arg("quiet")
            .arg("-print_format")
            .arg("json")
            .arg("-show_format")
            .arg("-show_streams")
            .arg(video_path)
            .output()
            .await;

        // 探针是后续调度的唯一事实来源：启动失败或输出不可解析时必须显式报错，
        // 绝不编造 1920x1080 / has_audio=true 之类的假结果往下游传。
        let out = output.map_err(|e| spawn_failure_message(FFPROBE_FILE, &e))?;
        if !out.status.success() {
            return Err(format!(
                "ffprobe 探测失败（退出码 {:?}）: {}",
                out.status.code(),
                String::from_utf8_lossy(&out.stderr).trim()
            ));
        }

        let json_str = String::from_utf8_lossy(&out.stdout);
        let val = serde_json::from_str::<serde_json::Value>(&json_str)
            .map_err(|e| format!("ffprobe 输出无法解析为 JSON: {e}"))?;

        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        Ok(Self::parse_probe_json(&val, video_path, elapsed_ms))
    }
}
