//! 进程级唯一 ORT 运行时：动态库探测 + CUDA 依赖目录注册。
//!
//! 设计约束：
//! - 探测逻辑全部是**纯函数**（[`resolve_ort_dylib`] / [`resolve_cuda_dll_dir`]），不触碰全局状态，
//!   因此可以离线单测；
//! - 真正的初始化收敛进 [`std::sync::OnceLock`]，进程内只执行一次，且并发安全；
//! - **绝不**调用会 panic 的 `ort::init()`：找不到 `onnxruntime.dll` 时显式返回
//!   [`OrtInferError::RuntimeInit`]。
//!
//! 这里**不含任何本机绝对路径知识**：只认调用层显式传入的路径、环境变量与相对布局
//! （`bin/`、`models/ort/`）。历史硬编码（用户数据目录、开发机绝对路径、`cuda12.zip`
//! 自解压）已全部删除。

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use ort::environment::Environment;

use crate::errors::OrtInferError;

/// ORT 动态库文件名（各平台）。
#[cfg(target_os = "windows")]
const ORT_DYLIB_FILE: &str = "onnxruntime.dll";
#[cfg(target_os = "macos")]
const ORT_DYLIB_FILE: &str = "libonnxruntime.dylib";
#[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
const ORT_DYLIB_FILE: &str = "libonnxruntime.so";

/// 自 `current_exe()` / `current_dir()` 向上回溯的最大祖先层数。
const MAX_ANCESTOR_DEPTH: usize = 6;

/// 进程内唯一的 ORT 运行时句柄。
#[derive(Debug)]
pub struct RuntimeHandle {
    environment: Environment,
    info: RuntimeInfo,
}

impl RuntimeHandle {
    /// 本进程共享的 ORT [`Environment`]（所有 `Session` 必须挂在它下面）。
    pub fn environment(&self) -> &Environment {
        &self.environment
    }

    /// 初始化时探测到的真实路径信息。
    pub fn info(&self) -> &RuntimeInfo {
        &self.info
    }
}

/// 运行时探测结果快照：便于上层日志 / 诊断输出「到底加载了哪份 DLL、挂了哪套 CUDA 库」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeInfo {
    /// 实际加载的 ORT 动态库路径（未找到时为 `None`）。
    pub dylib_path: Option<PathBuf>,
    /// 实际注入进程搜索空间的 CUDA 依赖目录（未找到时为 `None`）。
    pub cuda_dll_dir: Option<PathBuf>,
}

/// `Result` 也要能进 `OnceLock`（失败结果同样被缓存，避免每次调用都重复探测）。
static RUNTIME: OnceLock<Result<RuntimeHandle, OrtInferError>> = OnceLock::new();

/// CUDA 目录注入的一次性闸门：保证 `PATH` 在进程生命周期内只被本库写一次。
static CUDA_DIR_REGISTERED: OnceLock<Option<PathBuf>> = OnceLock::new();

/// 与 [`CUDA_DIR_REGISTERED`] 配合的互斥锁。
///
/// `std::env::set_var` 在 Rust 2024 里是 `unsafe`（它与并发的 `getenv` 存在数据竞争），
/// 因此写入必须被串行化：`OnceLock` 保证「只初始化一次」，`Mutex` 保证「临界区内单线程」，
/// 二者叠加保证进程内**有且仅有一次**、且在单一临界区内的 `PATH` 写入。
#[cfg(target_os = "windows")]
static PATH_WRITE_GUARD: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// 初始化（或取回）进程级 ORT 运行时。
///
/// - `explicit_dylib`：调用方显式指定的 `onnxruntime.dll` 路径，优先级最高但**只在该文件真实
///   存在时**才被采纳；
/// - 若既没有显式路径、也没有任何探测命中，返回 [`OrtInferError::RuntimeInit`]（不 panic）。
pub fn init_runtime(
    explicit_dylib: Option<&Path>,
) -> Result<&'static RuntimeHandle, OrtInferError> {
    match RUNTIME.get_or_init(|| init_runtime_inner(explicit_dylib)) {
        Ok(handle) => Ok(handle),
        // 失败结果被缓存，这里克隆一份交给调用方（`OrtInferError: Clone`）。
        Err(err) => Err(err.clone()),
    }
}

