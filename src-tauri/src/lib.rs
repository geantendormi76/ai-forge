pub mod logging;

use core_models_download::{
    get_cuda_pack_item, DependencyItem, DependencyProgressPayload, ModelManager,
};
use core_security::{gatekeeper::Gatekeeper, PortableEngine};
use format_converter::{service::FormatConvertService, FormatConvertResult, FormatConvertTask};
use pdf_parse::service::{PdfParseResult, PdfParseService};
use shared_contracts::VramTokenGuard;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::{Emitter, State};
use tauri_plugin_log::{Builder as LogBuilder, RotationStrategy, Target, TargetKind};
use tauri_plugin_updater::UpdaterExt;
use upscale_48k::{Upscale48kTool, UpscaleResult, UpscaleTask};
use video_subtitle::{
    VideoProbeResult, VideoProbeService, VideoSubtitleOptions, VideoSubtitleResult,
    VideoSubtitleTool,
};
use translation::{
    ImageTranslationResult, ImageTranslationTask, TranslationResult, TranslationTask,
    TranslationTool,
};

pub struct AppState {
    pub vram_guard: Arc<VramTokenGuard>,
    pub output_dir: PathBuf,
    pub cancel_token: Arc<AtomicBool>,
}

fn clean_path_str(p: &Path) -> String {
    p.to_string_lossy()
        .trim_start_matches(r"\\?\")
        .to_string()
}

pub fn resolve_log_dir_path() -> PathBuf {
    if let Some(portable_logs) = PortableEngine::resolve_data_path("logs") {
        let _ = std::fs::create_dir_all(&portable_logs);
        return portable_logs;
    }
    if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
        let log_dir = PathBuf::from(&local_appdata)
            .join("紫电AI")
            .join("Data")
            .join("logs");
        let _ = std::fs::create_dir_all(&log_dir);
        return log_dir;
    }
    let fallback = PathBuf::from("logs");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

#[tauri::command]
fn is_portable() -> bool {
    PortableEngine::is_portable()
}

/// 探测应用自带的 `onnxruntime.dll`（不写死任何开发机绝对路径）。
///
/// 优先级：
/// 1. 环境变量 `ORT_DYLIB_PATH`；
/// 2. 便携模式 `./Data/bin/onnxruntime.dll`（用户显式放置，最高文件级优先）；
/// 3. 用户数据目录 `%LOCALAPPDATA%\紫电AI\Data\bin\onnxruntime.dll`（热更新下发的
///    GPU 加速包落在此处时，必须能覆盖安装包内置的 CPU 版）；
/// 4. 安装包同级 `exe_dir/{,bin/,resources/}onnxruntime.dll`。
///
/// 全部未命中时返回 `None`，交给 `app_ort::init_runtime(None)` 做祖先回溯兜底。
pub fn resolve_app_ort_dylib() -> Option<PathBuf> {
    if let Ok(raw) = std::env::var("ORT_DYLIB_PATH") {
        if !raw.is_empty() {
            let candidate = PathBuf::from(raw);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    if let Some(portable) = PortableEngine::resolve_data_path("bin/onnxruntime.dll") {
        if portable.is_file() {
            return Some(portable);
        }
    }

    if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
        let candidate = PathBuf::from(&local_appdata)
            .join("紫电AI")
            .join("Data")
            .join("bin")
            .join("onnxruntime.dll");
        if candidate.is_file() {
            return Some(candidate);
        }
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(exe_dir) = exe.parent() {
            for candidate in [
                exe_dir.join("onnxruntime.dll"),
                exe_dir.join("bin").join("onnxruntime.dll"),
                exe_dir.join("resources").join("onnxruntime.dll"),
            ] {
                if candidate.is_file() {
                    return Some(candidate);
                }
            }
        }
    }

    None
}

/// 初始化进程级 ORT 运行时。**不 panic 阻断主窗口**：
/// 缺库 / 无模型时仍要让 UI 诊断面板能打开并提示用户。
fn init_onnx_runtime() {
    let explicit = resolve_app_ort_dylib();
    match app_ort::init_runtime(explicit.as_deref()) {
        Ok(handle) => {
            let info = handle.info();
            tracing::info!(
                dylib = ?info.dylib_path.as_deref().map(|p| p.display().to_string()),
                cuda_dir = ?info.cuda_dll_dir.as_deref().map(|p| p.display().to_string()),
                "ONNX Runtime 运行时就绪"
            );
        }
        Err(err) => {
            tracing::warn!(
                error = %err,
                "ONNX Runtime 初始化失败（主窗口仍启动，推理能力将在诊断面板里暴露）"
            );
        }
    }
}

#[tauri::command]
fn get_log_dir_path() -> Result<String, String> {
    Ok(clean_path_str(&resolve_log_dir_path()))
}

#[tauri::command]
async fn open_log_dir(app: tauri::AppHandle) -> Result<bool, String> {
    use tauri_plugin_opener::OpenerExt;
    let log_dir = resolve_log_dir_path();
    let dir_str = clean_path_str(&log_dir);
    app.opener()
        .open_path(dir_str, None::<&str>)
        .map_err(|e| format!("打开日志文件夹失败: {e}"))?;
    Ok(true)
}

#[tauri::command]
fn get_diagnostic_report() -> Result<String, String> {
    let mut lines = Vec::new();
    lines.push("==================================================".to_string());
    lines.push("⚡ 紫电 AI 客户端白盒诊断与运行黑匣子报告".to_string());
    lines.push("==================================================".to_string());
    lines.push(format!("• 操作系统: {} ({})", std::env::consts::OS, std::env::consts::ARCH));
    lines.push(format!("• 运行模式: {}", if PortableEngine::is_portable() { "便携免安装模式 (./Data)" } else { "标准模式 (%LOCALAPPDATA%)" }));
    lines.push(format!("• 日志物理目录: {}", clean_path_str(&resolve_log_dir_path())));
    #[cfg(target_os = "windows")]
    {
        let nvcuda = Path::new(r"C:\Windows\System32\nvcuda.dll").exists();
        let vcruntime = Path::new(r"C:\Windows\System32\vcruntime140.dll").exists();
        lines.push(format!("• NVIDIA 显卡驱动: {}", if nvcuda { "✅ 正常 (nvcuda.dll 在线)" } else { "❌ 缺失/未检测到独显" }));
        lines.push(format!("• 微软 VC++ 运行库: {}", if vcruntime { "✅ 正常" } else { "⚠️ 缺失" }));
    }
    let base_dir = ModelManager::resolve_models_base_dir();
    lines.push(format!("• 模型物理基准区: {}", clean_path_str(&base_dir)));
    let cuda_runtime = ModelManager::resolve_cuda_runtime_dir();
    lines.push(format!("• CUDA 动态库目录: {}", clean_path_str(&cuda_runtime)));
    match app_ort::runtime_info() {
        Some(info) => {
            let dylib = info
                .dylib_path
                .map(|p| clean_path_str(&p))
                .unwrap_or_else(|| "未加载".to_string());
            lines.push(format!("• 实际加载的 onnxruntime.dll: {dylib}"));
            match info.cuda_dll_dir {
                Some(dir) => lines.push(format!("• 已挂载 CUDA 依赖目录: {}", clean_path_str(&dir))),
                None => lines.push("• 已挂载 CUDA 依赖目录: 无（CPU 推理）".to_string()),
            }
        }
        None => lines.push("• ONNX Runtime 运行时: 尚未初始化（首次推理时才会探测）".to_string()),
    }
    lines.push("==================================================".to_string());
    Ok(lines.join("\n"))
}

#[tauri::command]
async fn install_app_update(app: tauri::AppHandle) -> Result<bool, String> {
    let updater = app.updater().map_err(|e| format!("初始化更新器失败: {e}"))?;
    if let Some(update) = updater.check().await.map_err(|e| format!("版本探针探测异常: {e}"))? {
        let app_handle = app.clone();
        log::info!("🚀 [更新中台] 发现可用更新: v{}, 正在流式拉取并验签...", update.version);
        let mut downloaded_bytes: u64 = 0;
        update
            .download_and_install(
                move |chunk_length, content_length| {
                    downloaded_bytes += chunk_length as u64;
                    let total = content_length.unwrap_or(0);
                    let percent = if total > 0 {
                        ((downloaded_bytes as f64 / total as f64) * 100.0) as u32
                    } else {
                        0
                    };
                    let _ = app_handle.emit(
                        "app-update-progress",
                        serde_json::json!({
                            "downloaded": downloaded_bytes,
                            "total": total,
                            "percent": percent
                        }),
                    );
                },
                || {
                    log::info!("🎉 [更新中台] 升级包写入完成，准备重启进程");
                },
            )
            .await
            .map_err(|e| format!("下载与安装更新包失败: {e}"))?;
        app.restart();
    } else {
        Ok(false)
    }
}

#[tauri::command]
async fn check_tool_dependencies(tool_id: String) -> Result<Vec<DependencyItem>, String> {
    let base_dir = ModelManager::resolve_models_base_dir();
    log::info!("🔍 [依赖检测] 目标功能: '{}', 基准目录: {}", tool_id, clean_path_str(&base_dir));
    Ok(ModelManager::get_tool_dependencies(&base_dir, &tool_id).await)
}

#[tauri::command]
async fn download_tool_dependencies(
    tool_id: String,
    window: tauri::Window,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let base_dir = ModelManager::resolve_models_base_dir();
    let deps = ModelManager::get_tool_dependencies(&base_dir, &tool_id).await;
    state.cancel_token.store(false, Ordering::SeqCst);
    for item in deps {
        if item.is_ready { continue; }
        let target_path = base_dir.join(&item.relative_path);
        let window_clone = window.clone();
        let tool_id_clone = tool_id.clone();
        let item_id = item.id.clone();
        let item_name = item.name.clone();
        let progress_cb = move |downloaded: u64, total: u64, phase: &str| {
            let percent = if total > 0 { ((downloaded as f64 / total as f64) * 100.0).min(100.0) as u32 } else { 0 };
            let payload = DependencyProgressPayload {
                tool_id: tool_id_clone.clone(),
                item_id: item_id.clone(),
                item_name: item_name.clone(),
                downloaded_bytes: downloaded,
                total_bytes: total,
                percent,
                phase: phase.to_string(),
            };
            let _ = window_clone.emit("dependency-download-progress", payload);
        };
        ModelManager::download_dependency_file(&target_path, &item, state.cancel_token.clone(), progress_cb).await
            .map_err(|e| format!("下载依赖 [{}] 失败: {}", item.name, e))?;
    }
    Ok(true)
}

#[tauri::command]
fn cancel_dependency_downloads(state: State<'_, AppState>) -> Result<bool, String> {
    state.cancel_token.store(true, Ordering::SeqCst);
    Ok(true)
}

/// GPU 运行状态胶囊载荷：真·硬件判定 + 加速包规格（体积/驱动要求如实展示）。
#[derive(serde::Serialize)]
pub struct GpuRuntimeStatus {
    pub hardware: app_ort::GpuHardwareState,
    pub pack: DependencyItem,
    /// 驱动最低版本提示（CUDA 12.9 → Windows 驱动 ≥ 576.02，NVIDIA 官方口径）。
    pub min_driver_note: &'static str,
}

/// 加速包解压目标目录（应用统一决定，不写死盘符）：
/// 便携 `./Data/bin` → `%LOCALAPPDATA%\紫电AI\Data\bin` → 兜底工作目录 `bin`。
fn resolve_app_bin_dir() -> PathBuf {
    if let Some(portable_bin) = PortableEngine::resolve_data_path("bin") {
        let _ = std::fs::create_dir_all(&portable_bin);
        return portable_bin;
    }
    if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
        let bin_dir = PathBuf::from(&local_appdata)
            .join("紫电AI")
            .join("Data")
            .join("bin");
        let _ = std::fs::create_dir_all(&bin_dir);
        return bin_dir;
    }
    let fallback = PathBuf::from("bin");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

/// 硬件状态胶囊数据源：驱动/算力/加速包三重实测判定（绝不只看文件存在）。
#[tauri::command]
fn get_gpu_runtime_status() -> Result<GpuRuntimeStatus, String> {
    let hardware = app_ort::probe_gpu_hardware();
    let mut pack = get_cuda_pack_item();
    // is_ready 语义 = 加速包已就绪：与探测结论 CudaReady 同口径（DLL 实测命中）。
    pack.is_ready = matches!(hardware, app_ort::GpuHardwareState::CudaReady { .. });
    Ok(GpuRuntimeStatus {
        hardware,
        pack,
        min_driver_note: "≥ 576.02",
    })
}

/// 下载 cuda12-ort-pack.zip 并解压进 Data\bin（复用依赖下载进度事件）。
#[tauri::command]
async fn download_cuda_pack(
    window: tauri::Window,
    state: State<'_, AppState>,
) -> Result<bool, String> {
    let bin_dir = resolve_app_bin_dir();
    let item = get_cuda_pack_item();
    state.cancel_token.store(false, Ordering::SeqCst);

    let window_clone = window.clone();
    let item_id = item.id.clone();
    let item_name = item.name.clone();
    let progress_cb = move |downloaded: u64, total: u64, phase: &str| {
        let percent = if total > 0 {
            ((downloaded as f64 / total as f64) * 100.0).min(100.0) as u32
        } else {
            0
        };
        let payload = DependencyProgressPayload {
            tool_id: "cuda-pack".to_string(),
            item_id: item_id.clone(),
            item_name: item_name.clone(),
            downloaded_bytes: downloaded,
            total_bytes: total,
            percent,
            phase: phase.to_string(),
        };
        let _ = window_clone.emit("dependency-download-progress", payload);
    };

    ModelManager::download_and_extract_zip_pack(&bin_dir, &item, state.cancel_token.clone(), progress_cb)
        .await
        .map_err(|e| format!("下载/解压 CUDA 加速包失败: {e}"))?;
    Ok(true)
}

#[tauri::command]
async fn run_upscale_48k(
    mut task: UpscaleTask,
    window: tauri::Window,
    state: State<'_, AppState>,
) -> Result<UpscaleResult, String> {
    if task.model_path.is_none() {
        let base_dir = ModelManager::resolve_models_base_dir();
        let candidate = base_dir.join("service-upscale").join("RealESRGAN_x4plus.onnx");
        if candidate.exists() {
            task.model_path = Some(candidate.to_string_lossy().to_string());
        }
    }
    let window_clone = window.clone();
    let progress_cb = move |current: usize, total: usize, msg: &str| {
        let _ = window_clone.emit("upscale-progress", serde_json::json!({ "current": current, "total": total, "message": msg }));
    };
    Upscale48kTool::execute(task, state.vram_guard.clone(), Some(progress_cb)).await
}

#[tauri::command]
async fn parse_pdf(
    file_path: String,
    window: tauri::Window,
    state: State<'_, AppState>,
) -> Result<PdfParseResult, String> {
    let window_clone = window.clone();
    let progress_cb = move |current: usize, total: usize, msg: &str| {
        let _ = window_clone.emit("pdf-parse-progress", serde_json::json!({ "current": current, "total": total, "message": msg }));
    };
    let pdf_input_path = Path::new(&file_path);
    let target_out_dir = pdf_input_path.parent().unwrap_or_else(|| Path::new("."));
    PdfParseService::run_parse(&file_path, target_out_dir, Some(&state.vram_guard), Some(progress_cb)).await
}

#[tauri::command]
async fn probe_video(video_path: String) -> Result<VideoProbeResult, String> {
    let path = std::path::Path::new(&video_path);
    VideoProbeService::probe(path).await
}

#[tauri::command]
async fn run_video_subtitle(
    options: VideoSubtitleOptions,
    window: tauri::Window,
    state: State<'_, AppState>,
) -> Result<VideoSubtitleResult, String> {
    state.cancel_token.store(false, Ordering::SeqCst);
    let window_clone = window.clone();
    let progress_cb = Arc::new(move |current: usize, total: usize, msg: &str| {
        let _ = window_clone.emit("video-subtitle-progress", serde_json::json!({ "current": current, "total": total, "message": msg }));
    });
    VideoSubtitleTool::run_pipeline_with_progress(options, Some(&state.vram_guard), state.cancel_token.clone(), Some(progress_cb)).await
}

#[tauri::command]
async fn run_translation(
    task: TranslationTask,
    window: tauri::Window,
    state: State<'_, AppState>,
) -> Result<TranslationResult, String> {
    state.cancel_token.store(false, Ordering::SeqCst);
    let window_clone = window.clone();
    let progress_cb = Arc::new(move |current: usize, total: usize, msg: &str| {
        let _ = window_clone.emit("translation-progress", serde_json::json!({ "current": current, "total": total, "message": msg }));
    });
    TranslationTool::execute(task, Some(&state.vram_guard), Some(state.cancel_token.clone()), Some(progress_cb)).await
}

#[tauri::command]
async fn run_image_translation(
    task: ImageTranslationTask,
    window: tauri::Window,
    state: State<'_, AppState>,
) -> Result<ImageTranslationResult, String> {
    state.cancel_token.store(false, Ordering::SeqCst);
    let window_clone = window.clone();
    let progress_cb = Arc::new(move |current: usize, total: usize, msg: &str| {
        let _ = window_clone.emit("translation-progress", serde_json::json!({ "current": current, "total": total, "message": msg }));
    });
    TranslationTool::execute_image_ocr(task, Some(&state.vram_guard), Some(state.cancel_token.clone()), Some(progress_cb)).await
}

#[tauri::command]
fn cancel_current_task(state: State<'_, AppState>) -> Result<bool, String> {
    state.cancel_token.store(true, Ordering::SeqCst);
    Ok(true)
}

#[tauri::command]
fn get_hardware_fingerprint() -> Result<String, String> {
    // 指纹盐值只在 core-security 里定义一份：两处各写一遍会让前端与后端算出不同指纹
    Gatekeeper::get_device_fingerprint()
}

#[tauri::command]
async fn run_format_convert(
    task: FormatConvertTask,
    window: tauri::Window,
) -> Result<FormatConvertResult, String> {
    let res = FormatConvertService::convert(&task);
    let _ = window.emit("format-convert-finished", &res);
    Ok(res)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    PortableEngine::init();
    // 日志订阅器必须在任何 tracing 发射点之前装好；guard 活到 run() 返回
    // （run() 阻塞到应用退出），保证非阻塞队列里的日志全部刷盘。
    let _log_guard = logging::init_logging();

    let logs_dir = resolve_log_dir_path();
    let output_dir = PortableEngine::resolve_data_path("outputs")
        .unwrap_or_else(|| std::env::temp_dir().join("ai_forge_outputs"));
    let _ = std::fs::create_dir_all(&output_dir);

    let app_state = AppState {
        // 并发预算由实测探测决定：探测不到可用 CUDA 就收敛到保守预算，
        // 不再默认假定每台机器都是 RTX 3060 12G。
        vram_guard: Arc::new(VramTokenGuard::for_desktop_auto(app_ort::probe_cuda().usable)),
        output_dir,
        cancel_token: Arc::new(AtomicBool::new(false)),
    };

    let log_plugin = LogBuilder::new()
        .level(log::LevelFilter::Info)
        .max_file_size(5_000_000)
        .rotation_strategy(RotationStrategy::KeepOne)
        .clear_targets()
        .targets([
            Target::new(TargetKind::Stdout),
            Target::new(TargetKind::Folder {
                path: logs_dir.clone(),
                file_name: Some("zidian".into()),
            }),
        ])
        .build();

    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_process::init())
        .plugin(log_plugin)
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(app_state)
        .invoke_handler(tauri::generate_handler![
            is_portable,
            get_log_dir_path,
            open_log_dir,
            get_diagnostic_report,
            parse_pdf,
            probe_video,
            run_video_subtitle,
            cancel_current_task,
            get_hardware_fingerprint,
            run_format_convert,
            run_upscale_48k,
            check_tool_dependencies,
            download_tool_dependencies,
            cancel_dependency_downloads,
            get_gpu_runtime_status,
            download_cuda_pack,
            install_app_update,
            run_translation,
            run_image_translation
        ])
        .setup(move |_app| {
            // setup 阶段 tauri-plugin-log 的全局 logger 已装好：此时发射的黑匣子头
            // 与 ORT 初始化日志能经桥接层同时落进 zidian*.log 与 app.*.log 双轨。
            logging::emit_blackbox_header();
            init_onnx_runtime();
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("🚨 启动 紫电 AI 桌面端失败");
}
