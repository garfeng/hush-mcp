use crate::error::ApiError;
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

/// Strip Windows verbatim prefix `\\?\` from canonicalized paths.
pub fn strip_verbatim_prefix(p: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        let s = p.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{}", rest));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            return PathBuf::from(rest);
        }
    }
    p
}

/// Lexically normalize a path (resolving `.` and `..` without hitting the filesystem).
pub fn clean_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Prefix(p) => out.push(p.as_os_str()),
            Component::RootDir => out.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    out.push("..");
                }
            }
            Component::Normal(c) => out.push(c),
        }
    }
    if out.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        out
    }
}

/// Resolve symlinks along the path even if the final file or leaf directories do not exist yet.
pub fn resolve_real_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        clean_path(path)
    } else if let Ok(cur) = std::env::current_dir() {
        clean_path(&cur.join(path))
    } else {
        clean_path(path)
    };

    if let Ok(canon) = fs::canonicalize(&abs) {
        return strip_verbatim_prefix(canon);
    }

    // Walk up until we find an existing ancestor, canonicalize it, then re-append remaining components.
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = abs.as_path();
    loop {
        if let Ok(canon) = fs::canonicalize(cur) {
            let mut base = strip_verbatim_prefix(canon);
            for part in tail.into_iter().rev() {
                base.push(part);
            }
            return clean_path(&base);
        }
        match (cur.parent(), cur.file_name()) {
            (Some(parent), Some(name)) if parent != cur => {
                tail.push(name.to_os_string());
                cur = parent;
            }
            _ => break,
        }
    }
    abs
}

/// Returns true iff `target` is equal to `root` or strictly inside `root`.
pub fn is_path_within_root(root: &Path, target: &Path) -> bool {
    let r = resolve_real_path(root);
    let t = resolve_real_path(target);

    let r_comps: Vec<String> = r
        .components()
        .map(|c| normalize_component(c.as_os_str().to_string_lossy().as_ref()))
        .collect();
    let t_comps: Vec<String> = t
        .components()
        .map(|c| normalize_component(c.as_os_str().to_string_lossy().as_ref()))
        .collect();

    if t_comps.len() < r_comps.len() {
        return false;
    }
    r_comps.iter().zip(t_comps.iter()).all(|(a, b)| a == b)
}

fn normalize_component(s: &str) -> String {
    #[cfg(windows)]
    {
        s.to_ascii_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.to_string()
    }
}

pub fn validate_sandbox_path(root: &Path, target: &Path) -> Result<PathBuf, ApiError> {
    let resolved = resolve_real_path(target);
    if !is_path_within_root(root, &resolved) {
        return Err(ApiError::new(
            "SANDBOX_VIOLATION",
            format!(
                "path '{}' escapes sandbox root '{}'",
                target.display(),
                root.display()
            ),
        ));
    }
    Ok(resolved)
}

