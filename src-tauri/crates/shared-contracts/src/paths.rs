//! 统一物理路径寻址：模型基准区、CUDA 12 运行时目录、打靶测试夹具目录。
//!
//! 铁律：源码内零开发机绝对路径。所有目录都由「便携标记 → 环境变量覆盖 → 可执行文件
//! 位置 → `%LOCALAPPDATA%`」这条链推导出，换机器/换用户不需要改代码。

use core_security::PortableEngine;
use std::path::{Path, PathBuf};

/// 模型根目录的部署级覆盖开关。非空**且为真实存在的目录**时才生效。
pub const MODELS_DIR_ENV: &str = "AI_FORGE_MODELS_DIR";

/// 打靶测试夹具根目录。未设置时，依赖真实夹具的测试必须显式跳过。
pub const TEST_DATA_DIR_ENV: &str = "AI_FORGE_TEST_DATA_DIR";

/// 模型基准区的解析优先级（高 → 低）：
/// 1. 便携模式 `./Data/models`：用户在应用目录里显式放置，最高优先，保证既有绿色
///    便携安装升级后模型位置不漂移；
/// 2. 环境变量 [`MODELS_DIR_ENV`]：部署/CI 级覆盖，必须是已存在的目录，否则显式
///    `warn` 后继续往下走（不静默吞掉错误配置）；
/// 3. 当前工作目录下的 `models/`；
/// 4. 可执行文件所在目录逐级向上回溯出的 `models/`（开发态 `cargo test` 命中仓内目录）；
/// 5. `%LOCALAPPDATA%\紫电AI\Data\models`（并把遗留 `ZiDianAI\models` 自动迁移上来）；
/// 6. 兜底：当前工作目录下的 `models/`。
pub fn resolve_models_base_dir() -> PathBuf {
    // 1. 便携模式
    if let Some(portable_models) = PortableEngine::resolve_data_path("models") {
        let _ = std::fs::create_dir_all(&portable_models);
        return portable_models;
    }

    // 2. 部署级环境变量覆盖
    if let Ok(raw) = std::env::var(MODELS_DIR_ENV) {
        if !raw.trim().is_empty() {
            let candidate = PathBuf::from(raw.trim());
            if candidate.is_dir() {
                return candidate;
            }
            tracing::warn!(
                env = MODELS_DIR_ENV,
                path = %candidate.display(),
                "模型目录环境变量指向不存在的目录，已忽略并继续常规寻址"
            );
        }
    }

    // 3. 当前工作目录
    if Path::new("models").is_dir() {
        if let Ok(abs) = Path::new("models").canonicalize() {
            return abs;
        }
    }

    // 4. 可执行文件目录逐级向上回溯
    if let Ok(exe_path) = std::env::current_exe() {
        let mut current = exe_path.parent();
        while let Some(p) = current {
            let candidate = p.join("models");
            if candidate.is_dir() {
                if let Ok(abs) = candidate.canonicalize() {
                    return abs;
                }
            }
            current = p.parent();
        }
    }

    // 5. 标准安装目录（含遗留 ZiDianAI 数据迁移）
    if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
        let base = PathBuf::from(&local_appdata);
        let modern_target = base.join("紫电AI").join("Data").join("models");
        let legacy_target = base.join("ZiDianAI").join("models");

        if legacy_target.is_dir() && !modern_target.exists() {
            let _ = std::fs::create_dir_all(&modern_target);
            if let Ok(entries) = std::fs::read_dir(&legacy_target) {
                for entry in entries.flatten() {
                    let _ = std::fs::rename(entry.path(), modern_target.join(entry.file_name()));
                }
            }
            let _ = std::fs::remove_dir_all(base.join("ZiDianAI"));
        }

        let _ = std::fs::create_dir_all(&modern_target);
        return modern_target;
    }

    // 6. 兜底
    let fallback = PathBuf::from("models");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

