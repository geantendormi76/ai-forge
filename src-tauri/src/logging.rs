//! 🛡️ 紫电 AI - 2026 SOTA 工业级日志与硬件黑匣子中台 (logging.rs)
//! 支持双轨输出 (每日自动切片落盘 + tracing→log 桥接进 tauri-plugin-log 的
//! zidian*.log/Stdout 双轨)、非阻塞高性能队列与开机硬件自愈诊断。
//!
//! 为什么需要桥接层：`app-ort` / `core-onnx-infer` / `service-*` 等底座 crate 统一用
//! `tracing` 宏输出，而 `zidian*.log` 与 Stdout 双轨的真身是 `tauri-plugin-log`
//! （挂在 `log` crate 上）。没有桥接时 tracing 事件永远到不了 zidian*.log，
//! 造成「选了 CPU 还是 CUDA 在日志里看不到」的运维盲区。

use core_security::PortableEngine;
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
        let mut visitor = EventTextVisitor::default();
        event.record(&mut visitor);
        if visitor.text.is_empty() {
            return;
        }
        // 级别如实透传：warn/error 在 tauri-plugin-log 里不会被 Info 门槛吞掉。
        match *event.metadata().level() {
            tracing::Level::TRACE => log::trace!("{}", visitor.text),
            tracing::Level::DEBUG => log::debug!("{}", visitor.text),
            tracing::Level::INFO => log::info!("{}", visitor.text),
            tracing::Level::WARN => log::warn!("{}", visitor.text),
            tracing::Level::ERROR => log::error!("{}", visitor.text),
        }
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
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::LogBridgeLayer;
    use std::sync::{Arc, Mutex, OnceLock};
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

    /// 全局 `log` 记录器在一个测试二进制里只能装一次，因此捕获缓冲区做成进程级共享：
    /// 多个测试各自发自己唯一的事件文本，再在自己的记录里找。
    static CAPTURED: OnceLock<Arc<Mutex<Vec<String>>>> = OnceLock::new();
    static SUBSCRIBER_INSTALLED: OnceLock<()> = OnceLock::new();

    /// 装好共享捕获记录器（幂等）。
    fn capture_records() -> Arc<Mutex<Vec<String>>> {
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
            records.iter().any(|r| r.contains("reason=cuda feature 未编译启用")),
            "reason 字段必须落在日志行里: {records:?}"
        );
        assert!(
            records.iter().any(|r| r.contains("driver_present=None")),
            "Debug 字段必须落在日志行里: {records:?}"
        );
        assert!(
            records.iter().any(|r| r.contains("CUDA 不可用，回退 CPU EP")),
            "message 正文必须与字段共存: {records:?}"
        );
    }
}
