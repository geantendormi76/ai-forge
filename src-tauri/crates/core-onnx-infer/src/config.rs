//! ONNX 会话配置：设备串解析、EP 选择、场景预设、硬件自适应与 `SessionBuilder` 构建。
//!
//! 公共签名**不泄漏 `ort` 内部类型**：`GraphOptimizationLevel` / `ConvAlgorithmSearch`
//! 分别被 [`OptLevel`] / [`CudaSearchAlgo`] 封在内部，只有构建会话时才做一次映射。
//!
//! 两套入口并存，语义严格区分：
//! - [`parse_device_config`] / [`OrtSessionConfig::build_session_builder`]：**显式**语义——
//!   要 CUDA 而环境不具备就返回 `Err`，绝不静默降级骗人；
//! - [`OrtSessionConfig::auto_detect`] / [`probe_cuda`]：**自适应**语义——探测不到 GPU 时
//!   显式记日志并落到 CPU，用于「普通笔记本不闪退」的商业适配层。

use std::path::{Path, PathBuf};

use ort::ep::ExecutionProviderDispatch;
use ort::session::builder::SessionBuilder;

use crate::errors::OrtInferError;
use crate::runtime::{resolve_cuda_dll_dir, resolve_ort_dylib};

/// ORT 的 CUDA EP 原生插件文件名（Windows）。
#[cfg(target_os = "windows")]
const CUDA_EP_PLUGIN: &str = "onnxruntime_providers_cuda.dll";
#[cfg(not(target_os = "windows"))]
const CUDA_EP_PLUGIN: &str = "libonnxruntime_providers_cuda.so";

/// NVIDIA 内核态驱动入口（Windows）。缺失即代表没有可用的 NVIDIA 驱动栈。
#[cfg(target_os = "windows")]
const NVCUDA_DRIVER: &str = r"C:\Windows\System32\nvcuda.dll";

/// 图优化级别（与 `ort` 的 `GraphOptimizationLevel` 一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OptLevel {
    /// 关闭全部图优化。
    Disable,
    /// 语义保持型重写（常量折叠 / 冗余节点消除）。
    Level1,
    /// 在 Level1 之上开放更多重写（含部分算子融合）。
    Level2,
    /// 布局优化 + 大部分算子融合，静态图收益最大。
    Level3,
    /// 全部可用优化（含对动态图不一定安全的激进融合）。
    All,
}

impl OptLevel {
    fn to_graph_optimization_level(self) -> ort::session::builder::GraphOptimizationLevel {
        use ort::session::builder::GraphOptimizationLevel;

        match self {
            Self::Disable => GraphOptimizationLevel::Disable,
            Self::Level1 => GraphOptimizationLevel::Level1,
            Self::Level2 => GraphOptimizationLevel::Level2,
            Self::Level3 => GraphOptimizationLevel::Level3,
            Self::All => GraphOptimizationLevel::All,
        }
    }
}

/// cuDNN 卷积算法搜索策略（与 `ort::ep::cuda::ConvAlgorithmSearch` 一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CudaSearchAlgo {
    /// 交给 cuDNN 默认策略（`DEFAULT`）。
    Default,
    /// 启发式选择（`HEURISTIC`）：首帧开销小，适合分辨率频繁变化的输入。
    Heuristic,
    /// 穷举搜索（`EXHAUSTIVE`）：首帧最慢，固定分辨率下长期收益最高。
    Exhaustive,
}

impl CudaSearchAlgo {
    #[cfg(feature = "cuda")]
    fn to_conv_algorithm_search(self) -> ort::ep::cuda::ConvAlgorithmSearch {
        use ort::ep::cuda::ConvAlgorithmSearch;

        match self {
            Self::Default => ConvAlgorithmSearch::Default,
            Self::Heuristic => ConvAlgorithmSearch::Heuristic,
            Self::Exhaustive => ConvAlgorithmSearch::Exhaustive,
        }
    }
}

