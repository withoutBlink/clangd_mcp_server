// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `workspace_symbol_search` tool — project-wide symbol search via LSP workspace/symbol.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use schemars::JsonSchema;
use serde_json::{json, Value};
use tracing::debug;

use crate::clangd_manager::ClangdManager;
use super::helper::{lsp_location_to_text, text_result, error_result};
use rmcp::model::CallToolResult;

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct WorkspaceSymbolSearchParams {
    /// The search query (symbol name or prefix).
    pub query: String,
}

pub async fn workspace_symbol_search(
    params: WorkspaceSymbolSearchParams,
    manager: &ClangdManager,
) -> CallToolResult {
    match workspace_symbol_search_inner(params, manager).await {
        Ok(r) => r,
        Err(e) => error_result(format!("workspace_symbol_search error: {}", e)),
    }
}

async fn workspace_symbol_search_inner(
    params: WorkspaceSymbolSearchParams,
    manager: &ClangdManager,
) -> Result<CallToolResult> {
    let client = manager.get_client().await?;
    let lsp_params = json!({ "query": params.query });

    debug!("workspace/symbol: query={}", params.query);

    let result = client
        .request("workspace/symbol", Some(lsp_params), 15_000)
        .await?;

    let symbols: Vec<Value> = match result {
        Value::Array(arr) => arr,
        Value::Null => vec![],
        _ => vec![],
    };

    if symbols.is_empty() {
        return Ok(text_result(format!(
            "No symbols found matching '{}'.",
            params.query
        )));
    }

    let lines: Vec<String> = symbols
        .iter()
        .map(|sym| {
            let name = sym.get("name").and_then(Value::as_str).unwrap_or("?");
            let kind = sym
                .get("kind")
                .and_then(Value::as_u64)
                .map(workspace_symbol_kind)
                .unwrap_or("Symbol");

            let container = sym
                .get("containerName")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(|s| format!("{}::", s))
                .unwrap_or_default();

            let loc = sym.get("location").map(lsp_location_to_text).unwrap_or_default();
            format!("{}{} {} — {}", container, kind, name, loc)
        })
        .collect();

    Ok(text_result(format!(
        "Found {} symbol(s) matching '{}':\n{}",
        lines.len(),
        params.query,
        lines.join("\n")
    )))
}

fn workspace_symbol_kind(kind: u64) -> &'static str {
    match kind {
        5 => "class",
        6 => "method",
        9 => "constructor",
        10 => "enum",
        11 => "interface",
        12 => "function",
        13 => "variable",
        14 => "constant",
        23 => "struct",
        3 => "namespace",
        _ => "symbol",
    }
}
