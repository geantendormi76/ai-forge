//! 🛡️ 紫电 AI - 2026 SOTA 工业级日志与硬件黑匣子中台 (logging.rs)
//! 支持双轨输出 (每日自动切片落盘 + tracing→log 桥接进 tauri-plugin-log 的
//! zidian*.log/Stdout 双轨)、非阻塞高性能队列与开机硬件自愈诊断。
//!
//! 为什么需要桥接层：`app-ort` / `core-onnx-infer` / `service-*` 等底座 crate 统一用
//! `tracing` 宏输出，而 `zidian*.log` 与 Stdout 双轨的真身是 `tauri-plugin-log`
//! （挂在 `log` crate 上）。没有桥接时 tracing 事件永远到不了 zidian*.log，
//! 造成「选了 CPU 还是 CUDA 在日志里看不到」的运维盲区。

use core_security::PortableEngine;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{filter::EnvFilter, fmt, layer::SubscriberExt, Layer};

/// 崩溃黑匣子文件名：panic 现场同步 append 落盘，供诊断报告与用户反馈直接引用。
pub const CRASH_LOG_FILE: &str = "crash.log";

/// tauri-plugin-log 的 Folder 目标文件名前缀（`zidian.log` 与滚动后的 `zidian.<日期>.log`）。
const ZIDIAN_LOG_PREFIX: &str = "zidian";

/// 诊断报告里附带 `crash.log` 的尾部行数。
const CRASH_TAIL_LINES: usize = 40;

/// tracing → `log` crate 桥接层：把每条 tracing 事件按级别转发给全局 `log` 记录器，
/// 由 `tauri-plugin-log` 统一写入 zidian*.log 与 Stdout。
///
/// 为什么不用 `tracing-log` 的 `LogTracer`：那是 log→tracing 的反方向，且会抢占
/// `log` 全局记录器导致 tauri-plugin-log 的落盘目标失效。方向必须是 tracing→log。
struct LogBridgeLayer;

impl<S> tracing_subscriber::layer::Layer<S> for LogBridgeLayer
where
    S: tracing::Subscriber + Send + Sync + 'static,
{
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _ctx: tracing_subscriber::layer::Context<'_, S>,
    ) {
        let mut visitor = EventTextVisitor::default();
        event.record(&mut visitor);
        if visitor.text.is_empty() {
            return;
        }
        // 级别与 target 双透传：
        // - 级别如实透传，warn/error 在 tauri-plugin-log 里不会被 Info 门槛吞掉；
        // - target 必须带原始 tracing 事件的 `metadata.target()`，否则所有底座 crate
        //   （`ort` / `core_onnx_infer` / `service-*`）的记录都会塌成同一个
        //   `ai_forge_lib::logging`，`ort=warn` 这类按 target 的过滤规则彻底失效。
        //
        // 为什么用 `log::log!` 宏而不是 `log::logger().log(...)`：宏在全局 logger
        // 尚未装好时是静默 no-op（插件初始化前的早期事件不会 panic），而
        // `log::logger()` 在无 logger 时会直接 panic。
        log::log!(
            target: event.metadata().target(),
            log_level_of(*event.metadata().level()),
            "{}",
            visitor.text
        );
    }
}

/// tracing 级别 → log crate 级别的如实映射（无降级、无静默丢弃）。
fn log_level_of(level: tracing::Level) -> log::Level {
    match level {
        tracing::Level::TRACE => log::Level::Trace,
        tracing::Level::DEBUG => log::Level::Debug,
        tracing::Level::INFO => log::Level::Info,
        tracing::Level::WARN => log::Level::Warn,
        tracing::Level::ERROR => log::Level::Error,
    }
}

/// 采集事件的全部文本：`message` 原文 + 其余结构化字段（`key=value`）。
///
/// 为什么必须连字段一起采：桥接层的落点是 `log` crate，而 `log::Record` 只能带一个
/// 格式化后的文本参数。只采 `message` 会把 `reason=...` / `cuda_dir=...` 这类运维判据
/// 整个丢掉（zidian*.log 里就只剩「回退 CPU」而看不到为什么），因此在这里把字段
/// 内联成文本。
#[derive(Default)]
struct EventTextVisitor {
    text: String,
}