/// 执行提供器（EP）选择。全部变体在任何 feature 组合下都存在，
/// 「是否真的能用」由 [`OrtSessionConfig::build_session_builder`] 严格判定。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrtExecutionProvider {
    /// CPU（MLAS）。
    CPU,
    /// NVIDIA CUDA（需 `cuda` feature）。
    CUDA { device_id: i32 },
    /// DirectML（需 `directml` feature）。
    DirectML { device_id: i32 },
    /// NVIDIA TensorRT（需 `tensorrt` feature）。
    TensorRT { device_id: i32 },
    /// Apple CoreML（需 `coreml` feature）。
    CoreML,
}

impl OrtExecutionProvider {
    /// 该 EP 是否需要占用 GPU 上下文（用于会话加载互斥判定）。
    pub fn is_gpu(self) -> bool {
        !matches!(self, Self::CPU)
    }
}

/// CUDA 可用性探测结论。
///
/// 每个字段都是**实测**结果，不做乐观假设；`usable = false` 时 [`reason`] 说明缺哪一环，
/// 供 UI 诊断面板与日志直接引用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CudaProbe {
    /// 本 crate 是否编译启用了 `cuda` feature。
    pub compiled_in: bool,
    /// NVIDIA 驱动是否存在。`None` = 当前平台不做该探测（非 Windows）。
    pub driver_present: Option<bool>,
    /// 命中的 CUDA 12 依赖目录（`cublas64_12.dll` + `cublasLt64_12.dll` 同时存在）。
    pub cuda_dll_dir: Option<PathBuf>,
    /// 命中的 CUDA EP 原生插件（[`CUDA_EP_PLUGIN`]）。
    pub ep_plugin: Option<PathBuf>,
    /// 综合判定：以上全部成立才为 `true`。
    pub usable: bool,
    /// 不可用原因（可用时为空串）。
    pub reason: String,
}

/// 探测本机是否具备跑 CUDA EP 的完整条件。
///
/// 判据（全部满足才 `usable`）：
/// 1. 编译期启用 `cuda` feature；
/// 2. Windows 下 `C:\Windows\System32\nvcuda.dll` 存在；
/// 3. [`resolve_cuda_dll_dir`] 找到含 `cublas64_12.dll` + `cublasLt64_12.dll` 的目录；
/// 4. [`CUDA_EP_PLUGIN`] 与选中的 `onnxruntime.dll` 同目录，或就在上述 CUDA 目录内。
pub fn probe_cuda() -> CudaProbe {
    let compiled_in = cfg!(feature = "cuda");

    let dylib_path = resolve_ort_dylib(None);
    let dylib_dir = dylib_path.as_deref().and_then(Path::parent);
    let cuda_dll_dir = resolve_cuda_dll_dir(dylib_dir);

    #[cfg(target_os = "windows")]
    let driver_present = Some(Path::new(NVCUDA_DRIVER).is_file());
    #[cfg(not(target_os = "windows"))]
    let driver_present: Option<bool> = None;

    let ep_plugin = [dylib_dir, cuda_dll_dir.as_deref()]
        .into_iter()
        .flatten()
        .map(|dir| dir.join(CUDA_EP_PLUGIN))
        .find(|candidate| candidate.is_file());

    let mut reasons: Vec<String> = Vec::new();
    if !compiled_in {
        reasons.push("cuda feature 未编译启用".to_string());
    }
    if driver_present == Some(false) {
        reasons.push(format!("NVIDIA 驱动缺失（{NVCUDA_DRIVER} 不存在）"));
    }
    if cuda_dll_dir.is_none() {
        reasons.push("未找到 CUDA 12 依赖目录（缺 cublas64_12.dll / cublasLt64_12.dll）".to_string());
    }
    if ep_plugin.is_none() {
        reasons.push(format!("未找到 CUDA EP 插件 {CUDA_EP_PLUGIN}（应与 onnxruntime.dll 同目录）"));
    }

    let usable = reasons.is_empty();
    CudaProbe {
        compiled_in,
        driver_present,
        cuda_dll_dir,
        ep_plugin,
        usable,
        reason: reasons.join("; "),
    }
}

