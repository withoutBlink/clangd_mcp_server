// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `find_implementations` tool — find virtual method overrides via LSP textDocument/implementation.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use schemars::JsonSchema;
use serde_json::Value;
use tracing::debug;

use crate::clangd_manager::ClangdManager;
use crate::file_tracker::FileTracker;
use super::helper::{lsp_location_to_text, position_params, text_result, error_result};
use rmcp::model::CallToolResult;

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct FindImplementationsParams {
    /// Absolute path to the source file.
    pub file_path: String,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column number.
    pub column: u32,
}

pub async fn find_implementations(
    params: FindImplementationsParams,
    manager: &ClangdManager,
    tracker: &FileTracker,
) -> CallToolResult {
    match find_implementations_inner(params, manager, tracker).await {
        Ok(r) => r,
        Err(e) => error_result(format!("find_implementations error: {}", e)),
    }
}

async fn find_implementations_inner(
    params: FindImplementationsParams,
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

    debug!(
        "textDocument/implementation: {}:{}",
        params.line, params.column
    );

    let result = client
        .request("textDocument/implementation", Some(lsp_params), 10_000)
        .await?;

    let locations: Vec<Value> = match result {
        Value::Array(arr) => arr,
        Value::Null => vec![],
        obj @ Value::Object(_) => vec![obj],
        _ => vec![],
    };

    if locations.is_empty() {
        return Ok(text_result("No implementations found."));
    }

    let lines: Vec<String> = locations.iter().map(lsp_location_to_text).collect();
    Ok(text_result(format!(
        "Found {} implementation(s):\n{}",
        lines.len(),
        lines.join("\n")
    )))
}