impl EventTextVisitor {
    /// 追加一段已格式化的文本，字段与 message 之间用单空格分隔。
    fn push(&mut self, piece: &str) {
        if !self.text.is_empty() && !piece.is_empty() {
            self.text.push(' ');
        }
        self.text.push_str(piece);
    }
}

impl tracing::field::Visit for EventTextVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            // `core::fmt::Arguments` 的 Debug 实现即其 Display 输出，不会带引号。
            self.push(&format!("{value:?}"));
            return;
        }
        // 其余字段（`%` 包装的 Display 值 Debug 输出不带引号，`?` 值保持 Debug 形态）。
        self.push(&format!("{}={value:?}", field.name()));
    }
}

/// 获取规范化的日志物理存储根目录 (%LOCALAPPDATA%\紫电AI\Data\logs 或 ./Data/logs)
pub fn resolve_logs_dir() -> PathBuf {
    // 1. 便携模式最高优先级 (./Data/logs)
    if let Some(portable_logs) = PortableEngine::resolve_data_path("logs") {
        let _ = std::fs::create_dir_all(&portable_logs);
        return portable_logs;
    }

    // 2. 标准模式：%LOCALAPPDATA%\紫电AI\Data\logs
    if let Ok(local_appdata) = std::env::var("LOCALAPPDATA") {
        let log_dir = PathBuf::from(&local_appdata)
            .join("紫电AI")
            .join("Data")
            .join("logs");
        let _ = std::fs::create_dir_all(&log_dir);
        return log_dir;
    }

    let fallback = PathBuf::from("logs");
    let _ = std::fs::create_dir_all(&fallback);
    fallback
}

/// 初始化全局 tracing 订阅器（在主程序 run() 开头调用，返回的 guard 必须活到进程退出）。
///
/// 双轨落点：
/// 1. `tracing_appender` 每日滚动切片 `app.YYYY-MM-DD.log`（生产黑匣子原件）；
/// 2. [`LogBridgeLayer`] 把事件转发进 `log` crate，由 tauri-plugin-log 写 zidian*.log
///    与 Stdout（全局 logger 在插件初始化时装好，晚于本函数调用，早期事件会无损落进第 1 轨）。
pub fn init_logging() -> Option<WorkerGuard> {
    let logs_dir = resolve_logs_dir();

    // 每日自动滚动切片文件 (例如: app.2026-08-26.log)
    let file_appender = tracing_appender::rolling::daily(&logs_dir, "app");
    let (non_blocking_file, guard) = tracing_appender::non_blocking(file_appender);

    let file_layer = fmt::layer()
        .with_ansi(false)
        .with_target(true)
        .with_thread_names(true)
        .with_writer(non_blocking_file)
        .with_filter(EnvFilter::new("info,ort=warn,core_onnx_infer=info,service_upscale=info"));

    // Stdout 不再单独挂 fmt 层：tauri-plugin-log 的 Stdout 目标经桥接层已覆盖，
    // 双挂会让每条 tracing 日志在控制台打印两遍。
    let subscriber = tracing_subscriber::registry()
        .with(file_layer)
        .with(LogBridgeLayer);

    // 铁律：绝不能用 `SubscriberInitExt::try_init/init`——本依赖图里
    // tracing-subscriber 的 default feature 带着 `tracing-log`，try_init 会顺手
    // `LogTracer::init()` 抢占 `log` 全局记录器：一是让 tauri-plugin-log 的
    // zidian*.log/Stdout 双轨彻底失效，二是与本桥接层形成 log→tracing→log 回流。
    // 直装 tracing 全局订阅器，把 log crate 的记录器留给 tauri-plugin-log。
    let dispatch: tracing::Dispatch = subscriber.into();
    if tracing::dispatcher::set_global_default(dispatch).is_ok() {
        Some(guard)
    } else {
        None
    }
}