/// ONNX 会话配置。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OrtSessionConfig {
    /// EP 列表，按顺序注册（ORT 会按顺序尝试分区）。
    pub execution_providers: Vec<OrtExecutionProvider>,
    /// 单个算子内部并行度。
    pub intra_threads: Option<usize>,
    /// 算子之间并行度。
    pub inter_threads: Option<usize>,
    /// 是否允许算子间并行执行。
    pub parallel_execution: Option<bool>,
    /// 图优化级别。
    pub optimization_level: OptLevel,
    /// 是否启用内存复用模式（固定 shape 下显著省内存）。
    pub enable_memory_pattern: bool,
    /// CUDA 卷积算法搜索策略。
    pub cuda_conv_algo: CudaSearchAlgo,
}

impl Default for OrtSessionConfig {
    fn default() -> Self {
        // 与重构前的「通用视觉口径」对齐（Level1 / 关内存模式 / 关算子间并行）；
        // 启用 `cuda` feature 时首选 CUDA:0，否则回退 CPU——绝不选未编译的 EP。
        #[cfg(feature = "cuda")]
        let provider = OrtExecutionProvider::CUDA { device_id: 0 };
        #[cfg(not(feature = "cuda"))]
        let provider = OrtExecutionProvider::CPU;

        Self::general(provider)
    }
}

impl OrtSessionConfig {
    /// 通用口径：Level1 + 关内存模式 + 关算子间并行 + 启发式卷积寻优。
    fn general(provider: OrtExecutionProvider) -> Self {
        Self {
            execution_providers: vec![provider],
            intra_threads: None,
            inter_threads: None,
            parallel_execution: Some(false),
            optimization_level: OptLevel::Level1,
            enable_memory_pattern: false,
            cuda_conv_algo: CudaSearchAlgo::Heuristic,
        }
    }

    /// 固定分辨率视觉模型预设（检测 / 超分等尺寸固定的模型）。
    pub fn for_fixed_vision(ep: OrtExecutionProvider) -> Self {
        Self {
            execution_providers: vec![ep],
            intra_threads: None,
            inter_threads: None,
            parallel_execution: Some(false),
            optimization_level: OptLevel::Level3,
            enable_memory_pattern: !matches!(ep, OrtExecutionProvider::DirectML { .. }),
            cuda_conv_algo: CudaSearchAlgo::Exhaustive,
        }
    }

    /// 动态 batch / 变长宽桶预设（OCR 识别流等变长 shape 模型）。
    pub fn for_dynamic_batch(ep: OrtExecutionProvider) -> Self {
        Self {
            execution_providers: vec![ep],
            intra_threads: None,
            inter_threads: None,
            parallel_execution: Some(false),
            optimization_level: OptLevel::Level1,
            enable_memory_pattern: false,
            cuda_conv_algo: CudaSearchAlgo::Heuristic,
        }
    }

    /// 纯 CPU 预设（无 GPU 的机器 / 单元测试 / 兜底）。
    pub fn for_cpu() -> Self {
        Self {
            execution_providers: vec![OrtExecutionProvider::CPU],
            intra_threads: None,
            inter_threads: None,
            parallel_execution: Some(false),
            optimization_level: OptLevel::Level2,
            enable_memory_pattern: true,
            cuda_conv_algo: CudaSearchAlgo::Heuristic,
        }
    }

    /// 控制流类模型（含 if/loop 子图）必须走 CPU 分区。
    ///
    /// 保留这个名字是因为下游 `service-formula` 直接调用它；语义等同于 [`Self::for_cpu`]。
    pub fn for_control_flow() -> Self {
        Self::for_cpu()
    }

