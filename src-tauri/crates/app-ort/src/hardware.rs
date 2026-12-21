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
    resolve_cuda_dll_dir, resolve_ort_dylib, runtime_info, OrtExecutionProvider, OrtInfer,
    OrtInferError, OrtSessionConfig,
};
use serde::Serialize;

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
/// 判据升级为真·门禁：[`classify_gpu_hardware`] 判 `CudaReady`（驱动 ≥ CUDA 12.9、
/// 算力 ≥ Maxwell 5.x、加速包 DLL 齐备）且编译期启用 `cuda` feature 时才 `usable`；
/// 旧驱动/低算力机器不再被文件存在性误导（避免污染 `VramTokenGuard` 的 GPU 预算）。
pub fn probe_cuda() -> CudaProbe {
    let compiled_in = cfg!(feature = "cuda");
    let facts = collect_gpu_probe_facts();
    let state = classify_gpu_hardware(&facts);

    let mut reasons: Vec<String> = Vec::new();
    if !compiled_in {
        reasons.push("cuda feature 未编译启用".to_string());
    }
    match &state {
        GpuHardwareState::NoNvidia => reasons.push("未检测到可用 NVIDIA 驱动/CUDA 设备".to_string()),
        GpuHardwareState::DriverTooOld { reason, .. } => reasons.push(reason.clone()),
        GpuHardwareState::CudaPackMissing { reason, .. } => reasons.push(reason.clone()),
        GpuHardwareState::CudaReady { .. } => {}
    }

    let usable = compiled_in && matches!(state, GpuHardwareState::CudaReady { .. });
    CudaProbe {
        compiled_in,
        driver_present: facts.driver_present,
        cuda_dll_dir: facts.cuda_dll_dir,
        ep_plugin: facts.ep_plugin,
        usable,
        reason: reasons.join("; "),
    }
}

/// CUDA 12.9 对应的驱动版本原始码（`cuDriverGetVersion` 口径：`major*1000 + minor*10`）。
/// 12090 = CUDA 12.9，对应 Windows 驱动 ≥ 576.02（NVIDIA 官方 Release Notes）。
pub const MIN_CUDA_DRIVER_RAW: i32 = 12090;

/// 最低 GPU 算力主版本：Maxwell（5.x）起；更早的 Kepler/费米不在 ORT CUDA EP 支持面内。
pub const MIN_COMPUTE_CAPABILITY_MAJOR: i32 = 5;

/// `cuDeviceGetAttribute` 的算力主版本属性号（CUDA Driver API 常量 75）。
pub const CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR: i32 = 75;

/// GPU 硬件与加速包就绪状态（前端状态胶囊直接消费，serde 标签蛇形命名）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum GpuHardwareState {
    /// 无 NVIDIA 驱动栈（`nvcuda.dll` 缺失/不可加载，或枚举到 0 个 CUDA 设备）。
    NoNvidia,
    /// 有 N 卡但驱动版本低于 CUDA 12.9，或算力低于 Maxwell（5.x）。
    DriverTooOld {
        cuda_version_raw: i32,
        min_required_raw: i32,
        reason: String,
    },
    /// 硬件合格但本地加速包（cublas/cudnn 依赖与 CUDA EP 插件）未落地。
    CudaPackMissing {
        cuda_version_raw: i32,
        compute_major: i32,
        reason: String,
    },
    /// 全部达标且本地加速包就绪。
    CudaReady {
        cuda_version_raw: i32,
        compute_major: i32,
    },
}

/// 硬件探测的原始事实（全部实测，不做乐观假设）。`None` = 该环节未探测或探测失败。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpuProbeFacts {
    pub driver_present: Option<bool>,
    pub cuda_version_raw: Option<i32>,
    pub device_count: Option<i32>,
    pub compute_major: Option<i32>,
    pub cuda_dll_dir: Option<PathBuf>,
    pub ep_plugin: Option<PathBuf>,
}

