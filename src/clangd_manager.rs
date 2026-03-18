// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Manages the lifetime of the clangd subprocess and the LSP connection.

use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use serde_json::{json};
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tracing::{info, warn};

use crate::config::ClangdConfig;
use crate::lsp_client::LspClient;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Convert a `std::path::Path` to a proper `file://` URI (delegates to file_tracker).
fn path_to_uri(path: &std::path::Path) -> String {
    crate::file_tracker::path_to_uri(&path.to_string_lossy())
}

// ---------------------------------------------------------------------------
// Inner state (shared via Arc<Mutex<…>>)
// ---------------------------------------------------------------------------

struct Inner {
    config: ClangdConfig,
    process: Option<Child>,
    client: Option<LspClient>,
    initialized: bool,
    shutting_down: bool,
    restart_count: u32,
    last_successful_start: Option<Instant>,
}

impl Inner {
    fn new(config: ClangdConfig) -> Self {
        Inner {
            config,
            process: None,
            client: None,
            initialized: false,
            shutting_down: false,
            restart_count: 0,
            last_successful_start: None,
        }
    }
}

// ---------------------------------------------------------------------------
// ClangdManager
// ---------------------------------------------------------------------------

#[allow(dead_code)]
const MAX_RESTARTS: u32 = 3;
const STABLE_PERIOD: Duration = Duration::from_secs(60);

/// Manages the clangd subprocess and LSP handshake.
/// Designed to be cheaply cloned (Arc inside).
#[derive(Clone)]
pub struct ClangdManager {
    inner: Arc<Mutex<Inner>>,
}

impl ClangdManager {
    pub fn new(config: ClangdConfig) -> Self {
        ClangdManager {
            inner: Arc::new(Mutex::new(Inner::new(config))),
        }
    }

    /// Start clangd and perform the LSP initialize handshake.
    /// Calling this when clangd is already running is a no-op.
    pub async fn start(&self) -> Result<()> {
        let mut guard = self.inner.lock().await;
        if guard.process.is_some() {
            warn!("Clangd already running");
            return Ok(());
        }
        Self::do_start(&mut guard).await?;
        Ok(())
    }

    /// Ensure clangd is running, starting it lazily if needed.
    /// This is called by every tool handler so the server can survive
    /// startup even without a valid project / clangd binary.
    pub async fn ensure_started(&self) -> Result<()> {
        let needs_start = {
            let guard = self.inner.lock().await;
            !guard.initialized || guard.client.is_none()
        };
        if needs_start {
            self.start().await?;
        }
        Ok(())
    }

    /// Register a one-time callback for `textDocument/publishDiagnostics`
    /// notifications.  Must be called after `ensure_started`.
    pub async fn register_diagnostics_handler<F>(&self, handler: F)
    where
        F: Fn(serde_json::Value) + Send + Sync + 'static,
    {
        if let Ok(client) = self.get_client().await {
            client.on_notification("textDocument/publishDiagnostics", handler).await;
        }
    }

