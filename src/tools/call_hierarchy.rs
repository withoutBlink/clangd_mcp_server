// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! `get_call_hierarchy` tool — incoming/outgoing calls via LSP callHierarchy.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use schemars::JsonSchema;
use serde_json::{json, Value};
use tracing::debug;

use crate::clangd_manager::ClangdManager;
use crate::file_tracker::FileTracker;
use super::helper::{position_params, text_result, error_result};
use rmcp::model::CallToolResult;

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum CallHierarchyDirection {
    Incoming,
    Outgoing,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct GetCallHierarchyParams {
    /// Absolute path to the source file.
    pub file_path: String,
    /// 1-based line number.
    pub line: u32,
    /// 1-based column number.
    pub column: u32,
    /// Direction: "incoming" (callers) or "outgoing" (callees). Default: "incoming".
    #[serde(default = "default_direction")]
    pub direction: CallHierarchyDirection,
}

fn default_direction() -> CallHierarchyDirection {
    CallHierarchyDirection::Incoming
}

pub async fn get_call_hierarchy(
    params: GetCallHierarchyParams,
    manager: &ClangdManager,
    tracker: &FileTracker,
) -> CallToolResult {
    match get_call_hierarchy_inner(params, manager, tracker).await {
        Ok(r) => r,
        Err(e) => error_result(format!("get_call_hierarchy error: {}", e)),
    }
}

async fn get_call_hierarchy_inner(
    params: GetCallHierarchyParams,
    manager: &ClangdManager,
    tracker: &FileTracker,
) -> Result<CallToolResult> {
    let client = manager.get_client().await?;
    tracker.ensure_open(&client, &params.file_path).await;

    let uri = crate::file_tracker::path_to_uri(&params.file_path);
    let prepare_params = position_params(
        &uri,
        params.line.saturating_sub(1),
        params.column.saturating_sub(1),
    );

    debug!(
        "callHierarchy/prepare: {}:{}",
        params.line, params.column
    );

    // Step 1: prepare
    let prepared = client
        .request(
            "textDocument/prepareCallHierarchy",
            Some(prepare_params),
            10_000,
        )
        .await?;

    let items: Vec<Value> = match prepared {
        Value::Array(arr) => arr,
        Value::Null => vec![],
        _ => vec![],
    };

    if items.is_empty() {
        return Ok(text_result(
            "No call hierarchy item found at this position.",
        ));
    }

    // Step 2: fetch callers or callees for each prepared item
    let mut all_lines: Vec<String> = Vec::new();

    for item in &items {
        let item_name = item.get("name").and_then(Value::as_str).unwrap_or("?");

        let (method, call_key, from_key) = match params.direction {
            CallHierarchyDirection::Incoming => (
                "callHierarchy/incomingCalls",
                "from",
                "fromRanges",
            ),
            CallHierarchyDirection::Outgoing => (
                "callHierarchy/outgoingCalls",
                "to",
                "fromRanges",
            ),
        };

        debug!("{}: item={}", method, item_name);

        let call_params = json!({ "item": item });
        let calls_result = client
            .request(method, Some(call_params), 10_000)
            .await
            .unwrap_or(Value::Null);

        let calls: Vec<Value> = match calls_result {
            Value::Array(arr) => arr,
            _ => vec![],
        };

        let direction_label = match params.direction {
            CallHierarchyDirection::Incoming => "caller",
            CallHierarchyDirection::Outgoing => "callee",
        };

        if calls.is_empty() {
            all_lines.push(format!("{}: no {}s found", item_name, direction_label));
        } else {
            all_lines.push(format!("{}:", item_name));
            for call in &calls {
                let target = call.get(call_key);
                let call_name = target
                    .and_then(|t| t.get("name"))
                    .and_then(Value::as_str)
                    .unwrap_or("?");

                let call_uri = target
                    .and_then(|t| t.get("uri"))
                    .and_then(Value::as_str)
                    .unwrap_or("");

                // fromRanges gives call sites
                let ranges = call.get(from_key).and_then(Value::as_array);
                if let Some(ranges) = ranges {
                    for range in ranges {
                        let line = range
                            .get("start")
                            .and_then(|s| s.get("line"))
                            .and_then(Value::as_u64)
                            .map(|l| l + 1)
                            .unwrap_or(0);
                        let path = if let Some(rest) = call_uri.strip_prefix("file://") {
                            rest
                        } else {
                            call_uri
                        };
                        all_lines.push(format!(
                            "  {} {} (at {}:{})",
                            direction_label, call_name, path, line
                        ));
                    }
                } else {
                    all_lines.push(format!("  {} {}", direction_label, call_name));
                }
            }
        }
    }

    Ok(text_result(all_lines.join("\n")))
}
