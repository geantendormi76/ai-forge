//! 🛡️ 开发期 6 大链路自动化端到端冒烟测试（tools_e2e_smoke.rs）。
//!
//! 目标：告别人工点界面，每条工具链路在 `cargo test` 里真实跑通；
//! 另含扫描版 PDF 深度学习轨（PP-DocLayoutV3 + PP-OCRv6）专项用例。
//!
//! 资产门禁（与 `service-upscale` 白盒打靶同一语义）：缺模型 / 缺 `bin` 外部程序时，
//! 默认打印 `[skip]` 优雅跳过（干净 clone / 无模型 CI 绝不假红）；
//! 置 `AI_FORGE_REQUIRE_ASSETS=1` 时恢复硬失败语义，供发版前自检把「缺资产」暴露成红灯。

use format_converter::service::FormatConvertService;
use format_converter::FormatConvertTask;
use pdf_parse::service::PdfParseService;
use shared_contracts::{
    external::{
        resolve_ffmpeg_binary, resolve_ffprobe_binary, resolve_pdfium_dll,
        resolve_translate_worker_binary,
    },
    paths::resolve_models_base_dir,
    VramTokenGuard,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::Instant;
use translation::{TranslationTask, TranslationTool, TranslationProgressCallback};
use upscale_48k::Upscale48kTool;
use video_subtitle::{
    DisplayMode, OutputMode, SubtitleProgressCallback, VideoProbeService, VideoSubtitleOptions,
    VideoSubtitleTool,
};

/// 资产门禁开关：置 `"1"` 时缺资产直接硬失败。
const ENV_REQUIRE_ASSETS: &str = "AI_FORGE_REQUIRE_ASSETS";

fn assets_enforced() -> bool {
    std::env::var(ENV_REQUIRE_ASSETS)
        .map(|v| v.trim() == "1")
        .unwrap_or(false)
}

/// 缺资产时的统一出口：门禁开启则断言失败（红），否则打印 `[skip]` 后由调用方返回。
fn gate_missing_assets(detail: &str) {
    let msg = format!(
        "[skip] 端到端冒烟测试缺少外部资产 ({detail})，已优雅跳过 \
         (置 {ENV_REQUIRE_ASSETS}=1 可改为硬失败)"
    );
    assert!(!assets_enforced(), "{msg}");
    eprintln!("{msg}");
}

/// 本测试套件专属临时目录（按测试名隔离，测完必须清理）。
fn smoke_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ai-forge-e2e-smoke-{tag}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("创建冒烟测试临时目录失败");
    dir
}

/// 生成 16-bit PCM 单声道正弦 WAV（不依赖任何外部音频库）。
fn write_test_wav(path: &Path, seconds: u32, sample_rate: u32) {
    let total_samples = (seconds as usize) * (sample_rate as usize);
    let mut pcm = Vec::with_capacity(total_samples * 2);
    for i in 0..total_samples {
        let t = i as f64 / sample_rate as f64;
        let v = (t * 440.0 * 2.0 * std::f64::consts::PI).sin() * 0.3;
        let sample = (v * 32767.0) as i16;
        pcm.extend_from_slice(&sample.to_le_bytes());
    }

    let data_len = pcm.len();
    let mut buf: Vec<u8> = Vec::with_capacity(44 + data_len);
    buf.extend_from_slice(b"RIFF");
    buf.extend_from_slice(&((36 + data_len) as u32).to_le_bytes());
    buf.extend_from_slice(b"WAVE");
    buf.extend_from_slice(b"fmt ");
    buf.extend_from_slice(&16u32.to_le_bytes());
    buf.extend_from_slice(&1u16.to_le_bytes()); // PCM
    buf.extend_from_slice(&1u16.to_le_bytes()); // mono
    buf.extend_from_slice(&sample_rate.to_le_bytes());
    buf.extend_from_slice(&(sample_rate * 2).to_le_bytes()); // byte rate
    buf.extend_from_slice(&2u16.to_le_bytes()); // block align
    buf.extend_from_slice(&16u16.to_le_bytes()); // bits
    buf.extend_from_slice(b"data");
    buf.extend_from_slice(&(data_len as u32).to_le_bytes());
    buf.extend_from_slice(&pcm);

    std::fs::write(path, buf).expect("写入测试 WAV 失败");
}

