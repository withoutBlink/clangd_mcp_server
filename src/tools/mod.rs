// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! MCP tool implementations for clangd code intelligence.

pub mod definition;
pub mod references;
pub mod hover;
pub mod diagnostics;
pub mod document_symbols;
pub mod workspace_symbols;
pub mod implementations;
pub mod call_hierarchy;

// Re-export the shared LSP helper types used across tools.
#[allow(unused_imports)]
pub use helper::{lsp_location_to_text, position_params, text_result, error_result};

mod helper {
    use serde_json::{json, Value};
    use rmcp::model::{CallToolResult, Content};

    /// Build the LSP `TextDocumentPositionParams` JSON object.
    pub fn position_params(uri: &str, line: u32, character: u32) -> Value {
        json!({
            "textDocument": { "uri": uri },
            "position": { "line": line, "character": character }
        })
    }

    /// Convert an LSP `Location` or `LocationLink` value to a human-readable string.
    pub fn lsp_location_to_text(loc: &Value) -> String {
        // Location: { uri, range: { start: {line, character}, end: … } }
        // LocationLink: { targetUri, targetRange, … }
        let uri = loc
            .get("uri")
            .or_else(|| loc.get("targetUri"))
            .and_then(Value::as_str)
            .unwrap_or("unknown");

        let range = loc
            .get("range")
            .or_else(|| loc.get("targetSelectionRange"))
            .or_else(|| loc.get("targetRange"));

        let path = if uri.starts_with("file://") {
            crate::file_tracker::uri_to_path(uri)
        } else {
            uri.to_string()
        };

        if let Some(range) = range {
            let line = range
                .get("start")
                .and_then(|s| s.get("line"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1; // convert 0-based to 1-based
            let col = range
                .get("start")
                .and_then(|s| s.get("character"))
                .and_then(Value::as_u64)
                .unwrap_or(0)
                + 1;
            format!("{}:{}:{}", path, line, col)
        } else {
            path.to_string()
        }
    }

    /// Wrap a plain string as a successful MCP tool result.
    pub fn text_result(text: impl Into<String>) -> CallToolResult {
        CallToolResult::success(vec![Content::text(text.into())])
    }

    /// Wrap an error message as a MCP tool error result.
    pub fn error_result(msg: impl Into<String>) -> CallToolResult {
        CallToolResult::error(vec![Content::text(msg.into())])
    }
}
