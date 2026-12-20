use crate::contracts::{FormulaConfig, FormulaResult};
use crate::postprocess::normalize_latex;
use crate::preprocess::FormulaPreprocessor;
use app_ort::{for_control_flow_config, parse_device_config, OrtI64Infer};
use image::RgbImage;
use shared_contracts::paths::resolve_models_base_dir;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;
use tokenizers::Tokenizer;

/// 引擎缓存：初始化失败也进缓存（克隆错误串返回给调用方），
/// 绝不 `panic!` 阻断主程序——缺模型 / 缺词表是用户可恢复状态。
static FORMULA_ENGINE: OnceLock<Result<Mutex<FormulaEngine>, String>> = OnceLock::new();

struct FormulaEngine {
    /// PP-FormulaNet-S 输出为 INT64 token 序列，走原生 i64 抽取会话。
    infer: OrtI64Infer,
    tokenizer: Tokenizer,
    sos_token_id: i64,
    eos_token_id: i64,
}

pub struct FormulaService;

impl FormulaService {
    /// 公式模型寻址：统一从模型基准区拼子路径，零开发机绝对路径。
    pub fn resolve_model_path() -> PathBuf {
        let base_dir = resolve_models_base_dir();
        let candidates = [
            base_dir.join("service-formula").join("PP-FormulaNet-S.onnx"),
            base_dir.join("service-formula").join("model.onnx"),
            base_dir
                .join("tool-pdf-parse")
                .join("PP-FormulaNet-S")
                .join("model.onnx"),
        ];
        let primary = candidates[0].clone();
        candidates
            .into_iter()
            .find(|candidate| candidate.is_file())
            .unwrap_or(primary)
    }

    pub fn resolve_tokenizer_path() -> PathBuf {
        let base_dir = resolve_models_base_dir();
        let candidates = [
            base_dir.join("service-formula").join("tokenizer.json"),
            base_dir
                .join("tool-pdf-parse")
                .join("PP-FormulaNet-S")
                .join("tokenizer.json"),
        ];
        let primary = candidates[0].clone();
        candidates
            .into_iter()
            .find(|candidate| candidate.is_file())
            .unwrap_or(primary)
    }

    fn extract_special_tokens(tokenizer: &Tokenizer) -> (i64, i64) {
        let bos_candidates = ["<s>", "[BOS]", "<bos>", "[CLS]"];
        let eos_candidates = ["</s>", "[EOS]", "<eos>", "[SEP]"];

        let sos_id = bos_candidates
            .iter()
            .find_map(|&token| tokenizer.token_to_id(token))
            .map(|id| id as i64)
            .unwrap_or(0);

        let eos_id = eos_candidates
            .iter()
            .find_map(|&token| tokenizer.token_to_id(token))
            .map(|id| id as i64)
            .unwrap_or(2);

        (sos_id, eos_id)
    }

    fn build_engine(device_override: Option<&str>) -> Result<Mutex<FormulaEngine>, String> {
        let model_path = Self::resolve_model_path();
        if !model_path.exists() {
            return Err(format!("ONNX 公式模型物理文件不存在: {model_path:?}"));
        }

        let tokenizer_path = Self::resolve_tokenizer_path();
        if !tokenizer_path.exists() {
            return Err(format!("FastTokenizer 物理文件不存在: {tokenizer_path:?}"));
        }

        let tokenizer = Tokenizer::from_file(&tokenizer_path)
            .map_err(|e| format!("加载 FastTokenizer 失败 ({tokenizer_path:?}): {e}"))?;
        let (sos_token_id, eos_token_id) = Self::extract_special_tokens(&tokenizer);

        // 控制流类模型（含 if/loop 子图）必须走 CPU 分区；显式设备串解析失败即显式报错，
        // 不做静默回退。
        //
        // 实测裁决（工单 #10B 任务 1.3，RTX 3060 / 驱动 CUDA 13.1 / PP-FormulaNet-S）：
        // CUDA:0 会话可建图但推理中位 2209 ms vs CPU 54 ms（慢 ≈40×），且输出序列
        // 不一致（[1,1026] vs CPU [1,9]，控制流子图在 CUDA EP 下行为漂移）。
        // 故默认通道保持纯 CPU；复现命令见 tests/formula_cuda_probe.rs。
        let onnx_config = if let Some(dev) = device_override {
            parse_device_config(dev)
                .map_err(|e| format!("设备串 '{dev}' 解析失败: {e}"))?
        } else {
            for_control_flow_config()
        };

        let infer = OrtI64Infer::new_with_config(&model_path, onnx_config)
            .map_err(|e| format!("创建 ONNX 公式推理 Session 失败 ({model_path:?}): {e}"))?;

        Ok(Mutex::new(FormulaEngine {
            infer,
            tokenizer,
            sos_token_id,
            eos_token_id,
        }))
    }

    pub fn recognize_crop(
        image: &RgbImage,
        config: Option<FormulaConfig>,
        device_override: Option<&str>,
    ) -> Result<FormulaResult, String> {
        let t0 = Instant::now();

        let engine_result = FORMULA_ENGINE.get_or_init(|| Self::build_engine(device_override));
        let engine_mutex = engine_result
            .as_ref()
            .map_err(|err| err.clone())?;

        let mut engine = engine_mutex
            .lock()
            .map_err(|e| format!("FormulaEngine 互斥锁竞争异常: {e}"))?;

        let cfg = config.unwrap_or_default();
        let preprocessor = FormulaPreprocessor::new(cfg);
        let batch_tensor = preprocessor.preprocess_batch(std::slice::from_ref(image))?;

        let token_ids_2d = engine
            .infer
            .infer_array2_i64(&batch_tensor)
            .map_err(|e| format!("ONNX 矩阵推导失败: {e}"))?;

        let row = token_ids_2d.index_axis(ndarray::Axis(0), 0);
        let raw_slice: Vec<i64> = row.iter().copied().collect();
        let vocab_size = engine.tokenizer.get_vocab_size(true) as u32;

        let tokens_to_decode: Vec<u32> = raw_slice
            .iter()
            .copied()
            .take_while(|&id| id != engine.eos_token_id)
            .filter(|&id| id > 0 && id != engine.sos_token_id)
            .map(|id| id as u32)
            .filter(|&id| id < vocab_size)
            .collect();

        let raw_text = engine
            .tokenizer
            .decode(&tokens_to_decode, true)
            .map_err(|e| format!("FastTokenizer 解码失败: {e}"))?;

        let clean_latex = normalize_latex(&raw_text);
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

        Ok(FormulaResult {
            latex: clean_latex,
            raw_token_ids: tokens_to_decode,
            elapsed_ms,
        })
    }
}