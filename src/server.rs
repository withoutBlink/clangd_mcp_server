// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! MCP server handler — wires together all clangd tools and exposes them
//! over the MCP stdio transport.

use anyhow::Result;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use rmcp::{
    ServerHandler, ServiceExt,
    handler::server::router::tool::ToolRouter,
    handler::server::wrapper::Parameters,
    model::*,
    tool, tool_handler, tool_router,
    transport::stdio,
    ErrorData as McpError,
};
use tracing::info;

use crate::clangd_manager::ClangdManager;
use crate::config::detect_configuration;
use crate::file_tracker::FileTracker;
use crate::tools::{
    definition::{FindDefinitionParams, find_definition},
    references::{FindReferencesParams, find_references},
    hover::{GetHoverParams, get_hover},
    diagnostics::{GetDiagnosticsParams, DiagnosticsStore, get_diagnostics},
    document_symbols::{GetDocumentSymbolsParams, get_document_symbols},
    workspace_symbols::{WorkspaceSymbolSearchParams, workspace_symbol_search},
    implementations::{FindImplementationsParams, find_implementations},
    call_hierarchy::{GetCallHierarchyParams, get_call_hierarchy},
};

// ---------------------------------------------------------------------------
// Helper: strip schemars 1.x draft-2020-12 metadata that VS Code rejects
// ---------------------------------------------------------------------------

/// VS Code's MCP client only accepts JSON Schema draft-07.
/// schemars 1.x emits `"$schema": "https://json-schema.org/draft/2020-12/schema"`
/// and uses `"$defs"` instead of `"definitions"`.  We strip `$schema`,
/// rename `$defs` → `definitions`, and rewrite `$ref: "#/$defs/..."` →
/// `$ref: "#/definitions/..."` throughout, so every tool's inputSchema is
/// valid draft-07.
fn strip_schema_from_router<S: Send + Sync + 'static>(
    router: ToolRouter<S>,
) -> ToolRouter<S> {
    let routes: Vec<_> = router.into_iter().collect();
    let mut new_router = ToolRouter::new();
    for mut route in routes {
        // `input_schema` is Arc<JsonObject>; clone into a Value, patch, replace.
        let mut value = serde_json::Value::Object((*route.attr.input_schema).clone());
        patch_schema(&mut value);
        if let serde_json::Value::Object(map) = value {
            route.attr.input_schema = std::sync::Arc::new(map);
        }
        new_router.add_route(route);
    }
    new_router
}

