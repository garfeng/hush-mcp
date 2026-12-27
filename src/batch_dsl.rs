use crate::args::{CMD_CAT, CMD_CTX, CMD_FIND, CMD_GREP, CMD_HEAD, CMD_LS, CMD_MAP, CMD_TAIL, CMD_TREE};
use crate::error::ApiError;
use crate::types::ViewOptions;
use crate::view::parse_view_spec;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BatchStep {
    pub op: String,
    pub path: String,
    pub paths: Vec<String>,
    pub pattern: String,
    pub query: String,
    pub glob: String,
    pub kind: String,
    pub depth: usize,
    pub limit: usize,
    pub ignore_case: bool,
    pub fixed: bool,
    pub files_only: bool,
    pub count_only: bool,
    pub dirs_only: bool,
    pub show_hidden: bool,
    pub no_map: bool,
    pub line_numbers: bool,
    pub context: Option<usize>,
    pub before_context: usize,
    pub after_context: usize,
    pub explicit_context: bool,
    pub start: Option<usize>,
    pub end: Option<usize>,
    pub names: Vec<String>,
    pub args: Vec<String>,
    pub cmd: Option<serde_json::Value>,
    pub command: Option<serde_json::Value>,
    pub shell: String,
    pub cwd: String,
    pub env: HashMap<String, String>,
    pub timeout_sec: Option<i64>,
    pub full: bool,
    pub max_chars: usize,
    pub view: String,
    #[serde(skip)]
    pub view_opts: Option<ViewOptions>,
}

/// Parse batch input: JSON array / `{"steps":[...]}` object OR line-based `@directive` DSL.
pub fn parse_batch_input(input: &str) -> Result<Vec<BatchStep>, ApiError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err(ApiError::usage("batch input is empty"));
    }
    if trimmed.starts_with('[') && !trimmed.starts_with("[ ") {
        return serde_json::from_str(trimmed)
            .map_err(|e| ApiError::usage(format!("invalid batch JSON array: {}", e)));
    }
    if trimmed.starts_with('{') && trimmed.contains("\"steps\"") {
        #[derive(Deserialize)]
        struct Wrapper { steps: Vec<BatchStep> }
        let w: Wrapper = serde_json::from_str(trimmed)
            .map_err(|e| ApiError::usage(format!("invalid batch JSON object: {}", e)))?;
        return Ok(w.steps);
    }

    let mut steps = Vec::new();
    for raw_line in trimmed.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with("//") { continue; }
        steps.push(parse_dsl_line(line)?);
    }
    if steps.is_empty() {
        return Err(ApiError::usage("batch input contains no executable steps"));
    }
    Ok(steps)
}

/// Check whether a line has shell metacharacters outside single/double quotes.
fn has_unquoted_shell_meta(s: &str) -> bool {
    let mut quote: Option<char> = None;
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if q == '"' && ch == '\\' && matches!(chars.peek(), Some('"')) {
                chars.next();
                continue;
            }
            if ch == q { quote = None; }
            continue;
        }
        match ch {
            '\'' | '"' => quote = Some(ch),
            '|' | '&' | ';' | '>' | '<' | '$' | '`' => return true,
            _ => {}
        }
    }
    false
}

/// If a bare line is a simple `hush <builtin> ...` (no shell metacharacters or global flags),
/// normalize it into `@<builtin> ...` so it runs on the in-process fast-path instead of spawning a shell.
fn try_rewrite_hush_builtin(trimmed: &str) -> Option<String> {
    if has_unquoted_shell_meta(trimmed) { return None; }
    let (first, rest) = trimmed.find(char::is_whitespace).map(|i| (&trimmed[..i], trimmed[i..].trim_start()))?;
    if !first.eq_ignore_ascii_case("hush") && !first.eq_ignore_ascii_case("hush.exe") { return None; }
    let (sub, tail) = rest.find(char::is_whitespace).map(|i| (&rest[..i], rest[i..].trim())).unwrap_or((rest, ""));
    let sub_l = sub.to_ascii_lowercase();
    if matches!(sub_l.as_str(), "ctx" | "map" | "tree" | "ls" | "find" | "grep" | "cat" | "head" | "tail" | "stat" | "which" | "sysinfo" | "history") {
        return Some(if tail.is_empty() { format!("@{}", sub_l) } else { format!("@{} {}", sub_l, tail) });
    }
    None
}

