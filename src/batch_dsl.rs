use crate::error::ApiError;
use crate::types::ViewOptions;
use crate::view::parse_view_spec;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct BatchStep {
    pub op: String,
    #[serde(default)]
    pub path: String,
    #[serde(default)]
    pub pattern: String,
    #[serde(default)]
    pub query: String,
    #[serde(default)]
    pub glob: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub depth: usize,
    #[serde(default)]
    pub limit: usize,
    #[serde(default)]
    pub ignore_case: bool,
    #[serde(default)]
    pub fixed: bool,
    #[serde(default)]
    pub files_only: bool,
    #[serde(default)]
    pub dirs_only: bool,
    #[serde(default)]
    pub context: Option<usize>,
    #[serde(default)]
    pub before_context: usize,
    #[serde(default)]
    pub after_context: usize,
    #[serde(default)]
    pub start: Option<usize>,
    #[serde(default)]
    pub end: Option<usize>,
    #[serde(default)]
    pub names: Vec<String>,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub cmd: Option<serde_json::Value>,
    #[serde(default)]
    pub command: Option<serde_json::Value>,
    #[serde(default)]
    pub shell: String,
    #[serde(default)]
    pub cwd: String,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub timeout_sec: i64,
    #[serde(default)]
    pub full: bool,
    #[serde(default)]
    pub raw: bool,
    #[serde(default)]
    pub max_chars: usize,
    #[serde(default)]
    pub view: String,
    #[serde(skip)]
    pub view_opts: Option<ViewOptions>,
}

/// Parse batch input: either a JSON array/object `{ "steps": [...] }` or line-based `@directive` DSL.
pub fn parse_batch_input(input: &str) -> Result<Vec<BatchStep>, ApiError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ApiError::usage("batch input is empty"));
    }
    if trimmed.starts_with('[') {
        let steps: Vec<BatchStep> = serde_json::from_str(trimmed)
            .map_err(|e| ApiError::usage(format!("invalid batch JSON array: {}", e)))?;
        return Ok(steps);
    }
    if trimmed.starts_with('{') {
        #[derive(Deserialize)]
        struct Wrapper {
            steps: Vec<BatchStep>,
        }
        let w: Wrapper = serde_json::from_str(trimmed)
            .map_err(|e| ApiError::usage(format!("invalid batch JSON object: {}", e)))?;
        return Ok(w.steps);
    }

    let mut steps = Vec::new();
    for raw_line in trimmed.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") {
            continue;
        }
        steps.push(parse_dsl_line(line)?);
    }
    if steps.is_empty() {
        return Err(ApiError::usage("batch input contains no executable steps"));
    }
    Ok(steps)
}

