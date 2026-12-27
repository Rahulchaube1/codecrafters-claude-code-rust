use std::fs;
use std::path::{Path, PathBuf};

/// Parsed `.claude/skills/<name>/SKILL.md` definition.
#[derive(Debug, Clone)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub body: String,
    pub dir: PathBuf,
    pub fork_context: bool,
}

impl Skill {
    /// Render the skill body with `${CLAUDE_SKILL_DIR}`, `$ARGUMENTS`, and `$1..$9` substituted.
    pub fn render_body(&self, args_str: &str) -> String {
        let dir_str = self.dir.to_string_lossy();
        let mut rendered = self.body.replace("${CLAUDE_SKILL_DIR}", &dir_str);

        let positional: Vec<&str> = args_str.split_whitespace().collect();
        let has_placeholder = rendered.contains("$ARGUMENTS")
            || (1..=9).any(|i| rendered.contains(&format!("${i}")));

        for (idx, val) in positional.iter().enumerate() {
            rendered = rendered.replace(&format!("$ARGUMENTS[{idx}]"), val);
        }
        rendered = rendered.replace("$ARGUMENTS", args_str);
        for (idx, val) in positional.iter().enumerate().take(9) {
            rendered = rendered.replace(&format!("${}", idx + 1), val);
        }

        if !args_str.is_empty() && !has_placeholder {
            rendered.push_str("\n\nARGUMENTS: ");
            rendered.push_str(args_str);
        }

        format!("Base directory for this skill: {dir_str}\n\n{rendered}")
    }
}

/// Discover all skills under `.claude/skills/*/SKILL.md` relative to `cwd`.
pub fn discover_skills(cwd: &Path) -> Vec<Skill> {
    let skills_root = cwd.join(".claude/skills");
    let Ok(entries) = fs::read_dir(&skills_root) else {
        return Vec::new();
    };

    let mut skills = Vec::new();
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() {
            continue;
        }
        let skill_md = dir.join("SKILL.md");
        if let Ok(raw) = fs::read_to_string(&skill_md) {
            let folder_name = dir
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            if let Some(skill) = parse_skill_md(&raw, &folder_name, dir) {
                skills.push(skill);
            }
        }
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    skills
}

fn parse_skill_md(raw: &str, folder_name: &str, dir: PathBuf) -> Option<Skill> {
    let normalized = raw.replace("\r\n", "\n");
    let trimmed = normalized.trim_start();
    let rest = trimmed.strip_prefix("---\n")?;
    let end_idx = rest.find("\n---")?;
    let frontmatter = &rest[..end_idx];
    let after_fence = &rest[end_idx + 4..];
    let body = after_fence
        .strip_prefix('\n')
        .unwrap_or(after_fence)
        .trim()
        .to_string();

    let mut name = folder_name.to_string();
    let mut description = String::new();
    let mut fork_context = false;

    for line in frontmatter.lines() {
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = v.trim().trim_matches('"').trim_matches('\'');
            match key {
                "name" if !val.is_empty() => name = val.to_string(),
                "description" => description = val.to_string(),
                "context" if val.eq_ignore_ascii_case("fork") => fork_context = true,
                _ => {}
            }
        }
    }

    Some(Skill {
        name,
        description,
        body,
        dir,
        fork_context,
    })
}

/// Build the level-1 system prompt advertising available skill names & descriptions.
pub fn build_skills_system_prompt(skills: &[Skill]) -> Option<String> {
    if skills.is_empty() {
        return None;
    }
    let mut out = String::from(
        "You have access to the following skills. When a user's request matches a skill, invoke the Skill tool with the skill's name to load its full instructions before responding:\n\n",
    );
    for s in skills {
        out.push_str(&format!("- {}: {}\n", s.name, s.description));
    }
    Some(out)
}

/// Resolved slash-command invocation(s) from a user prompt.
pub struct SlashResolution {
    pub prompt_text: String,
    pub fork_context: bool,
}

/// If `prompt` invokes one or more `/skill` commands, resolve them to their rendered bodies.
pub fn resolve_slash_prompt(prompt: &str, skills: &[Skill]) -> Option<SlashResolution> {
    let trimmed = prompt.trim();
    if !trimmed.starts_with('/') {
        return None;
    }

    let tokens: Vec<&str> = trimmed.split_whitespace().collect();
    if tokens.is_empty() {
        return None;
    }

    // Collect all leading `/skill` tokens that match a discovered skill.
    let mut invoked: Vec<&Skill> = Vec::new();
    let mut idx = 0;
    while idx < tokens.len() {
        if let Some(name) = tokens[idx].strip_prefix('/') {
            if let Some(skill) = skills.iter().find(|s| s.name == name) {
                invoked.push(skill);
                idx += 1;
                continue;
            }
        }
        break;
    }

    if invoked.is_empty() {
        return None;
    }

    let args_str = if idx < tokens.len() {
        tokens[idx..].join(" ")
    } else {
        String::new()
    };

    let fork_context = invoked.len() == 1 && invoked[0].fork_context;
    let rendered_parts: Vec<String> = invoked
        .iter()
        .map(|s| s.render_body(&args_str))
        .collect();

    Some(SlashResolution {
        prompt_text: rendered_parts.join("\n\n---\n\n"),
        fork_context,
    })
}
