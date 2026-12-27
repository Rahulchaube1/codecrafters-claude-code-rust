use std::env;
use std::io::Write;
use std::process::{Command, Stdio};

use crate::json::{self, Json};
use crate::lsp::{self, LspManager};
use crate::skills::{self, Skill};
use crate::tools;

pub const DEFAULT_MODEL: &str = "anthropic/claude-haiku-4.5";
pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// Run the multi-turn LLM tool-calling agent loop (with Skills, forked subagents, and LSP).
pub fn run_agent(prompt: &str, api_key: &str, base_url: &str) -> Result<String, String> {
    let cwd = env::current_dir().unwrap_or_else(|_| ".".into());
    let discovered = skills::discover_skills(&cwd);
    let mut lsp_mgr = LspManager::from_environment(&cwd);

    let mut messages = Vec::new();
    if let Some(sys) = skills::build_skills_system_prompt(&discovered) {
        messages.push(Json::obj(vec![
            ("role", Json::str("system")),
            ("content", Json::str(sys)),
        ]));
    }

    if let Some(resolved) = skills::resolve_slash_prompt(prompt, &discovered) {
        if resolved.fork_context {
            return run_loop(
                vec![Json::obj(vec![
                    ("role", Json::str("user")),
                    ("content", Json::str(resolved.prompt_text)),
                ])],
                &[],
                &mut lsp_mgr,
                api_key,
                base_url,
            );
        }
        messages.push(Json::obj(vec![
            ("role", Json::str("user")),
            ("content", Json::str(resolved.prompt_text)),
        ]));
    } else {
        messages.push(Json::obj(vec![
            ("role", Json::str("user")),
            ("content", Json::str(prompt)),
        ]));
    }

    run_loop(messages, &discovered, &mut lsp_mgr, api_key, base_url)
}

fn run_loop(
    mut messages: Vec<Json>,
    skills: &[Skill],
    lsp_mgr: &mut LspManager,
    api_key: &str,
    base_url: &str,
) -> Result<String, String> {
    let endpoint = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let mut tool_list = match tools::tool_definitions() {
        Json::Array(arr) => arr,
        _ => Vec::new(),
    };
    if !skills.is_empty() {
        tool_list.push(tools::skill_tool_definition());
    }
    if lsp_mgr.is_enabled() {
        tool_list.push(lsp::lsp_tool_definition());
    }
    let tool_defs = Json::Array(tool_list);

    for _turn in 0..32 {
        // Before each model request, poll queued LSP diagnostics and append to the latest tool result.
        if let Some(diag_text) = lsp_mgr.poll_new_diagnostics() {
            if let Some(Json::Object(last_msg)) = messages.last_mut() {
                if last_msg.get("role").and_then(Json::as_str) == Some("tool") {
                    let existing = last_msg
                        .get("content")
                        .and_then(Json::as_str)
                        .unwrap_or("")
                        .to_string();
                    let combined = if existing.is_empty() {
                        diag_text
                    } else {
                        format!("{existing}\n\n{diag_text}")
                    };
                    last_msg.insert("content".to_string(), Json::str(combined));
                }
            }
        }

        let req_body = Json::obj(vec![
            ("model", Json::str(DEFAULT_MODEL)),
            ("messages", Json::Array(messages.clone())),
            ("tools", tool_defs.clone()),
        ])
        .encode();

        let resp_str = post_json(&endpoint, api_key, &req_body)?;
        let resp = json::parse(&resp_str)?;

        let choice = resp
            .get("choices")
            .and_then(Json::as_array)
            .and_then(|arr| arr.first())
            .ok_or_else(|| format!("missing choices in LLM response: {resp_str}"))?;

        let message = choice
            .get("message")
            .ok_or_else(|| format!("missing message in choice: {resp_str}"))?;

        let tool_calls = message
            .get("tool_calls")
            .and_then(Json::as_array)
            .filter(|tc| !tc.is_empty());

        if let Some(calls) = tool_calls {
            messages.push(message.clone());

            for call in calls {
                let call_id = call.get("id").and_then(Json::as_str).unwrap_or("");
                let func = call.get("function");
                let name = func
                    .and_then(|f| f.get("name"))
                    .and_then(Json::as_str)
                    .unwrap_or("");
                let args_str = func
                    .and_then(|f| f.get("arguments"))
                    .and_then(Json::as_str)
                    .unwrap_or("{}");

                let result = match name {
                    "Skill" => execute_skill_tool(args_str, skills, lsp_mgr, api_key, base_url),
                    "LSP" => lsp_mgr.execute_lsp_tool(args_str),
                    "Write" => {
                        let out = tools::execute_tool(name, args_str);
                        if lsp_mgr.is_enabled() {
                            if let Ok(parsed) = json::parse(args_str) {
                                if let (Some(fp), Some(content)) = (
                                    parsed.get("file_path").and_then(Json::as_str),
                                    parsed.get("content").and_then(Json::as_str),
                                ) {
                                    lsp_mgr.on_file_written(fp, content);
                                }
                            }
                        }
                        out
                    }
                    _ => tools::execute_tool(name, args_str),
                };

                messages.push(Json::obj(vec![
                    ("role", Json::str("tool")),
                    ("tool_call_id", Json::str(call_id)),
                    ("content", Json::str(result)),
                ]));
            }
            continue;
        }

        let content = message
            .get("content")
            .and_then(Json::as_str)
            .unwrap_or("")
            .to_string();
        return Ok(content);
    }

    Err("agent loop exceeded maximum turns".to_string())
}

fn execute_skill_tool(
    args_json: &str,
    skills: &[Skill],
    lsp_mgr: &mut LspManager,
    api_key: &str,
    base_url: &str,
) -> String {
    let Ok(args) = json::parse(args_json) else {
        return "Error parsing Skill tool arguments".to_string();
    };
    let Some(skill_name) = args.get("skill").and_then(Json::as_str) else {
        return "Error: missing skill name".to_string();
    };
    let skill_args = args.get("args").and_then(Json::as_str).unwrap_or("");
    let Some(skill) = skills.iter().find(|s| s.name == skill_name) else {
        return format!("Error: unknown skill '{skill_name}'");
    };

    let body = skill.render_body(skill_args);
    if skill.fork_context {
        match run_loop(
            vec![Json::obj(vec![
                ("role", Json::str("user")),
                ("content", Json::str(body)),
            ])],
            &[],
            lsp_mgr,
            api_key,
            base_url,
        ) {
            Ok(out) => out,
            Err(e) => format!("Subagent error: {e}"),
        }
    } else {
        body
    }
}

fn post_json(url: &str, api_key: &str, body: &str) -> Result<String, String> {
    let mut child = Command::new("curl")
        .args([
            "-sS",
            "-X",
            "POST",
            "-H",
            "Content-Type: application/json",
            "-H",
            &format!("Authorization: Bearer {api_key}"),
            "--data-binary",
            "@-",
            url,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("failed to spawn curl: {e}"))?;

    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(body.as_bytes())
        .map_err(|e| e.to_string())?;
    let out = child.wait_with_output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!(
            "HTTP request failed: {}",
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    String::from_utf8(out.stdout).map_err(|e| e.to_string())
}
