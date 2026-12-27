use std::fs;
use std::path::Path;
use std::process::Command;

use crate::json::{self, Json};

/// OpenAI/OpenRouter tool schemas for `Read`, `Write`, and `Bash`.
pub fn tool_definitions() -> Json {
    Json::Array(vec![
        Json::obj(vec![
            ("type", Json::str("function")),
            (
                "function",
                Json::obj(vec![
                    ("name", Json::str("Read")),
                    (
                        "description",
                        Json::str("Read and return the contents of a file"),
                    ),
                    (
                        "parameters",
                        Json::obj(vec![
                            ("type", Json::str("object")),
                            (
                                "properties",
                                Json::obj(vec![(
                                    "file_path",
                                    Json::obj(vec![
                                        ("type", Json::str("string")),
                                        ("description", Json::str("The path to the file to read")),
                                    ]),
                                )]),
                            ),
                            ("required", Json::Array(vec![Json::str("file_path")])),
                        ]),
                    ),
                ]),
            ),
        ]),
        Json::obj(vec![
            ("type", Json::str("function")),
            (
                "function",
                Json::obj(vec![
                    ("name", Json::str("Write")),
                    ("description", Json::str("Write content to a file")),
                    (
                        "parameters",
                        Json::obj(vec![
                            ("type", Json::str("object")),
                            (
                                "properties",
                                Json::obj(vec![
                                    (
                                        "file_path",
                                        Json::obj(vec![
                                            ("type", Json::str("string")),
                                            (
                                                "description",
                                                Json::str("The path of the file to write to"),
                                            ),
                                        ]),
                                    ),
                                    (
                                        "content",
                                        Json::obj(vec![
                                            ("type", Json::str("string")),
                                            (
                                                "description",
                                                Json::str("The content to write to the file"),
                                            ),
                                        ]),
                                    ),
                                ]),
                            ),
                            (
                                "required",
                                Json::Array(vec![Json::str("file_path"), Json::str("content")]),
                            ),
                        ]),
                    ),
                ]),
            ),
        ]),
        Json::obj(vec![
            ("type", Json::str("function")),
            (
                "function",
                Json::obj(vec![
                    ("name", Json::str("Bash")),
                    ("description", Json::str("Execute a shell command")),
                    (
                        "parameters",
                        Json::obj(vec![
                            ("type", Json::str("object")),
                            (
                                "properties",
                                Json::obj(vec![(
                                    "command",
                                    Json::obj(vec![
                                        ("type", Json::str("string")),
                                        ("description", Json::str("The command to execute")),
                                    ]),
                                )]),
                            ),
                            ("required", Json::Array(vec![Json::str("command")])),
                        ]),
                    ),
                ]),
            ),
        ]),
    ])
}

/// Optional `Skill` tool schema advertised whenever `.claude/skills` are present.
pub fn skill_tool_definition() -> Json {
    Json::obj(vec![
        ("type", Json::str("function")),
        (
            "function",
            Json::obj(vec![
                ("name", Json::str("Skill")),
                (
                    "description",
                    Json::str("Invoke a skill by name to load its full instructions"),
                ),
                (
                    "parameters",
                    Json::obj(vec![
                        ("type", Json::str("object")),
                        (
                            "properties",
                            Json::obj(vec![
                                (
                                    "skill",
                                    Json::obj(vec![
                                        ("type", Json::str("string")),
                                        (
                                            "description",
                                            Json::str("The name of the skill to invoke"),
                                        ),
                                    ]),
                                ),
                                (
                                    "args",
                                    Json::obj(vec![
                                        ("type", Json::str("string")),
                                        (
                                            "description",
                                            Json::str("Optional arguments to pass to the skill"),
                                        ),
                                    ]),
                                ),
                            ]),
                        ),
                        ("required", Json::Array(vec![Json::str("skill")])),
                    ]),
                ),
            ]),
        ),
    ])
}

/// Execute a single tool call by name and JSON arguments string.
pub fn execute_tool(name: &str, args_json: &str) -> String {
    let args = match json::parse(args_json) {
        Ok(v) => v,
        Err(e) => return format!("Error parsing tool arguments: {e}"),
    };

    match name {
        "Read" => {
            let Some(path) = args.get("file_path").and_then(Json::as_str) else {
                return "Error: missing file_path".to_string();
            };
            match fs::read_to_string(path) {
                Ok(content) => content,
                Err(e) => format!("Error reading {path}: {e}"),
            }
        }
        "Write" => {
            let Some(path) = args.get("file_path").and_then(Json::as_str) else {
                return "Error: missing file_path".to_string();
            };
            let Some(content) = args.get("content").and_then(Json::as_str) else {
                return "Error: missing content".to_string();
            };
            if let Some(parent) = Path::new(path).parent() {
                if !parent.as_os_str().is_empty() {
                    let _ = fs::create_dir_all(parent);
                }
            }
            match fs::write(path, content) {
                Ok(()) => format!("Successfully wrote to {path}"),
                Err(e) => format!("Error writing {path}: {e}"),
            }
        }
        "Bash" => {
            let Some(cmd) = args.get("command").and_then(Json::as_str) else {
                return "Error: missing command".to_string();
            };
            match Command::new("sh").args(["-c", cmd]).output() {
                Ok(out) => {
                    let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                    let stderr = String::from_utf8_lossy(&out.stderr);
                    if !stderr.is_empty() {
                        if !combined.is_empty() && !combined.ends_with('\n') {
                            combined.push('\n');
                        }
                        combined.push_str(&stderr);
                    }
                    combined
                }
                Err(e) => format!("Error executing bash command: {e}"),
            }
        }
        other => format!("Error: unknown tool '{other}'"),
    }
}