pub fn parse_dsl_line(line: &str) -> Result<BatchStep, ApiError> {
    let trimmed = line.trim();
    if !trimmed.starts_with('@') {
        // Bare line treated as @run
        return Ok(BatchStep {
            op: "run".to_string(),
            cmd: Some(serde_json::Value::String(trimmed.to_string())),
            ..Default::default()
        });
    }
    let rest = &trimmed[1..];
    let (directive, tail) = match rest.find(char::is_whitespace) {
        Some(idx) => (&rest[..idx], rest[idx..].trim()),
        None => (rest, ""),
    };
    let op = directive.to_ascii_lowercase();
    let tokens = split_dsl_words(tail);

    match op.as_str() {
        "ctx" => {
            let mut s = BatchStep {
                op: "ctx".to_string(),
                ..Default::default()
            };
            let mut i = 0;
            while i < tokens.len() {
                match tokens[i].as_str() {
                    "-d" | "--depth" if i + 1 < tokens.len() => {
                        s.depth = tokens[i + 1].parse().unwrap_or(2);
                        i += 2;
                    }
                    "-n" | "--max-entries" if i + 1 < tokens.len() => {
                        s.limit = tokens[i + 1].parse().unwrap_or(120);
                        i += 2;
                    }
                    p => {
                        if s.path.is_empty() {
                            s.path = p.to_string();
                        }
                        i += 1;
                    }
                }
            }
            Ok(s)
        }
        "map" => {
            let mut s = BatchStep {
                op: "map".to_string(),
                ..Default::default()
            };
            if let Some(p) = tokens.first() {
                s.path = p.clone();
            }
            Ok(s)
        }
        "tree" | "ls" => {
            let mut s = BatchStep {
                op,
                ..Default::default()
            };
            let mut i = 0;
            while i < tokens.len() {
                match tokens[i].as_str() {
                    "-d" | "--depth" | "-L" if i + 1 < tokens.len() => {
                        s.depth = tokens[i + 1].parse().unwrap_or(2);
                        i += 2;
                    }
                    "-n" | "--limit" if i + 1 < tokens.len() => {
                        s.limit = tokens[i + 1].parse().unwrap_or(200);
                        i += 2;
                    }
                    "--dirs-only" | "-D" => {
                        s.dirs_only = true;
                        i += 1;
                    }
                    p => {
                        if s.path.is_empty() {
                            s.path = p.to_string();
                        }
                        i += 1;
                    }
                }
            }
            Ok(s)
        }
        "find" => {
            let mut s = BatchStep {
                op: "find".to_string(),
                ..Default::default()
            };
            let mut i = 0;
            let mut pos = Vec::new();
            while i < tokens.len() {
                match tokens[i].as_str() {
                    "--fuzzy" if i + 1 < tokens.len() => {
                        s.query = tokens[i + 1].clone();
                        i += 2;
                    }
                    "--type" | "-t" if i + 1 < tokens.len() => {
                        s.kind = tokens[i + 1].clone();
                        i += 2;
                    }
                    "-d" | "--depth" if i + 1 < tokens.len() => {
                        s.depth = tokens[i + 1].parse().unwrap_or(0);
                        i += 2;
                    }
                    "-n" | "--limit" if i + 1 < tokens.len() => {
                        s.limit = tokens[i + 1].parse().unwrap_or(200);
                        i += 2;
                    }
                    p => {
                        pos.push(p.to_string());
                        i += 1;
                    }
                }
            }
            if pos.len() == 1 {
                if s.query.is_empty() {
                    s.pattern = pos[0].clone();
                } else {
                    s.path = pos[0].clone();
                }
            } else if pos.len() >= 2 {
                s.pattern = pos[0].clone();
                s.path = pos[1].clone();
            }
            Ok(s)
        }
        "grep" => {
            let mut s = BatchStep {
                op: "grep".to_string(),
                ..Default::default()
            };
            let mut i = 0;
            let mut pos = Vec::new();
            while i < tokens.len() {
                match tokens[i].as_str() {
                    "-i" | "--ignore-case" => {
                        s.ignore_case = true;
                        i += 1;
                    }
                    "-F" | "--fixed-strings" => {
                        s.fixed = true;
                        i += 1;
                    }
                    "-l" | "--files-with-matches" => {
                        s.files_only = true;
                        i += 1;
                    }
                    "-n" | "--line-number" => {
                        // Line numbers are always included in grep output.
                        i += 1;
                    }
                    "-g" | "--glob" if i + 1 < tokens.len() => {
                        s.glob = tokens[i + 1].clone();
                        i += 2;
                    }
                    "-C" | "--context" if i + 1 < tokens.len() => {
                        s.context = Some(tokens[i + 1].parse().unwrap_or(1));
                        i += 2;
                    }
                    "-A" | "--after-context" if i + 1 < tokens.len() => {
                        s.after_context = tokens[i + 1].parse().unwrap_or(0);
                        i += 2;
                    }
                    "-B" | "--before-context" if i + 1 < tokens.len() => {
                        s.before_context = tokens[i + 1].parse().unwrap_or(0);
                        i += 2;
                    }
                    "-m" | "--limit" if i + 1 < tokens.len() => {
                        s.limit = tokens[i + 1].parse().unwrap_or(200);
                        i += 2;
                    }
                    p => {
                        pos.push(p.to_string());
                        i += 1;
                    }
                }
            }
            if pos.is_empty() {
                return Err(ApiError::usage("@grep requires a pattern"));
            }
            s.pattern = pos[0].clone();
            if pos.len() >= 2 {
                s.path = pos[1].clone();
            }
            Ok(s)
        }
        "cat" => {
            if tokens.is_empty() {
                return Err(ApiError::usage("@cat requires at least one file path"));
            }
            Ok(BatchStep {
                op: "cat".to_string(),
                path: tokens[0].clone(),
                args: tokens,
                ..Default::default()
            })
        }
        "stat" => {
            if tokens.is_empty() {
                return Err(ApiError::usage("@stat requires a path"));
            }
            Ok(BatchStep {
                op: "stat".to_string(),
                path: tokens[0].clone(),
                ..Default::default()
            })
        }
        "which" => Ok(BatchStep {
            op: "which".to_string(),
            names: tokens,
            ..Default::default()
        }),
        "sysinfo" => Ok(BatchStep {
            op: "sysinfo".to_string(),
            ..Default::default()
        }),
        "history" => Ok(BatchStep {
            op: "history".to_string(),
            args: tokens,
            ..Default::default()
        }),
        "build" | "test" => Ok(BatchStep {
            op,
            args: tokens,
            ..Default::default()
        }),
        "run" | "exec" => {
            if tail.is_empty() {
                return Err(ApiError::usage("@run requires a command"));
            }
            let mut s = BatchStep {
                op: "run".to_string(),
                ..Default::default()
            };
            // Support leading `--view <spec>`, `--full`, `--raw`, `--cwd <dir>` before command
            let mut rem = tail;
            loop {
                let r = rem.trim_start();
                if let Some(after) = r.strip_prefix("--full") {
                    if after.is_empty() || after.starts_with(char::is_whitespace) {
                        s.full = true;
                        rem = after;
                        continue;
                    }
                }
                if let Some(after) = r.strip_prefix("--raw") {
                    if after.is_empty() || after.starts_with(char::is_whitespace) {
                        s.raw = true;
                        rem = after;
                        continue;
                    }
                }
                if let Some(after) = r.strip_prefix("--view ") {
                    let after = after.trim_start();
                    if let Some(sp) = after.find(char::is_whitespace) {
                        let spec = &after[..sp];
                        s.view = spec.to_string();
                        s.view_opts = parse_view_spec(spec).ok();
                        rem = &after[sp..];
                        continue;
                    }
                }
                rem = r;
                break;
            }
            s.cmd = Some(serde_json::Value::String(rem.to_string()));
            Ok(s)
        }
        other => Err(ApiError::usage(format!(
            "unsupported batch directive '@{}'",
            other
        ))),
    }
}

pub fn split_dsl_words(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;

    for ch in input.chars() {
        if escaped {
            match ch {
                'n' => cur.push('\n'),
                'r' => cur.push('\r'),
                't' => cur.push('\t'),
                _ => cur.push(ch),
            }
            escaped = false;
            continue;
        }
        if ch == '\\' && quote == Some('"') {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            } else {
                cur.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if !cur.is_empty() {
                out.push(cur.clone());
                cur.clear();
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}