/// 纯函数判定器：离线可单测，不触碰任何全局状态与真实驱动。
pub fn classify_gpu_hardware(facts: &GpuProbeFacts) -> GpuHardwareState {
    if facts.driver_present != Some(true) {
        return GpuHardwareState::NoNvidia;
    }
    if facts.device_count.unwrap_or(0) < 1 {
        return GpuHardwareState::NoNvidia;
    }
    let version = facts.cuda_version_raw.unwrap_or(0);
    if version < MIN_CUDA_DRIVER_RAW {
        return GpuHardwareState::DriverTooOld {
            cuda_version_raw: version,
            min_required_raw: MIN_CUDA_DRIVER_RAW,
            reason: format!(
                "NVIDIA 驱动过低（CUDA {} < 12.9，需 Windows 驱动 ≥ 576.02）",
                format_driver_raw(version)
            ),
        };
    }
    let major = facts.compute_major.unwrap_or(0);
    if major < MIN_COMPUTE_CAPABILITY_MAJOR {
        return GpuHardwareState::DriverTooOld {
            cuda_version_raw: version,
            min_required_raw: MIN_CUDA_DRIVER_RAW,
            reason: format!(
                "GPU 算力过低（Compute Capability {major}.x < 5.x，需 Maxwell 及以上）"
            ),
        };
    }
    if facts.cuda_dll_dir.is_none() || facts.ep_plugin.is_none() {
        let mut missing: Vec<&str> = Vec::new();
        if facts.cuda_dll_dir.is_none() {
            missing.push("缺 CUDA 12 依赖目录（cublas64_12.dll / cublasLt64_12.dll）");
        }
        if facts.ep_plugin.is_none() {
            missing.push("缺 CUDA EP 插件 onnxruntime_providers_cuda.dll");
        }
        return GpuHardwareState::CudaPackMissing {
            cuda_version_raw: version,
            compute_major: major,
            reason: missing.join("；"),
        };
    }
    GpuHardwareState::CudaReady {
        cuda_version_raw: version,
        compute_major: major,
    }
}

/// 驱动原始码 → 人类可读的 CUDA 版本号（如 12090 → "12.9"）。纯函数。
pub fn format_driver_raw(raw: i32) -> String {
    format!("{}.{}", raw / 1000, (raw % 1000) / 10)
}

/// Windows：动态加载 `nvcuda.dll` 实测驱动版本、设备数与算力（严禁静态链接）。
///
/// 任一环节失败都只把对应事实留为 `None`，由 [`classify_gpu_hardware`] 如实归类；
/// 绝不在此乐观假设驱动可用。
#[cfg(target_os = "windows")]
fn probe_driver_api(facts: &mut GpuProbeFacts) {
    let lib = unsafe { libloading::Library::new(NVCUDA_DRIVER) };
    let lib = match lib {
        Ok(lib) => lib,
        Err(err) => {
            tracing::warn!(error = %err, "nvcuda.dll 存在但加载失败（驱动栈不可用）");
            facts.driver_present = Some(false);
            return;
        }
    };

    // SAFETY：以下全部是 CUDA Driver API 的 extern "system" 函数指针调用，
    // 参数均为合法的栈上可变引用，返回值一律是错误码（不抛异常）。
    unsafe {
        let cu_driver_get_version: libloading::Symbol<extern "system" fn(*mut i32) -> i32> =
            match lib.get(b"cuDriverGetVersion") {
                Ok(sym) => sym,
                Err(err) => {
                    tracing::warn!(error = %err, "cuDriverGetVersion 符号缺失");
                    return;
                }
            };
        let mut version: i32 = 0;
        if cu_driver_get_version(&mut version) == 0 {
            facts.cuda_version_raw = Some(version);
        } else {
            tracing::warn!("cuDriverGetVersion 返回非零错误码");
            return;
        }

        let cu_init: libloading::Symbol<extern "system" fn(u32) -> i32> =
            match lib.get(b"cuInit") {
                Ok(sym) => sym,
                Err(err) => {
                    tracing::warn!(error = %err, "cuInit 符号缺失");
                    return;
                }
            };
        if cu_init(0) != 0 {
            tracing::warn!("cuInit 失败（无可用 CUDA 上下文）");
            return;
        }

        let cu_device_get_count: libloading::Symbol<extern "system" fn(*mut i32) -> i32> =
            match lib.get(b"cuDeviceGetCount") {
                Ok(sym) => sym,
                Err(err) => {
                    tracing::warn!(error = %err, "cuDeviceGetCount 符号缺失");
                    return;
                }
            };
        let mut count: i32 = 0;
        if cu_device_get_count(&mut count) != 0 {
            tracing::warn!("cuDeviceGetCount 返回非零错误码");
            return;
        }
        facts.device_count = Some(count);
        if count < 1 {
            return;
        }

        let cu_device_get: libloading::Symbol<extern "system" fn(*mut i32, i32) -> i32> =
            match lib.get(b"cuDeviceGet") {
                Ok(sym) => sym,
                Err(err) => {
                    tracing::warn!(error = %err, "cuDeviceGet 符号缺失");
                    return;
                }
            };
        let cu_device_get_attribute: libloading::Symbol<
            extern "system" fn(*mut i32, i32, i32) -> i32,
        > = match lib.get(b"cuDeviceGetAttribute") {
            Ok(sym) => sym,
            Err(err) => {
                tracing::warn!(error = %err, "cuDeviceGetAttribute 符号缺失");
                return;
            }
        };
        let mut device: i32 = 0;
        if cu_device_get(&mut device, 0) != 0 {
            tracing::warn!("cuDeviceGet(0) 返回非零错误码");
            return;
        }
        let mut major: i32 = 0;
        if cu_device_get_attribute(
            &mut major,
            CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR,
            device,
        ) == 0
        {
            facts.compute_major = Some(major);
        } else {
            tracing::warn!("cuDeviceGetAttribute(COMPUTE_CAPABILITY_MAJOR) 返回非零错误码");
        }
    }
}

