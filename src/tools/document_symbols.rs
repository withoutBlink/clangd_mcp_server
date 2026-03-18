// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `get_document_symbols` tool — document outline via LSP textDocument/documentSymbol.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use schemars::JsonSchema;
use serde_json::{json, Value};
use tracing::debug;

use crate::clangd_manager::ClangdManager;
use crate::file_tracker::FileTracker;
use super::helper::{text_result, error_result};
use rmcp::model::CallToolResult;

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GetDocumentSymbolsParams {
    /// Absolute path to the source file.
    pub file_path: String,
}

pub async fn get_document_symbols(
    params: GetDocumentSymbolsParams,
    manager: &ClangdManager,
    tracker: &FileTracker,
) -> CallToolResult {
    match get_document_symbols_inner(params, manager, tracker).await {
        Ok(r) => r,
        Err(e) => error_result(format!("get_document_symbols error: {}", e)),
    }
}

async fn get_document_symbols_inner(
    params: GetDocumentSymbolsParams,
    manager: &ClangdManager,
    tracker: &FileTracker,
) -> Result<CallToolResult> {
    let client = manager.get_client().await?;
    tracker.ensure_open(&client, &params.file_path).await;

    let uri = crate::file_tracker::path_to_uri(&params.file_path);
    let lsp_params = json!({ "textDocument": { "uri": uri } });

    debug!("textDocument/documentSymbol: {}", params.file_path);

    let result = client
        .request("textDocument/documentSymbol", Some(lsp_params), 10_000)
        .await?;

    let symbols: Vec<Value> = match result {
        Value::Array(arr) => arr,
        Value::Null => vec![],
        _ => vec![],
    };

    if symbols.is_empty() {
        return Ok(text_result("No symbols found."));
    }

    let mut lines: Vec<String> = Vec::new();
    flatten_symbols(&symbols, 0, &mut lines);

    Ok(text_result(format!(
        "Symbols in {}:\n{}",
        params.file_path,
        lines.join("\n")
    )))
}

fn flatten_symbols(symbols: &[Value], depth: usize, out: &mut Vec<String>) {
    let indent = "  ".repeat(depth);
    for sym in symbols {
        let name = sym.get("name").and_then(Value::as_str).unwrap_or("?");
        let kind = sym
            .get("kind")
            .and_then(Value::as_u64)
            .map(symbol_kind_name)
            .unwrap_or("Symbol");

        // Location: DocumentSymbol uses "range", SymbolInformation uses "location.range"
        let line = sym
            .get("range")
            .or_else(|| sym.get("location").and_then(|l| l.get("range")))
            .and_then(|r| r.get("start"))
            .and_then(|s| s.get("line"))
            .and_then(Value::as_u64)
            .map(|l| l + 1) // 0-based → 1-based
            .unwrap_or(0);

        out.push(format!("{}{} {} (line {})", indent, kind, name, line));

        // Recurse into DocumentSymbol children
        if let Some(Value::Array(children)) = sym.get("children") {
            flatten_symbols(children, depth + 1, out);
        }
    }
}

fn symbol_kind_name(kind: u64) -> &'static str {
    match kind {
        1 => "File",
        2 => "Module",
        3 => "Namespace",
        4 => "Package",
        5 => "Class",
        6 => "Method",
        7 => "Property",
        8 => "Field",
        9 => "Constructor",
        10 => "Enum",
        11 => "Interface",
        12 => "Function",
        13 => "Variable",
        14 => "Constant",
        15 => "String",
        16 => "Number",
        17 => "Boolean",
        18 => "Array",
        19 => "Object",
        20 => "Key",
        21 => "Null",
        22 => "EnumMember",
        23 => "Struct",
        24 => "Event",
        25 => "Operator",
        26 => "TypeParameter",
        _ => "Symbol",
    }
}