/// 写入开机硬件黑匣子诊断头。
///
/// 独立成 pub 函数并由 `run()` 的 setup 阶段调用：此时 tauri-plugin-log 的全局
/// logger 已装好，黑匣子头能同时落进 zidian*.log 与 app.*.log 双轨。
pub fn emit_blackbox_header() {
    let logs_dir = resolve_logs_dir();
    tracing::info!("======================================================================");
    tracing::info!("🚀 [紫电 AI] 工业级桌面工坊已点火启动 (生产黑匣子已激活)");
    tracing::info!("📁 [日志物理路径] {:?}", logs_dir);
    tracing::info!("🖥️ [系统环境] OS: {} | Arch: {}", std::env::consts::OS, std::env::consts::ARCH);

    #[cfg(target_os = "windows")]
    {
        let sys32_nvcuda = std::path::Path::new(r"C:\Windows\System32\nvcuda.dll");
        if sys32_nvcuda.exists() {
            tracing::info!("🎮 [显卡驱动] NVIDIA 驱动核心 (nvcuda.dll) 在线");
        } else {
            tracing::warn!("⚠️ [显卡驱动] 未检测到 System32/nvcuda.dll，可能未安装 NVIDIA 独显驱动");
        }

        let sys32_vc = std::path::Path::new(r"C:\Windows\System32\vcruntime140.dll");
        if sys32_vc.exists() {
            tracing::info!("🧩 [VC++ 运行库] 微软 VC++ 2015-2022 基础库已就绪");
        } else {
            tracing::warn!("⚠️ [VC++ 运行库] 未检测到 vcruntime140.dll，可能需要安装运行库");
        }
    }
    tracing::info!("======================================================================\n");
}

/// 一键生成当前系统的白盒诊断报告文本 (用于前端一键复制/用户反馈)
pub fn generate_diagnostic_summary() -> String {
    let mut lines = Vec::new();
    lines.push("=== 📋 紫电 AI 客户端诊断报告 ===".to_string());
    lines.push(format!("• 操作系统: {} / {}", std::env::consts::OS, std::env::consts::ARCH));
    lines.push(format!("• 便携模式: {}", if PortableEngine::is_portable() { "已激活 (./Data)" } else { "标准模式 (%LOCALAPPDATA%)" }));
    lines.push(format!("• 日志目录: {:?}", resolve_logs_dir()));

    #[cfg(target_os = "windows")]
    {
        let nvcuda = std::path::Path::new(r"C:\Windows\System32\nvcuda.dll").exists();
        let vcruntime = std::path::Path::new(r"C:\Windows\System32\vcruntime140.dll").exists();
        lines.push(format!("• NVIDIA 驱动: {}", if nvcuda { "✅ 正常 (nvcuda.dll 在线)" } else { "❌ 异常/缺失" }));
        lines.push(format!("• VC++ 运行库: {}", if vcruntime { "✅ 正常" } else { "⚠️ 缺失" }));
    }

    let base_dir = core_models_download::ModelManager::resolve_models_base_dir();
    lines.push(format!("• 模型存储基准区: {:?}", base_dir));

    let cuda_runtime = core_models_download::ModelManager::resolve_cuda_runtime_dir();
    lines.push(format!("• CUDA 运行时目录: {:?}", cuda_runtime));

    lines.push("=================================".to_string());
    // 脱敏与 get_diagnostic_report 同口径：任何对外输出的诊断文本都不得带真实用户名。
    redact_user_paths(&lines.join("\n"))
}

/// 把 panic payload 转成人可读文本（`&str` / `String` 原样，其余走 Debug）。
fn panic_payload_to_string(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(text) = payload.downcast_ref::<&str>() {
        return (*text).to_string();
    }
    if let Some(text) = payload.downcast_ref::<String>() {
        return text.clone();
    }
    format!("{payload:?}")
}

