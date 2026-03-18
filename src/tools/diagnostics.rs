// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `get_diagnostics` tool — compiler diagnostics via LSP publishDiagnostics notifications.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use anyhow::Result;
use serde::{Deserialize, Serialize};
use schemars::JsonSchema;
use serde_json::Value;
use tracing::debug;

use crate::clangd_manager::ClangdManager;
use crate::file_tracker::FileTracker;
use super::helper::{text_result, error_result};
use rmcp::model::CallToolResult;

/// Shared diagnostic store updated by the publishDiagnostics notification handler.
#[derive(Clone, Default)]
pub struct DiagnosticsStore {
    inner: Arc<Mutex<HashMap<String, Vec<Diagnostic>>>>,
}

#[derive(Debug, Clone)]
pub(crate) struct Diagnostic {
    severity: Option<u8>,
    line: u32,
    character: u32,
    message: String,
    source: Option<String>,
}

impl DiagnosticsStore {
    pub fn new() -> Self {
        DiagnosticsStore::default()
    }

    /// Update the diagnostics for a given file URI.
    pub fn update(&self, uri: String, diags: Vec<Value>) {
        let parsed: Vec<Diagnostic> = diags
            .iter()
            .filter_map(|d| {
                let message = d.get("message")?.as_str()?.to_string();
                let range = d.get("range")?;
                let start = range.get("start")?;
                let line = start.get("line")?.as_u64()? as u32;
                let character = start.get("character")?.as_u64()? as u32;
                let severity = d
                    .get("severity")
                    .and_then(Value::as_u64)
                    .map(|s| s as u8);
                let source = d
                    .get("source")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                Some(Diagnostic {
                    severity,
                    line,
                    character,
                    message,
                    source,
                })
            })
            .collect();

        self.inner.lock().unwrap().insert(uri, parsed);
    }

    /// Get the diagnostics for a given file URI.
    pub fn get(&self, uri: &str) -> Vec<Diagnostic> {
        self.inner
            .lock()
            .unwrap()
            .get(uri)
            .cloned()
            .unwrap_or_default()
    }
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GetDiagnosticsParams {
    /// Absolute path to the source file.
    pub file_path: String,
}

pub async fn get_diagnostics(
    params: GetDiagnosticsParams,
    manager: &ClangdManager,
    tracker: &FileTracker,
    store: &DiagnosticsStore,
) -> CallToolResult {
    match get_diagnostics_inner(params, manager, tracker, store).await {
        Ok(r) => r,
        Err(e) => error_result(format!("get_diagnostics error: {}", e)),
    }
}

async fn get_diagnostics_inner(
    params: GetDiagnosticsParams,
    manager: &ClangdManager,
    tracker: &FileTracker,
    store: &DiagnosticsStore,
) -> Result<CallToolResult> {
    let client = manager.get_client().await?;
    tracker.ensure_open(&client, &params.file_path).await;

    let uri = crate::file_tracker::path_to_uri(&params.file_path);
    debug!("get_diagnostics for {}", uri);

    // Give clangd a moment to publish diagnostics after the didOpen/didChange.
    tokio::time::sleep(std::time::Duration::from_millis(500)).await;

    let diags = store.get(&uri);

    if diags.is_empty() {
        return Ok(text_result(format!(
            "No diagnostics found for {}",
            params.file_path
        )));
    }

    let lines: Vec<String> = diags
        .iter()
        .map(|d| {
            let severity = match d.severity {
                Some(1) => "error",
                Some(2) => "warning",
                Some(3) => "info",
                Some(4) => "hint",
                _ => "unknown",
            };
            let source = d
                .source
                .as_deref()
                .map(|s| format!("[{}] ", s))
                .unwrap_or_default();
            // Convert 0-based to 1-based
            format!(
                "{}:{}:{}: {}{}: {}",
                params.file_path,
                d.line + 1,
                d.character + 1,
                source,
                severity,
                d.message
            )
        })
        .collect();

    Ok(text_result(format!(
        "Found {} diagnostic(s):\n{}",
        lines.len(),
        lines.join("\n")
    )))
}