    /// 硬件自适应入口：能跑 CUDA 就用 `CUDA:0`，否则显式落回 CPU。
    ///
    /// 与 [`Self::default`] 的区别是**它探测真实硬件**，而不是无条件声明 CUDA:0——
    /// 普通笔记本上 `default()` 会让会话创建失败，而这里会记一条 `warn!` 后走 CPU。
    pub fn auto_detect() -> Self {
        let probe = probe_cuda();

        // `probe.usable` 蕴含 `compiled_in == true`，因此这段只在 cuda 特性开启时编译；
        // 特性关闭时探测恒不可用，直接落到下面的 CPU 分支（绝不在此谎称能用 GPU）。
        #[cfg(feature = "cuda")]
        if probe.usable {
            tracing::info!(
                cuda_dll_dir = ?probe.cuda_dll_dir.as_deref().map(|d| d.display().to_string()),
                ep_plugin = ?probe.ep_plugin.as_deref().map(|p| p.display().to_string()),
                "CUDA 可用，选用 CUDA EP (device_id=0)"
            );
            return Self::for_dynamic_batch(OrtExecutionProvider::CUDA { device_id: 0 });
        }

        tracing::warn!(
            reason = %probe.reason,
            driver_present = ?probe.driver_present,
            "CUDA 不可用，回退 CPU EP（普通笔记本兜底）"
        );
        Self::for_cpu()
    }

    fn has_directml(&self) -> bool {
        self.execution_providers
            .iter()
            .any(|provider| matches!(provider, OrtExecutionProvider::DirectML { .. }))
    }

    /// 生效的「算子间并行」开关：DirectML 下被强制为 `Some(false)`。
    pub fn effective_parallel_execution(&self) -> Option<bool> {
        if self.has_directml() {
            Some(false)
        } else {
            self.parallel_execution
        }
    }

    /// 生效的「内存模式」开关：DirectML 下被强制为 `false`。
    pub fn effective_memory_pattern(&self) -> bool {
        if self.has_directml() {
            false
        } else {
            self.enable_memory_pattern
        }
    }

    /// 构建已配置好的 [`SessionBuilder`]（EP 挂载失败一律返回错误，绝不静默吞掉）。
    pub fn build_session_builder(&self) -> Result<SessionBuilder, OrtInferError> {
        let environment = crate::runtime::shared_environment()?;
        let mut builder = SessionBuilder::new(environment).map_err(|err| {
            OrtInferError::InvalidConfig(format!("failed to create SessionBuilder: {err}"))
        })?;

        if self.has_directml()
            && (self.parallel_execution != Some(false) || self.enable_memory_pattern)
        {
            tracing::debug!(
                requested_parallel = ?self.parallel_execution,
                requested_memory_pattern = self.enable_memory_pattern,
                "DirectML EP 强制覆盖 parallel_execution=false / enable_memory_pattern=false"
            );
        }

        builder = builder
            .with_optimization_level(self.optimization_level.to_graph_optimization_level())
            .map_err(|err| {
                OrtInferError::InvalidConfig(format!("failed to set optimization level: {err}"))
            })?;

        if let Some(intra_threads) = self.intra_threads {
            builder = builder.with_intra_threads(intra_threads).map_err(|err| {
                OrtInferError::InvalidConfig(format!(
                    "failed to set intra_threads={intra_threads}: {err}"
                ))
            })?;
        }

        if let Some(inter_threads) = self.inter_threads {
            builder = builder.with_inter_threads(inter_threads).map_err(|err| {
                OrtInferError::InvalidConfig(format!(
                    "failed to set inter_threads={inter_threads}: {err}"
                ))
            })?;
        }

        if let Some(parallel_execution) = self.effective_parallel_execution() {
            builder = builder
                .with_parallel_execution(parallel_execution)
                .map_err(|err| {
                    OrtInferError::InvalidConfig(format!(
                        "failed to set parallel_execution={parallel_execution}: {err}"
                    ))
                })?;
        }

        let memory_pattern = self.effective_memory_pattern();
        builder = builder.with_memory_pattern(memory_pattern).map_err(|err| {
            OrtInferError::InvalidConfig(format!(
                "failed to set enable_memory_pattern={memory_pattern}: {err}"
            ))
        })?;

        let mut dispatches: Vec<ExecutionProviderDispatch> =
            Vec::with_capacity(self.execution_providers.len());
        for provider in &self.execution_providers {
            dispatches.push(self.provider_dispatch(provider)?);
        }

        if !dispatches.is_empty() {
            builder = builder
                .with_execution_providers(dispatches)
                .map_err(|err| {
                    OrtInferError::ProviderError(format!(
                        "failed to register execution providers {:?}: {err}",
                        self.execution_providers
                    ))
                })?;
        }

        tracing::debug!(
            providers = ?self.execution_providers,
            optimization_level = ?self.optimization_level,
            intra_threads = ?self.intra_threads,
            inter_threads = ?self.inter_threads,
            parallel_execution = ?self.effective_parallel_execution(),
            enable_memory_pattern = memory_pattern,
            cuda_conv_algo = ?self.cuda_conv_algo,
            "ONNX SessionBuilder configured"
        );

        Ok(builder)
    }