/// Pre-check every path referenced in a unified diff so `git apply` cannot escape `root`
/// via `..`, absolute paths, or symlinks inside the workspace.
pub fn validate_unified_diff_paths(
    root: &Path,
    cwd: &Path,
    patch: &str,
    strip: usize,
) -> Result<(), ApiError> {
    let mut paths: Vec<String> = Vec::new();
    for line in patch.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix("diff --git ") {
            let parts: Vec<&str> = rest.split_whitespace().collect();
            if parts.len() >= 2 {
                paths.push(unquote_diff_path(parts[0]));
                paths.push(unquote_diff_path(parts[1]));
            }
        } else if let Some(rest) = line.strip_prefix("--- ") {
            let p = rest.split('\t').next().unwrap_or("").trim();
            if p != "/dev/null" && !p.is_empty() {
                paths.push(unquote_diff_path(p));
            }
        } else if let Some(rest) = line.strip_prefix("+++ ") {
            let p = rest.split('\t').next().unwrap_or("").trim();
            if p != "/dev/null" && !p.is_empty() {
                paths.push(unquote_diff_path(p));
            }
        } else if let Some(rest) = line.strip_prefix("rename from ") {
            paths.push(unquote_diff_path(rest.trim()));
        } else if let Some(rest) = line.strip_prefix("rename to ") {
            paths.push(unquote_diff_path(rest.trim()));
        } else if let Some(rest) = line.strip_prefix("copy from ") {
            paths.push(unquote_diff_path(rest.trim()));
        } else if let Some(rest) = line.strip_prefix("copy to ") {
            paths.push(unquote_diff_path(rest.trim()));
        }
    }

    for raw in paths {
        if raw.is_empty() || raw == "/dev/null" {
            continue;
        }
        let stripped = strip_path_components(&raw, strip);
        if stripped.is_empty() {
            return Err(ApiError::new(
                "SANDBOX_VIOLATION",
                format!("patch path '{}' is empty after -p{}", raw, strip),
            ));
        }
        let p = Path::new(&stripped);
        if p.is_absolute()
            || stripped.starts_with('/')
            || stripped.starts_with('\\')
            || (stripped.len() >= 2 && stripped.as_bytes()[1] == b':')
        {
            return Err(ApiError::new(
                "SANDBOX_VIOLATION",
                format!("patch path '{}' must be relative", raw),
            ));
        }
        for comp in p.components() {
            if matches!(comp, Component::ParentDir) {
                return Err(ApiError::new(
                    "SANDBOX_VIOLATION",
                    format!("patch path '{}' contains parent traversal '..'", raw),
                ));
            }
        }
        let joined = cwd.join(p);
        // Check symlink escape on both existing target and its parent directories.
        validate_sandbox_path(root, &joined)?;
        // Also check if target itself is a symlink pointing outside root.
        if let Ok(meta) = fs::symlink_metadata(&joined) {
            if meta.file_type().is_symlink() {
                validate_sandbox_path(root, &joined)?;
            }
        }
    }
    Ok(())
}

