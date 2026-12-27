use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crate::json::{self, Json};

struct LspShared {
    responses: HashMap<u64, Json>,
    diagnostics: HashMap<String, Vec<Json>>,
    diag_version: HashMap<String, u64>,
}

struct LspServer {
    _child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
    shared: Arc<(Mutex<LspShared>, Condvar)>,
    next_id: u64,
    open_docs: HashMap<String, i64>,
    extensions: HashMap<String, String>,
}

impl LspServer {
    fn spawn(
        command: &str,
        args: &[String],
        extensions: HashMap<String, String>,
        cwd: &Path,
    ) -> Result<Self, String> {
        let mut child = Command::new(command)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| format!("failed to spawn LSP server {command}: {e}"))?;

        let stdin = Arc::new(Mutex::new(child.stdin.take().ok_or("missing LSP stdin")?));
        let stdout = child.stdout.take().ok_or("missing LSP stdout")?;
        let shared = Arc::new((
            Mutex::new(LspShared {
                responses: HashMap::new(),
                diagnostics: HashMap::new(),
                diag_version: HashMap::new(),
            }),
            Condvar::new(),
        ));

        let shared_bg = Arc::clone(&shared);
        let stdin_bg = Arc::clone(&stdin);
        thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            while let Ok(Some(msg)) = read_lsp_message(&mut reader) {
                let has_method = msg.get("method").and_then(Json::as_str);
                let has_id = msg.get("id");

                if let (Some(method), Some(id)) = (has_method, has_id) {
                    // Server-to-client request (e.g., workspace/configuration): reply with null/empty.
                    let result = if method == "workspace/configuration" {
                        Json::Array(vec![Json::obj(vec![])])
                    } else {
                        Json::Null
                    };
                    let reply = Json::obj(vec![
                        ("jsonrpc", Json::str("2.0")),
                        ("id", id.clone()),
                        ("result", result),
                    ]);
                    let _ = send_lsp_raw(&stdin_bg, &reply);
                } else if let Some(method) = has_method {
                    if method == "textDocument/publishDiagnostics" {
                        if let Some(params) = msg.get("params") {
                            if let Some(uri) = params.get("uri").and_then(Json::as_str) {
                                let diags = params
                                    .get("diagnostics")
                                    .and_then(Json::as_array)
                                    .map(|a| a.to_vec())
                                    .unwrap_or_default();
                                let (lock, cvar) = &*shared_bg;
                                let mut guard = lock.lock().unwrap();
                                guard.diagnostics.insert(uri.to_string(), diags);
                                *guard.diag_version.entry(uri.to_string()).or_insert(0) += 1;
                                cvar.notify_all();
                            }
                        }
                    }
                } else if let Some(Json::Number(id_f)) = has_id {
                    let id = *id_f as u64;
                    let (lock, cvar) = &*shared_bg;
                    let mut guard = lock.lock().unwrap();
                    guard.responses.insert(id, msg);
                    cvar.notify_all();
                }
            }
        });

        let mut srv = Self {
            _child: child,
            stdin,
            shared,
            next_id: 1,
            open_docs: HashMap::new(),
            extensions,
        };

        // Perform LSP initialize + initialized handshake immediately.
        let root_uri = path_to_uri(cwd);
        let init_params = Json::obj(vec![
            ("processId", Json::Number(std::process::id() as f64)),
            ("rootUri", Json::str(root_uri)),
            ("capabilities", Json::obj(vec![])),
        ]);
        let _ = srv.request("initialize", init_params)?;
        srv.notify("initialized", Json::obj(vec![]))?;
        Ok(srv)
    }

    fn request(&mut self, method: &str, params: Json) -> Result<Json, String> {
        let id = self.next_id;
        self.next_id += 1;

        let msg = Json::obj(vec![
            ("jsonrpc", Json::str("2.0")),
            ("id", Json::Number(id as f64)),
            ("method", Json::str(method)),
            ("params", params),
        ]);
        send_lsp_raw(&self.stdin, &msg)?;

        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(resp) = guard.responses.remove(&id) {
                return Ok(resp);
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(format!("LSP request '{method}' timed out"));
            }
            let (g, _) = cvar.wait_timeout(guard, deadline - now).unwrap();
            guard = g;
        }
    }

    fn notify(&self, method: &str, params: Json) -> Result<(), String> {
        let msg = Json::obj(vec![
            ("jsonrpc", Json::str("2.0")),
            ("method", Json::str(method)),
            ("params", params),
        ]);
        send_lsp_raw(&self.stdin, &msg)
    }

    fn language_for_path(&self, path: &Path) -> Option<String> {
        let ext = path.extension()?.to_str()?;
        let dotted = format!(".{ext}");
        self.extensions
            .get(&dotted)
            .or_else(|| self.extensions.get(ext))
            .cloned()
    }

    fn ensure_open(&mut self, abs_path: &Path) -> Result<String, String> {
        let uri = path_to_uri(abs_path);
        if self.open_docs.contains_key(&uri) {
            return Ok(uri);
        }
        let lang = self
            .language_for_path(abs_path)
            .unwrap_or_else(|| "plaintext".to_string());
        let text = fs::read_to_string(abs_path)
            .map_err(|e| format!("failed to read {} for LSP: {e}", abs_path.display()))?;
        self.notify(
            "textDocument/didOpen",
            Json::obj(vec![(
                "textDocument",
                Json::obj(vec![
                    ("uri", Json::str(&uri)),
                    ("languageId", Json::str(lang)),
                    ("version", Json::Number(1.0)),
                    ("text", Json::str(text)),
                ]),
            )]),
        )?;
        self.open_docs.insert(uri.clone(), 1);
        Ok(uri)
    }

    fn notify_file_changed(&mut self, abs_path: &Path, new_content: &str) -> Vec<Json> {
        let uri = path_to_uri(abs_path);
        let prev_diag_ver = {
            let (lock, _) = &*self.shared;
            let guard = lock.lock().unwrap();
            guard.diag_version.get(&uri).copied().unwrap_or(0)
        };

        if let Some(ver) = self.open_docs.get_mut(&uri) {
            *ver += 1;
            let next_ver = *ver;
            let _ = self.notify(
                "textDocument/didChange",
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
            );
        } else {
            let lang = self
                .language_for_path(abs_path)
                .unwrap_or_else(|| "plaintext".to_string());
            let _ = self.notify(
                "textDocument/didOpen",
                Json::obj(vec![(
                    "textDocument",
                    Json::obj(vec![
                        ("uri", Json::str(&uri)),
                        ("languageId", Json::str(lang)),
                        ("version", Json::Number(1.0)),
                        ("text", Json::str(new_content)),
                    ]),
                )]),
            );
            self.open_docs.insert(uri.clone(), 1);
        }

        let _ = self.notify(
            "textDocument/didSave",
            Json::obj(vec![
                ("textDocument", Json::obj(vec![("uri", Json::str(&uri))])),
                ("text", Json::str(new_content)),
            ]),
        );

        // Wait briefly for publishDiagnostics notification after the edit.
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap();
        let deadline = Instant::now() + Duration::from_millis(500);
        while guard.diag_version.get(&uri).copied().unwrap_or(0) == prev_diag_ver {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let (g, res) = cvar.wait_timeout(guard, deadline - now).unwrap();
            guard = g;
            if res.timed_out() {
                break;
            }
        }
        guard.diagnostics.get(&uri).cloned().unwrap_or_default()
    }
}