/// 崩溃记录文本（纯函数，可离线单测）。
fn format_crash_record(timestamp: &str, thread: &str, location: &str, payload: &str) -> String {
    format!(
        "[{timestamp}] 💥 PANIC\n  thread   = {thread}\n  location = {location}\n  payload  = {payload}\n"
    )
}

/// 同步 append 一条崩溃记录进 `<logs_dir>/crash.log`。
///
/// 为什么同步：release 档是 `panic = "abort"`，非阻塞队列来不及刷盘进程就已终止。
fn append_crash_record(logs_dir: &Path, record: &str) -> std::io::Result<()> {
    let _ = std::fs::create_dir_all(logs_dir);
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(logs_dir.join(CRASH_LOG_FILE))?;
    file.write_all(record.as_bytes())?;
    file.flush()?;
    Ok(())
}

/// 注册崩溃黑匣子钩子：崩溃前把时间戳、线程名、payload、源码位置同步写进
/// `<logs_dir>/crash.log`，并同步经 `log::error!` 输出一份。
///
/// 铁律：钩子里绝不 panic——二次 panic 会立刻 abort 并抹掉刚写的现场，
/// 因此所有 I/O 与格式化一律 `let _ =` / 不可失败路径。
pub fn install_panic_hook(logs_dir: PathBuf) {
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current()
            .name()
            .unwrap_or("<unnamed-thread>")
            .to_string();
        let location = match info.location() {
            Some(loc) => format!("{}:{}:{}", loc.file(), loc.line(), loc.column()),
            None => "<location unknown>".to_string(),
        };
        let record = format_crash_record(
            &format_utc_now(),
            &thread,
            &location,
            &panic_payload_to_string(info.payload()),
        );
        let _ = append_crash_record(&logs_dir, &record);
        log::error!(target: "ai-forge::panic", "{record}");
    }));
}

/// 当前 UTC 时间戳 `YYYY-MM-DD HH:MM:SSZ`。
///
/// 不引入 `chrono`：崩溃路径上不该为新依赖买单，日历换算只有十几行。
pub fn format_utc_now() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|delta| delta.as_secs() as i64)
        .unwrap_or(0);
    format_utc_timestamp(secs)
}

/// Unix 秒 → UTC 时间戳（纯函数，可离线单测）。
fn format_utc_timestamp(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let second_of_day = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}Z",
        year,
        month,
        day,
        second_of_day / 3600,
        (second_of_day % 3600) / 60,
        second_of_day % 60
    )
}

/// 天数 → 格里历 (年, 月, 日)（Howard Hinnant `civil_from_days` 算法）。
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = (z - era * 146_097) as u64;
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_index + 2) / 5 + 1) as u32;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

/// 列出 `logs_dir` 下全部 `zidian*.log`，附各自修改时间（取不到时间的按 UNIX_EPOCH 算）。
fn collect_zidian_logs(logs_dir: &Path) -> Vec<(PathBuf, SystemTime)> {
    // read_dir 失败时当「没有日志」处理：诊断链路不能因为目录不可读而阻断。
    let entries = std::fs::read_dir(logs_dir).into_iter().flatten();
    entries
        .filter_map(|entry| {
            let path = entry.ok().map(|e| e.path())?;
            let file_name = path.file_name().and_then(|n| n.to_str())?.to_string();
            if !file_name.starts_with(ZIDIAN_LOG_PREFIX) || !file_name.ends_with(".log") {
                return None;
            }
            let modified = std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            Some((path, modified))
        })
        .collect()
}

/// `logs_dir` 下按修改时间最新的 `zidian*.log`。
fn newest_zidian_log(logs_dir: &Path) -> Option<PathBuf> {
    collect_zidian_logs(logs_dir)
        .into_iter()
        .max_by(|a, b| a.1.cmp(&b.1))
        .map(|(path, _)| path)
}

