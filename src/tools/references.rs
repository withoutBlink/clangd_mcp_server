// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `find_references` tool — find all references via LSP textDocument/references.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use schemars::JsonSchema;
use serde_json::{json, Value};
use tracing::debug;

use crate::clangd_manager::ClangdManager;
use crate::file_tracker::FileTracker;
use super::helper::{lsp_location_to_text, text_result, error_result};
use rmcp::model::CallToolResult;

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct FindReferencesParams {
    /// Absolute path to the source file.
    pub file_path: String,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column number.
    pub column: u32,
    /// Whether to include the declaration itself in the results (default: true).
    #[serde(default = "default_true")]
    pub include_declaration: bool,
}

fn default_true() -> bool { true }

pub async fn find_references(
    params: FindReferencesParams,
    manager: &ClangdManager,
    tracker: &FileTracker,
) -> CallToolResult {
    match find_references_inner(params, manager, tracker).await {
        Ok(r) => r,
        Err(e) => error_result(format!("find_references error: {}", e)),
    }
}

async fn find_references_inner(
    params: FindReferencesParams,
    manager: &ClangdManager,
    tracker: &FileTracker,
) -> Result<CallToolResult> {
    let client = manager.get_client().await?;
    tracker.ensure_open(&client, &params.file_path).await;

    let uri = crate::file_tracker::path_to_uri(&params.file_path);
    let lsp_params = json!({
        "textDocument": { "uri": uri },
        "position": {
            "line": params.line.saturating_sub(1),
            "character": params.column.saturating_sub(1)
        },
        "context": { "includeDeclaration": params.include_declaration }
    });

    debug!("textDocument/references: {}:{}", params.line, params.column);

    let result = client
        .request("textDocument/references", Some(lsp_params), 30_000)
        .await?;

    let locations: Vec<Value> = match result {
        Value::Array(arr) => arr,
        Value::Null => vec![],
        _ => vec![],
    };

    if locations.is_empty() {
        return Ok(text_result("No references found."));
    }

    let mut lines: Vec<String> = locations.iter().map(lsp_location_to_text).collect();
    lines.sort();
    lines.dedup();

    Ok(text_result(format!(
        "Found {} reference(s):\n{}",
        lines.len(),
        lines.join("\n")
    )))
}
