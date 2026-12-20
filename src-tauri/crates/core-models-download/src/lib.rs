pub mod gguf_meta;

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Instant;
use thiserror::Error;
use tokio::fs;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[derive(Error, Debug)]
pub enum ModelError {
    #[error("网络请求异常: {0}")]
    Network(#[from] reqwest::Error),
    #[error("文件 I/O 异常: {0}")]
    Io(#[from] std::io::Error),
    #[error("哈希校验不匹配: 期望 {expected}, 实际得到 {actual}")]
    HashMismatch { expected: String, actual: String },
    #[error("ZIP 压缩包异常: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("下载已由用户取消")]
    Cancelled,
    #[error("HTTP 状态码异常: {0}")]
    HttpError(u16),
    #[error("下载最终失败，已重试所有可用镜像源")]
    DownloadFailed,
}

/// 单个模型/依赖项强类型描述契约
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct DependencyItem {
    pub id: String,
    pub name: String,
    pub relative_path: String,
    pub size_bytes: u64,
    pub size_formatted: String,
    pub sha256: String,
    pub download_urls: Vec<String>,
    pub is_ready: bool,
    /// 该依赖是「下载后解压进 bin 目录」的压缩包（如 cuda12-ort-pack）而非单文件。
    #[serde(default)]
    pub unpack_to_bin: bool,
}

/// 下载进度实时推送载荷
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DependencyProgressPayload {
    pub tool_id: String,
    pub item_id: String,
    pub item_name: String,
    pub downloaded_bytes: u64,
    pub total_bytes: u64,
    pub percent: u32,
    pub phase: String,
}

pub struct ModelManager;

impl ModelManager {
    /// 模型基准区寻址：真身在 [`shared_contracts::paths`]（全仓唯一一份规则）。
    /// 这里保留 `ModelManager::` 门面，是为了不破坏既有调用方与公开 API。
    pub fn resolve_models_base_dir() -> PathBuf {
        shared_contracts::paths::resolve_models_base_dir()
    }

    /// 🛡️ CUDA 12 动态库目录寻址：便携 → 工作目录 → exe 向上回溯 → `%LOCALAPPDATA%`。
    pub fn resolve_cuda_runtime_dir() -> PathBuf {
        shared_contracts::paths::resolve_cuda_runtime_dir()
    }

    pub fn format_bytes(bytes: u64) -> String {
        let mb = bytes as f64 / (1024.0 * 1024.0);
        if mb < 0.1 {
            return "0 MB".to_string();
        }
        if mb >= 1024.0 {
            format!("{:.2} GB", mb / 1024.0)
        } else {
            format!("{:.1} MB", mb)
        }
    }

    pub async fn compute_sha256(file_path: &Path) -> Result<String, ModelError> {
        if !file_path.exists() {
            return Ok(String::new());
        }
        let mut file = fs::File::open(file_path).await?;
        let mut hasher = Sha256::new();
        let mut buffer = vec![0u8; 65536];
        loop {
            let n = file.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            hasher.update(&buffer[..n]);
        }
        Ok(hex::encode(hasher.finalize()))
    }

    pub async fn get_tool_dependencies(base_dir: &Path, tool_id: &str) -> Vec<DependencyItem> {
        let specs = get_tool_manifest_specs(tool_id);
        let mut result = Vec::with_capacity(specs.len());
        for mut item in specs {
            let full_path = base_dir.join(&item.relative_path);
            let is_ready = if full_path.exists() {
                if let Ok(meta) = fs::metadata(&full_path).await {
                    meta.len() == item.size_bytes
                } else {
                    false
                }
            } else {
                false
            };
            item.is_ready = is_ready;
            result.push(item);
        }
        result
    }

    pub async fn is_tool_ready(base_dir: &Path, tool_id: &str) -> bool {
        let deps = Self::get_tool_dependencies(base_dir, tool_id).await;
        if deps.is_empty() {
            return true;
        }
        deps.iter().all(|d| d.is_ready)
    }

    pub async fn download_dependency_file<F>(
        target_path: &Path,
        item: &DependencyItem,
        cancel_token: Arc<AtomicBool>,
        on_progress: F,
    ) -> Result<PathBuf, ModelError>
    where
        F: Fn(u64, u64, &str) + Send + Sync + 'static,
    {
        if cancel_token.load(Ordering::Relaxed) {
            return Err(ModelError::Cancelled);
        }

        if target_path.exists() {
            if item.sha256.is_empty() {
                on_progress(item.size_bytes, item.size_bytes, "complete");
                return Ok(target_path.to_path_buf());
            }

            on_progress(item.size_bytes, item.size_bytes, "verifying");
            let actual_hash = Self::compute_sha256(target_path).await.unwrap_or_default();
            if actual_hash.eq_ignore_ascii_case(&item.sha256) {
                on_progress(item.size_bytes, item.size_bytes, "complete");
                return Ok(target_path.to_path_buf());
            }
        }

        if let Some(parent) = target_path.parent() {
            fs::create_dir_all(parent).await?;
        }

        let part_path = target_path.with_extension("part");
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(600))
            .build()?;

        let mut last_error = None;

        for url in &item.download_urls {
            if cancel_token.load(Ordering::Relaxed) {
                return Err(ModelError::Cancelled);
            }

            let mut resume_from = if part_path.exists() {
                fs::metadata(&part_path).await.map(|m| m.len()).unwrap_or(0)
            } else {
                0
            };

            let mut req = client.get(url).header("User-Agent", "ZiDianAI-Client/1.0");
            if resume_from > 0 {
                req = req.header("Range", format!("bytes={}-", resume_from));
            }

            let res = match req.send().await {
                Ok(r) if r.status().is_success() || r.status().as_u16() == 206 => r,
                Ok(r) => {
                    let code = r.status().as_u16();
                    last_error = Some(ModelError::HttpError(code));
                    continue;
                }
                Err(e) => {
                    last_error = Some(ModelError::Network(e));
                    continue;
                }
            };

            let is_append = resume_from > 0 && res.status().as_u16() == 206;
            if !is_append {
                resume_from = 0;
            }

            let total_size = if is_append {
                res.content_length().unwrap_or(0) + resume_from
            } else {
                res.content_length().unwrap_or(item.size_bytes)
            };

            let mut file = fs::OpenOptions::new()
                .create(true)
                .write(true)
                .append(is_append)
                .truncate(!is_append)
                .open(&part_path)
                .await?;

            let mut stream = res.bytes_stream();
            let mut downloaded = resume_from;
            let mut last_emit = Instant::now();
            let mut last_percent = 0u32;

            on_progress(downloaded, total_size, "downloading");

            while let Some(chunk_res) = stream.next().await {
                if cancel_token.load(Ordering::Relaxed) {
                    let _ = file.flush().await;
                    return Err(ModelError::Cancelled);
                }

                let chunk = chunk_res?;
                file.write_all(&chunk).await?;
                downloaded += chunk.len() as u64;

                let current_percent = if total_size > 0 {
                    ((downloaded as f64 / total_size as f64) * 100.0).min(100.0) as u32
                } else {
                    0
                };

                if current_percent != last_percent || last_emit.elapsed().as_millis() >= 80 {
                    last_percent = current_percent;
                    last_emit = Instant::now();
                    on_progress(downloaded, total_size, "downloading");
                }
            }

            file.flush().await?;
            drop(file);

            on_progress(downloaded, total_size, "verifying");

            if !item.sha256.is_empty() {
                let actual_hash = Self::compute_sha256(&part_path).await.unwrap_or_default();
                if !actual_hash.eq_ignore_ascii_case(&item.sha256) {
                    last_error = Some(ModelError::HashMismatch {
                        expected: item.sha256.clone(),
                        actual: actual_hash,
                    });
                    let _ = fs::remove_file(&part_path).await;
                    continue;
                }
            }

            fs::rename(&part_path, target_path).await?;
            on_progress(total_size, total_size, "complete");
            return Ok(target_path.to_path_buf());
        }

        Err(last_error.unwrap_or(ModelError::DownloadFailed))
    }

    /// 下载 `.zip` 加速包并安全解压进 `archive_target_dir`（目录由应用统一决定，
    /// 不写死盘符）：复用断点续传下载 + sha256 校验，校验通过后才解压，
    /// 解压成功后删除临时 zip 包。
    pub async fn download_and_extract_zip_pack<F>(
        archive_target_dir: &Path,
        item: &DependencyItem,
        cancel_token: Arc<AtomicBool>,
        on_progress: F,
    ) -> Result<(), ModelError>
    where
        F: Fn(u64, u64, &str) + Send + Sync + 'static,
    {
        fs::create_dir_all(archive_target_dir).await?;
        let zip_path = archive_target_dir.join(&item.relative_path);

        let on_progress = Arc::new(on_progress);

        // 下载阶段：断点续传 + sha256 校验（校验失败删除 .part 并返回 HashMismatch）。
        let download_cb = {
            let cb = on_progress.clone();
            move |downloaded: u64, total: u64, phase: &str| cb(downloaded, total, phase)
        };
        Self::download_dependency_file(&zip_path, item, cancel_token.clone(), download_cb).await?;

        // 解压是阻塞 IO/CPU：进 spawn_blocking，进度以 phase = "extracting" 实时推送。
        let zip_for_task = zip_path.clone();
        let target = archive_target_dir.to_path_buf();
        let extract_cb = on_progress.clone();
        tokio::task::spawn_blocking(move || {
            extract_zip_safely(&zip_for_task, &target, &move |done, total| {
                extract_cb(done, total, "extracting")
            })
        })
        .await
        .map_err(|err| {
            ModelError::Io(std::io::Error::new(
                std::io::ErrorKind::Other,
                format!("解压任务异常: {err}"),
            ))
        })??;

        // 解压成功后删除临时 zip 包（绝不把数 GB 的压缩包留在磁盘上）。
        let _ = fs::remove_file(&zip_path).await;
        Ok(())
    }
}

/// 安全解压 `.zip` 到 `target_dir`（同步函数，调用方负责 `spawn_blocking` 包装）。
///
/// Zip Slip 防线：只采纳 `entry.enclosed_name()`；无法安全归位的条目（如 `../` 路径
/// 穿越）显式 `warn` 后跳过，目录条目一律跳过，绝不静默落盘到目标目录之外。
pub fn extract_zip_safely(
    archive_path: &Path,
    target_dir: &Path,
    on_progress: &dyn Fn(u64, u64),
) -> Result<(), ModelError> {
    let file = std::fs::File::open(archive_path)?;
    let mut archive = zip::ZipArchive::new(file)?;

    let mut total_bytes: u64 = 0;
    for index in 0..archive.len() {
        if let Ok(entry) = archive.by_index(index) {
            if entry.is_file() && entry.enclosed_name().is_some() {
                total_bytes += entry.size();
            }
        }
    }

    std::fs::create_dir_all(target_dir)?;
    let mut done_bytes: u64 = 0;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index)?;
        let Some(relative) = entry.enclosed_name() else {
            tracing::warn!("跳过危险 ZIP 条目（Zip Slip 防线）: {}", entry.name());
            continue;
        };
        if entry.is_dir() {
            continue;
        }
        let out_path = target_dir.join(relative);
        if let Some(parent) = out_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let mut out_file = std::fs::File::create(&out_path)?;
        let copied = std::io::copy(&mut entry, &mut out_file)?;
        done_bytes += copied;
        on_progress(done_bytes, total_bytes);
    }
    on_progress(total_bytes, total_bytes);
    Ok(())
}