    fn provider_dispatch(
        &self,
        provider: &OrtExecutionProvider,
    ) -> Result<ExecutionProviderDispatch, OrtInferError> {
        match provider {
            OrtExecutionProvider::CPU => {
                tracing::debug!("ONNX EP: CPU (MLAS)");
                Ok(ort::ep::CPU::default().build())
            }
            OrtExecutionProvider::CUDA { device_id } => {
                cuda_dispatch(*device_id, self.cuda_conv_algo)
            }
            OrtExecutionProvider::DirectML { device_id } => directml_dispatch(*device_id),
            OrtExecutionProvider::TensorRT { device_id } => tensorrt_dispatch(*device_id),
            OrtExecutionProvider::CoreML => coreml_dispatch(),
        }
    }
}

fn provider_not_compiled(provider: &str, feature: &str) -> OrtInferError {
    OrtInferError::ProviderError(format!(
        "execution provider '{provider}' is not compiled in; rebuild with feature '{feature}' \
         (e.g. `--features core-onnx-infer/{feature}`)"
    ))
}

#[cfg(feature = "cuda")]
fn cuda_dispatch(
    device_id: i32,
    algo: CudaSearchAlgo,
) -> Result<ExecutionProviderDispatch, OrtInferError> {
    use ort::ep::ExecutionProvider;

    // 缺 DLL 时 ORT 会静默回退 CPU；先探一次，让「CUDA 到底可不可用」变成日志里的既成事实。
    match <ort::ep::CUDA as ExecutionProvider>::is_available() {
        Ok(true) => tracing::debug!(device_id, "CUDA execution provider available"),
        Ok(false) => tracing::warn!(
            device_id,
            "CUDA execution provider unavailable (ONNX Runtime may silently fall back to CPU)"
        ),
        Err(err) => tracing::error!(
            device_id,
            error = %err,
            "CUDA execution provider availability probe failed"
        ),
    }

    Ok(ort::ep::CUDA::default()
        .with_device_id(device_id)
        .with_conv_algorithm_search(algo.to_conv_algorithm_search())
        .build())
}

#[cfg(not(feature = "cuda"))]
fn cuda_dispatch(
    _device_id: i32,
    _algo: CudaSearchAlgo,
) -> Result<ExecutionProviderDispatch, OrtInferError> {
    Err(provider_not_compiled("CUDA", "cuda"))
}

#[cfg(feature = "directml")]
fn directml_dispatch(device_id: i32) -> Result<ExecutionProviderDispatch, OrtInferError> {
    Ok(ort::ep::DirectML::default()
        .with_device_id(device_id)
        .build())
}

