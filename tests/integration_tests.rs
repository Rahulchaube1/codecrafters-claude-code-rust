use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::process::Command;
use std::thread;

use codecrafters_claude_code::json::{self, Json};

fn read_http_post_body(reader: &mut BufReader<std::net::TcpStream>) -> String {
    let mut content_len = 0usize;
    loop {
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().unwrap_or(0);
            }
        }
    }
    let mut body = vec![0u8; content_len];
    reader.read_exact(&mut body).unwrap();
    String::from_utf8(body).unwrap()
}

fn send_json_response(stream: &mut std::net::TcpStream, body: &str) {
    let resp = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    );
    stream.write_all(resp.as_bytes()).unwrap();
    stream.flush().unwrap();
}

#[test]
fn agent_loop_executes_read_write_bash_and_returns_final_answer() {
    let dir = std::env::temp_dir().join(format!("cc_claude_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let in_file = dir.join("input.txt");
    let out_file = dir.join("output.txt");
    fs::write(&in_file, "secret-42").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    let in_path_str = in_file.to_string_lossy().into_owned();
    let out_path_str = out_file.to_string_lossy().into_owned();

    let srv = thread::spawn(move || {
        // Turn 1: return Read tool_call
        let (mut s1, _) = listener.accept().unwrap();
        let body1 = read_http_post_body(&mut BufReader::new(s1.try_clone().unwrap()));
        let j1 = json::parse(&body1).unwrap();
        assert_eq!(j1.get("tools").unwrap().as_array().unwrap().len(), 3);
        let read_args = Json::obj(vec![("file_path", Json::str(&in_path_str))]).encode();
        let r1 = Json::obj(vec![(
            "choices",
            Json::Array(vec![Json::obj(vec![(
                "message",
                Json::obj(vec![
                    ("role", Json::str("assistant")),
                    ("content", Json::Null),
                    (
                        "tool_calls",
                        Json::Array(vec![Json::obj(vec![
                            ("id", Json::str("call_1")),
                            ("type", Json::str("function")),
                            (
                                "function",
                                Json::obj(vec![
                                    ("name", Json::str("Read")),
                                    ("arguments", Json::str(read_args)),
                                ]),
                            ),
                        ])]),
                    ),
                ]),
            )])]),
        )])
        .encode();
        send_json_response(&mut s1, &r1);

        // Turn 2: verify Read result in messages, return Write + Bash tool_calls
        let (mut s2, _) = listener.accept().unwrap();
        let body2 = read_http_post_body(&mut BufReader::new(s2.try_clone().unwrap()));
        assert!(body2.contains("secret-42"));
        let write_args = Json::obj(vec![
            ("file_path", Json::str(&out_path_str)),
            ("content", Json::str("written-42")),
        ])
        .encode();
        let bash_args = Json::obj(vec![("command", Json::str("echo bash-ok"))]).encode();
        let r2 = Json::obj(vec![(
            "choices",
            Json::Array(vec![Json::obj(vec![(
                "message",
                Json::obj(vec![
                    ("role", Json::str("assistant")),
                    ("content", Json::Null),
                    (
                        "tool_calls",
                        Json::Array(vec![
                            Json::obj(vec![
                                ("id", Json::str("call_2")),
                                ("type", Json::str("function")),
                                (
                                    "function",
                                    Json::obj(vec![
                                        ("name", Json::str("Write")),
                                        ("arguments", Json::str(write_args)),
                                    ]),
                                ),
                            ]),
                            Json::obj(vec![
                                ("id", Json::str("call_3")),
                                ("type", Json::str("function")),
                                (
                                    "function",
                                    Json::obj(vec![
                                        ("name", Json::str("Bash")),
                                        ("arguments", Json::str(bash_args)),
                                    ]),
                                ),
                            ]),
                        ]),
                    ),
                ]),
            )])]),
        )])
        .encode();
        send_json_response(&mut s2, &r2);

        // Turn 3: verify Bash output, return final answer
        let (mut s3, _) = listener.accept().unwrap();
        let body3 = read_http_post_body(&mut BufReader::new(s3.try_clone().unwrap()));
        assert!(body3.contains("bash-ok"));
        let r3 = Json::obj(vec![(
            "choices",
            Json::Array(vec![Json::obj(vec![(
                "message",
                Json::obj(vec![
                    ("role", Json::str("assistant")),
                    ("content", Json::str("All done: secret-42")),
                ]),
            )])]),
        )])
        .encode();
        send_json_response(&mut s3, &r3);
    });

    let bin = env!("CARGO_BIN_EXE_codecrafters-claude-code");
    let out = Command::new(bin)
        .args(["-p", "Read input and write output"])
        .env("OPENROUTER_API_KEY", "test-key")
        .env("OPENROUTER_BASE_URL", format!("http://{addr}"))
        .output()
        .unwrap();
    srv.join().unwrap();

    assert!(
        out.status.success(),
        "agent failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "All done: secret-42");
    assert_eq!(fs::read_to_string(&out_file).unwrap(), "written-42");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn skills_discovery_invocation_args_and_stacking() {
    use codecrafters_claude_code::skills;

    let dir = std::env::temp_dir().join(format!("cc_skills_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let s1 = dir.join(".claude/skills/kestrel");
    let s2 = dir.join(".claude/skills/jasper");
    fs::create_dir_all(&s1).unwrap();
    fs::create_dir_all(&s2).unwrap();

    fs::write(
        s1.join("SKILL.md"),
        "---\nname: kestrel\ndescription: First skill.\n---\nRespond with $1 $0 and $ARGUMENTS\n",
    )
    .unwrap();
    fs::write(
        s2.join("SKILL.md"),
        "---\nname: jasper\ndescription: Second skill.\ncontext: fork\n---\nSecret word: kumquat\n",
    )
    .unwrap();

    let found = skills::discover_skills(&dir);
    assert_eq!(found.len(), 2);

    let sys = skills::build_skills_system_prompt(&found).unwrap();
    assert!(sys.contains("- kestrel: First skill."));
    assert!(sys.contains("- jasper: Second skill."));
    assert!(!sys.contains("kumquat"));

    let single = skills::resolve_slash_prompt("/kestrel alpha beta", &found).unwrap();
    assert!(!single.fork_context);
    assert!(single.prompt_text.contains("Respond with beta alpha and alpha beta"));
    assert!(!single.prompt_text.contains("kumquat"));

    let forked = skills::resolve_slash_prompt("/jasper", &found).unwrap();
    assert!(forked.fork_context);
    assert!(forked.prompt_text.contains("kumquat"));

    let stacked = skills::resolve_slash_prompt("/kestrel /jasper arg0 arg1", &found).unwrap();
    assert!(stacked.prompt_text.contains("Respond with arg1 arg0 and arg0 arg1"));
    assert!(stacked.prompt_text.contains("kumquat"));

    let _ = fs::remove_dir_all(&dir);
}
