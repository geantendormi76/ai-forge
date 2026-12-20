//! 翻译 Worker 的进程边界契约（`ai-forge-translate-worker.exe`）。
//!
//! 为什么放在 `shared-contracts`：翻译引擎已被拆到独立进程（消除 `llama-cpp` 与
//! `transcribe-cpp` 在主程序链接期的 `LNK2005` 符号冲突），主程序与工具 crate
//! 不再编译期链接 `service-translation`，双方必须共享同一份请求/响应/事件 DTO。
//!
//! 协议：Worker 的 `stdin` 收一行 `PureTranslationRequest` JSON；`stdout` 逐行输出
//! `TranslateWorkerEvent` JSON（`Progress` 流式推送、`Done` 收尾、`Error` 失败）；
//! 日志一律走 `stderr`，绝不污染 `stdout` 协议流。

use serde::{Deserialize, Serialize};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use crate::external::{
    resolve_translate_worker_binary, spawn_failure_message, TRANSLATE_WORKER_FILE,
};

/// 纯文本翻译请求载荷（Worker `stdin` 协议）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PureTranslationRequest {
    pub texts: Vec<String>,
    pub target_lang: Option<String>,
    /// 可选：显式指定 GGUF 模型绝对路径；缺省时由 Worker 按模型基准区寻址。
    pub model_path: Option<String>,
}

/// 纯文本翻译交付结果（Worker `Done` 事件载荷）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PureTranslationResponse {
    pub translations: Vec<String>,
    pub elapsed_ms: f64,
}

/// Worker `stdout` 单行事件流协议（tag = "type"，snake_case）。
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum TranslateWorkerEvent {
    Progress {
        current: usize,
        total: usize,
        message: String,
    },
    Done {
        response: PureTranslationResponse,
    },
    Error {
        message: String,
    },
}

/// 翻译进度回调：`(current, total, message)`。与 Worker 进程内回调同构。
pub type TranslateProgressCallback = Arc<dyn Fn(usize, usize, &str) + Send + Sync + 'static>;

/// 取消信号轮询间隔：Worker 是重推理进程，200ms 足以及时响应取消而不空转。
const CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(200);