/// 从「已初始化的 ORT 动态库」出发采集加速包事实。纯函数，不碰驱动与全局态，离线可单测。
///
/// 单一真相源口径：把运行时**实际加载**的那份 `onnxruntime.dll` 作为显式路径喂回
/// [`resolve_ort_dylib`] 的优先级链，再以它的父目录探测 CUDA EP 插件与 cuda12 依赖目录。
/// 不这么做的后果：探测走的是「exe 目录优先」链，而运行时初始化走的是应用层
/// 「`Data\bin` 优先」链（热更新下发的 GPU 加速包落在那里），两条链在「安装目录 CPU 版 +
/// `Data\bin` GPU 加速包并存」时会分叉，明明装着加速包却被判成 `CudaPackMissing`。
///
/// `registered_cuda_dir` 是运行时初始化时已经注入进程搜索空间的那份 CUDA 依赖目录；
/// 它已经过 cublas 双 DLL 校验，因此直接采信（它才是真正生效的那份）。
fn collect_facts_from_dylib(
    dylib_path: Option<&Path>,
    registered_cuda_dir: Option<&Path>,
) -> GpuProbeFacts {
    let dylib_path = resolve_ort_dylib(dylib_path);
    let dylib_dir = dylib_path.as_deref().and_then(Path::parent);
    let cuda_dll_dir = match registered_cuda_dir {
        Some(dir) => Some(dir.to_path_buf()),
        None => resolve_cuda_dll_dir(dylib_dir),
    };
    let ep_plugin = [dylib_dir, cuda_dll_dir.as_deref()]
        .into_iter()
        .flatten()
        .map(|dir| dir.join(CUDA_EP_PLUGIN))
        .find(|candidate| candidate.is_file());

    GpuProbeFacts {
        cuda_dll_dir,
        ep_plugin,
        ..GpuProbeFacts::default()
    }
}