/// Manages all configured LSP servers loaded from `.lsp.json`.
pub struct LspManager {
    cwd: PathBuf,
    servers: Vec<LspServer>,
}

impl LspManager {
    /// Load `.lsp.json` (if present) and initialize all configured LSP servers before the first LLM turn.
    pub fn from_workspace(cwd: &Path) -> Self {
        let cfg_path = cwd.join(".lsp.json");
        let mut servers = Vec::new();

        if let Ok(raw) = fs::read_to_string(&cfg_path) {
            if let Ok(Json::Object(map)) = json::parse(&raw) {
                for (_name, entry) in map {
                    let Some(cmd) = entry.get("command").and_then(Json::as_str) else {
                        continue;
                    };
                    let args: Vec<String> = entry
                        .get("args")
                        .and_then(Json::as_array)
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                                .collect()
                        })
                        .unwrap_or_default();
                    let mut extensions = HashMap::new();
                    if let Some(Json::Object(ext_map)) = entry.get("extensionToLanguage") {
                        for (k, v) in ext_map {
                            if let Some(lang) = v.as_str() {
                                extensions.insert(k.clone(), lang.to_string());
                            }
                        }
                    }
                    if let Ok(srv) = LspServer::spawn(cmd, &args, extensions, cwd) {
                        servers.push(srv);
                    }
                }
            }
        }

        Self {
            cwd: cwd.to_path_buf(),
            servers,
        }
    }

    pub fn is_enabled(&self) -> bool {
        !self.servers.is_empty()
    }

    fn find_server_mut(&mut self, path: &Path) -> Option<&mut LspServer> {
        let idx = self
            .servers
            .iter()
            .position(|s| s.language_for_path(path).is_some())
            .or_else(|| if !self.servers.is_empty() { Some(0) } else { None })?;
        self.servers.get_mut(idx)
    }

    fn abs_path(&self, file_path: &str) -> PathBuf {
        let p = PathBuf::from(file_path);
        let full = if p.is_absolute() { p } else { self.cwd.join(p) };
        fs::canonicalize(&full).unwrap_or(full)
    }

    /// Notify the matching LSP server of a file write and return any formatted diagnostics.
    pub fn on_file_written(&mut self, file_path: &str, content: &str) -> String {
        if self.servers.is_empty() {
            return String::new();
        }
        let abs = self.abs_path(file_path);
        let Some(srv) = self.find_server_mut(&abs) else {
            return String::new();
        };
        let diags = srv.notify_file_changed(&abs, content);
        if diags.is_empty() {
            return String::new();
        }
        format_diagnostics(&diags)
    }

    /// Execute an `LSP` tool call (`goToDefinition`, `findReferences`, `hover`, `documentSymbol`, `workspaceSymbol`, `diagnostics`).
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
        let cwd = self.cwd.clone();
        let Some(srv) = self.find_server_mut(&abs) else {
            return "No LSP server configured for this file.".to_string();
        };

        let uri = match srv.ensure_open(&abs) {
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
                let params = Json::obj(vec![("textDocument", td_obj), ("position", pos_obj)]);
                match srv.request("textDocument/definition", params) {
                    Ok(resp) => format_locations(&resp, &cwd),
                    Err(e) => format!("LSP error: {e}"),
                }
            }
            "findReferences" => {
                let params = Json::obj(vec![
                    ("textDocument", td_obj),
                    ("position", pos_obj),
                    (
                        "context",
                        Json::obj(vec![("includeDeclaration", Json::Bool(true))]),
                    ),
                ]);
                match srv.request("textDocument/references", params) {
                    Ok(resp) => format_locations(&resp, &cwd),
                    Err(e) => format!("LSP error: {e}"),
                }
            }
            "hover" => {
                let params = Json::obj(vec![("textDocument", td_obj), ("position", pos_obj)]);
                match srv.request("textDocument/hover", params) {
                    Ok(resp) => resp
                        .get("result")
                        .map(Json::encode)
                        .unwrap_or_else(|| "No hover info".to_string()),
                    Err(e) => format!("LSP error: {e}"),
                }
            }
            "documentSymbol" => {
                let params = Json::obj(vec![("textDocument", td_obj)]);
                match srv.request("textDocument/documentSymbol", params) {
                    Ok(resp) => resp
                        .get("result")
                        .map(Json::encode)
                        .unwrap_or_else(|| "[]".to_string()),
                    Err(e) => format!("LSP error: {e}"),
                }
            }
            "workspaceSymbol" => {
                let params = Json::obj(vec![("query", Json::str(""))]);
                match srv.request("workspace/symbol", params) {
                    Ok(resp) => resp
                        .get("result")
                        .map(Json::encode)
                        .unwrap_or_else(|| "[]".to_string()),
                    Err(e) => format!("LSP error: {e}"),
                }
            }
            "diagnostics" => {
                let (lock, _) = &*srv.shared;
                let guard = lock.lock().unwrap();
                let diags = guard.diagnostics.get(&uri).cloned().unwrap_or_default();
                if diags.is_empty() {
                    "No diagnostics.".to_string()
                } else {
                    format_diagnostics(&diags)
                }
            }
            other => format!("Unsupported LSP operation: {other}"),
        }
    }
}

