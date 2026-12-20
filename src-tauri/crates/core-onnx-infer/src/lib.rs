//! `core-onnx-infer` —— 进程级 ORT 运行时 + 面向视觉服务的零拷贝推理原语。
//!
//! 分层：
//! - [`runtime`]：`onnxruntime.dll` / CUDA 依赖目录的**纯函数探测** + `OnceLock` 一次性初始化，
//!   进程内只有一份 [`ort::environment::Environment`]；
//! - [`config`]：设备串严格解析、EP 选择、场景预设、硬件自适应探测与 `SessionBuilder` 构建
//!   （公共签名不泄漏 `ort` 内部类型）；
//! - [`infer`]：零拷贝推理原语 + 下游服务兼容入口；
//! - [`errors`]：可克隆、可判等的统一错误类型。
//!
//! ## Feature 隔离
//!
//! `default = ["cuda"]`；`cuda` / `directml` / `tensorrt` / `coreml` / `half` 直接透传到 `ort`。
//! 任何未编译启用的 EP 都会在**解析阶段**或**会话构建阶段**返回
//! [`OrtInferError::ProviderError`]，绝不静默回退。
//!
//! ## 设备语义
//!
//! - 显式路径：`parse_device_config` + `OrtInfer::new` —— 要 GPU 就严格要求 GPU；
//! - 自适应路径：`OrtSessionConfig::auto_detect` + `OrtInfer::new_auto` —— 探测不到 GPU
//!   就落 CPU，并在 GPU 会话创建失败时显式重试一次 CPU。

pub mod config;
pub mod errors;
pub mod infer;
pub mod runtime;

pub use config::{
    CudaProbe, CudaSearchAlgo, OptLevel, OrtExecutionProvider, OrtSessionConfig, parse_device_config,
    probe_cuda,
};
pub use errors::{OrtInferError, OrtInferResult};
pub use infer::OrtInfer;
pub use runtime::{
    RuntimeHandle, RuntimeInfo, init_runtime, resolve_cuda_dll_dir, resolve_ort_dylib,
    runtime_info, shared_environment,
};