/// 采集全部硬件/加速包事实（Windows 实测驱动 API，其余平台只查文件存在性）。
///
/// 加速包部分一律以运行时已加载的 dylib 为起点（见 [`collect_facts_from_dylib`]），
/// 运行时还没初始化时才退回 `resolve_ort_dylib` 的默认优先级链。
fn collect_gpu_probe_facts() -> GpuProbeFacts {
    let runtime = runtime_info();
    let initialized_dylib = runtime.as_ref().and_then(|info| info.dylib_path.as_deref());
    let registered_cuda_dir = runtime.as_ref().and_then(|info| info.cuda_dll_dir.as_deref());

    let mut facts = collect_facts_from_dylib(initialized_dylib, registered_cuda_dir);

    #[cfg(target_os = "windows")]
    {
        facts.driver_present = Some(Path::new(NVCUDA_DRIVER).is_file());
        if facts.driver_present == Some(true) {
            probe_driver_api(&mut facts);
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        facts.driver_present = None;
    }

    facts
}

/// 探测本机 GPU 硬件与加速包就绪状态（供前端状态胶囊与诊断面板直接消费）。
pub fn probe_gpu_hardware() -> GpuHardwareState {
    classify_gpu_hardware(&collect_gpu_probe_facts())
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

    // `reason` 直接拼进消息正文：它是运维唯一能看懂「为什么这台机器走 CPU」的判据，
    // 只挂结构化字段容易在日志搬运/裁剪时被丢掉。
    tracing::warn!(
        driver_present = ?probe.driver_present,
        "CUDA 不可用，回退 CPU EP（普通笔记本兜底）: {}", probe.reason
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
                "GPU 会话创建失败，显式改用 CPU EP 重试一次: {}", err
            );
            OrtInfer::new_with_config(model_path, OrtSessionConfig::for_cpu())
        }
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod gpu_state_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static TEMP_COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 测试用临时目录（不引入 `tempfile` 依赖，退出时显式清理）。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let unique = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "app-ort-hardware-{tag}-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

        /// 在临时目录里造出一个空的相对路径文件（父目录自动创建），模拟 DLL 落地。
        fn touch(&self, relative: &str) -> PathBuf {
            let target = self.path.join(relative);
            if let Some(parent) = target.parent() {
                std::fs::create_dir_all(parent).expect("create parent dir");
            }
            std::fs::write(&target, b"").expect("write temp file");
            target
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// 一台「驱动合格 + 算力合格 + 加速包齐」机器的完整事实。
    fn ready_facts() -> GpuProbeFacts {
        GpuProbeFacts {
            driver_present: Some(true),
            cuda_version_raw: Some(12090),
            device_count: Some(1),
            compute_major: Some(8),
            cuda_dll_dir: Some(PathBuf::from("C:/fake/bin/cuda12")),
            ep_plugin: Some(PathBuf::from("C:/fake/bin/onnxruntime_providers_cuda.dll")),
        }
    }

    #[test]
    fn missing_nvcuda_is_no_nvidia() {
        let facts = GpuProbeFacts { driver_present: Some(false), ..GpuProbeFacts::default() };
        assert_eq!(classify_gpu_hardware(&facts), GpuHardwareState::NoNvidia);
    }

    #[test]
    fn zero_cuda_devices_is_no_nvidia() {
        let mut facts = ready_facts();
        facts.device_count = Some(0);
        assert_eq!(classify_gpu_hardware(&facts), GpuHardwareState::NoNvidia);
    }

    #[test]
    fn driver_below_12090_is_driver_too_old() {
        let mut facts = ready_facts();
        facts.cuda_version_raw = Some(12000);
        match classify_gpu_hardware(&facts) {
            GpuHardwareState::DriverTooOld { cuda_version_raw, min_required_raw, .. } => {
                assert_eq!(cuda_version_raw, 12000);
                assert_eq!(min_required_raw, 12090);
            }
            other => panic!("旧驱动必须被如实判为 DriverTooOld，实际 {other:?}"),
        }
    }

    #[test]
    fn compute_capability_below_5_is_driver_too_old() {
        let mut facts = ready_facts();
        facts.compute_major = Some(3);
        match classify_gpu_hardware(&facts) {
            GpuHardwareState::DriverTooOld { cuda_version_raw, .. } => {
                assert_eq!(cuda_version_raw, 12090);
            }
            other => panic!("算力 3.x 必须判 DriverTooOld，实际 {other:?}"),
        }
    }

    #[test]
    fn qualified_gpu_without_pack_is_cuda_pack_missing() {
        let mut facts = ready_facts();
        facts.cuda_dll_dir = None;
        match classify_gpu_hardware(&facts) {
            GpuHardwareState::CudaPackMissing { cuda_version_raw, compute_major, .. } => {
                assert_eq!(cuda_version_raw, 12090);
                assert_eq!(compute_major, 8);
            }
            other => panic!("缺加速包必须判 CudaPackMissing，实际 {other:?}"),
        }
    }

    #[test]
    fn everything_green_is_cuda_ready() {
        assert_eq!(
            classify_gpu_hardware(&ready_facts()),
            GpuHardwareState::CudaReady {
                cuda_version_raw: 12090,
                compute_major: 8,
            }
        );
    }

    #[test]
    fn driver_raw_code_formats_as_cuda_version() {
        assert_eq!(format_driver_raw(12090), "12.9");
        assert_eq!(format_driver_raw(12000), "12.0");
        assert_eq!(format_driver_raw(13000), "13.0");
    }

    /// 双目录布局回归：安装目录里的 CPU 版 `onnxruntime.dll` 与 `Data\bin` 里的 GPU
    /// 加速包并存时，已初始化的 dylib 指向后者，探测就必须命中后者，绝不能因为
    /// exe 目录里有一份 CPU 版而误判「缺加速包」。
    #[test]
    fn initialized_data_dir_pack_wins_over_install_dir_cpu_copy() {
        let dir = TempDir::new("dual-layout");
        // 安装目录 CPU 版：无 cuda12、无 CUDA EP 插件
        dir.touch("exe_dir/bin/onnxruntime.dll");
        // Data\bin GPU 加速包：EP 插件 + cuda12 依赖齐备
        let gpu_dylib = dir.touch("data_dir/bin/onnxruntime.dll");
        dir.touch(&format!("data_dir/bin/{CUDA_EP_PLUGIN}"));
        dir.touch("data_dir/bin/cuda12/cublas64_12.dll");
        dir.touch("data_dir/bin/cuda12/cublasLt64_12.dll");

        let facts = collect_facts_from_dylib(Some(&gpu_dylib), None);

        assert_eq!(
            facts.cuda_dll_dir,
            Some(dir.path().join("data_dir").join("bin").join("cuda12")),
            "cuda_dll_dir 必须命中 Data\\bin\\cuda12，实际 {:?}",
            facts.cuda_dll_dir
        );
        assert_eq!(
            facts.ep_plugin,
            Some(dir.path().join("data_dir").join("bin").join(CUDA_EP_PLUGIN)),
            "ep_plugin 必须命中 Data\\bin 里的 CUDA EP 插件，实际 {:?}",
            facts.ep_plugin
        );
    }

    /// 运行时已经注册过 CUDA 依赖目录时，探测必须直接复用那份目录（单一真相源），
    /// 即使 dylib 自己所在目录里没有 EP 插件。
    #[test]
    fn registered_cuda_dir_hint_is_reused_for_ep_plugin() {
        let dir = TempDir::new("registered-cuda");
        let dylib = dir.touch("exe_dir/bin/onnxruntime.dll");
        dir.touch("accel/cuda12/cublas64_12.dll");
        dir.touch("accel/cuda12/cublasLt64_12.dll");
        dir.touch(&format!("accel/{CUDA_EP_PLUGIN}"));

        let accel = dir.path().join("accel");
        let facts = collect_facts_from_dylib(Some(&dylib), Some(accel.as_path()));

        assert_eq!(facts.cuda_dll_dir, Some(accel.clone()));
        assert_eq!(
            facts.ep_plugin,
            Some(accel.join(CUDA_EP_PLUGIN)),
            "EP 插件必须在已注册目录里也找得到，实际 {:?}",
            facts.ep_plugin
        );
    }

    #[test]
    fn gpu_state_serializes_with_snake_case_tags() {
        let ready = serde_json::to_value(GpuHardwareState::CudaReady {
            cuda_version_raw: 12090,
            compute_major: 8,
        })
        .expect("CudaReady 序列化失败");
        assert_eq!(ready["state"], "cuda_ready");
        assert_eq!(ready["cuda_version_raw"], 12090);

        let too_old = serde_json::to_value(GpuHardwareState::DriverTooOld {
            cuda_version_raw: 12000,
            min_required_raw: 12090,
            reason: "驱动过低".to_string(),
        })
        .expect("DriverTooOld 序列化失败");
        assert_eq!(too_old["state"], "driver_too_old");

        let missing = serde_json::to_value(GpuHardwareState::CudaPackMissing {
            cuda_version_raw: 12090,
            compute_major: 8,
            reason: "缺包".to_string(),
        })
        .expect("CudaPackMissing 序列化失败");
        assert_eq!(missing["state"], "cuda_pack_missing");

        let none = serde_json::to_value(GpuHardwareState::NoNvidia).expect("NoNvidia 序列化失败");
        assert_eq!(none["state"], "no_nvidia");
    }
}