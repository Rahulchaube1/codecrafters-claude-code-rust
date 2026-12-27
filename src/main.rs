use std::env;
use std::process;

use codecrafters_claude_code::agent::{self, DEFAULT_BASE_URL};

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut prompt: Option<String> = None;

    let mut i = 1;
    while i < args.len() {
        if args[i] == "-p" {
            prompt = args.get(i + 1).cloned();
            i += 2;
        } else {
            i += 1;
        }
    }

    let Some(prompt) = prompt else {
        eprintln!("usage: codecrafters-claude-code -p <prompt>");
        process::exit(1);
    };

    let api_key = env::var("OPENROUTER_API_KEY").unwrap_or_default();
    let base_url =
        env::var("OPENROUTER_BASE_URL").unwrap_or_else(|_| DEFAULT_BASE_URL.to_string());

    match agent::run_agent(&prompt, &api_key, &base_url) {
        Ok(answer) => print!("{answer}"),
        Err(e) => {
            eprintln!("error: {e}");
            process::exit(1);
        }
    }
}