/// 取回共享 [`Environment`]（首次调用即完成运行时初始化）。
pub fn shared_environment() -> Result<&'static Environment, OrtInferError> {
    Ok(init_runtime(None)?.environment())
}

/// 运行时探测结果；尚未初始化时返回 `None`（本函数**不会**触发初始化）。
pub fn runtime_info() -> Option<RuntimeInfo> {
    match RUNTIME.get() {
        Some(Ok(handle)) => Some(handle.info().clone()),
        _ => None,
    }
}

fn init_runtime_inner(explicit_dylib: Option<&Path>) -> Result<RuntimeHandle, OrtInferError> {
    let dylib_path = resolve_ort_dylib(explicit_dylib);
    let dylib_dir = dylib_path.as_deref().and_then(Path::parent);
    let cuda_dll_dir = resolve_cuda_dll_dir(dylib_dir);

    if let Some(dir) = cuda_dll_dir.as_deref() {
        register_cuda_dll_dir(dir);
    }

    let Some(path) = dylib_path.as_deref() else {
        return Err(OrtInferError::RuntimeInit {
            path: ORT_DYLIB_FILE.to_string(),
            reason: format!(
                "no `{ORT_DYLIB_FILE}` found (searched: explicit arg, ORT_DYLIB_PATH, \
                 exe dir & exe/bin, and up to {MAX_ANCESTOR_DEPTH} ancestor levels of \
                 current_exe()/current_dir() looking for <root>/bin/{ORT_DYLIB_FILE} \
                 and <root>/models/ort/{ORT_DYLIB_FILE})"
            ),
        });
    };

    let environment = ort::init_from(path)
        .map_err(|err| OrtInferError::RuntimeInit {
            path: path.display().to_string(),
            reason: format!("ort::init_from failed: {err}"),
        })?
        .with_name("aegis-ort")
        .with_telemetry(false)
        .build()
        .map_err(|err| OrtInferError::RuntimeInit {
            path: path.display().to_string(),
            reason: format!("failed to build ONNX Runtime environment: {err}"),
        })?;

    tracing::info!(
        dylib = %path.display(),
        cuda_dir = ?cuda_dll_dir.as_deref().map(|d| d.display().to_string()),
        "ORT runtime initialized (env='aegis-ort', telemetry=off)"
    );

    Ok(RuntimeHandle {
        environment,
        info: RuntimeInfo {
            dylib_path: Some(path.to_path_buf()),
            cuda_dll_dir,
        },
    })
}

