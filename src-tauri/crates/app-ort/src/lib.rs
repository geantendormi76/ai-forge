//! `app-ort` —— ai-forge 桌面端的薄适配层。
//!
//! 背景：`core-onnx-infer` 的真身在 `vne-sdk`（本工单对其 100% 只读）。此前为了桌面端
//! 便利，`ai-forge` 仓内维护了一份带私改的 `core-onnx-infer` 副本；本 crate 把其中**专为
//! 桌面端新增的两部分**迁出，其余类型与函数一律直通 `core-onnx-infer`：
//!
//! 1. **硬件自适应**（[`hardware`]）：[`probe_cuda`] / [`detect_best_session_config`] /
//!    [`open_session_auto`] —— 探测不到 GPU 就显式落 CPU，GPU 会话创建失败再显式重试一次；
//! 2. **下游兼容扩展**（[`compat`]）：[`OrtInferExt`]（`infer_array4` / `infer_array3` /
//!    `infer_dual_array3` / `infer_array2_i64`）与 [`for_control_flow_config`]，全部基于
//!    `core-onnx-infer` 的零拷贝原语实现，零裸 `.unwrap()`；
//! 3. **dtype 混合专用会话**（[`scale_aware_infer`]）：[`OrtScaleAwareInfer`] ——
//!    PP-DocLayoutV3 输出为 f32/i32 混合 dtype，`core-onnx-infer` 原语强制全输出按
//!    f32 抽取必报错，故仿 [`OrtI64Infer`] 模式自建会话只抽首输出。

pub use core_onnx_infer::*;

mod compat;
pub mod i64_infer;
mod hardware;
mod scale_aware_infer;

pub use compat::{for_control_flow_config, OrtInferExt};
pub use hardware::{
    detect_best_session_config, format_driver_raw, open_session_auto, CudaProbe, probe_cuda,
    probe_gpu_hardware, GpuHardwareState, MIN_COMPUTE_CAPABILITY_MAJOR, MIN_CUDA_DRIVER_RAW,
};
pub use i64_infer::OrtI64Infer;
pub use scale_aware_infer::OrtScaleAwareInfer;

#[cfg(test)]
mod tests {
    use crate::{detect_best_session_config, probe_cuda, OrtExecutionProvider};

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
    fn detect_best_only_picks_cuda_when_probe_is_usable() {
        let probe = probe_cuda();
        let config = detect_best_session_config();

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