#[cfg(not(feature = "directml"))]
fn directml_dispatch(_device_id: i32) -> Result<ExecutionProviderDispatch, OrtInferError> {
    Err(provider_not_compiled("DirectML", "directml"))
}

#[cfg(feature = "tensorrt")]
fn tensorrt_dispatch(device_id: i32) -> Result<ExecutionProviderDispatch, OrtInferError> {
    Ok(ort::ep::TensorRT::default()
        .with_device_id(device_id)
        .build())
}

#[cfg(not(feature = "tensorrt"))]
fn tensorrt_dispatch(_device_id: i32) -> Result<ExecutionProviderDispatch, OrtInferError> {
    Err(provider_not_compiled("TensorRT", "tensorrt"))
}

#[cfg(feature = "coreml")]
fn coreml_dispatch() -> Result<ExecutionProviderDispatch, OrtInferError> {
    Ok(ort::ep::CoreML::default().build())
}

#[cfg(not(feature = "coreml"))]
fn coreml_dispatch() -> Result<ExecutionProviderDispatch, OrtInferError> {
    Err(provider_not_compiled("CoreML", "coreml"))
}

/// 严格解析设备串。
///
/// 接受（大小写不敏感、首尾空白忽略、`N` 必须为非负 `i32`）：
/// `cpu` · `cuda` / `cuda:N` · `directml` / `directml:N` / `dml` / `dml:N` ·
/// `tensorrt` / `tensorrt:N` / `trt` / `trt:N` · `coreml`。
///
/// 规则：
/// - 请求了当前 Cargo feature 未启用的 EP → [`OrtInferError::ProviderError`]；
/// - 任何未知串 / 非法 `device_id` → [`OrtInferError::InvalidConfig`]；
/// - **绝不静默回退**（要 GPU 而没有 GPU 环境时，错误由会话创建阶段显式抛出）。
pub fn parse_device_config(device: &str) -> Result<OrtSessionConfig, OrtInferError> {
    let trimmed = device.trim();
    if trimmed.is_empty() {
        return Err(OrtInferError::InvalidConfig(
            "empty device string; expected one of cpu|cuda[:N]|directml[:N]|dml[:N]|tensorrt[:N]|trt[:N]|coreml".into(),
        ));
    }

    let lowered = trimmed.to_ascii_lowercase();
    let (name, raw_id) = match lowered.split_once(':') {
        Some((name, id)) => (name, Some(id)),
        None => (lowered.as_str(), None),
    };

    match name {
        "cpu" => {
            if raw_id.is_some() {
                return Err(OrtInferError::InvalidConfig(format!(
                    "'cpu' does not accept a device id (got '{trimmed}')"
                )));
            }
            Ok(OrtSessionConfig {
                execution_providers: vec![OrtExecutionProvider::CPU],
                ..OrtSessionConfig::default()
            })
        }
        "cuda" => {
            let device_id = parse_device_id(trimmed, raw_id)?;
            if cfg!(feature = "cuda") {
                Ok(OrtSessionConfig {
                    execution_providers: vec![OrtExecutionProvider::CUDA { device_id }],
                    ..OrtSessionConfig::default()
                })
            } else {
                Err(provider_not_compiled("CUDA", "cuda"))
            }
        }
        "directml" | "dml" => {
            let device_id = parse_device_id(trimmed, raw_id)?;
            if cfg!(feature = "directml") {
                Ok(OrtSessionConfig {
                    execution_providers: vec![OrtExecutionProvider::DirectML { device_id }],
                    ..OrtSessionConfig::default()
                })
            } else {
                Err(provider_not_compiled("DirectML", "directml"))
            }
        }
        "tensorrt" | "trt" => {
            let device_id = parse_device_id(trimmed, raw_id)?;
            if cfg!(feature = "tensorrt") {
                Ok(OrtSessionConfig {
                    execution_providers: vec![OrtExecutionProvider::TensorRT { device_id }],
                    ..OrtSessionConfig::default()
                })
            } else {
                Err(provider_not_compiled("TensorRT", "tensorrt"))
            }
        }
        "coreml" => {
            if raw_id.is_some() {
                return Err(OrtInferError::InvalidConfig(format!(
                    "'coreml' does not accept a device id (got '{trimmed}')"
                )));
            }
            if cfg!(feature = "coreml") {
                Ok(OrtSessionConfig {
                    execution_providers: vec![OrtExecutionProvider::CoreML],
                    ..OrtSessionConfig::default()
                })
            } else {
                Err(provider_not_compiled("CoreML", "coreml"))
            }
        }
        other => Err(OrtInferError::InvalidConfig(format!(
            "unknown device '{other}' (original '{trimmed}'); expected one of \
             cpu|cuda[:N]|directml[:N]|dml[:N]|tensorrt[:N]|trt[:N]|coreml"
        ))),
    }
}

