//! 🛡️ 紫电 AI - 2026 SOTA 工业级日志与硬件黑匣子中台 (logging.rs)
//! 支持双轨输出 (每日自动切片落盘 + tracing→log 桥接进 tauri-plugin-log 的
//! zidian*.log/Stdout 双轨)、非阻塞高性能队列与开机硬件自愈诊断。
//!
//! 为什么需要桥接层：`app-ort` / `core-onnx-infer` / `service-*` 等底座 crate 统一用
//! `tracing` 宏输出，而 `zidian*.log` 与 Stdout 双轨的真身是 `tauri-plugin-log`
//! （挂在 `log` crate 上）。没有桥接时 tracing 事件永远到不了 zidian*.log，
//! 造成「选了 CPU 还是 CUDA 在日志里看不到」的运维盲区。

use core_security::PortableEngine;
use std::fmt::Write as _;
use std::path::PathBuf;
use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::{filter::EnvFilter, fmt, layer::SubscriberExt, Layer};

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
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        if visitor.message.is_empty() {
            return;
        }
        // 级别如实透传：warn/error 在 tauri-plugin-log 里不会被 Info 门槛吞掉。
        match *event.metadata().level() {
            tracing::Level::TRACE => log::trace!("{}", visitor.message),
            tracing::Level::DEBUG => log::debug!("{}", visitor.message),
            tracing::Level::INFO => log::info!("{}", visitor.message),
            tracing::Level::WARN => log::warn!("{}", visitor.message),
            tracing::Level::ERROR => log::error!("{}", visitor.message),
        }
    }
}

/// 从事件字段里摘出 `message`（tracing 的 message 字段按 Display 语义落文本）。
#[derive(Default)]
struct MessageVisitor {
    message: String,
}

impl tracing::field::Visit for MessageVisitor {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            // `core::fmt::Arguments` 的 Debug 实现即其 Display 输出，不会带引号。
            write!(self.message, "{value:?}").ok();
        }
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
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::LogBridgeLayer;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::SubscriberExt;

    /// 测试专用 `log` 记录器：把记录文本全部收进内存断言。
    #[derive(Clone)]
    struct CaptureLogger(Arc<Mutex<Vec<String>>>);

    impl log::Log for CaptureLogger {
        fn enabled(&self, _metadata: &log::Metadata) -> bool {
            true
        }

        fn log(&self, record: &log::Record) {
            self.0.lock().unwrap().push(record.args().to_string());
        }

        fn flush(&self) {}
    }

    /// 桥接层白盒断言：tracing 事件必须原文（无引号包裹）落进 log 记录，
    /// 级别如实透传。这是「CPU/CUDA 选型能在 zidian*.log 里看到」的机制底座。
    #[test]
    fn bridge_forwards_tracing_events_into_log_records() {
        let captured = Arc::new(Mutex::new(Vec::new()));
        log::set_boxed_logger(Box::new(CaptureLogger(captured.clone())))
            .expect("测试二进制内只能装一次全局 logger");
        log::set_max_level(log::LevelFilter::Trace);

        // 与 init_logging 同路径：直装订阅器，不碰 log 记录器
        // （绝不用 try_init：default feature 带 tracing-log 会抢装 LogTracer）。
        let subscriber = tracing_subscriber::registry().with(LogBridgeLayer);
        let dispatch: tracing::Dispatch = subscriber.into();
        assert!(
            tracing::dispatcher::set_global_default(dispatch).is_ok(),
            "全局 tracing 订阅器必须能直接装好"
        );

        tracing::info!("hello {} world", "cuda");
        tracing::warn!("tile {}/{} done", 3, 8);
        tracing::error!("plain failure message");

        let records = captured.lock().unwrap();
        assert!(
            records.iter().any(|r| r == "hello cuda world"),
            "带参 message 必须原文转发且无引号: {records:?}"
        );
        assert!(
            records.iter().any(|r| r == "tile 3/8 done"),
            "多参数 message 必须原文转发: {records:?}"
        );
        assert!(
            records.iter().any(|r| r == "plain failure message"),
            "无参 message 也必须原文转发: {records:?}"
        );
    }
}