/// 按固定优先级探测 `onnxruntime.dll`：
///
/// 1. `explicit`（必须真实存在）；
/// 2. 环境变量 `ORT_DYLIB_PATH`（非空且文件存在）；
/// 3. `current_exe()` 所在目录、以及其 `bin/` 子目录；
/// 4. 从 `current_exe()` 与 `current_dir()` 各自向上回溯最多 [`MAX_ANCESTOR_DEPTH`] 层，
///    查找 `<root>/bin/onnxruntime.dll` 与 `<root>/models/ort/onnxruntime.dll`。
pub fn resolve_ort_dylib(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit.filter(|path| path.is_file()) {
        return Some(path.to_path_buf());
    }

    if let Some(path) = env_ort_dylib_override() {
        return Some(path);
    }

    if let Some(exe_dir) = current_exe_dir() {
        for candidate in [
            exe_dir.join(ORT_DYLIB_FILE),
            exe_dir.join("bin").join(ORT_DYLIB_FILE),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    for root in ancestor_roots() {
        for candidate in [
            root.join("bin").join(ORT_DYLIB_FILE),
            root.join("models").join("ort").join(ORT_DYLIB_FILE),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

/// 探测 CUDA 12 依赖目录（以 `cublas64_12.dll` + `cublasLt64_12.dll` 同时存在为判据）：
///
/// 1. `dylib_dir/cuda12` 与 `dylib_dir`；
/// 2. `exe_dir/cuda12`、`exe_dir/bin/cuda12`；
/// 3. 从 `current_exe()` / `current_dir()` 向上回溯最多 [`MAX_ANCESTOR_DEPTH`] 层找 `<root>/bin/cuda12`；
/// 4. 环境变量 `CUDA_PATH` 下的 `bin`。
pub fn resolve_cuda_dll_dir(dylib_dir: Option<&Path>) -> Option<PathBuf> {
    if let Some(dir) = dylib_dir {
        for candidate in [dir.join("cuda12"), dir.to_path_buf()] {
            if is_cuda_dll_dir(&candidate) {
                return Some(candidate);
            }
        }
    }

    if let Some(exe_dir) = current_exe_dir() {
        for candidate in [exe_dir.join("cuda12"), exe_dir.join("bin").join("cuda12")] {
            if is_cuda_dll_dir(&candidate) {
                return Some(candidate);
            }
        }
    }

    for root in ancestor_roots() {
        let candidate = root.join("bin").join("cuda12");
        if is_cuda_dll_dir(&candidate) {
            return Some(candidate);
        }
    }

    if let Some(cuda_path) = non_empty_env_path("CUDA_PATH") {
        let candidate = cuda_path.join("bin");
        if is_cuda_dll_dir(&candidate) {
            return Some(candidate);
        }
    }

    None
}

fn env_ort_dylib_override() -> Option<PathBuf> {
    let path = non_empty_env_path("ORT_DYLIB_PATH")?;
    path.is_file().then_some(path)
}

fn non_empty_env_path(key: &str) -> Option<PathBuf> {
    let raw = std::env::var_os(key)?;
    if raw.is_empty() {
        return None;
    }
    Some(PathBuf::from(raw))
}

fn current_exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
}

/// `current_exe()` 与 `current_dir()` 向上回溯得到的去重祖先目录列表。
fn ancestor_roots() -> Vec<PathBuf> {
    let mut roots: Vec<PathBuf> = Vec::with_capacity(MAX_ANCESTOR_DEPTH * 2);
    if let Some(dir) = current_exe_dir() {
        collect_ancestors(&dir, &mut roots);
    }
    if let Ok(dir) = std::env::current_dir() {
        collect_ancestors(&dir, &mut roots);
    }
    roots
}

fn collect_ancestors(start: &Path, out: &mut Vec<PathBuf>) {
    for ancestor in start.ancestors().take(MAX_ANCESTOR_DEPTH) {
        if !out.iter().any(|known| known == ancestor) {
            out.push(ancestor.to_path_buf());
        }
    }
}

fn is_cuda_dll_dir(dir: &Path) -> bool {
    dir.is_dir() && dir.join("cublas64_12.dll").is_file() && dir.join("cublasLt64_12.dll").is_file()
}

/// 把命中的 CUDA 目录注入进程动态库搜索空间（进程内仅一次）。
///
/// Windows 下同时做两件事：
/// 1. 前置写入进程 `PATH`（`onnxruntime_providers_cuda.dll` 靠它解析 `cublas*`/`cudnn*`）；
/// 2. 调用 `SetDllDirectoryW`，让 `LoadLibrary` 的默认搜索路径也覆盖该目录。
#[cfg(target_os = "windows")]
fn register_cuda_dll_dir(dir: &Path) {
    let registered = CUDA_DIR_REGISTERED.get_or_init(|| {
        // SAFETY（`std::env::set_var`）：Rust 2024 起该函数为 unsafe，因为与并发的 `getenv`
        // 存在数据竞争。此处的唯一写入点被 `OnceLock::get_or_init`（进程内只跑一次）+ 下面的
        // `PATH_WRITE_GUARD` 互斥锁（临界区内单线程）双重保护；并且该调用发生在
        // `ort::init_from` 之前——此时进程里还没有任何 ONNX Runtime 线程，因此不存在
        // 与 ORT/CUDA 线程并发读写环境块的窗口。
        let _guard = PATH_WRITE_GUARD
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());

        let dir_string = dir.to_string_lossy().into_owned();
        let current = std::env::var_os("PATH")
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_default();
        let known = current
            .split(';')
            .any(|entry| entry.trim_end_matches(['\\', '/']) == dir_string);
        if !known {
            let merged = if current.is_empty() {
                dir_string.clone()
            } else {
                format!("{dir_string};{current}")
            };
            unsafe { std::env::set_var("PATH", merged) };
        }

        set_dll_directory(dir);
        tracing::info!(cuda_dir = %dir_string, "CUDA runtime dir injected into process search path");
        Some(dir.to_path_buf())
    });

    tracing::debug!(registered = ?registered.as_deref(), "CUDA dll dir registration gate");
}

/// 非 Windows 平台没有 DLL 搜索路径概念，仅记录一条 debug 日志。
#[cfg(not(target_os = "windows"))]
fn register_cuda_dll_dir(dir: &Path) {
    let registered = CUDA_DIR_REGISTERED.get_or_init(|| Some(dir.to_path_buf()));
    tracing::debug!(
        registered = ?registered.as_deref(),
        "non-Windows host: CUDA dll dir recorded only"
    );
}

#[cfg(target_os = "windows")]
fn set_dll_directory(dir: &Path) {
    use std::os::windows::ffi::OsStrExt;

    // 最小 FFI 声明：不为此引入 `windows-sys` 依赖。
    unsafe extern "system" {
        fn SetDllDirectoryW(lp_path_name: *const u16) -> i32;
    }

    let wide: Vec<u16> = dir
        .as_os_str()
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();
    // SAFETY：`wide` 以 NUL 结尾且在调用期间保持存活；`SetDllDirectoryW` 只读取该缓冲区。
    let applied = unsafe { SetDllDirectoryW(wide.as_ptr()) };
    if applied == 0 {
        tracing::debug!(cuda_dir = %dir.display(), "SetDllDirectoryW returned FALSE");
    }
}

#[cfg(test)]
mod tests {
    use super::{resolve_cuda_dll_dir, resolve_ort_dylib};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    /// 测试用临时目录（不引入 `tempfile` 依赖，退出时显式清理）。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "core-onnx-infer-{tag}-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }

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

    #[test]
    fn explicit_dylib_wins_when_file_exists() {
        let dir = TempDir::new("explicit");
        let explicit = dir.touch("onnxruntime.dll");
        assert_eq!(resolve_ort_dylib(Some(&explicit)), Some(explicit));
    }

    #[test]
    fn missing_explicit_dylib_is_not_adopted() {
        let dir = TempDir::new("missing");
        let bogus = dir.path().join("does-not-exist").join("onnxruntime.dll");
        assert!(!bogus.exists());
        assert_ne!(resolve_ort_dylib(Some(&bogus)), Some(bogus));
    }

    #[test]
    fn cuda_dir_prefers_dylib_dir_subfolder() {
        let dir = TempDir::new("cuda-priority");
        dir.touch("cublas64_12.dll");
        dir.touch("cublasLt64_12.dll");
        dir.touch("cuda12/cublas64_12.dll");
        dir.touch("cuda12/cublasLt64_12.dll");

        let found = resolve_cuda_dll_dir(Some(dir.path()));
        assert_eq!(found, Some(dir.path().join("cuda12")));
    }

    #[test]
    fn cuda_dir_falls_back_to_dylib_dir() {
        let dir = TempDir::new("cuda-fallback");
        dir.touch("cublas64_12.dll");
        dir.touch("cublasLt64_12.dll");

        let found = resolve_cuda_dll_dir(Some(dir.path()));
        assert_eq!(found, Some(dir.path().to_path_buf()));
    }

    #[test]
    fn cuda_dir_requires_both_cublas_dlls() {
        let dir = TempDir::new("cuda-partial");
        dir.touch("cublas64_12.dll");
        // 只命中一半的目录不得被采纳（后续优先级链可能命中仓内 bin/cuda12，
        // 因此这里断言「没选这个残缺目录」而不是「一定是 None」）。
        assert_ne!(
            resolve_cuda_dll_dir(Some(dir.path())),
            Some(dir.path().to_path_buf())
        );
    }

    #[test]
    fn empty_dir_is_never_adopted() {
        let dir = TempDir::new("empty");
        assert_ne!(
            resolve_ort_dylib(Some(dir.path())),
            Some(dir.path().to_path_buf())
        );
        assert_ne!(
            resolve_cuda_dll_dir(Some(dir.path())),
            Some(dir.path().to_path_buf())
        );
    }
}