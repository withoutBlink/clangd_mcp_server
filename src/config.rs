// This Source Code Form is subject to the terms of the Mozilla Public
// License, v. 2.0. If a copy of the MPL was not distributed with this
// file, You can obtain one at https://mozilla.org/MPL/2.0/.

//! Configuration detection for the clangd MCP server.
//! Mirrors the TypeScript config-detector module.

use std::path::{Path, PathBuf};
use std::process::Command;
use tracing::{debug, info, warn};

/// On Windows, forward-slashes are accepted by `CreateProcess` but the user
/// may also supply native backslash paths.  Normalise both directions so that
/// whatever the user puts in the `CLANGD_PATH` env variable works:
///   - strip surrounding whitespace and accidental surrounding quotes
///   - on Windows, convert forward-slashes → backslashes (optional but tidy)
///   - on non-Windows, leave the path untouched
fn normalise_clangd_path(raw: &str) -> String {
    // Strip surrounding whitespace and accidental quote wrapping
    let trimmed = raw.trim().trim_matches('"').trim_matches('\'');
    #[cfg(target_os = "windows")]
    {
        // Accept both slash styles; normalise to backslash for Windows APIs
        trimmed.replace('/', "\\")
    }
    #[cfg(not(target_os = "windows"))]
    {
        trimmed.to_string()
    }
}

/// Returns the platform-appropriate clangd binary name.
#[cfg(target_os = "windows")]
fn default_clangd_name() -> String { "clangd.exe".into() }
#[cfg(not(target_os = "windows"))]
fn default_clangd_name() -> String { "clangd".into() }

/// On Windows, search well-known LLVM install locations if `clangd.exe` is
/// not on PATH.  Returns the first path that exists, or falls back to
/// `"clangd.exe"` (relies on PATH).
#[cfg(target_os = "windows")]
fn find_clangd_windows() -> String {
    // Standard installer locations
    let candidates = [
        r"C:\Program Files\LLVM\bin\clangd.exe",
        r"C:\Program Files (x86)\LLVM\bin\clangd.exe",
    ];
    // Also check every drive letter A-Z
    let drives: Vec<String> = ('A'..='Z')
        .map(|d| format!(r"{}:\Program Files\LLVM\bin\clangd.exe", d))
        .collect();

    for path in candidates.iter().map(|s| s.to_string()).chain(drives) {
        if std::path::Path::new(&path).exists() {
            return path;
        }
    }
    // Fall back to relying on PATH
    "clangd.exe".into()
}
#[cfg(not(target_os = "windows"))]
fn find_clangd_windows() -> String { "clangd".into() }

#[derive(Debug, Clone)]
pub struct ClangdConfig {
    pub clangd_path: String,
    pub clangd_args: Vec<String>,
    pub project_root: PathBuf,
    pub compile_commands_path: Option<PathBuf>,
    pub is_chromium_project: bool,
}

/// Detect whether the project root contains a bundled Chromium clangd.
fn detect_chromium_project(project_root: &Path) -> bool {
    let paths = [
        "third_party/llvm-build/Release+Asserts/bin/clangd",
        "third_party/llvm-build/Release/bin/clangd",
    ];
    paths.iter().any(|p| project_root.join(p).exists())
}

/// Try to run `clangd --version` and extract the version string.
fn get_clangd_version(clangd_path: &str) -> Option<String> {
    let output = Command::new(clangd_path)
        .arg("--version")
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    // e.g. "clangd version 18.1.3" or "clangd version 22.0.0git"
    let re = regex_lite(&stdout, "clangd version ([\\d.]+\\w*)");
    re
}

/// Minimal regex helper — avoids pulling in a regex crate for a single use.
fn regex_lite(haystack: &str, _pattern: &str) -> Option<String> {
    // Pattern: "clangd version <VERSION>"
    let prefix = "clangd version ";
    let pos = haystack.find(prefix)?;
    let rest = &haystack[pos + prefix.len()..];
    let end = rest.find(|c: char| c.is_whitespace()).unwrap_or(rest.len());
    Some(rest[..end].to_string())
}

/// Find a project-bundled clangd (currently Chromium only).
fn find_project_bundled_clangd(project_root: &Path, is_chromium: bool) -> Option<PathBuf> {
    if !is_chromium {
        return None;
    }
    let paths = [
        "third_party/llvm-build/Release+Asserts/bin/clangd",
        "third_party/llvm-build/Release/bin/clangd",
    ];
    for p in paths.iter() {
        let full = project_root.join(p);
        if full.exists() {
            return Some(full);
        }
    }
    None
}

/// Search for `compile_commands.json` in standard locations.
fn find_compile_commands(project_root: &Path) -> Option<PathBuf> {
    // Explicit override from env
    if let Ok(dir) = std::env::var("COMPILE_COMMANDS_DIR") {
        let p = PathBuf::from(&dir).join("compile_commands.json");
        if p.exists() {
            return Some(p);
        }
    }

    let search = [
        "compile_commands.json",
        "build/compile_commands.json",
        "out/Default/compile_commands.json",
        "out/Release/compile_commands.json",
        "out/Debug/compile_commands.json",
        ".build/compile_commands.json",
    ];
    for rel in search.iter() {
        let p = project_root.join(rel);
        if p.exists() {
            return Some(p);
        }
    }
    None
}

