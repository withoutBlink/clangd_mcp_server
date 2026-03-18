// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Tracks which files are currently "open" in the LSP session.
//! Sends textDocument/didOpen and textDocument/didChange notifications
//! to clangd so it has the latest content before running queries.

use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;

use serde_json::json;
use tracing::{debug, warn};

use crate::lsp_client::LspClient;

/// Tracks open documents and ensures clangd has seen them.
#[derive(Clone)]
pub struct FileTracker {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    /// Map from file URI to (version, content).
    open_files: HashMap<String, (i64, String)>,
}

impl FileTracker {
    pub fn new() -> Self {
        FileTracker {
            inner: Arc::new(Mutex::new(Inner {
                open_files: HashMap::new(),
            })),
        }
    }

    /// Ensure clangd has the given file open.
    /// If the file is not yet tracked, read it from disk, send didOpen,
    /// and record it. If it is already open we send a didChange to
    /// refresh (in case the file changed on disk since it was first opened).
    pub async fn ensure_open(&self, client: &LspClient, file_path: &str) {
        let uri = path_to_uri(file_path);
        let content = match std::fs::read_to_string(file_path) {
            Ok(c) => c,
            Err(e) => {
                warn!("Cannot read file {}: {}", file_path, e);
                return;
            }
        };

        let language_id = detect_language_id(file_path);

        let mut guard = self.inner.lock().await;

        if let Some((version, _)) = guard.open_files.get_mut(&uri) {
            // Already open — send didChange to refresh
            *version += 1;
            let new_version = *version;
            debug!("Refreshing {} (version {})", file_path, new_version);
            client.notify(
                "textDocument/didChange",
                Some(json!({
                    "textDocument": {
                        "uri": uri,
                        "version": new_version
                    },
                    "contentChanges": [{ "text": content }]
                })),
            );
            guard.open_files.insert(uri, (new_version, content));
        } else {
            // First time — send didOpen
            debug!("Opening {} in clangd", file_path);
            client.notify(
                "textDocument/didOpen",
                Some(json!({
                    "textDocument": {
                        "uri": uri,
                        "languageId": language_id,
                        "version": 1,
                        "text": content
                    }
                })),
            );
            guard.open_files.insert(uri, (1, content));
        }
    }

    /// Close a previously opened document.
    pub async fn close(&self, client: &LspClient, file_path: &str) {
        let uri = path_to_uri(file_path);
        let mut guard = self.inner.lock().await;
        if guard.open_files.remove(&uri).is_some() {
            client.notify(
                "textDocument/didClose",
                Some(json!({ "textDocument": { "uri": uri } })),
            );
        }
    }

    /// Close all open documents (called on shutdown).
    pub async fn close_all(&self, client: &LspClient) {
        let mut guard = self.inner.lock().await;
        for uri in guard.open_files.keys() {
            client.notify(
                "textDocument/didClose",
                Some(json!({ "textDocument": { "uri": uri } })),
            );
        }
        guard.open_files.clear();
    }

    /// Returns true if the given file URI is currently tracked as open.
    pub async fn is_open(&self, file_path: &str) -> bool {
        let uri = path_to_uri(file_path);
        self.inner.lock().await.open_files.contains_key(&uri)
    }
}

/// Convert an absolute filesystem path to a `file://` URI string.
///
/// On Windows:
///   - backslashes are converted to forward-slashes
///   - drive letters get the required triple-slash: `file:///C:/foo`
/// On Unix:
///   - standard double-slash form: `file:///home/…`  (slash is part of path)
pub fn path_to_uri(path: &str) -> String {
    if path.starts_with("file://") {
        return path.to_string();
    }

    // Normalise separators on Windows
    #[cfg(target_os = "windows")]
    let path = path.replace('\\', "/");
    #[cfg(not(target_os = "windows"))]
    let path = path;

    // Percent-encode characters that are illegal in URI paths.
    let encoded: String = path
        .chars()
        .flat_map(|c| match c {
            // Unreserved URI path characters + forward-slash
            'A'..='Z' | 'a'..='z' | '0'..='9' | '-' | '_' | '.' | '~' | '/' | ':' => {
                vec![c]
            }
            c => {
                let mut buf = [0u8; 4];
                let s = c.encode_utf8(&mut buf);
                s.bytes()
                    .flat_map(|b| {
                        let hi = b >> 4;
                        let lo = b & 0xf;
                        vec![
                            '%',
                            char::from_digit(hi as u32, 16).unwrap().to_ascii_uppercase(),
                            char::from_digit(lo as u32, 16).unwrap().to_ascii_uppercase(),
                        ]
                    })
                    .collect()
            }
        })
        .collect();

    // Absolute paths already start with '/'; Windows drive paths like "C:/..."
    // do not, so we always emit "file:///" and trim any leading slash to avoid
    // "file:////…".
    format!("file:///{}", encoded.trim_start_matches('/'))
}

/// Convert a `file://` URI back to a native filesystem path.
///
/// Handles both `file:///C:/foo` (Windows) and `file:///home/foo` (Unix).
pub fn uri_to_path(uri: &str) -> String {
    // Strip the scheme — after stripping "file://" we have either
    //   "/home/foo"   (Unix absolute path, keep the leading slash)
    //   "/C:/foo"     (Windows path embedded in URI, drop the leading slash)
    let path = if let Some(rest) = uri.strip_prefix("file://") {
        // Percent-decode
        let mut out = String::with_capacity(rest.len());
        let mut chars = rest.chars().peekable();
        while let Some(c) = chars.next() {
            if c == '%' {
                let h = chars.next().unwrap_or('0');
                let l = chars.next().unwrap_or('0');
                let byte = u8::from_str_radix(&format!("{}{}", h, l), 16).unwrap_or(b'?');
                out.push(byte as char);
            } else {
                out.push(c);
            }
        }
        out
    } else {
        return uri.to_string();
    };

    // On Windows, LSP URIs look like "/C:/foo/bar" after stripping "file://".
    // Strip the leading '/' so we get a valid Windows path "C:/foo/bar".
    #[cfg(target_os = "windows")]
    {
        let p = path.trim_start_matches('/');
        // Convert forward-slashes back to backslashes for Windows APIs
        p.replace('/', "\\")
    }
    #[cfg(not(target_os = "windows"))]
    {
        path
    }
}

fn detect_language_id(path: &str) -> &'static str {
    if path.ends_with(".cpp")
        || path.ends_with(".cc")
        || path.ends_with(".cxx")
        || path.ends_with(".c++")
    {
        "cpp"
    } else if path.ends_with(".c") {
        "c"
    } else if path.ends_with(".h")
        || path.ends_with(".hpp")
        || path.ends_with(".hh")
        || path.ends_with(".hxx")
    {
        "cpp"
    } else if path.ends_with(".m") {
        "objective-c"
    } else if path.ends_with(".mm") {
        "objective-cpp"
    } else {
        "cpp"
    }
}