/// 取文本末尾 `max_lines` 行（行不足时全量返回）。
fn tail_lines(text: &str, max_lines: usize) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    if start >= lines.len() {
        return String::new();
    }
    format!("{}\n", lines[start..].join("\n"))
}

/// 读取最近 `max_lines` 行真实流水日志；存在非空 `crash.log` 时附带其最后
/// [`CRASH_TAIL_LINES`] 行崩溃现场。返回文本不做脱敏（由调用方决定）。
pub fn read_recent_log_tail(logs_dir: &Path, max_lines: usize) -> String {
    let mut report = String::new();

    match newest_zidian_log(logs_dir) {
        Some(path) => {
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or("zidian*.log");
            report.push_str(&format!("--- 最近 {max_lines} 行流水日志: {file_name} ---\n"));
            match std::fs::read_to_string(&path) {
                Ok(text) => report.push_str(&tail_lines(&text, max_lines)),
                Err(err) => report.push_str(&format!("[读取失败] {err}\n")),
            }
        }
        None => report.push_str("--- 未找到 zidian*.log（应用尚未产生落盘日志）---\n"),
    }

    let crash_path = logs_dir.join(CRASH_LOG_FILE);
    if let Ok(crash_text) = std::fs::read_to_string(&crash_path) {
        if !crash_text.trim().is_empty() {
            report.push_str(&format!(
                "\n--- crash.log 最近 {CRASH_TAIL_LINES} 行（崩溃现场）---\n"
            ));
            report.push_str(&tail_lines(&crash_text, CRASH_TAIL_LINES));
        }
    }

    report
}

/// 把 `C:\Users\<任意用户名>\`（大小写不敏感，兼容 `/` 与 `\`）脱敏成
/// `C:\Users\<USER>\`。用户反馈里的绝对路径不该带出真实用户名。
pub fn redact_user_paths(text: &str) -> String {
    const REDACTED: &str = r"C:\Users\<USER>\";
    let chars: Vec<char> = text.chars().collect();
    let lower: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();

    let mut redacted = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < chars.len() {
        match redact_span(&lower, cursor) {
            Some(end) => {
                redacted.push_str(REDACTED);
                cursor = end;
            }
            None => {
                redacted.push(chars[cursor]);
                cursor += 1;
            }
        }
    }
    redacted
}

/// 若 `start` 处是一段 `C:<sep>users<sep><用户名><sep>`，返回该段结束后的下标。
fn redact_span(lowered: &[char], start: usize) -> Option<usize> {
    const USERS: [char; 5] = ['u', 's', 'e', 'r', 's'];

    let at = |offset: usize| -> Option<char> { lowered.get(start + offset).copied() };
    if at(0)? != 'c' || at(1)? != ':' {
        return None;
    }
    if !is_path_sep(at(2)?) {
        return None;
    }
    if start + 8 > lowered.len() || !lowered[start + 3..start + 8].eq(USERS.as_slice()) {
        return None;
    }
    if !is_path_sep(at(8)?) {
        return None;
    }
    // 用户名必须非空且以分隔符收尾（`C:\Users\` 这种裸前缀不动）。
    let mut end = start + 9;
    while end < lowered.len() && !is_path_sep(lowered[end]) {
        end += 1;
    }
    if end == start + 9 || end >= lowered.len() {
        return None;
    }
    Some(end + 1)
}

fn is_path_sep(ch: char) -> bool {
    ch == '\\' || ch == '/'
}