/// CUDA 12 依赖目录（`cublas64_12.dll` + `cublasLt64_12.dll`）的解析优先级：
/// 便携 `./Data/bin/cuda12` → 工作目录 `bin/cuda12` → exe 逐级向上回溯 →
/// `%LOCALAPPDATA%\紫电AI\Data\bin\cuda12` → 兜底工作目录 `bin/cuda12`。
pub fn resolve_cuda_runtime_dir() -> PathBuf {
    if let Some(portable_cuda) = PortableEngine::resolve_data_path("bin/cuda12") {
        let _ = std::fs::create_dir_all(&portable_cuda);
        return portable_cuda;
    }

    if Path::new("bin")
        .join("cuda12")
        .join("cublas64_12.dll")
        .exists()
    {
        if let Ok(abs) = Path::new("bin").join("cuda12").canonicalize() {
            return abs;
        }
    }

    if let Ok(exe_path) = std::env::current_exe() {
        let mut current = exe_path.parent();
        while let Some(p) = current {
            let candidate = p.join("bin").join("cuda12");
            if candidate.join("cublas64_12.dll").exists() {
                if let Ok(abs) = candidate.canonicalize() {
                    return abs;
                }
            }
            current = p.parent();
        }
    }

    if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
        let target = PathBuf::from(&local_appdata)
            .join("紫电AI")
            .join("Data")
            .join("bin")
            .join("cuda12");
        let _ = std::fs::create_dir_all(&target);
        return target;
    }

    let fallback = PathBuf::from("bin").join("cuda12");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

/// 打靶测试夹具根目录：仅由 [`TEST_DATA_DIR_ENV`] 显式给出。
///
/// 未设置时返回 `None`，调用方据此显式跳过测试并打印提示——绝不写死某台开发机的
/// 绝对路径，也绝不在缺夹具时假装通过。
pub fn resolve_test_data_dir() -> Option<PathBuf> {
    let raw = std::env::var(TEST_DATA_DIR_ENV).ok()?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let dir = PathBuf::from(trimmed);
    if !dir.is_dir() {
        tracing::warn!(
            env = TEST_DATA_DIR_ENV,
            path = %dir.display(),
            "测试夹具目录不存在，依赖真实夹具的测试将被跳过"
        );
        return None;
    }
    Some(dir)
}

/// 打靶测试产物落盘目录：统一进系统临时目录，不污染仓库也不写死开发机路径。
pub fn resolve_test_output_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join("ai-forge-test-outs").join(tag);
    let _ = std::fs::create_dir_all(&dir);
    dir
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Mutex, MutexGuard};

    /// 环境变量是全局的：所有碰它的单测必须串行，否则互相污染。
    fn env_lock() -> MutexGuard<'static, ()> {
        static LOCK: Mutex<()> = Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    #[test]
    fn models_base_dir_is_absolute_and_stable() {
        let _guard = env_lock();
        let dir = resolve_models_base_dir();
        assert!(dir.is_dir(), "模型基准区必须真实存在: {:?}", dir);
        // 两次解析必须落在同一目录（否则单次任务内模型路径会漂移）
        assert_eq!(dir, resolve_models_base_dir());
    }

    #[test]
    fn models_dir_env_override_is_honored() {
        let _guard = env_lock();
        // 选一个确定不会被其它优先级命中的目录：便携未激活、CWD 无 models/、exe 祖先链无 models/
        std::env::set_var(MODELS_DIR_ENV, std::env::temp_dir());
        let resolved = resolve_models_base_dir();
        std::env::remove_var(MODELS_DIR_ENV);

        assert_eq!(resolved, std::env::temp_dir(), "AI_FORGE_MODELS_DIR 必须直接生效");
    }

    #[test]
    fn missing_test_data_dir_env_is_reported_as_none() {
        let _guard = env_lock();
        std::env::remove_var(TEST_DATA_DIR_ENV);
        assert_eq!(resolve_test_data_dir(), None);
    }

    #[test]
    fn bogus_test_data_dir_is_rejected() {
        let _guard = env_lock();
        std::env::set_var(TEST_DATA_DIR_ENV, "Z:\\definitely-not-a-real-dir-9f3a");
        assert_eq!(resolve_test_data_dir(), None);
        std::env::remove_var(TEST_DATA_DIR_ENV);
    }

    #[test]
    fn test_output_dir_is_created_under_temp() {
        let dir = resolve_test_output_dir("shared-contracts-unit");
        assert!(dir.is_dir());
        assert!(dir.starts_with(std::env::temp_dir()));
    }
}