fn unquote_diff_path(s: &str) -> String {
    let trimmed = s.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        trimmed[1..trimmed.len() - 1]
            .replace(r"\\", r"\")
            .replace(r#"\""#, "\"")
    } else {
        trimmed.to_string()
    }
}

fn strip_path_components(p: &str, strip: usize) -> String {
    if strip == 0 {
        return p.to_string();
    }
    let norm = p.replace('\\', "/");
    let parts: Vec<&str> = norm.split('/').collect();
    if parts.len() <= strip {
        return String::new();
    }
    parts[strip..].join("/")
}

/// Remove sensitive environment variables before spawning MCP subprocesses.
pub fn sanitize_subprocess_env(env: Vec<(String, String)>) -> Vec<(String, String)> {
    const EXACT_DENY: &[&str] = &[
        "AWS_ACCESS_KEY_ID",
        "AWS_SECRET_ACCESS_KEY",
        "AWS_SESSION_TOKEN",
        "GITHUB_TOKEN",
        "GH_TOKEN",
        "GITLAB_TOKEN",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "GOOGLE_API_KEY",
        "AZURE_CLIENT_SECRET",
        "NPM_TOKEN",
        "PYPI_API_TOKEN",
        "CARGO_REGISTRY_TOKEN",
        "DOCKER_PASSWORD",
        "SSH_AUTH_SOCK",
        "DATABASE_URL",
        "REDIS_URL",
    ];
    let exact_set: HashSet<&str> = EXACT_DENY.iter().copied().collect();

    const SENSITIVE_SUBSTRS: &[&str] = &[
        "SECRET",
        "TOKEN",
        "PASSWORD",
        "PASSWD",
        "API_KEY",
        "APIKEY",
        "PRIVATE_KEY",
        "CREDENTIAL",
        "AUTH_KEY",
        "COOKIE",
        "BEARER",
    ];

    env.into_iter()
        .filter(|(k, _)| {
            let upper = k.to_ascii_uppercase();
            if exact_set.contains(upper.as_str()) {
                return false;
            }
            for sub in SENSITIVE_SUBSTRS {
                if upper.contains(sub) {
                    return false;
                }
            }
            true
        })
        .collect()
}

#[derive(Debug, Clone, Default)]
pub struct McpExecPolicy {
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

impl McpExecPolicy {
    pub fn new(allow: Vec<String>, deny: Vec<String>) -> Self {
        Self {
            allow: allow
                .into_iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
            deny: deny
                .into_iter()
                .map(|s| s.trim().to_ascii_lowercase())
                .filter(|s| !s.is_empty())
                .collect(),
        }
    }

    pub fn load_with_workspace(
        workspace: &Path,
        cli_allow: Vec<String>,
        cli_deny: Vec<String>,
    ) -> Self {
        let mut allow = Vec::new();
        let mut deny = Vec::new();
        let toml_path = workspace.join(".lsh.toml");
        if let Ok(content) = fs::read_to_string(&toml_path) {
            let (file_allow, file_deny) = parse_mcp_policy_from_toml(&content);
            allow.extend(file_allow);
            deny.extend(file_deny);
        }
        allow.extend(cli_allow);
        deny.extend(cli_deny);
        Self::new(allow, deny)
    }

    pub fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.deny.is_empty()
    }

    pub fn check_command(&self, command: &str) -> Result<(), ApiError> {
        if self.is_empty() {
            return Ok(());
        }
        let trimmed = command.trim();
        let lower = trimmed.to_ascii_lowercase();
        let segments = split_shell_segments(&lower);

        for d in &self.deny {
            if matches_policy_entry(&lower, d)
                || segments.iter().any(|seg| matches_policy_entry(seg, d))
            {
                return Err(ApiError::new(
                    "POLICY_DENIED",
                    format!("command blocked by exec_deny rule '{}'", d),
                ));
            }
        }
        if !self.allow.is_empty() {
            let full_regex_allowed = self
                .allow
                .iter()
                .filter(|a| is_regex_rule(a))
                .any(|a| matches_policy_entry(&lower, a));
            let all_segments_allowed = !segments.is_empty()
                && segments
                    .iter()
                    .all(|seg| self.allow.iter().any(|a| matches_policy_entry(seg, a)));
            if !full_regex_allowed && !all_segments_allowed {
                let first_word = extract_first_command_token(&lower);
                return Err(ApiError::new(
                    "POLICY_DENIED",
                    format!(
                        "command '{}' is not in exec_allow list",
                        if first_word.is_empty() { &lower } else { &first_word }
                    ),
                ));
            }
        }
        Ok(())
    }
}

fn is_regex_rule(rule: &str) -> bool {
    rule.chars()
        .any(|c| matches!(c, '^' | '$' | '\\' | '(' | ')' | '[' | ']' | '|' | '+' | '?' | '.'))
}

fn split_shell_segments(cmd: &str) -> Vec<String> {
    let mut segs = Vec::new();
    let mut cur = String::new();
    let bytes = cmd.as_bytes();
    let mut i = 0;
    let mut in_single = false;
    let mut in_double = false;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'\\' && !in_single && i + 1 < bytes.len() {
            cur.push('\\');
            let next_ch = cmd[i + 1..].chars().next().unwrap();
            cur.push(next_ch);
            i += 1 + next_ch.len_utf8();
            continue;
        }
        if b == b'\'' && !in_double {
            in_single = !in_single;
            cur.push('\'');
            i += 1;
            continue;
        }
        if b == b'"' && !in_single {
            in_double = !in_double;
            cur.push('"');
            i += 1;
            continue;
        }
        // Extract $(...) subshell expressions (evaluated both unquoted and inside double quotes).
        if !in_single && b == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'(' {
            let inner_start = i + 2;
            let mut j = inner_start;
            let mut depth = 1usize;
            let mut sub_single = false;
            let mut sub_double = false;
            while j < bytes.len() && depth > 0 {
                let c = bytes[j];
                if c == b'\\' && !sub_single && j + 1 < bytes.len() {
                    let next_ch = cmd[j + 1..].chars().next().unwrap();
                    j += 1 + next_ch.len_utf8();
                    continue;
                }
                if c == b'\'' && !sub_double {
                    sub_single = !sub_single;
                } else if c == b'"' && !sub_single {
                    sub_double = !sub_double;
                } else if !sub_single && !sub_double {
                    if c == b'(' {
                        depth += 1;
                    } else if c == b')' {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                }
                j += 1;
            }
            let inner = &cmd[inner_start..j];
            for sub in split_shell_segments(inner) {
                segs.push(sub);
            }
            i = if j < bytes.len() { j + 1 } else { j };
            continue;
        }
        // Extract paired `...` POSIX backtick subshells; treat unpaired backticks as PowerShell escape chars.
        if !in_single && b == b'`' {
            let inner_start = i + 1;
            let mut j = inner_start;
            let mut found_close = false;
            while j < bytes.len() {
                if bytes[j] == b'\\' && j + 1 < bytes.len() {
                    let next_ch = cmd[j + 1..].chars().next().unwrap();
                    j += 1 + next_ch.len_utf8();
                    continue;
                }
                if bytes[j] == b'`' {
                    found_close = true;
                    break;
                }
                j += 1;
            }
            if found_close {
                let inner = &cmd[inner_start..j];
                for sub in split_shell_segments(inner) {
                    segs.push(sub);
                }
                i = j + 1;
                continue;
            }
            // Unpaired backtick (PowerShell escape, e.g. `r`m`): drop the backtick so the token stays intact.
            i += 1;
            continue;
        }
        if !in_single && !in_double {
            if b == b';' || b == b'\n' || b == b'\r' {
                let t = cur.trim().to_string();
                if !t.is_empty() {
                    segs.push(t);
                }
                cur.clear();
                i += 1;
                continue;
            }
            if b == b'|' || b == b'&' {
                let t = cur.trim().to_string();
                if !t.is_empty() {
                    segs.push(t);
                }
                cur.clear();
                if i + 1 < bytes.len() && bytes[i + 1] == b {
                    i += 2;
                } else {
                    i += 1;
                }
                continue;
            }
        }
        // Preserve full UTF-8 character safely
        let ch = cmd[i..].chars().next().unwrap();
        cur.push(ch);
        i += ch.len_utf8();
    }
    let t = cur.trim().to_string();
    if !t.is_empty() {
        segs.push(t);
    }
    segs
}

fn extract_first_command_token(cmd: &str) -> String {
    let mut iter = cmd.split_whitespace();
    let mut tok = iter.next().unwrap_or("");
    // Skip PowerShell call operator `&` (e.g. `& "rm" -rf /`) or dot-sourcing `.`
    if tok == "&" || tok == "." {
        tok = iter.next().unwrap_or(tok);
    }
    // Strip shell escape characters (`^` in cmd, `` ` `` in PowerShell) and surrounding quotes.
    let cleaned: String = tok
        .chars()
        .filter(|&c| c != '^' && c != '`')
        .collect();
    let tok = cleaned.trim_matches(|c| c == '"' || c == '\'' || c == '(' || c == ')');
    let base = tok
        .rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or(tok);
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".cmd"))
        .or_else(|| base.strip_suffix(".bat"))
        .or_else(|| base.strip_suffix(".ps1"))
        .unwrap_or(base)
        .to_string()
}