/// Parse a shell-like argument string, respecting single/double quotes.
fn parse_shell_args(input: &str) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;

    for ch in input.chars() {
        if escaped {
            current.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && (in_double || !in_single) {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch == ' ' && !in_single && !in_double {
            if !current.is_empty() {
                args.push(current.clone());
                current.clear();
            }
            continue;
        }
        current.push(ch);
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

/// Generate the clangd command-line arguments.
fn generate_clangd_args(is_chromium: bool, compile_commands_path: Option<&Path>) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();

    // User-supplied extra args
    if let Ok(extra) = std::env::var("CLANGD_ARGS") {
        args.extend(parse_shell_args(&extra));
    }

    // compile-commands-dir
    if let Some(cc) = compile_commands_path {
        if let Some(parent) = cc.parent() {
            args.push(format!("--compile-commands-dir={}", parent.display()));
        }
    }

    // Disable background indexing by default
    if !args.iter().any(|a| a.starts_with("--background-index")) {
        args.push("--background-index=false".into());
    }

    if is_chromium && !args.iter().any(|a| a.starts_with("--remote-index-address")) {
        info!("Consider setting up a remote index server for better performance on Chromium");
    }

    if !args.iter().any(|a| a.starts_with("--limit-references")) {
        args.push("--limit-references=1000".into());
    }
    if !args.iter().any(|a| a.starts_with("--limit-results")) {
        args.push("--limit-results=1000".into());
    }
    // --malloc-trim is a Linux/glibc-only flag; skip it on Windows
    #[cfg(not(target_os = "windows"))]
    if !args.iter().any(|a| a.contains("malloc-trim")) {
        args.push("--malloc-trim".into());
    }
    if !args.iter().any(|a| a.starts_with("--pch-storage")) {
        args.push("--pch-storage=memory".into());
    }
    if !args.iter().any(|a| a.starts_with("--clang-tidy")) {
        args.push("--clang-tidy=false".into());
    }
    if !args.iter().any(|a| a.starts_with("--log")) {
        let level = std::env::var("CLANGD_LOG_LEVEL").unwrap_or_else(|_| "error".into());
        args.push(format!("--log={}", level));
    }

    args
}

/// Main entry point — detect project configuration from the environment.
pub fn detect_configuration() -> ClangdConfig {
    // Log the env vars that control our behaviour so issues are easy to diagnose.
    for var in &["CLANGD_PATH", "PROJECT_ROOT", "COMPILE_COMMANDS_DIR",
                  "CLANGD_ARGS", "CLANGD_LOG_LEVEL", "LOG_LEVEL"] {
        match std::env::var(var) {
            Ok(v) => info!("env {}={}", var, v),
            Err(_) => debug!("env {} not set", var),
        }
    }
    let project_root = std::env::var("PROJECT_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::current_dir().expect("cannot get cwd"));
    let project_root = project_root
        .canonicalize()
        .unwrap_or(project_root);
    info!("Project root: {}", project_root.display());

    let is_chromium = detect_chromium_project(&project_root);
    if is_chromium {
        info!("Detected Chromium project");
    }

    // Resolve clangd binary
    let clangd_path: String;
    let project_clangd: Option<PathBuf>;

    if let Ok(path) = std::env::var("CLANGD_PATH") {
        clangd_path = normalise_clangd_path(&path);
        project_clangd = None;
        // Validate immediately so the user gets a clear error at startup.
        if !std::path::Path::new(&clangd_path).exists() {
            warn!(
                "CLANGD_PATH is set to '{}' but that file does not exist. \
                 Check the path (use forward-slashes or double-backslashes in JSON).",
                clangd_path
            );
        }
        info!("Using clangd from CLANGD_PATH: {}", &clangd_path);
    } else {
        project_clangd = find_project_bundled_clangd(&project_root, is_chromium);
        if let Some(ref p) = project_clangd {
            clangd_path = p.to_string_lossy().to_string();
            info!("Using bundled clangd: {}", &clangd_path);
        } else if is_chromium {
            clangd_path = find_clangd_windows();
            warn!("Chromium project detected but bundled clangd not found, falling back to system clangd");
        } else {
            clangd_path = find_clangd_windows();
            info!("Using system clangd from PATH");
        }
    }

    // Version detection
    if let Some(version) = get_clangd_version(&clangd_path) {
        info!("Clangd version: {}", version);
        if is_chromium && project_clangd.is_none() {
            if let Ok(major) = version.split('.').next().unwrap_or("0").parse::<u32>() {
                if major < 20 {
                    warn!(
                        "Using older system clangd ({}) for Chromium. Consider using bundled clangd (v22+)",
                        version
                    );
                }
            }
        }
    } else {
        warn!("Could not detect clangd version");
    }

    let compile_commands_path = find_compile_commands(&project_root);
    if let Some(ref p) = compile_commands_path {
        info!("Found compile_commands.json at: {}", p.display());
    } else {
        warn!("compile_commands.json not found – clangd may not work correctly");
    }

    let clangd_args = generate_clangd_args(is_chromium, compile_commands_path.as_deref());
    debug!("Clangd arguments: {}", clangd_args.join(" "));

    ClangdConfig {
        clangd_path,
        clangd_args,
        project_root,
        compile_commands_path,
        is_chromium_project: is_chromium,
    }
}
