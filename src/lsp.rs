use std::collections::{BTreeMap, HashMap};
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::json::{self, Json};

type DiagKey = (u64, u64, String);

/// Zero-dependency client for CodeCrafters' local HTTP LSP bridge (`CODECRAFTERS_LSP_URL`).
pub struct LspManager {
    cwd: PathBuf,
    address: String,
    path_prefix: String,
    extension_to_language: HashMap<String, String>,
    open_docs: HashMap<String, i64>,
    notif_cursor: u64,
    last_shown_diags: HashMap<String, Vec<DiagKey>>,
    connected: bool,
}

impl LspManager {
    /// Connect to `CODECRAFTERS_LSP_URL` if set, call `configuration` with `{}`,
    /// and log `LSP client connected` to stderr.
    pub fn from_environment(cwd: &Path) -> Self {
        let Ok(url) = env::var("CODECRAFTERS_LSP_URL") else {
            return Self::disabled(cwd);
        };
        let Some(local) = url.strip_prefix("http://127.0.0.1:") else {
            return Self::disabled(cwd);
        };
        let (port, path) = local.split_once('/').unwrap_or((local, ""));
        let mut mgr = Self {
            cwd: cwd.to_path_buf(),
            address: format!("127.0.0.1:{port}"),
            path_prefix: if path.is_empty() {
                String::new()
            } else {
                format!("/{path}")
            },
            extension_to_language: HashMap::new(),
            open_docs: HashMap::new(),
            notif_cursor: 0,
            last_shown_diags: HashMap::new(),
            connected: false,
        };

        if let Ok(config) = mgr.call("configuration", &Json::obj(vec![])) {
            if let Some(Json::Object(ext_map)) = config.get("extensionToLanguage") {
                for (k, v) in ext_map {
                    if let Some(lang) = v.as_str() {
                        mgr.extension_to_language.insert(k.clone(), lang.to_string());
                    }
                }
            }
            mgr.connected = true;
            eprintln!("LSP client connected");
        }

        mgr
    }

    fn disabled(cwd: &Path) -> Self {
        Self {
            cwd: cwd.to_path_buf(),
            address: String::new(),
            path_prefix: String::new(),
            extension_to_language: HashMap::new(),
            open_docs: HashMap::new(),
            notif_cursor: 0,
            last_shown_diags: HashMap::new(),
            connected: false,
        }
    }

    pub fn is_enabled(&self) -> bool {
        self.connected
    }

    /// Call an action (`configuration`, `notify`, `request`, `notifications`) on the HTTP bridge.
    pub fn call(&self, action: &str, payload: &Json) -> Result<Json, String> {
        let body = payload.encode();
        let mut stream = TcpStream::connect(&self.address)
            .map_err(|e| format!("failed to connect to LSP bridge {}: {e}", self.address))?;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

        write!(
            stream,
            "POST {}/{} HTTP/1.0\r\nHost: {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            self.path_prefix,
            action,
            self.address,
            body.len(),
            body
        )
        .map_err(|e| e.to_string())?;
        let _ = stream.flush();

        let mut response = String::new();
        stream
            .read_to_string(&mut response)
            .map_err(|e| format!("failed reading LSP bridge response: {e}"))?;
        let (headers, result) = response
            .split_once("\r\n\r\n")
            .ok_or_else(|| "invalid LSP bridge HTTP response".to_string())?;
        if headers.split_whitespace().nth(1) != Some("200") {
            return Err(result.to_string());
        }
        if result.trim().is_empty() {
            return Ok(Json::Null);
        }
        json::parse(result)
    }

    fn abs_path(&self, file_path: &str) -> PathBuf {
        let p = PathBuf::from(file_path);
        let full = if p.is_absolute() { p } else { self.cwd.join(p) };
        fs::canonicalize(&full).unwrap_or(full)
    }