fn matches_policy_entry(cmd_lower: &str, rule: &str) -> bool {
    if rule == "*" {
        return true;
    }
    if is_regex_rule(rule) {
        if let Ok(re) = regex_lite::Regex::new(&format!("(?i){}", rule)) {
            return re.is_match(cmd_lower);
        }
    }
    let first_word = extract_first_command_token(cmd_lower);
    if rule.contains(' ') {
        return cmd_lower == rule || cmd_lower.starts_with(&format!("{} ", rule));
    }
    first_word == rule || cmd_lower == rule || cmd_lower.starts_with(&format!("{} ", rule))
}

/// Minimal parser for `[mcp]` section `exec_allow = [...]` and `exec_deny = [...]` in `.lsh.toml`.
pub fn parse_mcp_policy_from_toml(content: &str) -> (Vec<String>, Vec<String>) {
    let mut in_mcp = false;
    let mut allow = Vec::new();
    let mut deny = Vec::new();
    for raw in content.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            let sec = line[1..line.len() - 1].trim();
            in_mcp = sec == "mcp";
            continue;
        }
        if !in_mcp {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = k.trim();
            let val = v.trim();
            if key == "exec_allow" {
                allow.extend(parse_toml_string_array(val));
            } else if key == "exec_deny" {
                deny.extend(parse_toml_string_array(val));
            }
        }
    }
    (allow, deny)
}

pub fn parse_toml_string_array(raw: &str) -> Vec<String> {
    let s = raw.trim();
    let inner = s
        .strip_prefix('[')
        .and_then(|x| x.strip_suffix(']'))
        .unwrap_or(s);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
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
                out.push(cur.clone());
                cur.clear();
            } else {
                cur.push(ch);
            }
        } else if ch == '"' || ch == '\'' {
            quote = Some(ch);
        }
    }
    out
}