/// cuda12-ort-pack 依赖规格。
///
/// `size_bytes` / `sha256` 是工单 #10B 任务 3 用 `scripts/pack_cuda_runtime.ps1`
/// 对真实 DLL 集实测打包得出的值（严禁编造）；编译期可用环境变量
/// `AI_FORGE_CUDA_PACK_URL` / `AI_FORGE_CUDA_PACK_SHA256` / `AI_FORGE_CUDA_PACK_SIZE` 覆盖。
pub fn get_cuda_pack_item() -> DependencyItem {
    let url = option_env!("AI_FORGE_CUDA_PACK_URL")
        .unwrap_or("https://assets.geantendormi.top/runtime/cuda12-ort-pack.zip");
    let sha256 = option_env!("AI_FORGE_CUDA_PACK_SHA256").unwrap_or(
        "5f9db5249bff090543650f088b1508b71a1b36575c5c878083ffb3d6ee3e88a8",
    );
    let size_bytes: u64 = option_env!("AI_FORGE_CUDA_PACK_SIZE")
        .and_then(|raw| raw.trim().parse().ok())
        .unwrap_or(1_838_754_847);

    DependencyItem {
        id: "cuda12-ort-pack".to_string(),
        name: "CUDA 12 GPU 加速引擎包（onnxruntime + cuBLAS/cuDNN）".to_string(),
        relative_path: "cuda12-ort-pack.zip".to_string(),
        size_bytes,
        size_formatted: ModelManager::format_bytes(size_bytes),
        sha256: sha256.to_string(),
        download_urls: vec![url.to_string()],
        is_ready: false,
        unpack_to_bin: true,
    }
}

