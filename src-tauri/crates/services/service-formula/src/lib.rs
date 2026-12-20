pub mod contracts;
pub mod postprocess;
pub mod preprocess;
pub mod service;

pub use contracts::{FormulaConfig, FormulaResult};
pub use postprocess::{normalize_latex, FormulaPostprocessor};
pub use preprocess::FormulaPreprocessor;
pub use service::FormulaService;

#[cfg(test)]
mod tests {
    use super::*;
    use image::open;
    use shared_contracts::paths::{resolve_test_data_dir, resolve_test_output_dir};
    use std::fs;

    #[test]
    fn test_formula_pipeline_real_images() {
        // 夹具目录只由 AI_FORGE_TEST_DATA_DIR 显式给出：没夹具就显式跳过，不写死开发机路径
        let Some(fixture_dir) = resolve_test_data_dir() else {
            println!("⚠️ [跳过] 未设置 AI_FORGE_TEST_DATA_DIR，无公式打靶夹具可用");
            return;
        };
        let fixture_dir = fixture_dir.join("fixtures").join("service-formula");
        let output_dir = resolve_test_output_dir("service-formula");
        let _ = fs::create_dir_all(&output_dir);

        println!("\n=== 🚀 [service-formula] 纯血 ONNX 4 图打靶压测启动 ===");

        for i in 1..=4 {
            let img_name = format!("{}.png", i);
            let img_path = fixture_dir.join(&img_name);
            if !img_path.exists() {
                println!("⚠️ [跳过] 测试图片不存在: {:?}", img_path);
                continue;
            }

            let img = open(&img_path).expect("读取图片失败").to_rgb8();
            let result = FormulaService::recognize_crop(&img, None, None)
                .unwrap_or_else(|e| panic!("图片 {} 识别失败: {}", img_name, e));

            println!(
                "🎯 图片 {} 识别成功 ➔ LaTeX:\n   \"{}\"\n   ⏱️ 耗时: {:.2} ms | Tokens: {}",
                img_name,
                result.latex,
                result.elapsed_ms,
                result.raw_token_ids.len()
            );

            let out_json_path = output_dir.join(format!("{}_formula.json", i));
            let json_content = serde_json::to_string_pretty(&result).unwrap();
            fs::write(&out_json_path, json_content).unwrap();
        }

        println!("💾 全部 4 张公式图打靶产物物理落盘至: {:?}", output_dir);
    }
}
