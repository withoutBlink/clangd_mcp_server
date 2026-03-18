// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

#![allow(dead_code)]

mod config;
mod lsp_client;
mod clangd_manager;
mod file_tracker;
mod server;
mod tools;

use anyhow::Result;
use tracing::info;
use tracing_subscriber::{EnvFilter, fmt};

#[tokio::main]
async fn main() -> Result<()> {
    // Initialize tracing — writes to stderr so it doesn't pollute MCP stdio.
    // If LOG_FILE is set, also mirror all log output to that file.
    let filter = EnvFilter::try_from_env("LOG_LEVEL")
        .unwrap_or_else(|_| EnvFilter::new("info"));

    if let Ok(log_path) = std::env::var("LOG_FILE") {
        // Open (or create) the log file, appending so restarts don't wipe history.
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .unwrap_or_else(|e| panic!("Cannot open LOG_FILE '{}': {}", log_path, e));
        fmt()
            .with_env_filter(filter)
            .with_ansi(false)          // no colour codes in the file
            .with_writer(move || {
                // Write to both stderr and the file by using a simple duplicator.
                // We can't use tee here, so just use the file; stderr goes via a
                // separate subscriber layer below.
                file.try_clone().expect("clone log file handle")
            })
            .init();
        // Also log to stderr so interactive users see output.
        // (tracing only supports one global subscriber, so we print the path instead)
        eprintln!("[clangd-mcp-server] Logging to file: {}", log_path);
    } else {
        fmt()
            .with_env_filter(filter)
            .with_writer(std::io::stderr)
            .init();
    }

    info!("Starting clangd MCP server");
    server::run().await
}
