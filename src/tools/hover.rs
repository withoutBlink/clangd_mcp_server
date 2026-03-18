// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `get_hover` tool — hover information via LSP textDocument/hover.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use schemars::JsonSchema;
use serde_json::Value;
use tracing::debug;

use crate::clangd_manager::ClangdManager;
use crate::file_tracker::FileTracker;
use super::helper::{position_params, text_result, error_result};
use rmcp::model::CallToolResult;

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GetHoverParams {
    /// Absolute path to the source file.
    pub file_path: String,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column number.
    pub column: u32,
}

pub async fn get_hover(
    params: GetHoverParams,
    manager: &ClangdManager,
    tracker: &FileTracker,
) -> CallToolResult {
    match get_hover_inner(params, manager, tracker).await {
        Ok(r) => r,
        Err(e) => error_result(format!("get_hover error: {}", e)),
    }
}

async fn get_hover_inner(
    params: GetHoverParams,
    manager: &ClangdManager,
    tracker: &FileTracker,
) -> Result<CallToolResult> {
    let client = manager.get_client().await?;
    tracker.ensure_open(&client, &params.file_path).await;

    let uri = crate::file_tracker::path_to_uri(&params.file_path);
    let lsp_params = position_params(
        &uri,
        params.line.saturating_sub(1),
        params.column.saturating_sub(1),
    );

    debug!("textDocument/hover: {}:{}", params.line, params.column);

    let result = client
        .request("textDocument/hover", Some(lsp_params), 10_000)
        .await?;

    if result.is_null() {
        return Ok(text_result("No hover information available."));
    }

    let text = extract_hover_text(&result);
    Ok(text_result(if text.is_empty() {
        "No hover information available.".to_string()
    } else {
        text
    }))
}

fn extract_hover_text(hover: &Value) -> String {
    // Hover result: { contents: MarkupContent | MarkedString | MarkedString[], range? }
    let contents = match hover.get("contents") {
        Some(c) => c,
        None => return String::new(),
    };

    match contents {
        // MarkupContent: { kind: "markdown"|"plaintext", value: "…" }
        Value::Object(map) if map.contains_key("value") => {
            map.get("value")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string()
        }
        // MarkedString (string)
        Value::String(s) => s.clone(),
        // MarkedString (object { language, value })
        Value::Object(map) => map
            .get("value")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
        // Array of MarkedString
        Value::Array(arr) => arr
            .iter()
            .map(|item| match item {
                Value::String(s) => s.clone(),
                Value::Object(m) => m
                    .get("value")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
                _ => String::new(),
            })
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => String::new(),
    }
}