#[cfg(test)]
mod zip_extraction_tests {
    use super::*;
    use std::io::{Read, Write};

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "ai_forge_zip_test_{}_{}", tag, std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn make_zip(path: &Path, entries: &[(&str, &[u8])]) {
        let file = std::fs::File::create(path).unwrap();
        let mut writer = zip::ZipWriter::new(file);
        for (name, data) in entries {
            writer.start_file(*name, zip::write::SimpleFileOptions::default()).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
    }

    fn read_file(path: &Path) -> Vec<u8> {
        let mut buf = Vec::new();
        std::fs::File::open(path).unwrap().read_to_end(&mut buf).unwrap();
        buf
    }

    #[test]
    fn extracts_normal_zip_into_target_dir() {
        let root = temp_dir("normal");
        let archive = root.join("pack.zip");
        let target = root.join("bin");
        make_zip(&archive, &[("onnxruntime.dll", b"ORT"), ("cuda12/cudart64_12.dll", b"CUDART")]);

        let progress = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
        let cb = progress.clone();
        extract_zip_safely(&archive, &target, &move |done, _total| {
            cb.store(done, std::sync::atomic::Ordering::SeqCst);
        })
        .expect("正常 zip 解压失败");

        assert_eq!(&read_file(&target.join("onnxruntime.dll")), b"ORT");
        assert_eq!(&read_file(&target.join("cuda12/cudart64_12.dll")), b"CUDART");
        assert!(progress.load(std::sync::atomic::Ordering::SeqCst) > 0, "进度必须被推送");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn blocks_zip_slip_entry() {
        let root = temp_dir("zipslip");
        let archive = root.join("evil.zip");
        let target = root.join("bin");
        make_zip(
            &archive,
            &[("../evil.txt", b"pwned"), ("ok.txt", b"safe")],
        );

        extract_zip_safely(&archive, &target, &|_, _| {}).expect("合法条目解压失败");

        assert!(target.join("ok.txt").is_file(), "合法条目必须落地");
        assert!(
            !root.join("evil.txt").is_file(),
            "Zip Slip：../evil.txt 绝不允许落到目标目录之外"
        );
        std::fs::remove_dir_all(&root).ok();
    }
}

fn get_tool_manifest_specs(tool_id: &str) -> Vec<DependencyItem> {
    match tool_id.to_lowercase().as_str() {
        "upscale" | "upscale-48k" | "tool-upscale-48k" => vec![
            DependencyItem {
                id: "realesrgan-x4plus".to_string(),
                name: "RealESRGAN x4plus 超分大模型".to_string(),
                relative_path: "service-upscale/RealESRGAN_x4plus.onnx".to_string(),
                size_bytes: 33754215,
                size_formatted: "32.2 MB".to_string(),
                sha256: "c61f3c947c46af0c3ae188364923b3050b1d0089cc1e8394c8ce8306def2ce25".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-upscale/RealESRGAN_x4plus.onnx".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
        ],
        "asr" | "video-subtitle" | "tool-asr" => vec![
            DependencyItem {
                id: "moss-transcribe-diarize-q5".to_string(),
                name: "MOSS 语音识别与说话人分段大模型 (Q5_K_M GGUF)".to_string(),
                relative_path: "service-asr/MOSS-Transcribe-Diarize-Q5_K_M.gguf".to_string(),
                size_bytes: 700313760,
                size_formatted: "667.9 MB".to_string(),
                sha256: "52deaeff931272f3d49eb437f0f4916e42fce9f42e68db250047408241cf473c".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-asr/MOSS-Transcribe-Diarize-Q5_K_M.gguf".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
            // 源码实证：video-subtitle 两条流水线（软字幕直通/纯语音 ASR）都无条件
            // 调度 run_translation_worker 生成双语译文，Hy-MT2 GGUF 是硬依赖。
            DependencyItem {
                id: "hy-mt2-1.8b-q4".to_string(),
                name: "Hy-MT2 1.8B 双语字幕神经翻译模型 (Q4 GGUF)".to_string(),
                relative_path: "service-translation/Hy-MT2-1.8B-Q4.gguf".to_string(),
                size_bytes: 1133080736,
                size_formatted: "1.08 GB".to_string(),
                sha256: "d17d2b8d0b1abac7dd8b15dfc3a50998aa4be2735987341c49a5a0b4d3b5b2ee".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-translation/Hy-MT2-1.8B-Q4.gguf".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
        ],
        "trans" | "translation" | "tool-translation" | "tool-trans" => vec![
            DependencyItem {
                id: "hy-mt2-1.8b-q4".to_string(),
                name: "Hy-MT2 1.8B 神经翻译大模型 (Q4 GGUF)".to_string(),
                relative_path: "service-translation/Hy-MT2-1.8B-Q4.gguf".to_string(),
                size_bytes: 1133080736,
                size_formatted: "1.08 GB".to_string(),
                sha256: "d17d2b8d0b1abac7dd8b15dfc3a50998aa4be2735987341c49a5a0b4d3b5b2ee".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-translation/Hy-MT2-1.8B-Q4.gguf".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
            // 源码实证：TranslationTool::execute_image_ocr（图片翻译/剪贴板截图翻译）
            // 依赖 service-ocr 的 PP-OCRv6 检测/识别模型与字符词表，缺一即报错。
            DependencyItem {
                id: "pp-ocrv6-det".to_string(),
                name: "PP-OCRv6 图片文字检测模型".to_string(),
                relative_path: "service-ocr/PP-OCRv6_small/pp-ocrv6_small_det.onnx".to_string(),
                size_bytes: 9880512,
                size_formatted: "9.4 MB".to_string(),
                sha256: "d73e0058b7a8086bbd57f3d10b8bcd4ff95363f67e06e2762b5e814fe9c9410e".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-ocr/PP-OCRv6_small/pp-ocrv6_small_det.onnx".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
            DependencyItem {
                id: "pp-ocrv6-rec".to_string(),
                name: "PP-OCRv6 图片文字识别模型".to_string(),
                relative_path: "service-ocr/PP-OCRv6_small/pp-ocrv6_small_rec.onnx".to_string(),
                size_bytes: 21159378,
                size_formatted: "20.2 MB".to_string(),
                sha256: "5435fd747c9e0efe15a96d0b378d5bd157e9492ed8fd80edf08f30d02fa24634".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-ocr/PP-OCRv6_small/pp-ocrv6_small_rec.onnx".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
            DependencyItem {
                id: "ppocrv6-dict".to_string(),
                name: "PP-OCRv6 字符词表".to_string(),
                relative_path: "service-ocr/PP-OCRv6_small/ppocrv6_dict.txt".to_string(),
                size_bytes: 93655,
                size_formatted: "0.1 MB".to_string(),
                sha256: "769e7fa79bb297b5f18d8dbd149e364a45bc61f2b3f574e5ea836f0b261c23a6".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-ocr/PP-OCRv6_small/ppocrv6_dict.txt".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
        ],
        "pdf" | "pdf-parse" | "tool-pdf-parse" => vec![
            DependencyItem {
                id: "pp-doclayoutv3".to_string(),
                name: "PP-DocLayoutV3 版面分析模型".to_string(),
                relative_path: "service-layout/PP-DocLayoutV3.onnx".to_string(),
                size_bytes: 130502049,
                size_formatted: "124.5 MB".to_string(),
                sha256: "45bf71750b00739a41fc209f132eb104a4d6b5bb29483c9078164d8b87cf28ba".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-layout/PP-DocLayoutV3.onnx".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
            DependencyItem {
                id: "pp-formulanet-s".to_string(),
                name: "PP-FormulaNet-S 公式识别模型".to_string(),
                relative_path: "service-formula/PP-FormulaNet-S.onnx".to_string(),
                size_bytes: 231878904,
                size_formatted: "221.1 MB".to_string(),
                sha256: "9fbcf2d7b5d7534e4c596e241f5c60be482a4d24d6a9625f2e79e140c7522877".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-formula/PP-FormulaNet-S.onnx".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
            DependencyItem {
                id: "pp-ocrv6-det".to_string(),
                name: "PP-OCRv6 文本检测模型".to_string(),
                relative_path: "service-ocr/PP-OCRv6_small/pp-ocrv6_small_det.onnx".to_string(),
                size_bytes: 9880512,
                size_formatted: "9.4 MB".to_string(),
                sha256: "d73e0058b7a8086bbd57f3d10b8bcd4ff95363f67e06e2762b5e814fe9c9410e".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-ocr/PP-OCRv6_small/pp-ocrv6_small_det.onnx".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
            DependencyItem {
                id: "pp-ocrv6-rec".to_string(),
                name: "PP-OCRv6 文本识别模型".to_string(),
                relative_path: "service-ocr/PP-OCRv6_small/pp-ocrv6_small_rec.onnx".to_string(),
                size_bytes: 21159378,
                size_formatted: "20.2 MB".to_string(),
                sha256: "5435fd747c9e0efe15a96d0b378d5bd157e9492ed8fd80edf08f30d02fa24634".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-ocr/PP-OCRv6_small/pp-ocrv6_small_rec.onnx".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
            DependencyItem {
                id: "slanet-plus".to_string(),
                name: "SLANet_plus 表格结构还原模型".to_string(),
                relative_path: "service-table/SLANet_plus.onnx".to_string(),
                size_bytes: 7781309,
                size_formatted: "7.4 MB".to_string(),
                sha256: "e48a401a4ebcddd47fe3822427db24d867a557324f58e438692f588bbe9231de".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-table/SLANet_plus.onnx".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
            // 运行时实证读取的辅助文件：词表 / tokenizer 缺失会让对应服务直接报错，
            // 因此必须随 pdf-parse 工具链一起下发。
            DependencyItem {
                id: "ppocrv6-dict".to_string(),
                name: "PP-OCRv6 字符词表".to_string(),
                relative_path: "service-ocr/PP-OCRv6_small/ppocrv6_dict.txt".to_string(),
                size_bytes: 93655,
                size_formatted: "0.1 MB".to_string(),
                sha256: "769e7fa79bb297b5f18d8dbd149e364a45bc61f2b3f574e5ea836f0b261c23a6".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-ocr/PP-OCRv6_small/ppocrv6_dict.txt".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
            DependencyItem {
                id: "pp-formulanet-tokenizer".to_string(),
                name: "PP-FormulaNet-S 分词器词表".to_string(),
                relative_path: "service-formula/tokenizer.json".to_string(),
                size_bytes: 2240079,
                size_formatted: "2.1 MB".to_string(),
                sha256: "23d8fa64d068f450b61d6581dac0fe234441770365d64ba39ba74e34079bc022".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-formula/tokenizer.json".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
            DependencyItem {
                id: "table-structure-dict".to_string(),
                name: "SLANet 表格结构词表".to_string(),
                relative_path: "service-table/table_structure_dict.txt".to_string(),
                size_bytes: 624,
                size_formatted: "0.6 KB".to_string(),
                sha256: "e43477e1819efb450e33a2a37d78ba408951bb1c1357901eb62f35dbfa382652".to_string(),
                download_urls: vec![
                    "https://assets.geantendormi.top/models/service-table/table_structure_dict.txt".to_string(),
                ],
                unpack_to_bin: false,
                is_ready: false,
            },
        ],
        "format" | "format-converter" | "tool-format-convert" => vec![],
        _ => vec![],
    }
}