/// 生成 64×64 带渐变内容的测试 PNG（纯色图会被部分模型判为无信息输入）。
fn write_test_png(path: &Path, size: u32) {
    let mut img = image::ImageBuffer::new(size, size);
    for (x, y, pixel) in img.enumerate_pixels_mut() {
        let r = (x * 255 / size.max(1)) as u8;
        let g = (y * 255 / size.max(1)) as u8;
        let b = ((x + y) * 255 / (2 * size.max(1))) as u8;
        *pixel = image::Rgb([r, g, b]);
    }
    img.save(path).expect("写入测试 PNG 失败");
}

/// 手工装配一份最小合法 PDF 1.4：单页矢量文本（Helvetica base-14），
/// xref 偏移逐对象实测累加，lopdf 与 pdfium 都能确定性解析。
fn build_minimal_text_pdf(path: &Path, lines: &[&str]) {
    let mut content = String::from("BT\n/F1 24 Tf\n72 720 Td\n");
    for (idx, line) in lines.iter().enumerate() {
        if idx > 0 {
            content.push_str("0 -36 Td\n");
        }
        // PDF 字符串必须用圆括号包裹，否则裸文本会被解析器逐词当成操作符。
        content.push('(');
        content.push_str(line);
        content.push(')');
        content.push_str("\nTj\n");
    }
    content.push_str("ET");

    let mut buf: Vec<u8> = Vec::new();
    let mut offsets: Vec<usize> = Vec::with_capacity(5);

    buf.extend_from_slice(b"%PDF-1.4\n");

    offsets.push(buf.len());
    buf.extend_from_slice(b"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n");

    offsets.push(buf.len());
    buf.extend_from_slice(b"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n");

    offsets.push(buf.len());
    buf.extend_from_slice(
        b"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 612 792] \
         /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>\nendobj\n",
    );

    offsets.push(buf.len());
    buf.extend_from_slice(b"4 0 obj\n<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>\nendobj\n");

    offsets.push(buf.len());
    buf.extend_from_slice(
        format!(
            "5 0 obj\n<< /Length {} >>\nstream\n{}\nendstream\nendobj\n",
            content.len(),
            content
        )
        .as_bytes(),
    );

    let xref_pos = buf.len();
    buf.extend_from_slice(b"xref\n0 6\n0000000000 65535 f \n");
    for offset in &offsets {
        buf.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    buf.extend_from_slice(
        format!("trailer\n<< /Size 6 /Root 1 0 R >>\nstartxref\n{xref_pos}\n%%EOF\n").as_bytes(),
    );

    std::fs::write(path, buf).expect("写入最小测试 PDF 失败");
}

/// Windows 子进程统一不弹控制台黑窗。
#[cfg(windows)]
fn no_window(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x0800_0000);
}

#[cfg(not(windows))]
fn no_window(_cmd: &mut std::process::Command) {}

