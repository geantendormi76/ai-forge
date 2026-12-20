//! PP-FormulaNet-S 的 CUDA / CPU 实测对表探针（环境变量门控）。
//!
//! 用途：工单 #10B 任务 1.3 要求「以实测为准」决定 `service-formula` 默认通道走
//! `open_auto`（GPU 自适应）还是保留纯 CPU。本测试不改变任何生产代码，只打印
//! 两种 EP 下会话创建与推理的真实耗时，供人读后裁决。
//!
//! 运行前置：
//! - `AI_FORGE_FORMULA_CUDA_PROBE_MODEL` = PP-FormulaNet-S.onnx 物理路径；
//! - `ORT_DYLIB_PATH` = onnxruntime.dll 路径（或让 `resolve_ort_dylib` 祖先回溯命中）；
//! - `cargo test -p service-formula --test formula_cuda_probe -- --nocapture`。
//!
//! 干净 clone / 无模型 CI 上打印 `[skip]` 后直接返回，绝不假红。

use app_ort::{
    for_control_flow_config, probe_gpu_hardware, OrtExecutionProvider, OrtI64Infer,
    OrtSessionConfig,
};
use image::RgbImage;
use service_formula::FormulaPreprocessor;
use std::time::Instant;

/// 构造一张「有内容的」测试图：白底 + 中部深色矩形块（模拟公式墨迹）。
fn synthetic_formula_image() -> RgbImage {
    let mut img = RgbImage::from_pixel(640, 120, image::Rgb([255, 255, 255]));
    for y in 30..90 {
        for x in 40..600 {
            img.put_pixel(x, y, image::Rgb([20, 20, 20]));
        }
    }
    img
}

fn bench_infer(label: &str, model: &std::path::Path, config: OrtSessionConfig, input: &ndarray::Array4<f32>) {
    let t_create = Instant::now();
    let mut infer = match OrtI64Infer::new_with_config(model, config) {
        Ok(infer) => infer,
        Err(err) => {
            println!("[{label}] 会话创建失败: {err}");
            return;
        }
    };
    let create_ms = t_create.elapsed().as_secs_f64() * 1000.0;

    // 预热一次（首个 Session 建图/引擎搜索的一次性代价不计入对表）。
    if let Err(err) = infer.infer_array2_i64(input) {
        println!("[{label}] 预热推理失败: {err}");
        return;
    }

    let mut samples_ms: Vec<f64> = Vec::new();
    for _ in 0..5 {
        let t0 = Instant::now();
        match infer.infer_array2_i64(input) {
            Ok(out) => {
                samples_ms.push(t0.elapsed().as_secs_f64() * 1000.0);
                println!("[{label}] 单次推理 ok，输出 shape={:?} tokens={}", out.shape(), out.shape()[1]);
            }
            Err(err) => {
                println!("[{label}] 推理失败: {err}");
                return;
            }
        }
    }
    let median = {
        let mut sorted = samples_ms.clone();
        sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        sorted[sorted.len() / 2]
    };
    println!(
        "[{label}] 建图 {create_ms:.1} ms；5 次推理中位 {median:.1} ms；样本 {:?}",
        samples_ms.iter().map(|v| v.round() as u64).collect::<Vec<_>>()
    );
}

#[test]
fn formula_cuda_vs_cpu_probe() {
    let Ok(raw_model) = std::env::var("AI_FORGE_FORMULA_CUDA_PROBE_MODEL") else {
        println!("[skip] 未设置 AI_FORGE_FORMULA_CUDA_PROBE_MODEL，跳过 CUDA 实测探针");
        return;
    };
    let model_path = std::path::PathBuf::from(raw_model.trim());
    if !model_path.is_file() {
        println!("[skip] 模型文件不存在: {}", model_path.display());
        return;
    }

    if let Err(err) = app_ort::init_runtime(None) {
        println!("[skip] ORT 运行时初始化失败（检查 ORT_DYLIB_PATH）: {err}");
        return;
    }

    println!("probe_gpu_hardware() = {:?}", probe_gpu_hardware());

    let input = FormulaPreprocessor::new(Default::default())
        .preprocess_batch(&[synthetic_formula_image()])
        .expect("合成公式图预处理失败");
    println!("输入张量 shape = {:?}", input.shape());

    // 对表 A：显式 CUDA:0（动态 batch 预设，与 open_auto 命中 CUDA 时同构）。
    bench_infer(
        "CUDA",
        &model_path,
        OrtSessionConfig::for_dynamic_batch(OrtExecutionProvider::CUDA { device_id: 0 }),
        &input,
    );

    // 对表 B：纯 CPU（现行 for_control_flow_config 通道）。
    bench_infer("CPU", &model_path, for_control_flow_config(), &input);

    // 对表 C：硬件自适应 open_auto（若 CUDA 建图失败会自动落 CPU 重试）。
    let t0 = Instant::now();
    match OrtI64Infer::open_auto(&model_path) {
        Ok(mut infer) => {
            let create = t0.elapsed();
            let t1 = Instant::now();
            match infer.infer_array2_i64(&input) {
                Ok(out) => println!(
                    "[open_auto] 建图 {:.1} ms；首推 {:.1} ms，输出 shape={:?}",
                    create.as_secs_f64() * 1000.0,
                    t1.elapsed().as_secs_f64() * 1000.0,
                    out.shape()
                ),
                Err(err) => println!("[open_auto] 首推失败: {err}"),
            }
        }
        Err(err) => println!("[open_auto] 会话创建失败: {err}"),
    }
}