fn parse_device_id(trimmed: &str, raw_id: Option<&str>) -> Result<i32, OrtInferError> {
    let Some(raw_id) = raw_id else {
        return Ok(0);
    };
    let device_id = raw_id.trim().parse::<i32>().map_err(|err| {
        OrtInferError::InvalidConfig(format!(
            "invalid device id in '{trimmed}': {err} (expected a non-negative i32)"
        ))
    })?;
    if device_id < 0 {
        return Err(OrtInferError::InvalidConfig(format!(
            "invalid device id in '{trimmed}': {device_id} (must be >= 0)"
        )));
    }
    Ok(device_id)
}

#[cfg(test)]
mod tests {
    use super::{
        CudaSearchAlgo, OptLevel, OrtExecutionProvider, OrtSessionConfig, parse_device_config,
        probe_cuda,
    };
    use crate::errors::OrtInferError;

    fn providers(config: &OrtSessionConfig) -> &[OrtExecutionProvider] {
        &config.execution_providers
    }

    #[test]
    fn cpu_device_is_parsed_strictly() {
        let config = parse_device_config("cpu").expect("cpu must parse");
        assert_eq!(providers(&config), &[OrtExecutionProvider::CPU]);

        let padded = parse_device_config("  CPU  ").expect("case/whitespace insensitive");
        assert_eq!(providers(&padded), &[OrtExecutionProvider::CPU]);

        assert!(matches!(
            parse_device_config("cpu:0"),
            Err(OrtInferError::InvalidConfig(_))
        ));
    }

    #[test]
    fn unknown_device_never_falls_back_to_cuda() {
        for bogus in [
            "", "   ", "gpu", "cuda-x", "tpu", "npu", "rocm", "cuda:0:1", "cuda:",
        ] {
            let err = parse_device_config(bogus).expect_err(bogus);
            assert!(
                matches!(err, OrtInferError::InvalidConfig(_)),
                "{bogus} => {err:?}"
            );
        }
    }

    #[test]
    fn negative_device_id_is_rejected() {
        let err = parse_device_config("cuda:-1").expect_err("negative id must fail");
        assert!(matches!(err, OrtInferError::InvalidConfig(_)), "{err:?}");
    }

    #[test]
    fn cuda_requires_feature() {
        let parsed = parse_device_config("cuda:1");
        if cfg!(feature = "cuda") {
            let config = parsed.expect("cuda feature enabled");
            assert_eq!(
                providers(&config),
                &[OrtExecutionProvider::CUDA { device_id: 1 }]
            );
        } else {
            assert!(matches!(parsed, Err(OrtInferError::ProviderError(_))));
        }
    }

    #[test]
    fn directml_aliases_and_feature_gate() {
        for alias in ["directml", "dml", "DirectML:2", " DML:2 "] {
            let parsed = parse_device_config(alias);
            if cfg!(feature = "directml") {
                let config = parsed.expect("directml feature enabled");
                let expected_id = if alias.contains('2') { 2 } else { 0 };
                assert_eq!(
                    providers(&config),
                    &[OrtExecutionProvider::DirectML { device_id: expected_id }],
                    "{alias}"
                );
            } else {
                assert!(
                    matches!(parsed, Err(OrtInferError::ProviderError(_))),
                    "{alias}"
                );
            }
        }
    }