// ============================================================================
// 1. 格式转换：PNG→JPG / PNG→ICO / WAV→MP3（内置 ffmpeg.exe 真实转码）
// ============================================================================
#[test]
fn smoke_format_converter() {
    if resolve_ffmpeg_binary().is_none() {
        gate_missing_assets("ffmpeg.exe 未找到 (可设 FFMPEG_PATH 指向内置 bin)");
        return;
    }

    let dir = smoke_dir("format");
    let png_path = dir.join("sample.png");
    let wav_path = dir.join("sample.wav");
    write_test_png(&png_path, 64);
    write_test_wav(&wav_path, 1, 16000);

    // 1.1 PNG -> JPG（FFmpeg mjpeg 内存管道）
    let t0 = Instant::now();
    let res_jpg = FormatConvertService::convert(&FormatConvertTask {
        input_path: png_path.to_string_lossy().to_string(),
        target_format: "jpg".to_string(),
        output_dir: Some(dir.to_string_lossy().to_string()),
    });
    assert!(res_jpg.success, "PNG→JPG 转换失败: {:?}", res_jpg.message);
    let jpg_out = PathBuf::from(res_jpg.output_path.clone().expect("应有输出路径"));
    assert!(jpg_out.is_file(), "PNG→JPG 产物不存在: {:?}", jpg_out);
    assert!(std::fs::metadata(&jpg_out).unwrap().len() > 0, "PNG→JPG 产物为空");
    println!(
        "✅ [格式转换] PNG→JPG 成功: {:?} ({} bytes, {} ms)",
        jpg_out,
        std::fs::metadata(&jpg_out).unwrap().len(),
        t0.elapsed().as_millis()
    );

    // 1.2 PNG -> ICO（纯血 Rust 多尺寸图标压制）
    let res_ico = FormatConvertService::convert(&FormatConvertTask {
        input_path: png_path.to_string_lossy().to_string(),
        target_format: "ico".to_string(),
        output_dir: Some(dir.to_string_lossy().to_string()),
    });
    assert!(res_ico.success, "PNG→ICO 转换失败: {:?}", res_ico.message);
    let ico_out = PathBuf::from(res_ico.output_path.clone().expect("应有输出路径"));
    assert!(ico_out.is_file(), "PNG→ICO 产物不存在: {:?}", ico_out);
    assert!(std::fs::metadata(&ico_out).unwrap().len() > 0, "PNG→ICO 产物为空");
    println!("✅ [格式转换] PNG→ICO 成功: {:?}", ico_out);

    // 1.3 WAV -> MP3（内置 ffmpeg.exe 媒体转码）
    let res_mp3 = FormatConvertService::convert(&FormatConvertTask {
        input_path: wav_path.to_string_lossy().to_string(),
        target_format: "mp3".to_string(),
        output_dir: Some(dir.to_string_lossy().to_string()),
    });
    assert!(res_mp3.success, "WAV→MP3 转码失败: {:?}", res_mp3.message);
    let mp3_out = PathBuf::from(res_mp3.output_path.clone().expect("应有输出路径"));
    assert!(mp3_out.is_file(), "WAV→MP3 产物不存在: {:?}", mp3_out);
    assert!(std::fs::metadata(&mp3_out).unwrap().len() > 0, "WAV→MP3 产物为空");
    println!("✅ [格式转换] WAV→MP3 成功: {:?}", mp3_out);

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// 2. 4K/8K 超分：64×64 → 256×256 真实 RealESRGAN 推理 + 进度文案真实性断言
// ============================================================================
#[tokio::test]
async fn smoke_upscale_48k() {
    let explicit_dylib = ai_forge_lib::resolve_app_ort_dylib();
    if let Err(err) = app_ort::init_runtime(explicit_dylib.as_deref()) {
        gate_missing_assets(&format!("onnxruntime.dll 初始化失败: {err}"));
        return;
    }

    let model_path = resolve_models_base_dir()
        .join("service-upscale")
        .join("RealESRGAN_x4plus.onnx");
    if !model_path.is_file() {
        gate_missing_assets(&format!(
            "模型缺失: {} (可设 AI_FORGE_MODELS_DIR 指向已下载模型目录)",
            model_path.display()
        ));
        return;
    }

    // 参考模型：实测本次会话真实生效的 EP，用于断言进度文案不撒谎。
    // 参考模型与流水线内部模型走同一 `open_session_auto` 路径，EP 判定确定性一致。
    let reference =
        service_upscale::RealESRGANModel::new(&model_path, 4).expect("参考超分模型初始化失败");
    let expected_tag = reference.ep_tag();
    let expected_wording = reference.ep_progress_label();
    drop(reference);

    let probe = app_ort::probe_cuda();
    let dir = smoke_dir("upscale");
    let input_path = dir.join("input_64.png");
    write_test_png(&input_path, 64);
    let output_path = dir.join("output_256.png");

    let task = upscale_48k::UpscaleTask {
        input_path: input_path.to_string_lossy().to_string(),
        output_path: output_path.to_string_lossy().to_string(),
        model_path: Some(model_path.to_string_lossy().to_string()),
        target_scale: Some(4.0),
        max_output_side: Some(3840),
        tile_size: Some(256),
        tile_pad: Some(10),
    };

    let vram_guard = Arc::new(VramTokenGuard::for_desktop_auto(probe.usable));
    let messages: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = messages.clone();

    let t0 = Instant::now();
    let result = Upscale48kTool::execute(task, vram_guard, Some(move |cur: usize, total: usize, msg: &str| {
        sink.lock().unwrap_or_else(|p| p.into_inner()).push(format!("{cur}/{total} {msg}"));
    }))
    .await
    .expect("超分任务执行失败");
    let elapsed = t0.elapsed();

    assert!(result.success, "超分结果 success=false: {:?}", result);
    assert_eq!(result.output_size, (256, 256), "64×64 走 4x 必须输出 256×256");

    let out_img = image::open(&output_path).expect("打开超分产物失败");
    assert_eq!(
        (out_img.width(), out_img.height()),
        (256, 256),
        "产物物理尺寸必须真实为 256×256"
    );

    // 进度文案真实性：必须出现与实测 EP 一致的诚实文案，且绝不许出现写死的 "RTX"。
    let collected = messages.lock().unwrap_or_else(|p| p.into_inner());
    assert!(
        collected.iter().any(|m| m.contains(expected_wording)),
        "进度文案必须包含实测 EP 文案 '{expected_wording}'，实际收集到: {collected:?}"
    );
    assert!(
        !collected.iter().any(|m| m.contains("RTX")),
        "进度文案禁止写死 RTX 显卡（实际收集到: {collected:?}）"
    );

    println!(
        "✅ [超分冒烟] EP={expected_tag} (CUDA 探测 usable={}, 原因={:?}) | 64×64→256×256 | \
         耗时 {:.2} s | 切块 {} 块 | 进度文案样例: {:?}",
        probe.usable,
        probe.reason,
        elapsed.as_secs_f64(),
        result.total_tiles,
        collected.first()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// 3. PDF 解析：手工装配最小矢量 PDF → pdfium.dll + 文档解析链路 → 非空 Markdown
// ============================================================================
#[tokio::test]
async fn smoke_pdf_parse() {
    if resolve_pdfium_dll().is_none() {
        gate_missing_assets("pdfium.dll 未找到 (可设 PDFIUM_PATH 指向内置 bin)");
        return;
    }

    let layout_model = resolve_models_base_dir()
        .join("service-layout")
        .join("PP-DocLayoutV3.onnx");
    if !layout_model.is_file() {
        gate_missing_assets(&format!("版面模型缺失: {}", layout_model.display()));
        return;
    }

    let explicit_dylib = ai_forge_lib::resolve_app_ort_dylib();
    if let Err(err) = app_ort::init_runtime(explicit_dylib.as_deref()) {
        gate_missing_assets(&format!("onnxruntime.dll 初始化失败: {err}"));
        return;
    }

    let dir = smoke_dir("pdf");
    let pdf_path = dir.join("smoke_minimal.pdf");
    build_minimal_text_pdf(
        &pdf_path,
        &[
            "Hello AI-Forge PDF smoke test",
            "This document is generated by the automated E2E suite.",
        ],
    );

    let out_dir = dir.join("parsed");
    let t0 = Instant::now();
    let result = PdfParseService::run_parse(
        &pdf_path.to_string_lossy(),
        &out_dir,
        None,
        Some(|cur: usize, total: usize, msg: &str| {
            println!("   [PDF 进度 {cur}/{total}] {msg}")
        }),
    )
    .await
    .expect("PDF 解析链路执行失败");

    assert!(result.success, "PDF 解析 success=false: {:?}", result.error);
    assert!(
        !result.markdown.trim().is_empty(),
        "Markdown 产物不能为空 (route={})",
        result.route_label
    );
    assert!(
        Path::new(&result.output_md_path).is_file(),
        "Markdown 产物文件不存在: {}",
        result.output_md_path
    );

    println!(
        "✅ [PDF 冒烟] 路由: {} | Markdown {} 字符 | 耗时 {:.2} s | 产物: {}",
        result.route_label,
        result.markdown.trim().len(),
        t0.elapsed().as_secs_f64(),
        result.output_md_path
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// 4. 离线高精翻译：1 句真实文本走 ai-forge-translate-worker.exe + Hy-MT2 GGUF
// ============================================================================
#[tokio::test]
async fn smoke_translation() {
    if resolve_translate_worker_binary().is_none() {
        gate_missing_assets(
            "ai-forge-translate-worker.exe 未找到 (可设 AI_FORGE_TRANSLATE_WORKER_PATH)",
        );
        return;
    }

    let gguf_path = resolve_models_base_dir()
        .join("service-translation")
        .join("Hy-MT2-1.8B-Q4.gguf");
    if !gguf_path.is_file() {
        gate_missing_assets(&format!("翻译模型缺失: {}", gguf_path.display()));
        return;
    }

    let task = TranslationTask {
        texts: vec!["Hello world.".to_string()],
        source_lang: None,
        target_lang: "Chinese".to_string(),
        style: None,
        output_file_path: None,
    };

    let progress: TranslationProgressCallback = Arc::new(|current: usize, total: usize, msg: &str| {
        println!("   [翻译进度 {current}/{total}] {msg}");
    });

    let t0 = Instant::now();
    let result = TranslationTool::execute(task, None, None, Some(progress))
        .await
        .expect("翻译任务执行失败");

    assert!(result.success, "翻译 success=false: {:?}", result.error);
    assert_eq!(result.translations.len(), 1, "1 句输入必须产出 1 条译文");
    assert!(
        !result.translations[0].trim().is_empty(),
        "译文不能为空 (原句 'Hello world.')"
    );

    println!(
        "✅ [翻译冒烟] 'Hello world.' → '{}' | 耗时 {:.2} s",
        result.translations[0].trim(),
        t0.elapsed().as_secs_f64()
    );
}

// ============================================================================
// 5. 视频字幕：ffmpeg 生成 2 秒音视频样本 → 探针 + MOSS ASR 流水线收敛不崩溃
// ============================================================================
#[tokio::test]
async fn smoke_video_subtitle() {
    if resolve_ffmpeg_binary().is_none() {
        gate_missing_assets("ffmpeg.exe 未找到 (可设 FFMPEG_PATH 指向内置 bin)");
        return;
    }
    if resolve_ffprobe_binary().is_none() {
        gate_missing_assets("ffprobe.exe 未找到 (可设 FFPROBE_PATH 指向内置 bin)");
        return;
    }
    if resolve_translate_worker_binary().is_none() {
        gate_missing_assets(
            "ai-forge-translate-worker.exe 未找到 (可设 AI_FORGE_TRANSLATE_WORKER_PATH)",
        );
        return;
    }

    let moss_gguf = resolve_models_base_dir()
        .join("service-asr")
        .join("MOSS-Transcribe-Diarize-Q5_K_M.gguf");
    if !moss_gguf.is_file() {
        gate_missing_assets(&format!("ASR 模型缺失: {}", moss_gguf.display()));
        return;
    }

    let dir = smoke_dir("video");
    let sample_path = dir.join("smoke_sample_2s.mp4");

    // 2 秒样本：纯色画面 + 440Hz 正弦音频（无真实人声，ASR 链路照常全量跑通）
    let ffmpeg_bin = resolve_ffmpeg_binary().expect("已在门禁中确认 ffmpeg 存在");
    let mut cmd = std::process::Command::new(&ffmpeg_bin);
    no_window(&mut cmd);
    let gen = cmd
        .args([
            "-y",
            "-hide_banner",
            "-f", "lavfi",
            "-i", "color=c=0x101010:s=320x240:r=10:d=2",
            "-f", "lavfi",
            "-i", "sine=frequency=440:duration=2",
            "-c:v", "libx264",
            "-preset", "ultrafast",
            "-pix_fmt", "yuv420p",
            "-c:a", "aac",
            "-shortest",
        ])
        .arg(&sample_path)
        .output()
        .expect("启动 ffmpeg 生成测试样本失败");
    assert!(
        gen.status.success() && sample_path.is_file(),
        "ffmpeg 生成 2 秒测试样本失败: {}",
        String::from_utf8_lossy(&gen.stderr)
    );
    println!("✅ [视频冒烟] 2 秒测试样本生成: {:?}", sample_path);

    // 探针链路：真实 ffprobe 解析产物轨道
    let probe = VideoProbeService::probe(&sample_path)
        .await
        .expect("视频探针探测失败");
    assert!(probe.has_audio, "测试样本必须含音轨");
    assert!(
        (0.5..5.0).contains(&probe.duration_sec),
        "探针时长必须在 2 秒样本的合理区间，实际: {}",
        probe.duration_sec
    );
    println!(
        "✅ [视频冒烟] 探针: {}x{} | {} s | 音轨 {} 条 | 推荐形态: {:?}",
        probe.width, probe.height, probe.duration_sec, probe.audio_streams_count, probe.recommended_mode
    );

    let options = VideoSubtitleOptions {
        video_path: sample_path.to_string_lossy().to_string(),
        output_dir: Some(dir.to_string_lossy().to_string()),
        target_lang: "Chinese".to_string(),
        display_mode: DisplayMode::TargetOnly,
        show_speaker: false,
        font_size_multiplier: 1.0,
        output_mode: OutputMode::SoftMkv,
        hotwords: None,
        glossary: None,
        source_kind: None,
        subtitle_stream_index: None,
        mask_hardsub: false,
    };

    let cancel_token = Arc::new(AtomicBool::new(false));
    let progress: SubtitleProgressCallback = Arc::new(|current: usize, total: usize, msg: &str| {
        println!("   [视频字幕进度 {current}/{total}] {msg}");
    });

    let t0 = Instant::now();
    let outcome =
        VideoSubtitleTool::run_pipeline_with_progress(options, None, cancel_token, Some(progress))
            .await;

    match outcome {
        Ok(result) => {
            assert!(result.success, "字幕流水线 success=false: {:?}", result.error);
            assert!(
                Path::new(&result.srt_path).is_file(),
                "SRT 产物不存在: {}",
                result.srt_path
            );
            assert!(
                Path::new(&result.output_video_path).is_file(),
                "封装视频产物不存在: {}",
                result.output_video_path
            );
            println!(
                "✅ [视频冒烟] ASR+翻译全链路收敛: {} 段字幕 | 耗时 {:.2} s | 产物: {}",
                result.total_segments,
                t0.elapsed().as_secs_f64(),
                result.output_video_path
            );
        }
        Err(err) => {
            // 正弦波样本不含真实人声：流水线按契约显式收敛在「未识别出语音台词」，
            // 这属于正常收敛不崩溃；其它任何报错都是不可接受的失控失败。
            assert!(
                err.contains("未识别出任何语音台词"),
                "视频字幕流水线出现非预期报错（正常收敛只允许『无语音台词』）: {err}"
            );
            println!("⚠️ [视频冒烟] 正弦波样本无真实语音，流水线按契约显式收敛: {err}");
        }
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// ============================================================================
// 6. PDF 解析（扫描轨）：build_images_pdf 纯位图页 → DeepTrack 真实触发
//    PP-DocLayoutV3（OrtScaleAwareInfer）+ PP-OCRv6 + service-doc-parse 链路
// ============================================================================
#[tokio::test]
async fn smoke_pdf_scanned_parse() {
    if resolve_pdfium_dll().is_none() {
        gate_missing_assets("pdfium.dll 未找到 (可设 PDFIUM_PATH 指向内置 bin)");
        return;
    }

    let models_root = resolve_models_base_dir();
    let layout_model = models_root
        .join("service-layout")
        .join("PP-DocLayoutV3.onnx");
    if !layout_model.is_file() {
        gate_missing_assets(&format!("版面模型缺失: {}", layout_model.display()));
        return;
    }

    // 深轨无条件加载 OCR 引擎（OcrService::default_engine），三个资产缺一不可。
    let ocr_dir = models_root.join("service-ocr").join("PP-OCRv6_small");
    for (label, path) in [
        ("det 模型", ocr_dir.join("pp-ocrv6_small_det.onnx")),
        ("rec 模型", ocr_dir.join("pp-ocrv6_small_rec.onnx")),
        ("字符词表", ocr_dir.join("ppocrv6_dict.txt")),
    ] {
        if !path.is_file() {
            gate_missing_assets(&format!("OCR {label}缺失: {}", path.display()));
            return;
        }
    }

    let explicit_dylib = ai_forge_lib::resolve_app_ort_dylib();
    if let Err(err) = app_ort::init_runtime(explicit_dylib.as_deref()) {
        gate_missing_assets(&format!("onnxruntime.dll 初始化失败: {err}"));
        return;
    }

    // 400×400 白底 + 中央深灰块：纯位图页（矢量字数恒为 0），
    // 路由探针必然判 DeepTrackGpu，真实触发版面检测 + OCR 全链路。
    let side = 400u32;
    let mut rgb = vec![255u8; (side as usize) * (side as usize) * 3];
    for y in 100..300 {
        for x in 100..300 {
            let base = ((y * side + x) * 3) as usize;
            rgb[base] = 40;
            rgb[base + 1] = 40;
            rgb[base + 2] = 40;
        }
    }

    let dir = smoke_dir("pdf-scanned");
    let pdf_path = dir.join("smoke_scanned.pdf");
    let page = service_converter::image::pdf::ImagePageInput {
        width: side,
        height: side,
        rgb_data: &rgb,
    };
    let pdf_bytes = service_converter::image::pdf::build_images_pdf(&[page])
        .expect("生成扫描版测试 PDF 失败");
    std::fs::write(&pdf_path, pdf_bytes).expect("写入扫描版测试 PDF 失败");

    let out_dir = dir.join("parsed");
    let t0 = Instant::now();
    let result = PdfParseService::run_parse(
        &pdf_path.to_string_lossy(),
        &out_dir,
        None,
        Some(|cur: usize, total: usize, msg: &str| {
            println!("   [PDF 扫描轨进度 {cur}/{total}] {msg}")
        }),
    )
    .await
    .expect("PDF 扫描轨解析链路执行失败（dtype 崩溃或链路失控）");

    assert!(result.success, "PDF 扫描轨解析 success=false: {:?}", result.error);
    assert!(
        result.route_label.contains("扫描轨 (1页)"),
        "纯位图页必须路由到扫描轨，实际: {}",
        result.route_label
    );
    assert!(
        result.route_label.contains("矢量轨 (0页)"),
        "纯位图页不得产生矢量轨页数，实际: {}",
        result.route_label
    );
    // dtype 崩溃显式阻断：整条链路不得泄漏混合 f32/i32 抽取错误。
    let error_text = result.error.unwrap_or_default();
    assert!(
        !error_text.contains("Cannot extract Tensor"),
        "dtype 抽取崩溃泄漏: {error_text}"
    );

    println!(
        "✅ [PDF 扫描轨冒烟] 路由: {} | Markdown {} 字符 | 耗时 {:.2} s | 产物: {}",
        result.route_label,
        result.markdown.trim().len(),
        t0.elapsed().as_secs_f64(),
        result.output_md_path
    );

    let _ = std::fs::remove_dir_all(&dir);
}