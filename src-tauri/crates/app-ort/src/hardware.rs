//! 硬件自适应：CUDA 可用性探测 + 最优会话配置选择 + 自适应会话创建。
//!
//! 迁自 `ai-forge` 仓内 `core-onnx-infer` 副本的桌面端新增部分（`vne-sdk` 零改动）。
//! 探测逻辑全部是纯函数式路径检查；会话创建一律走 `core-onnx-infer` 的公开 API。
//!
//! 语义（不撒谎原则）：
//! - [`detect_best_session_config`]：探测真实硬件，而不是无条件声明 CUDA:0——
//!   普通笔记本上会显式记一条 `warn!` 后走 CPU；
//! - [`open_session_auto`]：在探测之上再兜一层——GPU 会话创建失败时显式用 CPU 重试一次。

use std::path::{Path, PathBuf};

use core_onnx_infer::{
    resolve_cuda_dll_dir, resolve_ort_dylib, OrtExecutionProvider, OrtInfer, OrtInferError,
    OrtSessionConfig,
};

/// ORT 的 CUDA EP 原生插件文件名（Windows）。
#[cfg(target_os = "windows")]
const CUDA_EP_PLUGIN: &str = "onnxruntime_providers_cuda.dll";
#[cfg(not(target_os = "windows"))]
const CUDA_EP_PLUGIN: &str = "libonnxruntime_providers_cuda.so";

/// NVIDIA 内核态驱动入口（Windows）。缺失即代表没有可用的 NVIDIA 驱动栈。
#[cfg(target_os = "windows")]
const NVCUDA_DRIVER: &str = r"C:\Windows\System32\nvcuda.dll";

/// CUDA 可用性探测结论。
///
/// 每个字段都是**实测**结果，不做乐观假设；`usable = false` 时 [`CudaProbe::reason`]
/// 说明缺哪一环，供 UI 诊断面板与日志直接引用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CudaProbe {
    /// 本 crate 是否编译启用了 `cuda` feature。
    pub compiled_in: bool,
    /// NVIDIA 驱动是否存在。`None` = 当前平台不做该探测（非 Windows）。
    pub driver_present: Option<bool>,
    /// 命中的 CUDA 12 依赖目录（`cublas64_12.dll` + `cublasLt64_12.dll` 同时存在）。
    pub cuda_dll_dir: Option<PathBuf>,
    /// 命中的 CUDA EP 原生插件（`onnxruntime_providers_cuda.dll`）。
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
/// 4. CUDA EP 插件与选中的 `onnxruntime.dll` 同目录，或就在上述 CUDA 目录内。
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
        reasons.push(
            "未找到 CUDA 12 依赖目录（缺 cublas64_12.dll / cublasLt64_12.dll）".to_string(),
        );
    }
    if ep_plugin.is_none() {
        reasons.push(format!(
            "未找到 CUDA EP 插件 {CUDA_EP_PLUGIN}（应与 onnxruntime.dll 同目录）"
        ));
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

/// 硬件自适应的会话配置：能跑 CUDA 就用 `CUDA:0`，否则显式落回 CPU。
///
/// 与 [`OrtSessionConfig::default`] 的区别是**它探测真实硬件**，而不是无条件声明
/// CUDA:0——普通笔记本上 `default()` 会让会话创建失败，而这里会记一条 `warn!` 后走 CPU。
pub fn detect_best_session_config() -> OrtSessionConfig {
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
        return OrtSessionConfig::for_dynamic_batch(OrtExecutionProvider::CUDA { device_id: 0 });
    }

    tracing::warn!(
        reason = %probe.reason,
        driver_present = ?probe.driver_present,
        "CUDA 不可用，回退 CPU EP（普通笔记本兜底）"
    );
    OrtSessionConfig::for_cpu()
}

/// 硬件自适应入口：探测不到 GPU 就落 CPU；GPU 会话创建失败再显式用 CPU 重试一次。
///
/// 用于「普通笔记本不能闪退」的商业适配场景。两次失败时返回**第二次（CPU）**的错误，
/// 因为那才是调用方真正请求的能力。
pub fn open_session_auto(model_path: &Path) -> Result<OrtInfer, OrtInferError> {
    let config = detect_best_session_config();
    let wants_gpu = config
        .execution_providers
        .iter()
        .any(|provider| provider.is_gpu());

    match OrtInfer::new_with_config(model_path, config) {
        Ok(infer) => Ok(infer),
        Err(err) if wants_gpu => {
            tracing::warn!(
                model = %model_path.display(),
                error = %err,
                "GPU 会话创建失败，显式改用 CPU EP 重试一次"
            );
            OrtInfer::new_with_config(model_path, OrtSessionConfig::for_cpu())
        }
        Err(err) => Err(err),
    }
}