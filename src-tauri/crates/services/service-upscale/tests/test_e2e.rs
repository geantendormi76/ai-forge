//! 8K 超分端到端白盒打靶。
//!
//! 资产门禁（对齐 `vne-sdk` 规范）：`RealESRGAN_x4plus.onnx`（约 64 MB）与
//! `onnxruntime.dll` 都不进 Git，干净 clone / 客户机上必然缺。默认**优雅跳过**（打印
//! `[skip]` 并返回，绝不假红），置 `AI_FORGE_REQUIRE_ASSETS=1` 时恢复**硬失败**语义，
//! 供 CI 与发版前自检把「缺资产」暴露成红灯。

use service_upscale::{RealESRGANModel, UpscaleService, UpscaleTask};
use shared_contracts::paths::{resolve_test_data_dir, resolve_test_output_dir};
use std::time::Instant;
use tracing_subscriber::EnvFilter;

/// 资产门禁开关：置 `"1"` 时缺模型 / 缺 ORT 直接硬失败。
const ENV_REQUIRE_ASSETS: &str = "AI_FORGE_REQUIRE_ASSETS";

/// 缺资产时的统一出口：门禁开启则断言失败（红），否则打印 `[skip]` 后正常返回。
fn gate_missing_assets(detail: &str) {
    let enforced = std::env::var(ENV_REQUIRE_ASSETS)
        .map(|v| v.trim() == "1")
        .unwrap_or(false);
    let msg = format!(
        "[skip] 超分白盒打靶缺少外部资产 ({detail})，已优雅跳过 \
         (置 {ENV_REQUIRE_ASSETS}=1 可改为硬失败)"
    );
    assert!(!enforced, "{msg}");
    eprintln!("{msg}");
}

#[tokio::test]
async fn test_upscale_whitebox_diagnostics() {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| EnvFilter::new("info,ort=warn,service_upscale=info")),
        )
        .try_init();

    // 🛡️ 节点 0: 在任何 ORT 接口调用前初始化进程级运行时（探测 onnxruntime.dll 与 CUDA 目录）。
    // 探测失败即视为资产不齐：默认跳过，门禁开启时硬失败。
    if let Err(err) = app_ort::init_runtime(None) {
        gate_missing_assets(&format!("onnxruntime.dll 初始化失败: {err}"));
        return;
    }

    let model_path = UpscaleService::resolve_default_model_path();
    if !model_path.is_file() {
        gate_missing_assets(&format!(
            "模型缺失: {}（可用 AI_FORGE_MODELS_DIR 指向已下载模型目录）",
            model_path.display()
        ));
        return;
    }

    println!("\n======================================================================");
    println!("🚀 [8K 超分 GPU 满血白盒测试点火启动]");
    println!("  模型路径: {}", model_path.display());

    let t_load = Instant::now();
    let mut model = RealESRGANModel::new(&model_path, 4).expect("初始化 RealESRGANModel 失败");
    println!("⏱️ 模型加载与 Session 创建耗时: {:.2} ms", t_load.elapsed().as_secs_f64() * 1000.0);

    let dummy_img = image::DynamicImage::new_rgb8(276, 276);
    let t_inf = Instant::now();
    let out = model.forward_tile(&dummy_img).expect("单块推理失败");
    let inf_ms = t_inf.elapsed().as_secs_f64() * 1000.0;
    println!("✅ 单块 GPU 硬件推演完成 (尺寸: {}x{}), 耗时: {:.2} ms", out.width(), out.height(), inf_ms);
    println!("======================================================================\n");

    // 真实输入图只来自显式测试夹具目录；未配置时只跑合成图白盒断言
    let in_path = resolve_test_data_dir()
        .map(|root| root.join("input").join("service-upscale").join("1.png"));
    if let Some(in_path) = in_path.filter(|p| p.is_file()) {
        let out_dir = resolve_test_output_dir("service-upscale");
        let out_path = out_dir.join("whitebox_out_1.png");
        let task = UpscaleTask {
            input_path: in_path.to_string_lossy().to_string(),
            output_path: out_path.to_string_lossy().to_string(),
            model_path: None,
            target_scale: Some(4.0),
            max_output_side: Some(3840),
            tile_size: Some(256),
            tile_pad: Some(10),
        };
        let res = UpscaleService::run_upscale(&task, None, Some(|cur, total, msg: &str| {
            println!("   [进度 {}/{}] {}", cur, total, msg);
        }))
        .await
        .expect("任务执行失败");
        println!("🎉 真实物理图像任务完成，端到端总耗时: {} ms ({:.2} s)", res.elapsed_ms, res.elapsed_ms as f64 / 1000.0);
    }
}