/// Recursively:
/// - remove `$schema` keys
/// - rename `$defs` → `definitions`
/// - rewrite `$ref` values from `#/$defs/X` to `#/definitions/X`
fn patch_schema(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            map.remove("$schema");
            if let Some(defs) = map.remove("$defs") {
                map.insert("definitions".to_string(), defs);
            }
            if let Some(serde_json::Value::String(ref_str)) = map.get_mut("$ref") {
                if ref_str.starts_with("#/$defs/") {
                    *ref_str = ref_str.replacen("#/$defs/", "#/definitions/", 1);
                }
            }
            for v in map.values_mut() {
                patch_schema(v);
            }
        }
        serde_json::Value::Array(arr) => {
            for v in arr.iter_mut() {
                patch_schema(v);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------
// Server struct
// ---------------------------------------------------------------------------

#[derive(Clone)]
pub struct ClangdMcpServer {
    manager: ClangdManager,
    tracker: FileTracker,
    diag_store: DiagnosticsStore,
    tool_router: ToolRouter<Self>,
    /// Set to true once the diagnostics push-notification handler has been
    /// registered on the LspClient, so we don't re-register on every call.
    diag_registered: Arc<AtomicBool>,
}

// ---------------------------------------------------------------------------
// Tool implementations via #[tool_router]
// Each method receives `Parameters<T>` which the macro uses to generate
// the JSON Schema for the tool's input.
// ---------------------------------------------------------------------------

#[tool_router(router = tool_router)]
impl ClangdMcpServer {
    fn new(manager: ClangdManager, tracker: FileTracker, diag_store: DiagnosticsStore) -> Self {
        Self {
            manager,
            tracker,
            diag_store,
            tool_router: strip_schema_from_router(Self::tool_router()),
            diag_registered: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Lazily start clangd and register the diagnostics push-notification
    /// handler on the first tool call.  Subsequent calls are instant (no-op).
    async fn ensure_ready(&self) -> Result<(), McpError> {
        self.manager.ensure_started().await.map_err(|e| {
            McpError::internal_error(
                format!("clangd failed to start: {e}"),
                None,
            )
        })?;

        // Register the publishDiagnostics callback once after clangd is up.
        if !self.diag_registered.swap(true, Ordering::SeqCst) {
            let store_clone = self.diag_store.clone();
            self.manager
                .register_diagnostics_handler(move |params| {
                    let uri = params
                        .get("uri")
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string();
                    let diags = params
                        .get("diagnostics")
                        .and_then(|v| v.as_array())
                        .cloned()
                        .unwrap_or_default();
                    store_clone.update(uri, diags);
                })
                .await;
        }

        Ok(())
    }

    /// Find the definition(s) of the symbol at the given source position.
    /// Returns file paths with line:column locations.
    #[tool(name = "find_definition")]
    async fn find_definition_tool(
        &self,
        params: Parameters<FindDefinitionParams>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_ready().await?;
        Ok(find_definition(params.0, &self.manager, &self.tracker).await)
    }

    /// Find all references to the symbol at the given source position.
    #[tool(name = "find_references")]
    async fn find_references_tool(
        &self,
        params: Parameters<FindReferencesParams>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_ready().await?;
        Ok(find_references(params.0, &self.manager, &self.tracker).await)
    }

    /// Get hover information (type, documentation) for the symbol at the given position.
    #[tool(name = "get_hover")]
    async fn get_hover_tool(
        &self,
        params: Parameters<GetHoverParams>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_ready().await?;
        Ok(get_hover(params.0, &self.manager, &self.tracker).await)
    }

    /// Get compiler diagnostics (errors, warnings) for a source file.
    #[tool(name = "get_diagnostics")]
    async fn get_diagnostics_tool(
        &self,
        params: Parameters<GetDiagnosticsParams>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_ready().await?;
        Ok(get_diagnostics(params.0, &self.manager, &self.tracker, &self.diag_store).await)
    }

    /// List all symbols (functions, classes, variables…) defined in a source file.
    #[tool(name = "get_document_symbols")]
    async fn get_document_symbols_tool(
        &self,
        params: Parameters<GetDocumentSymbolsParams>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_ready().await?;
        Ok(get_document_symbols(params.0, &self.manager, &self.tracker).await)
    }

    /// Search for symbols by name across the entire workspace / project.
    #[tool(name = "workspace_symbol_search")]
    async fn workspace_symbol_search_tool(
        &self,
        params: Parameters<WorkspaceSymbolSearchParams>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_ready().await?;
        Ok(workspace_symbol_search(params.0, &self.manager).await)
    }

    /// Find all implementations of the virtual method or interface at the given position.
    #[tool(name = "find_implementations")]
    async fn find_implementations_tool(
        &self,
        params: Parameters<FindImplementationsParams>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_ready().await?;
        Ok(find_implementations(params.0, &self.manager, &self.tracker).await)
    }

    /// Get the incoming or outgoing call hierarchy for the function at the given position.
    #[tool(name = "get_call_hierarchy")]
    async fn get_call_hierarchy_tool(
        &self,
        params: Parameters<GetCallHierarchyParams>,
    ) -> Result<CallToolResult, McpError> {
        self.ensure_ready().await?;
        Ok(get_call_hierarchy(params.0, &self.manager, &self.tracker).await)
    }
}

// ---------------------------------------------------------------------------
// ServerHandler impl
// ---------------------------------------------------------------------------

#[tool_handler(router = self.tool_router)]
impl ServerHandler for ClangdMcpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            protocol_version: ProtocolVersion::LATEST,
            server_info: Implementation {
                name: "clangd-mcp-server".into(),
                version: env!("CARGO_PKG_VERSION").to_string(),
                ..Default::default()
            },
            instructions: Some(
                "C/C++ code intelligence via clangd. Available tools: \
                 find_definition, find_references, get_hover, get_diagnostics, \
                 get_document_symbols, workspace_symbol_search, find_implementations, \
                 get_call_hierarchy."
                    .into(),
            ),
            capabilities: ServerCapabilities::builder().enable_tools().build(),
        }
    }
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Start the MCP server and run until EOF on stdin.
pub async fn run() -> Result<()> {
    let config = detect_configuration();

    let manager = ClangdManager::new(config);
    // Clangd is started lazily on the first tool call, so the MCP server
    // comes up immediately even if clangd is unavailable or the project root
    // has no compile_commands.json yet.
    info!("MCP server starting (clangd will be launched on first tool call)");

    let tracker = FileTracker::new();
    let diag_store = DiagnosticsStore::new();

    let server = ClangdMcpServer::new(manager.clone(), tracker, diag_store);

    // Serve over stdio (MCP standard transport)
    let service = server.serve(stdio()).await?;

    info!("MCP server running (waiting for client disconnect)");
    service.waiting().await?;

    // Graceful shutdown
    manager.shutdown().await?;
    info!("Shutdown complete");

    Ok(())
}