    async fn do_start(guard: &mut Inner) -> Result<()> {
        info!("Spawning clangd: {} {}", guard.config.clangd_path, guard.config.clangd_args.join(" "));

        // On Windows, prepend the directory that contains clangd.exe to PATH so
        // that clangd can locate its own DLLs (e.g. libclang.dll) even when the
        // MCP host launched us with a stripped environment.
        let child_path_env = {
            let current_path = std::env::var("PATH").unwrap_or_default();
            let clangd_dir = std::path::Path::new(&guard.config.clangd_path)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !clangd_dir.is_empty() && !current_path.contains(&clangd_dir) {
                #[cfg(target_os = "windows")]
                let sep = ";";
                #[cfg(not(target_os = "windows"))]
                let sep = ":";
                format!("{}{}{}", clangd_dir, sep, current_path)
            } else {
                current_path
            }
        };

        let mut child = Command::new(&guard.config.clangd_path)
            .args(&guard.config.clangd_args)
            .current_dir(&guard.config.project_root)
            .env("PATH", &child_path_env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .map_err(|e| anyhow!(
                "Failed to spawn clangd '{}': {} — is clangd installed and on PATH? \
                 Set the CLANGD_PATH environment variable to its full path.",
                guard.config.clangd_path, e
            ))?;

        let stdin = child.stdin.take().ok_or_else(|| anyhow!("no stdin"))?;
        let stdout = child.stdout.take().ok_or_else(|| anyhow!("no stdout"))?;
        let stderr = child.stderr.take().ok_or_else(|| anyhow!("no stderr"))?;

        // Log stderr from clangd — use warn so startup errors are always visible
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};
            let mut lines = BufReader::new(stderr).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                // clangd writes its own log lines to stderr; surface errors/warnings
                // at warn level so they appear without needing debug logging enabled.
                if line.contains("error") || line.contains("Error") || line.contains("fatal") {
                    tracing::warn!("clangd: {}", line);
                } else {
                    tracing::debug!("clangd: {}", line);
                }
            }
        });

        let client = LspClient::new(stdout, stdin);

        // Initialize LSP
        Self::initialize_lsp(&client, &guard.config).await?;

        guard.client = Some(client);
        guard.process = Some(child);
        guard.initialized = true;
        guard.last_successful_start = Some(Instant::now());

        // Reset restart count after stable run
        if guard.restart_count > 0 {
            if let Some(t) = guard.last_successful_start {
                if t.elapsed() >= STABLE_PERIOD {
                    guard.restart_count = 0;
                }
            }
        }

        info!("Clangd started and initialized successfully");
        Ok(())
    }

    async fn initialize_lsp(client: &LspClient, config: &ClangdConfig) -> Result<()> {
        info!("Initializing LSP connection");

        let root_uri = path_to_uri(&config.project_root);

        let params = json!({
            "processId": std::process::id(),
            "clientInfo": { "name": "clangd-mcp-server", "version": "0.1.0" },
            "rootUri": root_uri,
            "capabilities": {
                "textDocument": {
                    "definition": { "linkSupport": true },
                    "references": {},
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "implementation": { "linkSupport": true },
                    "documentSymbol": { "hierarchicalDocumentSymbolSupport": true },
                    "publishDiagnostics": { "relatedInformation": true }
                },
                "workspace": {
                    "symbol": {}
                }
            },
            "initializationOptions": {}
        });

        let result = client
            .request("initialize", Some(params), 30_000)
            .await?;

        info!("LSP initialized: {:?}", result.get("serverInfo"));

        // Send initialized notification (fire-and-forget)
        client.notify("initialized", Some(json!({})));

        info!("LSP initialization complete");
        Ok(())
    }

    /// Gracefully shut down clangd.
    pub async fn shutdown(&self) -> Result<()> {
        let mut guard = self.inner.lock().await;
        if guard.shutting_down {
            return Ok(());
        }
        guard.shutting_down = true;
        info!("Shutting down clangd");

        if let Some(ref client) = guard.client {
            if guard.initialized {
                // LSP shutdown request
                let _ = client.request("shutdown", None, 5_000).await;
                client.notify("exit", None);
            }
        }

        // Give clangd a moment to exit gracefully
        tokio::time::sleep(Duration::from_millis(500)).await;

        if let Some(mut child) = guard.process.take() {
            // SIGTERM
            let _ = child.kill().await;
        }
        guard.client = None;
        guard.initialized = false;
        Ok(())
    }

    /// Get the LSP client handle (panics if not initialized).
    pub async fn get_client(&self) -> Result<LspClient> {
        let guard = self.inner.lock().await;
        guard
            .client
            .clone()
            .ok_or_else(|| anyhow!("Clangd not initialized"))
    }

    /// Returns true if clangd is running and the LSP handshake is complete.
    pub async fn is_ready(&self) -> bool {
        let guard = self.inner.lock().await;
        guard.initialized && guard.client.is_some()
    }
}