    #[test]
    fn preset_fields_are_wired_as_specified() {
        let fixed = OrtSessionConfig::for_fixed_vision(OrtExecutionProvider::CPU);
        assert_eq!(fixed.optimization_level, OptLevel::Level3);
        assert!(fixed.enable_memory_pattern);
        assert_eq!(fixed.parallel_execution, Some(false));

        let dynamic = OrtSessionConfig::for_dynamic_batch(OrtExecutionProvider::CPU);
        assert_eq!(dynamic.optimization_level, OptLevel::Level1);
        assert!(!dynamic.enable_memory_pattern);
        assert_eq!(dynamic.parallel_execution, Some(false));

        let cpu = OrtSessionConfig::for_cpu();
        assert_eq!(cpu.execution_providers, vec![OrtExecutionProvider::CPU]);
        assert_eq!(cpu.optimization_level, OptLevel::Level2);
        assert!(cpu.enable_memory_pattern);
        assert_eq!(cpu.parallel_execution, Some(false));

        // `for_control_flow` 是下游 `service-formula` 的既有入口，语义等同 for_cpu。
        let flow = OrtSessionConfig::for_control_flow();
        assert_eq!(flow.execution_providers, cpu.execution_providers);
        assert_eq!(flow.optimization_level, cpu.optimization_level);
    }

    #[test]
    fn directml_forces_parallel_and_memory_pattern_off() {
        let mut config =
            OrtSessionConfig::for_fixed_vision(OrtExecutionProvider::DirectML { device_id: 0 });
        assert!(!config.enable_memory_pattern);
        config.parallel_execution = Some(true);
        config.enable_memory_pattern = true;
        assert_eq!(config.effective_parallel_execution(), Some(false));
        assert!(!config.effective_memory_pattern());
    }

    #[test]
    fn default_never_selects_an_uncompiled_provider() {
        let config = OrtSessionConfig::default();
        assert_eq!(config.execution_providers.len(), 1);

        #[cfg(feature = "cuda")]
        {
            let OrtExecutionProvider::CUDA { device_id } = config.execution_providers[0] else {
                panic!(
                    "cuda 特性开启时默认 EP 必须是 CUDA，实际 {:?}",
                    config.execution_providers[0]
                );
            };
            assert_eq!(device_id, 0, "CUDA 默认设备号必须是 0");
        }
        #[cfg(not(feature = "cuda"))]
        {
            assert_eq!(
                config.execution_providers[0],
                OrtExecutionProvider::CPU,
                "cuda 特性关闭时默认 EP 必须是 CPU"
            );
        }
        assert_eq!(config.cuda_conv_algo, CudaSearchAlgo::Heuristic);
    }

    #[test]
    fn probe_cuda_is_honest_about_reasons() {
        let probe = probe_cuda();
        if probe.usable {
            assert!(probe.reason.is_empty(), "usable 时不应有原因串");
            assert!(probe.compiled_in);
            assert!(probe.cuda_dll_dir.is_some());
            assert!(probe.ep_plugin.is_some());
        } else {
            assert!(!probe.reason.is_empty(), "不可用时必须说明缺哪一环");
        }
    }

    #[test]
    fn auto_detect_only_picks_cuda_when_probe_is_usable() {
        let probe = probe_cuda();
        let config = OrtSessionConfig::auto_detect();

        if probe.usable {
            assert_eq!(
                config.execution_providers,
                vec![OrtExecutionProvider::CUDA { device_id: 0 }],
                "探测通过却没用 CUDA:0"
            );
        } else {
            assert_eq!(
                config.execution_providers,
                vec![OrtExecutionProvider::CPU],
                "探测不通过必须落 CPU，不能撒谎要 GPU"
            );
        }
    }
}