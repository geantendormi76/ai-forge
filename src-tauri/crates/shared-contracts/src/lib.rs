use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{Semaphore, SemaphorePermit};

pub mod external;
pub mod paths;
pub mod translation;

pub use external::{
    expected_placement_hint, external_binary_candidates, path_fallback_command,
    resolve_external_binary, resolve_ffmpeg_binary, resolve_ffprobe_binary, resolve_pdfium_dll,
    resolve_translate_worker_binary, spawn_failure_message, FFMPEG_ENV, FFMPEG_FILE,
    FFPROBE_ENV, FFPROBE_FILE, PDFIUM_ENV, PDFIUM_FILE, TRANSLATE_WORKER_ENV, TRANSLATE_WORKER_FILE,
};
pub use paths::{
    resolve_cuda_runtime_dir, resolve_models_base_dir, resolve_test_data_dir,
    resolve_test_output_dir, MODELS_DIR_ENV, TEST_DATA_DIR_ENV,
};
pub use translation::{
    run_translation_worker, PureTranslationRequest, PureTranslationResponse,
    TranslateProgressCallback, TranslateWorkerEvent,
};

pub const TOTAL_VRAM_POOL_MB: usize = 11_000;
pub const TOKEN_UNIT_MB: usize = 1_000;

/// 无独显/核显机器上的保守并发预算（4 GB 有效池）。
/// 为什么是 4：CPU 推理与共享显存都要吃内存，两个 Heavy 任务并行已接近普通轻薄本上限。
pub const CONSERVATIVE_VRAM_POOL_MB: usize = 4_000;

// 编译期不变量：无独显预算必须严格小于独显预算，否则“硬件自适应”就是假的。
const _: () = assert!(
    CONSERVATIVE_VRAM_POOL_MB < TOTAL_VRAM_POOL_MB,
    "CONSERVATIVE_VRAM_POOL_MB 必须小于 TOTAL_VRAM_POOL_MB"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskWeight {
    Light = 1,   // ~1,000 MB
    Medium = 3,  // ~3,000 MB (PDF 深度解析)
    Heavy = 8,   // ~8,000 MB (MOSS ASR 视频翻译)
}

impl TaskWeight {
    pub fn required_mb(&self) -> usize {
        match self {
            TaskWeight::Light => 1000,
            TaskWeight::Medium => 3000,
            TaskWeight::Heavy => 8000,
        }
    }

    pub fn permits(&self) -> u32 {
        *self as u32
    }
}

#[derive(Clone)]
pub struct VramTokenGuard {
    semaphore: Arc<Semaphore>,
    total_tokens: usize,
    used_vram_mb: Arc<AtomicUsize>,
}

impl VramTokenGuard {
    pub fn new(total_tokens: usize) -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(total_tokens)),
            total_tokens,
            used_vram_mb: Arc::new(AtomicUsize::new(0)),
        }
    }

    /// 桌面端通用并发预算：不再默认假定所有用户都是「RTX 3060 12G」。
    ///
    /// `cuda_available` 必须是**实测**结论（例如 `app_ort::probe_cuda().usable`），
    /// 而不是配置里的猜测：探测成立才按 [`TOTAL_VRAM_POOL_MB`] 放开并发，否则收敛到
    /// [`CONSERVATIVE_VRAM_POOL_MB`] 触发 CPU 降级保护。
    pub fn for_desktop_auto(cuda_available: bool) -> Self {
        let pool_mb = if cuda_available {
            TOTAL_VRAM_POOL_MB
        } else {
            CONSERVATIVE_VRAM_POOL_MB
        };
        Self::new(pool_mb / TOKEN_UNIT_MB)
    }

    pub async fn acquire(&self, weight: TaskWeight) -> Result<VramPermit<'_>, String> {
        let permits_needed = weight.permits();
        let mb_needed = weight.required_mb();

        let permit = self
            .semaphore
            .acquire_many(permits_needed)
            .await
            .map_err(|e| format!("显存守卫已关闭: {e}"))?;

        self.used_vram_mb.fetch_add(mb_needed, Ordering::SeqCst);

        Ok(VramPermit {
            _permit: permit,
            guard: self,
            weight,
        })
    }

    /// 🛡️ 端侧核心：非阻塞尝试申请！直接借用 self.semaphore 避免临时变量生命周期悬垂
    pub fn try_acquire(&self, weight: TaskWeight) -> Option<VramPermit<'_>> {
        let permits_needed = weight.permits();
        let mb_needed = weight.required_mb();

        match self.semaphore.try_acquire_many(permits_needed) {
            Ok(permit) => {
                self.used_vram_mb.fetch_add(mb_needed, Ordering::SeqCst);
                Some(VramPermit {
                    _permit: permit,
                    guard: self,
                    weight,
                })
            }
            Err(_) => None, // 显存不足，触发 CPU 降级防护
        }
    }

    pub fn available_vram_mb(&self) -> usize {
        let total_mb = self.total_tokens * TOKEN_UNIT_MB;
        let used = self.used_vram_mb.load(Ordering::SeqCst);
        total_mb.saturating_sub(used)
    }
}

pub struct VramPermit<'a> {
    _permit: SemaphorePermit<'a>,
    guard: &'a VramTokenGuard,
    pub weight: TaskWeight,
}

impl<'a> Drop for VramPermit<'a> {
    fn drop(&mut self) {
        let mb = self.weight.required_mb();
        self.guard.used_vram_mb.fetch_sub(mb, Ordering::SeqCst);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_auto_budget_follows_the_measured_probe() {
        let gpu = VramTokenGuard::for_desktop_auto(true);
        assert_eq!(gpu.available_vram_mb(), TOTAL_VRAM_POOL_MB);

        let cpu = VramTokenGuard::for_desktop_auto(false);
        assert_eq!(cpu.available_vram_mb(), CONSERVATIVE_VRAM_POOL_MB);
    }

    #[test]
    fn cpu_budget_refuses_a_heavy_task() {
        let cpu = VramTokenGuard::for_desktop_auto(false);
        assert!(cpu.try_acquire(TaskWeight::Heavy).is_none());
        assert!(cpu.try_acquire(TaskWeight::Light).is_some());
    }
}