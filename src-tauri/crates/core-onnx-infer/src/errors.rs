//! ONNX 推理层统一错误类型。
//!
//! 契约：可 `Debug` 打印、可 `Clone` 透传（`runtime.rs` 要把失败结果存进 `OnceLock`）、
//! 可 `PartialEq` / `Eq` 判等，便于在测试与上层契约里直接断言错误语义。

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum OrtInferError {
    /// `onnxruntime.dll` 未找到，或 `ort::init_from` 加载 / 构建环境失败。
    #[error("ORT runtime init failed for '{path}': {reason}")]
    RuntimeInit { path: String, reason: String },

    /// ONNX 模型文件加载失败（`commit_from_file`）。
    #[error("Failed to load ONNX model at '{path}': {context}")]
    ModelLoad { path: String, context: String },

    /// 推理执行失败（`session.run` / 输出张量解包）。
    #[error("Inference execution failed for model '{model_name}': {context}")]
    Inference { model_name: String, context: String },

    /// 张量形状或数据非法。
    #[error("Invalid tensor shape or data: {0}")]
    InvalidInput(String),

    /// 非法设备串或非法线程 / 配置参数。
    #[error("Invalid ONNX session config: {0}")]
    InvalidConfig(String),

    /// 请求了当前未编译启用的 EP，或硬件 EP 初始化失败。
    #[error("Hardware execution provider error: {0}")]
    ProviderError(String),
}

pub type OrtInferResult<T> = Result<T, OrtInferError>;

#[cfg(test)]
mod tests {
    use super::{OrtInferError, OrtInferResult};

    #[test]
    fn error_is_cloneable_and_comparable() {
        let original = OrtInferError::InvalidConfig("bogus device string: 'gpu'".into());
        let cloned = original.clone();
        assert_eq!(original, cloned);

        let other = OrtInferError::InvalidConfig("bogus device string: 'tpu'".into());
        assert_ne!(original, other);
    }

    #[test]
    fn structured_variants_keep_payload_in_equality() {
        let a = OrtInferError::RuntimeInit {
            path: "bin/onnxruntime.dll".into(),
            reason: "not found".into(),
        };
        let b = OrtInferError::RuntimeInit {
            path: "bin/onnxruntime.dll".into(),
            reason: "not found".into(),
        };
        let c = OrtInferError::RuntimeInit {
            path: "bin/onnxruntime.dll".into(),
            reason: "version mismatch".into(),
        };
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a, b.clone());
    }

    #[test]
    fn display_messages_carry_context() {
        let err = OrtInferError::Inference {
            model_name: "pp-ocrv6_small_det".into(),
            context: "no output tensor returned".into(),
        };
        let text = err.to_string();
        assert!(text.contains("pp-ocrv6_small_det"), "{text}");
        assert!(text.contains("no output tensor returned"), "{text}");

        let provider = OrtInferError::ProviderError("CUDA 未编译启用".into());
        assert!(provider.to_string().contains("CUDA 未编译启用"));
    }

    #[test]
    fn result_alias_is_usable() {
        let ok: OrtInferResult<u8> = Ok(7);
        assert_eq!(ok, Ok(7));
    }
}