/// 🛡️ 以独立进程方式执行 Hy-MT2 神经翻译：
/// 启动 `ai-forge-translate-worker.exe`，经 `stdin`/`stdout` JSON 协议交换数据，
/// 主程序二进制不再链接 `llama-cpp`，从根上消除 `LNK2005` 重复符号。
pub async fn run_translation_worker(
    req: PureTranslationRequest,
    cancel_token: Option<Arc<AtomicBool>>,
    on_progress: Option<TranslateProgressCallback>,
) -> Result<PureTranslationResponse, String> {
    if let Some(ref flag) = cancel_token {
        if flag.load(Ordering::Relaxed) {
            return Err("任务已由用户主动取消".into());
        }
    }

    let worker_path = resolve_translate_worker_binary().ok_or_else(|| {
        let err = std::io::Error::new(std::io::ErrorKind::NotFound, "program not found");
        spawn_failure_message(TRANSLATE_WORKER_FILE, &err)
    })?;

    let payload = serde_json::to_string(&req)
        .map_err(|e| format!("序列化 PureTranslationRequest 失败: {e}"))?;

    let mut command = tokio::process::Command::new(&worker_path);
    command
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    {
        // CREATE_NO_WINDOW：Worker 是后台推理进程，绝不能弹控制台黑窗。
        // tokio::process::Command 自带安全 inherent 方法（内部转发 std 的 unsafe 实现），无需手动 unsafe
        command.creation_flags(0x0800_0000);
    }

    let mut child = command
        .spawn()
        .map_err(|e| spawn_failure_message(TRANSLATE_WORKER_FILE, &e))?;

    // 写入请求后立即关闭 stdin：Worker 以 EOF 作为「请求就绪」信号
    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(payload.as_bytes())
            .await
            .map_err(|e| format!("向翻译 Worker 写入请求失败: {e}"))?;
        stdin
            .write_all(b"\n")
            .await
            .map_err(|e| format!("向翻译 Worker 写入请求失败: {e}"))?;
    }

    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| "翻译 Worker stdout 句柄缺失".to_string())?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| "翻译 Worker stderr 句柄缺失".to_string())?;

    // stderr 必须持续排空：Worker 日志若撑满管道缓冲会反压阻塞 Worker 本身
    let stderr_task = tokio::spawn(async move {
        let mut reader = tokio::io::BufReader::new(stderr);
        let mut collected = String::new();
        let mut line_buf = Vec::new();
        loop {
            line_buf.clear();
            match reader.read_until(b'\n', &mut line_buf).await {
                Ok(0) => break,
                Ok(_) => collected.push_str(&String::from_utf8_lossy(&line_buf)),
                Err(_) => break,
            }
        }
        collected
    });

    let mut lines = tokio::io::BufReader::new(stdout).lines();
    let mut final_response: Option<PureTranslationResponse> = None;
    let mut worker_error: Option<String> = None;
    let mut cancel_ticker = tokio::time::interval(CANCEL_POLL_INTERVAL);

    loop {
        tokio::select! {
            _ = cancel_ticker.tick() => {
                if let Some(ref flag) = cancel_token {
                    if flag.load(Ordering::Relaxed) {
                        let _ = child.kill().await;
                        return Err("任务已由用户主动取消".into());
                    }
                }
            }
            line_result = lines.next_line() => {
                let raw = match line_result {
                    Ok(Some(line)) => line,
                    Ok(None) => break,
                    Err(e) => return Err(format!("读取翻译 Worker stdout 失败: {e}")),
                };
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                match serde_json::from_str::<TranslateWorkerEvent>(trimmed) {
                    Ok(TranslateWorkerEvent::Progress { current, total, message }) => {
                        if let Some(ref cb) = on_progress {
                            cb(current, total, &message);
                        }
                    }
                    Ok(TranslateWorkerEvent::Done { response }) => {
                        final_response = Some(response);
                    }
                    Ok(TranslateWorkerEvent::Error { message }) => {
                        worker_error = Some(message);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "⚠️ [翻译 Worker] stdout 出现非协议行，已跳过: {e}"
                        );
                    }
                }
            }
        }
    }

    let status = child
        .wait()
        .await
        .map_err(|e| format!("等待翻译 Worker 退出失败: {e}"))?;
    let stderr_tail = match stderr_task.await {
        Ok(tail) => tail,
        Err(e) => format!("收集翻译 Worker stderr 失败: {e}"),
    };
    let stderr_tail = stderr_tail.trim();

    if let Some(message) = worker_error {
        if stderr_tail.is_empty() {
            return Err(format!("翻译 Worker 报错: {message}"));
        }
        return Err(format!("翻译 Worker 报错: {message}\nWorker stderr 末段:\n{stderr_tail}"));
    }
    if let Some(response) = final_response {
        return Ok(response);
    }

    Err(format!(
        "翻译 Worker 异常退出（exit={status}），未产出 Done 事件。stderr 末段:\n{stderr_tail}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_roundtrips_with_optional_fields() {
        let req = PureTranslationRequest {
            texts: vec!["你好".to_string(), "world".to_string()],
            target_lang: Some("Chinese".to_string()),
            model_path: None,
        };
        let json = serde_json::to_string(&req).unwrap();
        let back: PureTranslationRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back.texts, req.texts);
        assert_eq!(back.target_lang, req.target_lang);
        assert!(back.model_path.is_none());
    }

    #[test]
    fn event_protocol_uses_type_tag_snake_case() {
        let progress = serde_json::to_string(&TranslateWorkerEvent::Progress {
            current: 1,
            total: 3,
            message: "翻译中".to_string(),
        })
        .unwrap();
        assert_eq!(
            progress,
            r#"{"type":"progress","current":1,"total":3,"message":"翻译中"}"#
        );

        let done = serde_json::to_string(&TranslateWorkerEvent::Done {
            response: PureTranslationResponse {
                translations: vec!["你好".to_string()],
                elapsed_ms: 12.5,
            },
        })
        .unwrap();
        assert!(done.starts_with(r#"{"type":"done","response":{"translations":["你好"],"elapsed_ms":12.5}}"#));

        let err = serde_json::to_string(&TranslateWorkerEvent::Error {
            message: "模型缺失".to_string(),
        })
        .unwrap();
        assert_eq!(err, r#"{"type":"error","message":"模型缺失"}"#);
    }

    #[test]
    fn event_roundtrips_through_line_protocol() {
        let events = vec![
            TranslateWorkerEvent::Progress {
                current: 2,
                total: 5,
                message: "Hy-MT2 神经翻译中 (2/5)".to_string(),
            },
            TranslateWorkerEvent::Done {
                response: PureTranslationResponse {
                    translations: vec!["a".to_string(), "b".to_string()],
                    elapsed_ms: 99.0,
                },
            },
        ];
        for event in events {
            let line = serde_json::to_string(&event).unwrap();
            assert!(!line.contains('\n'), "协议行绝不允许内嵌换行: {line}");
            let back: TranslateWorkerEvent = serde_json::from_str(&line).unwrap();
            assert!(matches!(back, TranslateWorkerEvent::Progress { .. } | TranslateWorkerEvent::Done { .. }));
        }
    }
}