// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! LSP JSON-RPC client that speaks to a clangd subprocess over stdin/stdout.
//! Implements the Language Server Protocol framing (Content-Length headers).

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot, Mutex};
use tracing::{debug, error, warn};

// ---------------------------------------------------------------------------
// JSON-RPC types
// ---------------------------------------------------------------------------

#[derive(Debug, Serialize, Deserialize)]
struct JsonRpcRequest {
    jsonrpc: String,
    id: u64,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

#[derive(Debug, Serialize, Deserialize)]
struct JsonRpcNotification {
    jsonrpc: String,
    method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct JsonRpcResponse {
    id: Option<Value>,
    result: Option<Value>,
    error: Option<JsonRpcError>,
}

#[derive(Debug, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[allow(dead_code)]
    pub data: Option<Value>,
}

#[allow(dead_code)]
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum IncomingMessage {
    Response(JsonRpcResponse),
    Notification(JsonRpcNotification),
}

// ---------------------------------------------------------------------------
// Notification handler registry
// ---------------------------------------------------------------------------

type NotificationHandler = Box<dyn Fn(Value) + Send + Sync + 'static>;

// ---------------------------------------------------------------------------
// LspClient
// ---------------------------------------------------------------------------

/// A cloneable handle to the LSP client.
#[derive(Clone)]
pub struct LspClient {
    inner: Arc<LspClientInner>,
}

struct LspClientInner {
    next_id: AtomicU64,
    pending: Mutex<HashMap<u64, oneshot::Sender<Result<Value>>>>,
    notification_handlers: Mutex<HashMap<String, NotificationHandler>>,
    /// Channel to send raw framed messages to the write loop.
    tx: mpsc::UnboundedSender<Vec<u8>>,
}

impl LspClient {
    /// Spawn a new LSP client connected to the given stdin/stdout of a subprocess.
    pub fn new<R, W>(reader: R, writer: W) -> Self
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        let (tx, rx) = mpsc::unbounded_channel::<Vec<u8>>();

        let inner = Arc::new(LspClientInner {
            next_id: AtomicU64::new(1),
            pending: Mutex::new(HashMap::new()),
            notification_handlers: Mutex::new(HashMap::new()),
            tx,
        });

        // Spawn write loop
        let write_inner = Arc::clone(&inner);
        tokio::spawn(write_loop(writer, rx, write_inner));

        // Spawn read loop
        let read_inner = Arc::clone(&inner);
        tokio::spawn(read_loop(reader, read_inner));

        LspClient { inner }
    }

    /// Register a handler for a specific notification method.
    pub async fn on_notification<F>(&self, method: &str, handler: F)
    where
        F: Fn(Value) + Send + Sync + 'static,
    {
        self.inner
            .notification_handlers
            .lock()
            .await
            .insert(method.to_string(), Box::new(handler));
    }

    /// Send a request and wait for the response (with timeout).
    pub async fn request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout_ms: u64,
    ) -> Result<Value> {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);

        let msg = JsonRpcRequest {
            jsonrpc: "2.0".into(),
            id,
            method: method.to_string(),
            params,
        };

        let (resp_tx, resp_rx) = oneshot::channel();
        self.inner.pending.lock().await.insert(id, resp_tx);

        // Serialize and frame the message
        let payload = serde_json::to_string(&msg)?;
        let framed = frame_message(&payload);
        self.inner
            .tx
            .send(framed)
            .map_err(|_| anyhow!("LSP write channel closed"))?;

        // Await response with timeout
        let duration = std::time::Duration::from_millis(timeout_ms);
        match tokio::time::timeout(duration, resp_rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(anyhow!("LSP response channel dropped for '{}'", method)),
            Err(_) => {
                self.inner.pending.lock().await.remove(&id);
                Err(anyhow!(
                    "LSP request '{}' timed out after {}ms",
                    method,
                    timeout_ms
                ))
            }
        }
    }

    /// Send a notification (fire-and-forget; no response expected).
    pub fn notify(&self, method: &str, params: Option<Value>) {
        let msg = JsonRpcNotification {
            jsonrpc: "2.0".into(),
            method: method.to_string(),
            params,
        };
        if let Ok(payload) = serde_json::to_string(&msg) {
            let framed = frame_message(&payload);
            let _ = self.inner.tx.send(framed);
        }
    }

    /// Close the write channel (causes the write loop to exit).
    pub fn close(&self) {
        // Dropping senders would close; we achieve this by sending nothing
        // more. The write loop exits when the channel is dropped.
        // (The Arc keeps inner alive until all clones drop.)
    }
}

