use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::Mutex;

use crate::win_util::kill_process_tree;

struct RpcInner {
    next_id: u64,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    child: Child,
}

#[derive(Clone)]
pub struct StdioRpcClient {
    inner: Arc<Mutex<RpcInner>>,
    alive: Arc<AtomicBool>,
    pid: Option<u32>,
}

impl StdioRpcClient {
    pub fn new(mut child: Child) -> Result<Self, String> {
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "RPC stdin is not connected".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "RPC stdout is not connected".to_string())?;

        Ok(Self {
            inner: Arc::new(Mutex::new(RpcInner {
                next_id: 1,
                stdin: Some(stdin),
                stdout: BufReader::new(stdout),
                child,
            })),
            alive: Arc::new(AtomicBool::new(true)),
            pid,
        })
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub async fn request(
        &self,
        method: &str,
        params: Value,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        if !self.is_alive() {
            return Err("RPC 连接已关闭".to_string());
        }

        let mut guard = self.inner.lock().await;
        if let Ok(Some(_)) = guard.child.try_wait() {
            self.alive.store(false, Ordering::Release);
            return Err("RPC 连接已关闭".to_string());
        }

        let id = guard.next_id;
        guard.next_id += 1;

        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let body = serde_json::to_vec(&payload).map_err(|e| e.to_string())?;
        let header = format!("Content-Length: {}\r\n\r\n", body.len());

        let write_res = async {
            let stdin = guard
                .stdin
                .as_mut()
                .ok_or_else(|| "RPC 连接已关闭".to_string())?;
            stdin
                .write_all(header.as_bytes())
                .await
                .map_err(|_| "RPC 连接已关闭".to_string())?;
            stdin
                .write_all(&body)
                .await
                .map_err(|_| "RPC 连接已关闭".to_string())?;
            stdin
                .flush()
                .await
                .map_err(|_| "RPC 连接已关闭".to_string())?;
            Ok::<(), String>(())
        }
        .await;

        if let Err(err) = write_res {
            self.alive.store(false, Ordering::Release);
            return Err(err);
        }

        let read_fut = read_matching_frame(&mut guard.stdout, id);
        let response = match tokio::time::timeout(Duration::from_millis(timeout_ms), read_fut).await
        {
            Ok(Ok(val)) => val,
            Ok(Err(err)) => {
                self.alive.store(false, Ordering::Release);
                return Err(err);
            }
            Err(_) => {
                return Err("RPC timeout".to_string());
            }
        };

        if let Some(err_obj) = response.get("error") {
            let msg = err_obj
                .get("message")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| err_obj.to_string());
            return Err(msg);
        }

        let result = response
            .get("result")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if result.get("ok").and_then(|v| v.as_bool()) == Some(false) {
            let msg = result
                .get("error")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .unwrap_or_else(|| result.to_string());
            return Err(msg);
        }

        Ok(result)
    }

    pub async fn close_and_kill(&self) {
        self.alive.store(false, Ordering::Release);
        if let Some(pid) = self.pid {
            kill_process_tree(pid);
        }
        if let Ok(mut guard) = self.inner.try_lock() {
            guard.stdin.take();
            let _ = guard.child.start_kill();
        }
    }
}

async fn read_matching_frame(
    reader: &mut BufReader<ChildStdout>,
    expected_id: u64,
) -> Result<Value, String> {
    loop {
        let mut content_length: Option<usize> = None;
        let mut line = String::new();
        loop {
            line.clear();
            let n = reader
                .read_line(&mut line)
                .await
                .map_err(|_| "RPC stdout closed".to_string())?;
            if n == 0 {
                return Err("RPC stdout closed".to_string());
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                break;
            }
            if let Some((k, v)) = trimmed.split_once(':') {
                if k.trim().eq_ignore_ascii_case("content-length") {
                    content_length = v.trim().parse::<usize>().ok();
                }
            }
        }

        let Some(len) = content_length else {
            continue;
        };

        let mut body = vec![0u8; len];
        reader
            .read_exact(&mut body)
            .await
            .map_err(|_| "RPC stdout closed".to_string())?;
        let parsed: Value = serde_json::from_slice(&body)
            .map_err(|e| format!("RPC JSON parse error: {e}"))?;

        if parsed.get("id").and_then(|v| v.as_u64()) == Some(expected_id) {
            return Ok(parsed);
        }
    }
}