/// Unified DSL parser delegating built-in `@ops` directly to `args::CMD_*` schemas (zero flag drift!).
pub fn parse_dsl_line(line: &str) -> Result<BatchStep, ApiError> {
    let trimmed = line.trim();
    if !trimmed.starts_with('@') {
        if let Some(rewritten) = try_rewrite_hush_builtin(trimmed) {
            return parse_dsl_line(&rewritten);
        }
        return Ok(BatchStep { op: "run".into(), cmd: Some(serde_json::Value::String(trimmed.into())), ..Default::default() });
    }
    let rest = &trimmed[1..];
    let (directive, tail) = rest.find(char::is_whitespace).map(|i| (&rest[..i], rest[i..].trim())).unwrap_or((rest, ""));
    let op = directive.to_ascii_lowercase();
    let tokens = split_dsl_words(tail);

    let mut s = BatchStep { op: op.clone(), ..Default::default() };
    match op.as_str() {
        "ctx" => {
            let p = CMD_CTX.parse(&tokens)?;
            s.depth = p.num_or("-d", 0)?;
            s.limit = p.num_or("-n", 0)?;
            s.no_map = p.has("--no-map");
            if let Some(path) = p.pos().first() { s.path = path.clone(); }
        }
        "map" => {
            let p = CMD_MAP.parse(&tokens)?;
            s.limit = p.num_or("--max-files", 0)?;
            s.depth = p.num_or("--max-symbols", 0)?;
            if let Some(path) = p.pos().first() { s.path = path.clone(); }
        }
        "tree" | "ls" => {
            let p = if op == "tree" { CMD_TREE.parse(&tokens)? } else { CMD_LS.parse(&tokens)? };
            s.depth = p.num_or("-d", 0)?;
            s.limit = p.num_or("-n", 0)?;
            s.show_hidden = p.has("-a");
            s.dirs_only = p.has("-D");
            if let Some(path) = p.pos().first() { s.path = path.clone(); }
        }
        "find" => {
            let p = CMD_FIND.parse(&tokens)?;
            s.pattern = p.str_or("--name", "").to_string();
            s.query = p.str_or("-q", "").to_string();
            s.kind = match p.str_or("-t", "") { "f" | "file" => "file", "d" | "dir" | "directory" => "dir", o => o }.to_string();
            s.depth = p.num_or("-d", 0)?;
            s.limit = p.num_or("-n", 0)?;
            let pos = p.pos();
            if pos.len() == 1 {
                if s.pattern.is_empty() && s.query.is_empty() { s.pattern = pos[0].clone(); } else { s.path = pos[0].clone(); }
            } else if pos.len() >= 2 {
                if s.pattern.is_empty() && s.query.is_empty() { s.pattern = pos[0].clone(); s.path = pos[1].clone(); }
                else { s.path = pos[0].clone(); }
            }
        }
        "grep" => {
            let p = CMD_GREP.parse(&tokens)?;
            s.ignore_case = p.has("-i");
            s.fixed = p.has("-F");
            s.files_only = p.has("-l");
            s.count_only = p.has("-c");
            s.glob = p.str_or("-g", "").to_string();
            s.kind = p.str_or("--symbol-kind", "").to_string();
            let explicit_c = p.num_opt("-C")?;
            let explicit_a = p.num_opt("-A")?;
            let explicit_b = p.num_opt("-B")?;
            s.context = explicit_c;
            s.after_context = explicit_a.unwrap_or(0);
            s.before_context = explicit_b.unwrap_or(0);
            s.explicit_context = explicit_c.is_some() || explicit_a.is_some() || explicit_b.is_some();
            s.limit = p.num_or("-m", 0)?;
            s.depth = p.num_or("-d", 0)?;
            let pos = p.pos();
            if pos.is_empty() { return Err(ApiError::usage("@grep requires a pattern")); }
            s.pattern = pos[0].clone();
            if pos.len() >= 2 {
                s.path = pos[1].clone();
                s.paths = pos[1..].to_vec();
            }
        }
        "cat" => {
            let p = CMD_CAT.parse(&tokens)?;
            s.start = p.num_opt("-s")?;
            s.end = p.num_opt("-e")?;
            s.line_numbers = p.last_toggle("-n", "--plain", false);
            if p.pos().is_empty() { return Err(ApiError::usage("@cat requires at least one file path")); }
            s.path = p.pos()[0].clone();
            s.args = p.pos().to_vec();
        }
        "head" | "tail" => {
            let mut norm = Vec::with_capacity(tokens.len());
            let mut after_sep = false;
            for t in &tokens {
                if t == "--" { after_sep = true; norm.push(t.clone()); }
                else if !after_sep && t.len() >= 2 && t.starts_with('-') && t[1..].bytes().all(|b| b.is_ascii_digit()) {
                    norm.push("-n".into());
                    norm.push(t[1..].into());
                } else { norm.push(t.clone()); }
            }
            let p = if op == "head" { CMD_HEAD.parse(&norm)? } else { CMD_TAIL.parse(&norm)? };
            s.limit = p.num_or("-n", 20)?;
            s.line_numbers = p.has("--line-numbers");
            if p.pos().is_empty() { return Err(ApiError::usage(format!("@{} requires at least one file path", op))); }
            s.path = p.pos()[0].clone();
            s.args = p.pos().to_vec();
        }
        "stat" => {
            s.path = tokens.first().ok_or_else(|| ApiError::usage("@stat requires a path"))?.clone();
        }
        "which" => { s.names = tokens; }
        "sysinfo" => {}
        "history" => { s.args = tokens; }
        "run" | "exec" => {
            s.op = "run".into();
            let mut rem = tail;
            loop {
                let r = rem.trim_start();
                if let Some(after) = r.strip_prefix("--full").filter(|a| a.is_empty() || a.starts_with(char::is_whitespace)) {
                    s.full = true; rem = after; continue;
                }
                if let Some(after) = r.strip_prefix("--cwd").filter(|a| a.starts_with(char::is_whitespace)) {
                    let (val, next) = take_first_word(after.trim_start());
                    if val.is_empty() { return Err(ApiError::usage("@run --cwd requires a directory")); }
                    s.cwd = val; rem = next; continue;
                }
                if let Some(after) = r.strip_prefix("--view").filter(|a| a.starts_with(char::is_whitespace)) {
                    let (spec, next) = take_first_word(after.trim_start());
                    if spec.is_empty() { return Err(ApiError::usage("@run --view requires a spec")); }
                    s.view_opts = Some(parse_view_spec(&spec)?);
                    s.view = spec; rem = next; continue;
                }
                rem = r; break;
            }
            if rem.is_empty() { return Err(ApiError::usage("@run requires a command")); }
            s.cmd = Some(serde_json::Value::String(rem.to_string()));
        }
        other => return Err(ApiError::usage(format!("unsupported batch directive '@{}'", other))),
    }
    Ok(s)
}