fn send_lsp_raw(stdin: &Arc<Mutex<ChildStdin>>, msg: &Json) -> Result<(), String> {
    let body = msg.encode();
    let frame = format!("Content-Length: {}\r\n\r\n{}", body.len(), body);
    let mut guard = stdin.lock().unwrap();
    guard
        .write_all(frame.as_bytes())
        .and_then(|_| guard.flush())
        .map_err(|e| format!("failed to write to LSP stdin: {e}"))
}

fn read_lsp_message<R: BufRead>(reader: &mut R) -> Result<Option<Json>, String> {
    let mut content_len: Option<usize> = None;
    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).map_err(|e| e.to_string())?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse::<usize>().ok();
            }
        }
    }
    let Some(len) = content_len else {
        return Ok(None);
    };
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).map_err(|e| e.to_string())?;
    let s = String::from_utf8(body).map_err(|e| e.to_string())?;
    Ok(Some(json::parse(&s)?))
}

fn path_to_uri(path: &Path) -> String {
    let abs = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    format!("file://{}", abs.to_string_lossy())
}

fn uri_to_display(uri: &str, cwd: &Path) -> String {
    let raw = uri.strip_prefix("file://").unwrap_or(uri);
    let p = Path::new(raw);
    let canon_cwd = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    if let Ok(rel) = p.strip_prefix(&canon_cwd) {
        rel.to_string_lossy().into_owned()
    } else if let Ok(rel) = p.strip_prefix(cwd) {
        rel.to_string_lossy().into_owned()
    } else {
        raw.to_string()
    }
}