    fn language_for_path(&self, path: &Path) -> String {
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let dotted = format!(".{ext}");
            if let Some(lang) = self
                .extension_to_language
                .get(&dotted)
                .or_else(|| self.extension_to_language.get(ext))
            {
                return lang.clone();
            }
        }
        "plaintext".to_string()
    }

    fn ensure_open(&mut self, abs_path: &Path) -> Result<String, String> {
        let uri = path_to_uri(abs_path);
        if self.open_docs.contains_key(&uri) {
            return Ok(uri);
        }
        let text = fs::read_to_string(abs_path)
            .map_err(|e| format!("failed to read {} for LSP: {e}", abs_path.display()))?;
        let lang = self.language_for_path(abs_path);
        let payload = Json::obj(vec![
            ("method", Json::str("textDocument/didOpen")),
            (
                "params",
                Json::obj(vec![(
                    "textDocument",
                    Json::obj(vec![
                        ("uri", Json::str(&uri)),
                        ("languageId", Json::str(lang)),
                        ("version", Json::Number(1.0)),
                        ("text", Json::str(text)),
                    ]),
                )]),
            ),
        ]);
        self.call("notify", &payload)?;
        self.open_docs.insert(uri.clone(), 1);
        Ok(uri)
    }

    /// Synchronize a `Write` edit to the language server via `didChange` (if open) or `didOpen` (if closed).
    pub fn on_file_written(&mut self, file_path: &str, new_content: &str) {
        if !self.connected {
            return;
        }
        let abs = self.abs_path(file_path);
        let uri = path_to_uri(&abs);

        if let Some(&prev_ver) = self.open_docs.get(&uri) {
            let next_ver = prev_ver + 1;
            let payload = Json::obj(vec![
                ("method", Json::str("textDocument/didChange")),
                (
                    "params",
                    Json::obj(vec![
                        (
                            "textDocument",
                            Json::obj(vec![
                                ("uri", Json::str(&uri)),
                                ("version", Json::Number(next_ver as f64)),
                            ]),
                        ),
                        (
                            "contentChanges",
                            Json::Array(vec![Json::obj(vec![("text", Json::str(new_content))])]),
                        ),
                    ]),
                ),
            ]);
            if self.call("notify", &payload).is_ok() {
                self.open_docs.insert(uri, next_ver);
            }
        } else {
            let lang = self.language_for_path(&abs);
            let payload = Json::obj(vec![
                ("method", Json::str("textDocument/didOpen")),
                (
                    "params",
                    Json::obj(vec![(
                        "textDocument",
                        Json::obj(vec![
                            ("uri", Json::str(&uri)),
                            ("languageId", Json::str(lang)),
                            ("version", Json::Number(1.0)),
                            ("text", Json::str(new_content)),
                        ]),
                    )]),
                ),
            ]);
            if self.call("notify", &payload).is_ok() {
                self.open_docs.insert(uri, 1);
            }
        }
    }

    /// Poll queued `textDocument/publishDiagnostics` notifications, filter out stale versions
    /// and already-shown issues, and return formatted `<new-diagnostics>` feedback if any.
    pub fn poll_new_diagnostics(&mut self) -> Option<String> {
        if !self.connected {
            return None;
        }
        let req = Json::obj(vec![
            ("after", Json::Number(self.notif_cursor as f64)),
            ("timeoutMs", Json::Number(0.0)),
        ]);
        let resp = self.call("notifications", &req).ok()?;
        if let Some(Json::Number(c)) = resp.get("cursor") {
            self.notif_cursor = *c as u64;
        }
        let Some(notifs) = resp.get("notifications").and_then(Json::as_array) else {
            return None;
        };

        let mut new_by_file: BTreeMap<String, Vec<DiagKey>> = BTreeMap::new();

        for notif in notifs {
            if notif.get("method").and_then(Json::as_str)
                != Some("textDocument/publishDiagnostics")
            {
                continue;
            }
            let Some(params) = notif.get("params") else {
                continue;
            };
            let Some(uri) = params.get("uri").and_then(Json::as_str) else {
                continue;
            };

            // Version check: if version is supplied, it must match the last sent version for this file.
            if let Some(Json::Number(v)) = params.get("version") {
                let reported_ver = *v as i64;
                if let Some(&expected_ver) = self.open_docs.get(uri) {
                    if reported_ver != expected_ver {
                        continue;
                    }
                }
            }

            let diags = params
                .get("diagnostics")
                .and_then(Json::as_array)
                .unwrap_or(&[]);

            let mut current_keys: Vec<DiagKey> = Vec::with_capacity(diags.len());
            for d in diags {
                let start = d.get("range").and_then(|r| r.get("start"));
                let line = start
                    .and_then(|s| s.get("line"))
                    .and_then(|v| match v {
                        Json::Number(n) => Some(*n as u64 + 1),
                        _ => None,
                    })
                    .unwrap_or(1);
                let ch = start
                    .and_then(|s| s.get("character"))
                    .and_then(|v| match v {
                        Json::Number(n) => Some(*n as u64 + 1),
                        _ => None,
                    })
                    .unwrap_or(1);
                let msg = d
                    .get("message")
                    .and_then(Json::as_str)
                    .unwrap_or("")
                    .to_string();
                current_keys.push((line, ch, msg));
            }

            let prev = self
                .last_shown_diags
                .get(uri)
                .cloned()
                .unwrap_or_default();

            let added: Vec<DiagKey> = current_keys
                .iter()
                .filter(|k| !prev.contains(k))
                .cloned()
                .collect();

            // Replace stored diagnostics for this URI (an empty array clears earlier issues).
            self.last_shown_diags.insert(uri.to_string(), current_keys);

            let rel = uri_to_display(uri, &self.cwd);
            if added.is_empty() {
                new_by_file.remove(&rel);
            } else {
                new_by_file.insert(rel, added);
            }
        }

        if new_by_file.is_empty() {
            return None;
        }

        let mut out = String::from(
            "<new-diagnostics>The following new diagnostic issues were detected:\n",
        );
        for (file, issues) in new_by_file {
            out.push_str(&format!("\n{file}:\n"));
            for (line, ch, msg) in issues {
                out.push_str(&format!("  [Line {line}:{ch}] {msg}\n"));
            }
        }
        out.push_str("</new-diagnostics>");
        Some(out)
    }

    /// Execute an `LSP` tool call (`goToDefinition` or `findReferences`).
    pub fn execute_lsp_tool(&mut self, args_json: &str) -> String {
        let args = match json::parse(args_json) {
            Ok(v) => v,
            Err(e) => return format!("Error parsing LSP arguments: {e}"),
        };
        let Some(op) = args.get("operation").and_then(Json::as_str) else {
            return "Error: missing operation".to_string();
        };
        let file_path = args.get("filePath").and_then(Json::as_str).unwrap_or("");
        let line_1 = match args.get("line") {
            Some(Json::Number(n)) => (*n as i64).max(1) as u64,
            _ => 1,
        };
        let char_1 = match args.get("character") {
            Some(Json::Number(n)) => (*n as i64).max(1) as u64,
            _ => 1,
        };

        let abs = self.abs_path(file_path);
        let uri = match self.ensure_open(&abs) {
            Ok(u) => u,
            Err(e) => return e,
        };

        let pos_obj = Json::obj(vec![
            ("line", Json::Number((line_1 - 1) as f64)),
            ("character", Json::Number((char_1 - 1) as f64)),
        ]);
        let td_obj = Json::obj(vec![("uri", Json::str(&uri))]);

        match op {
            "goToDefinition" => {
                let payload = Json::obj(vec![
                    ("method", Json::str("textDocument/definition")),
                    (
                        "params",
                        Json::obj(vec![("textDocument", td_obj), ("position", pos_obj)]),
                    ),
                ]);
                match self.call("request", &payload) {
                    Ok(resp) => format_locations(&resp, &self.cwd, "No definition found."),
                    Err(e) => format!("LSP error: {e}"),
                }
            }
            "findReferences" => {
                let payload = Json::obj(vec![
                    ("method", Json::str("textDocument/references")),
                    (
                        "params",
                        Json::obj(vec![
                            ("textDocument", td_obj),
                            ("position", pos_obj),
                            (
                                "context",
                                Json::obj(vec![("includeDeclaration", Json::Bool(true))]),
                            ),
                        ]),
                    ),
                ]);
                match self.call("request", &payload) {
                    Ok(resp) => format_locations(&resp, &self.cwd, "No references found."),
                    Err(e) => format!("LSP error: {e}"),
                }
            }
            other => format!("Unsupported LSP operation: {other}"),
        }
    }
}