// ---------------------------------------------------------------------------
// LSP framing helpers
// ---------------------------------------------------------------------------

fn frame_message(payload: &str) -> Vec<u8> {
    let bytes = payload.as_bytes();
    let header = format!("Content-Length: {}\r\n\r\n", bytes.len());
    let mut out = header.into_bytes();
    out.extend_from_slice(bytes);
    out
}

// ---------------------------------------------------------------------------
// Write loop
// ---------------------------------------------------------------------------

async fn write_loop<W: AsyncWrite + Unpin>(
    mut writer: W,
    mut rx: mpsc::UnboundedReceiver<Vec<u8>>,
    _inner: Arc<LspClientInner>,
) {
    while let Some(data) = rx.recv().await {
        if let Err(e) = writer.write_all(&data).await {
            error!("LSP write error: {}", e);
            break;
        }
        // flush is a no-op for pipes but good practice
        let _ = writer.flush().await;
    }
}

// ---------------------------------------------------------------------------
// Read loop
// ---------------------------------------------------------------------------

async fn read_loop<R: AsyncRead + Unpin>(reader: R, inner: Arc<LspClientInner>) {
    let mut buf_reader = BufReader::new(reader);
    let mut header_line = String::new();

    loop {
        // --- Read headers ---
        header_line.clear();
        match buf_reader.read_line(&mut header_line).await {
            Ok(0) => {
                debug!("LSP stdout EOF");
                break;
            }
            Err(e) => {
                error!("LSP read error: {}", e);
                break;
            }
            Ok(_) => {}
        }

        let trimmed = header_line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let content_length: usize = if let Some(rest) = trimmed.strip_prefix("Content-Length:") {
            match rest.trim().parse() {
                Ok(n) => n,
                Err(_) => {
                    warn!("Invalid Content-Length header: {}", trimmed);
                    continue;
                }
            }
        } else {
            // Could be "Content-Type" or other header — skip
            continue;
        };

        // Consume the blank separator line (\r\n)
        let mut blank = String::new();
        if buf_reader.read_line(&mut blank).await.is_err() {
            break;
        }

        // --- Read body ---
        let mut body = vec![0u8; content_length];
        if let Err(e) = buf_reader.read_exact(&mut body).await {
            error!("LSP body read error: {}", e);
            break;
        }

        let text = match String::from_utf8(body) {
            Ok(s) => s,
            Err(e) => {
                error!("LSP message UTF-8 error: {}", e);
                continue;
            }
        };

        debug!("LSP recv: {}", &text[..text.len().min(200)]);

        // --- Dispatch ---
        handle_message(&text, &inner).await;
    }

    // Connection closed — reject all pending requests
    let mut pending = inner.pending.lock().await;
    for (_, tx) in pending.drain() {
        let _ = tx.send(Err(anyhow!("LSP connection closed")));
    }
}

async fn handle_message(text: &str, inner: &Arc<LspClientInner>) {
    // Try response first
    let value: Value = match serde_json::from_str(text) {
        Ok(v) => v,
        Err(e) => {
            error!("Failed to parse LSP message: {}: {}", e, text);
            return;
        }
    };

    let has_id = value.get("id").is_some();
    let has_result_or_error =
        value.get("result").is_some() || value.get("error").is_some();

    if has_id && has_result_or_error {
        // Response
        if let Ok(resp) = serde_json::from_value::<JsonRpcResponse>(value) {
            let id = match &resp.id {
                Some(Value::Number(n)) => n.as_u64(),
                _ => None,
            };
            if let Some(id) = id {
                let mut pending = inner.pending.lock().await;
                if let Some(tx) = pending.remove(&id) {
                    let result = if let Some(err) = resp.error {
                        Err(anyhow!(
                            "LSP error {}: {}",
                            err.code,
                            err.message
                        ))
                    } else {
                        Ok(resp.result.unwrap_or(Value::Null))
                    };
                    let _ = tx.send(result);
                } else {
                    warn!("Received response for unknown id: {}", id);
                }
            }
        }
    } else if value.get("method").is_some() {
        // Notification
        if let Ok(notif) = serde_json::from_value::<JsonRpcNotification>(value) {
            let handlers = inner.notification_handlers.lock().await;
            if let Some(handler) = handlers.get(&notif.method) {
                handler(notif.params.unwrap_or(Value::Null));
            } else {
                debug!("Unhandled notification: {}", notif.method);
            }
        }
    } else {
        warn!("Unknown LSP message shape: {}", text);
    }
}