/// 启动时只保留最近 `keep` 份 `zidian*.log`，返回实际删除份数。
///
/// 为什么需要：改用 [`tauri_plugin_log::RotationStrategy::KeepAll`] 后旧日志不会
/// 被覆盖，磁盘会无限膨胀；这里在插件初始化前把历史份数收敛到 `keep`。
pub fn prune_old_logs(logs_dir: &Path, keep: usize) -> usize {
    let mut logs = collect_zidian_logs(logs_dir);
    logs.sort_by_key(|(_, modified)| std::cmp::Reverse(*modified));

    let mut removed = 0;
    for (index, (path, _)) in logs.into_iter().enumerate() {
        if index < keep {
            continue;
        }
        if std::fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex, OnceLock};
    use tracing_subscriber::layer::SubscriberExt;

    /// 测试专用 `log` 记录器：把 `(target, 文本)` 全部收进内存断言。
    #[derive(Clone)]
    struct CaptureLogger(Arc<Mutex<Vec<(String, String)>>>);

    impl log::Log for CaptureLogger {
        fn enabled(&self, _metadata: &log::Metadata) -> bool {
            true
        }

        fn log(&self, record: &log::Record) {
            self.0.lock().unwrap().push((
                record.target().to_string(),
                record.args().to_string(),
            ));
        }

        fn flush(&self) {}
    }

    /// 全局 `log` 记录器在一个测试二进制里只能装一次，因此捕获缓冲区做成进程级共享：
    /// 多个测试各自发自己唯一的事件文本，再在自己的记录里找。
    type CapturedRecords = Arc<Mutex<Vec<(String, String)>>>;

    static CAPTURED: OnceLock<CapturedRecords> = OnceLock::new();
    static SUBSCRIBER_INSTALLED: OnceLock<()> = OnceLock::new();

    /// 装好共享捕获记录器（幂等）。
    fn capture_records() -> CapturedRecords {
        CAPTURED
            .get_or_init(|| {
                let captured = Arc::new(Mutex::new(Vec::new()));
                log::set_boxed_logger(Box::new(CaptureLogger(captured.clone())))
                    .expect("测试二进制内只能装一次全局 logger");
                log::set_max_level(log::LevelFilter::Trace);
                captured
            })
            .clone()
    }

    /// 与 `init_logging` 同路径装全局订阅器（幂等），绝不碰 `log` 记录器。
    fn install_bridge_subscriber() {
        SUBSCRIBER_INSTALLED.get_or_init(|| {
            // 绝不用 try_init：default feature 带 tracing-log 会抢装 LogTracer。
            let subscriber = tracing_subscriber::registry().with(LogBridgeLayer);
            let dispatch: tracing::Dispatch = subscriber.into();
            assert!(
                tracing::dispatcher::set_global_default(dispatch).is_ok(),
                "全局 tracing 订阅器必须能直接装好"
            );
        });
    }

    /// 桥接层白盒断言：tracing 事件必须原文（无引号包裹）落进 log 记录，
    /// 级别如实透传。这是「CPU/CUDA 选型能在 zidian*.log 里看到」的机制底座。
    #[test]
    fn bridge_forwards_tracing_events_into_log_records() {
        let captured = capture_records();
        install_bridge_subscriber();

        tracing::info!("hello {} world", "cuda");
        tracing::warn!("tile {}/{} done", 3, 8);
        tracing::error!("plain failure message");

        let records = captured.lock().unwrap();
        assert!(
            records.iter().any(|(_, r)| r == "hello cuda world"),
            "带参 message 必须原文转发且无引号: {records:?}"
        );
        assert!(
            records.iter().any(|(_, r)| r == "tile 3/8 done"),
            "多参数 message 必须原文转发: {records:?}"
        );
        assert!(
            records.iter().any(|(_, r)| r == "plain failure message"),
            "无参 message 也必须原文转发: {records:?}"
        );
    }

    /// target 透传回归：桥接后记录必须带原 `tracing` 事件的 target，
    /// 否则所有底座 crate 的记录都塌成同一个模块名，`ort=warn` 类按 target 的
    /// 过滤规则彻底失效。
    #[test]
    fn bridge_preserves_original_tracing_target() {
        let captured = capture_records();
        install_bridge_subscriber();

        tracing::info!(target: "ort::session", "ort target passthrough probe");
        tracing::warn!(target: "service_upscale::pipeline", "service target probe");

        let records = captured.lock().unwrap();
        assert!(
            records.iter().any(|(target, r)| target == "ort::session" && r == "ort target passthrough probe"),
            "ort target 必须原样透传: {records:?}"
        );
        assert!(
            records
                .iter()
                .any(|(target, r)| target == "service_upscale::pipeline" && r == "service target probe"),
            "service target 必须原样透传: {records:?}"
        );
    }

    /// 结构化字段不得被丢弃：`reason=...` 这类运维判据必须真实出现在日志行里，
    /// 否则「为什么这台机器走了 CPU」在 zidian*.log 里永远查不到。
    #[test]
    fn bridge_keeps_structured_fields_in_log_line() {
        let captured = capture_records();
        install_bridge_subscriber();

        tracing::warn!(
            reason = %"cuda feature 未编译启用",
            driver_present = ?Option::<bool>::None,
            "CUDA 不可用，回退 CPU EP"
        );

        let records = captured.lock().unwrap();
        assert!(
            records.iter().any(|(_, r)| r.contains("reason=cuda feature 未编译启用")),
            "reason 字段必须落在日志行里: {records:?}"
        );
        assert!(
            records.iter().any(|(_, r)| r.contains("driver_present=None")),
            "Debug 字段必须落在日志行里: {records:?}"
        );
        assert!(
            records.iter().any(|(_, r)| r.contains("CUDA 不可用，回退 CPU EP")),
            "message 正文必须与字段共存: {records:?}"
        );
    }

    /// 脱敏回归：用户反馈里不得带出真实用户名（大小写、分隔符、中文用户名全兼容）。
    #[test]
    fn redact_user_paths_masks_every_drive_users_form() {
        assert_eq!(
            redact_user_paths(r"C:\Users\52484\AppData\Local\紫电AI\Data\logs\zidian.log"),
            r"C:\Users\<USER>\AppData\Local\紫电AI\Data\logs\zidian.log"
        );
        // 只脱敏 `C:\Users\<用户名>\` 这一段，其余分隔符形态原样保留
        assert_eq!(
            redact_user_paths("c:/users/johnny/Documents/a.mp4"),
            r"C:\Users\<USER>\Documents/a.mp4"
        );
        assert_eq!(
            redact_user_paths(r"\\?\C:\Users\张三 李四\Desktop\x.pdf"),
            r"\\?\C:\Users\<USER>\Desktop\x.pdf"
        );
        // 裸前缀 / 空用户名 / 非 Users 目录都不得被误伤
        assert_eq!(redact_user_paths(r"C:\Users\"), r"C:\Users\");
        assert_eq!(redact_user_paths(r"D:\Users\bob\x"), r"D:\Users\bob\x");
        assert_eq!(
            redact_user_paths(r"C:\Program Files\紫电AI\bin"),
            r"C:\Program Files\紫电AI\bin"
        );
        // 幂等：已脱敏文本再过一遍不变
        let once = redact_user_paths(r"C:\Users\bob\x");
        assert_eq!(redact_user_paths(&once), once);
    }

    /// 测试用临时日志目录（不引入 `tempfile` 依赖，退出时显式清理）。
    struct TempLogDir {
        path: PathBuf,
    }

    impl TempLogDir {
        fn new(tag: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
            let unique = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ai-forge-logs-{tag}-{}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp logs dir");
            Self { path }
        }

        fn write(&self, file_name: &str, content: &str) {
            std::fs::write(self.path.join(file_name), content).expect("write temp log");
        }
    }

    impl Drop for TempLogDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// 尾部截断回归：取末尾 N 行，并按修改时间选中最新的 `zidian*.log`，
    /// 附带非空 `crash.log` 的崩溃现场。
    #[test]
    fn read_recent_log_tail_tails_newest_log_and_crash() {
        let dir = TempLogDir::new("tail");
        // 旧一份先写，再睡一小会儿让 mtime 严格递增（NTFS 分辨率 ~10ms）
        dir.write("zidian.2020-01-01_00-00-00.log", "stale-old-line\n");
        std::thread::sleep(std::time::Duration::from_millis(120));
        let newest_lines: String = (0..10)
            .map(|index| format!("line-{index}\n"))
            .collect();
        dir.write("zidian.log", &newest_lines);
        dir.write("crash.log", "[2026-08-26 01:02:03Z] 💥 PANIC\n  payload  = 炸了\n");

        let tail = read_recent_log_tail(&dir.path, 5);

        assert!(
            tail.contains("line-9") && tail.contains("line-5") && !tail.contains("line-4"),
            "只能保留末尾 5 行，实际:\n{tail}"
        );
        assert!(
            !tail.contains("stale-old-line"),
            "旧日志不得混进最新一份的尾部，实际:\n{tail}"
        );
        assert!(
            tail.contains("crash.log 最近 40 行") && tail.contains("payload  = 炸了"),
            "非空 crash.log 必须被附带，实际:\n{tail}"
        );
    }

    /// 空 crash.log 与无日志目录都不能谎报内容。
    #[test]
    fn read_recent_log_tail_is_honest_when_empty() {
        let dir = TempLogDir::new("empty");
        dir.write("crash.log", "   \n");
        let tail = read_recent_log_tail(&dir.path, 120);
        assert!(
            tail.contains("未找到 zidian*.log"),
            "没有流水日志时必须如实说明，实际:\n{tail}"
        );
        assert!(
            !tail.contains("crash.log 最近"),
            "空白 crash.log 不得当成崩溃现场，实际:\n{tail}"
        );
    }

    /// 收敛回归：KeepAll 下只留最近 `keep` 份，非 zidian 文件（app.*.log / crash.log）不动。
    #[test]
    fn prune_old_logs_keeps_only_newest_n() {
        let dir = TempLogDir::new("prune");
        for index in 0..4 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            dir.write(&format!("zidian.2026-01-0{index}.log"), "x\n");
        }
        dir.write("app.2026-08-26.log", "keep-me\n");
        dir.write("crash.log", "keep-me-too\n");

        let removed = prune_old_logs(&dir.path, 2);
        assert_eq!(removed, 2, "4 份留 2 份必须删掉 2 份");

        let survivors: Vec<String> = std::fs::read_dir(&dir.path)
            .expect("read temp dir")
            .flatten()
            .filter_map(|entry| entry.file_name().into_string().ok())
            .collect();
        assert!(survivors.contains(&"app.2026-08-26.log".to_string()), "第一轨日志不得被删");
        assert!(survivors.contains(&"crash.log".to_string()), "崩溃黑匣子不得被删");
        assert_eq!(
            survivors.iter().filter(|name| name.starts_with("zidian")).count(),
            2,
            "zidian*.log 必须只剩 2 份，实际 {survivors:?}"
        );
    }

    /// 崩溃记录文本必须同时带上时间戳、线程名、源码位置与 payload（缺一就排不了障）。
    #[test]
    fn crash_record_carries_every_forensic_field() {
        let record = format_crash_record(
            "2026-08-26 01:02:03Z",
            "tokio-3",
            "src/lib.rs:42:9",
            "session 创建失败",
        );
        assert!(record.contains("2026-08-26 01:02:03Z"));
        assert!(record.contains("tokio-3"));
        assert!(record.contains("src/lib.rs:42:9"));
        assert!(record.contains("session 创建失败"));
    }

    /// UTC 时间戳换算（已知 Unix 秒 → 已知日历，避免崩溃现场时间不可信）。
    #[test]
    fn utc_timestamp_formats_known_epoch() {
        // 期望值均经 ISO-8601 基准对照（node `new Date(s*1000).toISOString()`）
        assert_eq!(format_utc_timestamp(0), "1970-01-01 00:00:00Z");
        assert_eq!(format_utc_timestamp(86_399), "1970-01-01 23:59:59Z");
        assert_eq!(format_utc_timestamp(1_700_000_000), "2023-11-14 22:13:20Z");
        assert_eq!(format_utc_timestamp(1_756_166_523), "2025-08-26 00:02:03Z");
    }
}