fn take_first_word(s: &str) -> (String, &str) {
    let mut chars = s.char_indices();
    let Some((_, first)) = chars.next() else { return (String::new(), "") };
    if first == '"' || first == '\'' {
        let mut out = String::new();
        for (i, ch) in chars {
            if ch == first { return (out, &s[i + ch.len_utf8()..]); }
            out.push(ch);
        }
        return (out, "");
    }
    match s.find(char::is_whitespace) {
        Some(i) => (s[..i].to_string(), &s[i..]),
        None => (s.to_string(), ""),
    }
}

pub fn split_dsl_words(input: &str) -> Vec<String> {
    let (mut out, mut cur, mut quote, mut has_token) = (Vec::new(), String::new(), None::<char>, false);
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if let Some(q) = quote {
            if ch == '\\' && q == '"' {
                if let Some(&next) = chars.peek() {
                    if next == '"' || next == '\\' { cur.push(chars.next().unwrap()); continue; }
                }
            }
            if ch == q { quote = None; } else { cur.push(ch); }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
            has_token = true;
        } else if ch.is_whitespace() {
            if has_token { out.push(std::mem::take(&mut cur)); has_token = false; }
        } else {
            cur.push(ch);
            has_token = true;
        }
    }
    if has_token { out.push(cur); }
    out
}
