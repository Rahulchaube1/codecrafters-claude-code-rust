use std::io::Write;
use std::process::{Command, Stdio};

use crate::json::{self, Json};
use crate::tools;

pub const DEFAULT_MODEL: &str = "anthropic/claude-haiku-4.5";
pub const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// Run the multi-turn LLM tool-calling agent loop and return the final assistant text response.
pub fn run_agent(prompt: &str, api_key: &str, base_url: &str) -> Result<String, String> {
    let endpoint = format!("{}/chat/completions", base_url.trim_end_matches('/'));
    let tool_defs = tools::tool_definitions();

    let mut messages = vec![Json::obj(vec![
        ("role", Json::str("user")),
        ("content", Json::str(prompt)),
    ])];

    for _turn in 0..32 {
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
            // Append assistant message with tool_calls to conversation history.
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

                let result = tools::execute_tool(name, args_str);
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