fn path_to_uri(path: &Path) -> String {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let raw = abs.to_string_lossy();
    let mut encoded = String::with_capacity(raw.len() + 7);
    encoded.push_str("file://");
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    for &b in raw.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':') {
            encoded.push(b as char);
        } else {
            encoded.push('%');
            encoded.push(HEX[(b >> 4) as usize] as char);
            encoded.push(HEX[(b & 0x0F) as usize] as char);
        }
    }
    encoded
}

fn percent_decode_uri(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(val) = u8::from_str_radix(hex, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn uri_to_display(uri: &str, cwd: &Path) -> String {
    let stripped = uri.strip_prefix("file://").unwrap_or(uri);
    let decoded = percent_decode_uri(stripped);
    let p = Path::new(&decoded);
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if let Ok(rel) = p.strip_prefix(&canon_cwd) {
        rel.to_string_lossy().into_owned()
    } else if let Ok(rel) = p.strip_prefix(cwd) {
        rel.to_string_lossy().into_owned()
    } else {
        decoded
    }
}

fn format_locations(resp: &Json, cwd: &Path, empty_msg: &str) -> String {
    let result = resp.get("result").unwrap_or(resp);
    let items: Vec<&Json> = match result {
        Json::Null => return empty_msg.to_string(),
        Json::Array(arr) => arr.iter().collect(),
        obj @ Json::Object(_) => vec![obj],
        _ => return result.encode(),
    };
    if items.is_empty() {
        return empty_msg.to_string();
    }
    let mut lines = Vec::new();
    for item in items {
        let uri = item
            .get("uri")
            .or_else(|| item.get("targetUri"))
            .and_then(Json::as_str)
            .unwrap_or("");
        let range = item
            .get("range")
            .or_else(|| item.get("targetSelectionRange"))
            .or_else(|| item.get("targetRange"));
        let start = range.and_then(|r| r.get("start"));
        let line = start
            .and_then(|s| s.get("line"))
            .and_then(|v| match v {
                Json::Number(n) => Some(*n as u64 + 1),
                _ => None,
            })
            .unwrap_or(1);
        let ch = start
            .and_then(|s| s.get("character"))
            .and_then(|v| match v {
                Json::Number(n) => Some(*n as u64 + 1),
                _ => None,
            })
            .unwrap_or(1);
        lines.push(format!("{}:{line}:{ch}", uri_to_display(uri, cwd)));
    }
    lines.join("\n")
}

/// OpenAI/OpenRouter tool schema for the `LSP` tool.
pub fn lsp_tool_definition() -> Json {
    let mut props = BTreeMap::new();
    props.insert(
        "operation".to_string(),
        Json::obj(vec![
            ("type", Json::str("string")),
            (
                "enum",
                Json::Array(vec![
                    Json::str("goToDefinition"),
                    Json::str("findReferences"),
                ]),
            ),
            ("description", Json::str("The LSP operation to perform")),
        ]),
    );
    props.insert(
        "filePath".to_string(),
        Json::obj(vec![
            ("type", Json::str("string")),
            (
                "description",
                Json::str("Absolute path, or a path relative to the agent's current working directory."),
            ),
        ]),
    );
    props.insert(
        "line".to_string(),
        Json::obj(vec![
            ("type", Json::str("integer")),
            ("minimum", Json::Number(1.0)),
            ("description", Json::str("1-based line number of the symbol.")),
        ]),
    );
    props.insert(
        "character".to_string(),
        Json::obj(vec![
            ("type", Json::str("integer")),
            ("minimum", Json::Number(1.0)),
            (
                "description",
                Json::str("1-based character offset in UTF-16 code units (same as character count for ASCII)."),
            ),
        ]),
    );

    Json::obj(vec![
        ("type", Json::str("function")),
        (
            "function",
            Json::obj(vec![
                ("name", Json::str("LSP")),
                (
                    "description",
                    Json::str("Returns the file, line, and character where a symbol is defined or referenced."),
                ),
                (
                    "parameters",
                    Json::obj(vec![
                        ("type", Json::str("object")),
                        ("properties", Json::Object(props)),
                        (
                            "required",
                            Json::Array(vec![
                                Json::str("operation"),
                                Json::str("filePath"),
                                Json::str("line"),
                                Json::str("character"),
                            ]),
                        ),
                    ]),
                ),
            ]),
        ),
    ])
}