fn format_locations(resp: &Json, cwd: &Path) -> String {
    let Some(result) = resp.get("result") else {
        return resp.encode();
    };
    let items: Vec<&Json> = match result {
        Json::Null => return "No results found.".to_string(),
        Json::Array(arr) => arr.iter().collect(),
        obj @ Json::Object(_) => vec![obj],
        _ => return result.encode(),
    };
    if items.is_empty() {
        return "No results found.".to_string();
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

fn format_diagnostics(diags: &[Json]) -> String {
    let mut lines = Vec::new();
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
        let msg = d.get("message").and_then(Json::as_str).unwrap_or("");
        lines.push(format!("Line {line}, Char {ch}: {msg}"));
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
                    Json::str("hover"),
                    Json::str("documentSymbol"),
                    Json::str("workspaceSymbol"),
                    Json::str("diagnostics"),
                ]),
            ),
            ("description", Json::str("The LSP operation to perform")),
        ]),
    );
    props.insert(
        "filePath".to_string(),
        Json::obj(vec![
            ("type", Json::str("string")),
            ("description", Json::str("The file path")),
        ]),
    );
    props.insert(
        "line".to_string(),
        Json::obj(vec![
            ("type", Json::str("integer")),
            ("description", Json::str("The 1-based line number")),
        ]),
    );
    props.insert(
        "character".to_string(),
        Json::obj(vec![
            ("type", Json::str("integer")),
            ("description", Json::str("The 1-based character offset")),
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
                    Json::str("Interact with Language Server Protocol servers for code navigation (goToDefinition, findReferences, hover, diagnostics)"),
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
