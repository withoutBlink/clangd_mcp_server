// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `find_definition` tool — jump-to-definition via LSP textDocument/definition.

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
pub struct FindDefinitionParams {
    /// Absolute path to the source file.
    pub file_path: String,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column number.
    pub column: u32,
}

pub async fn find_definition(
    params: FindDefinitionParams,
    manager: &ClangdManager,
    tracker: &FileTracker,
) -> CallToolResult {
    match find_definition_inner(params, manager, tracker).await {
        Ok(r) => r,
        Err(e) => error_result(format!("find_definition error: {}", e)),
    }
}

async fn find_definition_inner(
    params: FindDefinitionParams,
    manager: &ClangdManager,
    tracker: &FileTracker,
) -> Result<CallToolResult> {
    let client = manager.get_client().await?;
    tracker.ensure_open(&client, &params.file_path).await;

    let uri = crate::file_tracker::path_to_uri(&params.file_path);
    // LSP uses 0-based lines/columns
    let lsp_params = position_params(&uri, params.line.saturating_sub(1), params.column.saturating_sub(1));

    debug!("textDocument/definition: {}:{}", params.line, params.column);

    let result = client
        .request("textDocument/definition", Some(lsp_params), 10_000)
        .await?;

    let locations = normalize_locations(result);

    if locations.is_empty() {
        return Ok(text_result("No definition found."));
    }

    let lines: Vec<String> = locations.iter().map(lsp_location_to_text).collect();
    Ok(text_result(lines.join("\n")))
}

/// Normalize LSP response: may be null, a single Location, or an array.
fn normalize_locations(val: Value) -> Vec<Value> {
    match val {
        Value::Null => vec![],
        Value::Array(arr) => arr,
        obj @ Value::Object(_) => vec![obj],
        _ => vec![],
    }
}
