//! 🛡️ `ai-forge-translate-worker` 进程协议集成测试。
//!
//! 用空文本请求命中引擎早返回路径（不加载 GGUF），确定性地验证：
//! stdin 请求 → stdout 单行事件流 → 退出码 契约。

use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};

const WORKER_BIN: &str = env!("CARGO_BIN_EXE_ai-forge-translate-worker");

/// 启动 Worker、写入一行请求 JSON 并关闭 stdin（Worker 以 EOF 判定请求就绪）。
fn spawn_with_request(request_json: &str) -> Child {
    let mut child = Command::new(WORKER_BIN)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("启动 ai-forge-translate-worker 失败");

    {
        let mut stdin = child.stdin.take().expect("stdin 句柄缺失");
        stdin
            .write_all(request_json.as_bytes())
            .expect("写请求失败");
        stdin.write_all(b"\n").expect("写换行失败");
    }

    child
}

/// 读完 stdout 全部协议行并等待退出，返回 (非空行集合, 退出状态)。
fn drain(mut child: Child) -> (Vec<String>, std::process::ExitStatus) {
    let stdout = child.stdout.take().expect("stdout 句柄缺失");
    let mut reader = BufReader::new(stdout);
    let mut lines = Vec::new();
    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) => break,
            Ok(_) => {
                let trimmed = line.trim().to_string();
                if !trimmed.is_empty() {
                    lines.push(trimmed);
                }
            }
            Err(e) => panic!("读 stdout 失败: {e}"),
        }
    }
    let status = child.wait().expect("等待 Worker 退出失败");
    (lines, status)
}

#[test]
fn empty_texts_request_yields_single_done_event_and_exit_zero() {
    let request = r#"{"texts":[],"target_lang":"Chinese","model_path":null}"#;
    let (lines, status) = drain(spawn_with_request(request));

    assert!(status.success(), "空文本请求必须成功退出，实际: {status}");
    assert_eq!(lines.len(), 1, "stdout 协议流必须恰好一行: {lines:?}");

    let event: serde_json::Value =
        serde_json::from_str(&lines[0]).expect("Done 事件必须是合法 JSON");
    assert_eq!(event["type"], "done");
    assert_eq!(
        event["response"]["translations"].as_array().map(Vec::len),
        Some(0)
    );
}

#[test]
fn malformed_request_yields_error_event_and_exit_one() {
    let (lines, status) = drain(spawn_with_request("{not-json"));

    assert!(!status.success(), "非法请求必须非零退出，实际: {status}");
    assert_eq!(lines.len(), 1, "必须恰好一行 Error 事件: {lines:?}");

    let event: serde_json::Value =
        serde_json::from_str(&lines[0]).expect("Error 事件必须是合法 JSON");
    assert_eq!(event["type"], "error");
    assert!(
        event["message"].as_str().is_some_and(|m| !m.is_empty()),
        "Error 事件必须携带非空 message"
    );
}