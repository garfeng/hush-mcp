use crate::error::{parse_num_flag, ApiError};
use crate::types::CLI_VERSION;
use std::collections::HashMap;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnknownFlagMode { Reject, Positional, Ignore }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SurfaceMode {
    Both,
    Shell,
    Mcp,
}

impl SurfaceMode {
    pub const fn supports_shell(self) -> bool { matches!(self, Self::Both | Self::Shell) }
    pub const fn supports_mcp(self) -> bool { matches!(self, Self::Both | Self::Mcp) }
}

#[derive(Debug, Clone, Copy)]
pub struct FlagDef {
    pub names: &'static [&'static str],
    pub hidden_aliases: &'static [&'static str],
    pub value: Option<&'static str>,
    pub default: Option<&'static str>,
    pub help: &'static str,
    pub surface: SurfaceMode,
}

impl FlagDef {
    pub const fn switch(names: &'static [&'static str], help: &'static str) -> Self {
        Self { names, hidden_aliases: &[], value: None, default: None, help, surface: SurfaceMode::Both }
    }
    pub const fn val(names: &'static [&'static str], value: &'static str, default: Option<&'static str>, help: &'static str) -> Self {
        Self { names, hidden_aliases: &[], value: Some(value), default, help, surface: SurfaceMode::Both }
    }
    pub const fn aliases(mut self, hidden: &'static [&'static str]) -> Self { self.hidden_aliases = hidden; self }
    pub const fn surface(mut self, surface: SurfaceMode) -> Self { self.surface = surface; self }
    pub fn canonical(&self) -> &'static str { self.names[0] }
    pub fn matches(&self, token: &str) -> bool { self.names.contains(&token) || self.hidden_aliases.contains(&token) }
    pub fn match_attached_short<'a>(&self, token: &'a str) -> Option<&'a str> {
        self.value?;
        self.names.iter().chain(self.hidden_aliases.iter()).find_map(|&n| {
            (n.len() == 2 && n.starts_with('-') && !n.starts_with("--"))
                .then(|| token.strip_prefix(n).filter(|r| !r.is_empty() && r.bytes().all(|b| b.is_ascii_digit()))).flatten()
        })
    }
    pub fn format_label(&self) -> String {
        let joined = self.names.join(", ");
        match self.value { Some(v) => format!("{} {}", joined, v), None => joined }
    }
}

pub fn parse_bool_inline(flag: &str, v: &str) -> Result<bool, ApiError> {
    match v.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Ok(true),
        "false" | "0" | "no" => Ok(false),
        _ => Err(ApiError::usage(format!("invalid boolean value for {}: '{}'", flag, v))),
    }
}

/// Single-pass Unicode-only unescaper decoding `\uXXXX` (with UTF-16 surrogate pairs)
/// and `\u{X..X}` while leaving all other backslash sequences (`\n`, `\t`, `\\`, `C:\path`, `\d`) untouched.
/// To emit a literal `\uXXXX`, write `\u005cuXXXX`.
pub fn unescape_unicode(input: &str) -> String {
    if !input.contains("\\u") {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut copy_from = 0usize;

    while i < len {
        if bytes[i] == b'\\' && i + 1 < len && bytes[i + 1] == b'u' {
            if i + 2 < len && bytes[i + 2] == b'{' {
                let mut j = i + 3;
                while j < len && j - (i + 3) < 6 && bytes[j].is_ascii_hexdigit() {
                    j += 1;
                }
                if j > i + 3 && j < len && bytes[j] == b'}' {
                    if let Ok(cp) = u32::from_str_radix(&input[i + 3..j], 16) {
                        if let Some(ch) = char::from_u32(cp) {
                            out.push_str(&input[copy_from..i]);
                            out.push(ch);
                            i = j + 1;
                            copy_from = i;
                            continue;
                        }
                    }
                }
            } else if i + 6 <= len && bytes[i + 2..i + 6].iter().all(|b| b.is_ascii_hexdigit()) {
                if let Ok(code) = u16::from_str_radix(&input[i + 2..i + 6], 16) {
                    if (0xD800..=0xDBFF).contains(&code) {
                        if i + 12 <= len
                            && bytes[i + 6] == b'\\'
                            && bytes[i + 7] == b'u'
                            && bytes[i + 8..i + 12].iter().all(|b| b.is_ascii_hexdigit())
                        {
                            if let Ok(lo) = u16::from_str_radix(&input[i + 8..i + 12], 16) {
                                if (0xDC00..=0xDFFF).contains(&lo) {
                                    let cp = 0x10000
                                        + (((code - 0xD800) as u32) << 10)
                                        + ((lo - 0xDC00) as u32);
                                    if let Some(ch) = char::from_u32(cp) {
                                        out.push_str(&input[copy_from..i]);
                                        out.push(ch);
                                        i += 12;
                                        copy_from = i;
                                        continue;
                                    }
                                }
                            }
                        }
                    } else if !(0xDC00..=0xDFFF).contains(&code) {
                        if let Some(ch) = char::from_u32(code as u32) {
                            out.push_str(&input[copy_from..i]);
                            out.push(ch);
                            i += 6;
                            copy_from = i;
                            continue;
                        }
                    }
                }
            }
        }
        i += 1;
    }
    if copy_from == 0 {
        return input.to_string();
    }
    out.push_str(&input[copy_from..]);
    out
}

#[derive(Debug, Default)]
pub struct ParsedArgs {
    values: HashMap<&'static str, String>,
    order: Vec<&'static str>,
    positionals: Vec<String>,
    pre_sep_count: usize,
}

impl ParsedArgs {
    pub fn has(&self, k: &str) -> bool { self.values.contains_key(k) }
    pub fn str_opt(&self, k: &str) -> Option<&str> { self.values.get(k).map(|s| s.as_str()) }
    pub fn str_or<'a>(&'a self, k: &str, default: &'a str) -> &'a str { self.str_opt(k).unwrap_or(default) }
    pub fn num_opt<T: FromStr>(&self, k: &str) -> Result<Option<T>, ApiError> { self.values.get(k).map(|r| parse_num_flag(k, r)).transpose() }
    pub fn num_or<T: FromStr>(&self, k: &str, default: T) -> Result<T, ApiError> { Ok(self.num_opt(k)?.unwrap_or(default)) }
    pub fn last_toggle(&self, on_key: &str, off_key: &str, default: bool) -> bool {
        self.order.iter().fold(default, |acc, &k| if k == on_key { true } else if k == off_key { false } else { acc })
    }
    pub fn pos(&self) -> &[String] { &self.positionals }
    pub fn pre_sep_pos(&self) -> &[String] { &self.positionals[..self.pre_sep_count] }
}

#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    pub name: &'static str, pub aliases: &'static [&'static str], pub category: &'static str,
    pub summary: &'static str, pub usage: &'static str, pub flags: &'static [FlagDef],
    pub unknown_flags: UnknownFlagMode, pub examples: &'static [&'static str], pub notes: &'static str,
    pub surface: SurfaceMode,
}

impl CommandSpec {
    pub fn wants_help(&self, args: &[String]) -> bool {
        let mut i = 0;
        while i < args.len() {
            let tok = args[i].as_str();
            if tok == "--" { return false; }
            if tok == "-h" || tok == "--help" { return true; }
            let flag_part = if tok.starts_with("--") { tok.split_once('=').map(|(k, _)| k).unwrap_or(tok) } else { tok };
            if self.flags.iter().any(|f| f.surface.supports_shell() && f.matches(flag_part) && f.value.is_some() && !tok.contains('=')) { i += 2; continue; }
            i += 1;
        }
        false
    }

    pub fn parse(&self, args: &[String]) -> Result<ParsedArgs, ApiError> {
        if !self.surface.supports_shell() {
            return Err(ApiError::usage(format!("command '{}' is only available in MCP mode", self.name)));
        }
        let (mut parsed, mut i) = (ParsedArgs::default(), 0);
        while i < args.len() {
            let tok = args[i].as_str();
            if tok == "--" {
                parsed.pre_sep_count = parsed.positionals.len();
                parsed.positionals.extend(args[i + 1..].iter().cloned());
                return Ok(parsed);
            }
            let (flag_part, inline_val) = if tok.starts_with("--") { tok.split_once('=').map(|(k, v)| (k, Some(v))).unwrap_or((tok, None)) } else { (tok, None) };
            if let Some(def) = self.flags.iter().find(|f| f.surface.supports_shell() && f.matches(flag_part)) {
                let key = def.canonical();
                if def.value.is_some() {
                    if parsed.values.contains_key(key) {
                        return Err(ApiError::usage(format!(
                            "duplicate flag '{}' for 'hush {}' (pass each value flag at most once)",
                            flag_part, self.name
                        )));
                    }
                    let val = if let Some(v) = inline_val { i += 1; v.to_string() }
                        else if i + 1 < args.len() { let v = args[i + 1].clone(); i += 2; v }
                        else { return Err(ApiError::usage(format!("flag '{}' requires a value", flag_part))); };
                    parsed.values.insert(key, val);
                    parsed.order.push(key);
                } else {
                    let on = match inline_val { Some(v) => parse_bool_inline(flag_part, v)?, None => true };
                    if on { parsed.values.insert(key, "true".into()); parsed.order.push(key); } else { parsed.values.remove(key); }
                    i += 1;
                }
                continue;
            }
            if let Some((def, val)) = self.flags.iter().filter(|f| f.surface.supports_shell()).find_map(|f| f.match_attached_short(tok).map(|v| (f, v))) {
                if parsed.values.contains_key(def.canonical()) {
                    return Err(ApiError::usage(format!(
                        "duplicate flag '{}' for 'hush {}' (pass each value flag at most once)",
                        tok, self.name
                    )));
                }
                parsed.values.insert(def.canonical(), val.to_string());
                parsed.order.push(def.canonical());
                i += 1;
                continue;
            }
            // GNU bundled short switches (e.g. `-laR`, `-rnI`, `-in`, `-il`, `-rC 2`)
            if tok.starts_with('-') && !tok.starts_with("--") && tok.len() > 2 && tok.is_ascii() {
                let chars: Vec<char> = tok[1..].chars().collect();
                let mut matched_defs: Vec<&FlagDef> = Vec::with_capacity(chars.len());
                let mut all_ok = true;
                for (idx, ch) in chars.iter().enumerate() {
                    let single = format!("-{}", ch);
                    if let Some(def) = self.flags.iter().find(|f| f.surface.supports_shell() && f.matches(&single)) {
                        if def.value.is_some() && idx + 1 != chars.len() {
                            all_ok = false;
                            break;
                        }
                        matched_defs.push(def);
                    } else {
                        all_ok = false;
                        break;
                    }
                }
                if all_ok && !matched_defs.is_empty() {
                    for def in &matched_defs {
                        let key = def.canonical();
                        if def.value.is_some() {
                            if parsed.values.contains_key(key) {
                                return Err(ApiError::usage(format!(
                                    "duplicate flag '{}' for 'hush {}' (pass each value flag at most once)",
                                    tok, self.name
                                )));
                            }
                            if i + 1 < args.len() {
                                parsed.values.insert(key, args[i + 1].clone());
                                parsed.order.push(key);
                                i += 1;
                            } else {
                                return Err(ApiError::usage(format!("flag '{}' requires a value", tok)));
                            }
                        } else {
                            parsed.values.insert(key, "true".into());
                            parsed.order.push(key);
                        }
                    }
                    i += 1;
                    continue;
                }
            }
            if tok.starts_with('-') && tok != "-" {
                match self.unknown_flags {
                    UnknownFlagMode::Ignore => { i += 1; continue; }
                    UnknownFlagMode::Reject => {
                        let key = tok.split('=').next().unwrap_or(tok);
                        if (GLOBAL_FLAGS.iter().any(|f| f.surface.supports_shell() && f.matches(key)) && key.starts_with("--")) || key == "--read-only" {
                            return Err(ApiError::usage(format!(
                                "global option '{}' must precede the subcommand (e.g. `hush {} ... {} ...`)",
                                tok, key, self.name
                            )));
                        }
                        let hint = suggest_flag(flag_part, self.flags)
                            .map(|s| format!("; did you mean '{}'?", s))
                            .unwrap_or_default();
                        return Err(ApiError::usage(format!(
                            "unknown flag '{}' for 'hush {}'{} (use '--' before paths/patterns starting with '-'; run 'hush {} --help')",
                            flag_part, self.name, hint, self.name
                        )));
                    }
                    UnknownFlagMode::Positional => {}
                }
            }
            parsed.positionals.push(tok.to_string());
            i += 1;
        }
        parsed.pre_sep_count = parsed.positionals.len();
        Ok(parsed)
    }
}

fn suggest_flag(input: &str, flags: &[FlagDef]) -> Option<&'static str> {
    let mut best: Option<(&'static str, usize)> = None;
    for f in flags.iter().filter(|f| f.surface.supports_shell()) {
        for &cand in f.names.iter().chain(f.hidden_aliases.iter()) {
            let d = levenshtein(input, cand);
            if d <= 2 && best.is_none_or(|(_, bd)| d < bd) {
                best = Some((f.canonical(), d));
            }
        }
    }
    best.map(|(n, _)| n)
}

fn levenshtein(a: &str, b: &str) -> usize {
    let (ab, bb) = (a.as_bytes(), b.as_bytes());
    let mut prev: Vec<usize> = (0..=bb.len()).collect();
    let mut cur = vec![0usize; bb.len() + 1];
    for (i, &ac) in ab.iter().enumerate() {
        cur[0] = i + 1;
        for (j, &bc) in bb.iter().enumerate() {
            let cost = usize::from(ac != bc);
            cur[j + 1] = (prev[j + 1] + 1).min(cur[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    prev[bb.len()]
}

macro_rules! sw {
    ($n:expr, $h:literal) => { FlagDef::switch($n, $h) };
    ($n:expr, $h:literal, $a:expr) => { FlagDef::switch($n, $h).aliases($a) };
}
macro_rules! vl {
    ($n:expr, $v:literal, $d:expr, $h:literal) => { FlagDef::val($n, $v, $d, $h) };
    ($n:expr, $v:literal, $d:expr, $h:literal, $a:expr) => { FlagDef::val($n, $v, $d, $h).aliases($a) };
}
macro_rules! cmd {
    ($id:ident, $name:literal, $cat:literal, $sum:literal, $usage:literal, flags: $flags:expr, examples: $ex:expr
     $(, aliases: $al:expr)? $(, unknown: $unk:expr)? $(, notes: $notes:literal)? $(, surface: $surf:expr)? $(,)?) => {
        pub const $id: CommandSpec = CommandSpec {
            name: $name, aliases: cmd!(@or $($al)? ; &[]), category: $cat, summary: $sum, usage: $usage,
            flags: $flags, unknown_flags: cmd!(@or $($unk)? ; UnknownFlagMode::Reject), examples: $ex, notes: cmd!(@or $($notes)? ; ""),
            surface: cmd!(@or $($surf)? ; SurfaceMode::Both),
        };
    };
    (@or $v:expr ; $_def:expr) => { $v };
    (@or ; $def:expr) => { $def };
}

pub const GLOBAL_FLAGS: &[FlagDef] = &[
    vl!(&["--cwd"], "<dir>", None, "Working directory"),
    sw!(&["--full"], "Bypass filters and output cap (raw output)"),
    vl!(&["--max-chars"], "<N>", Some("16384"), "Override inline output budget"),
    sw!(&["--readonly"], "Disable mutating filesystem & shell commands").surface(SurfaceMode::Shell),
    sw!(&["--json"], "Structured JSON output").surface(SurfaceMode::Shell),
    sw!(&["--unescape"], "Decode \\uXXXX / \\u{X..X} Unicode escapes in args & stdin (ASCII-safe transport)").surface(SurfaceMode::Shell),
    sw!(&["--from-json"], "Read structured JSON invocation {\"argv\":[...],\"stdin\"?:...} from stdin").surface(SurfaceMode::Shell),
    vl!(&["--shell"], "<name>", Some("direct"), "Shell mode: direct (default) or explicit pwsh|powershell|cmd|bash|sh"),
    vl!(&["--env"], "<KEY=VAL>", None, "Extra environment variable").surface(SurfaceMode::Shell),
    vl!(&["--timeout-sec"], "<sec>", None, "Command timeout in seconds", &["--timeout", "--job-timeout"]),
    vl!(&["--history-dir"], "<dir>", None, "Override offline history directory").surface(SurfaceMode::Shell),
    vl!(&["--tail"], "<N>", None, "First-call tail N lines view"),
    vl!(&["--head"], "<N>", None, "First-call head N lines view"),
    vl!(&["--grep"], "<PAT>", None, "First-call grep view"),
    vl!(&["--fuzzy"], "<Q>", None, "First-call fuzzy view").surface(SurfaceMode::Shell),
    vl!(&["--view"], "<SPEC>", None, "View spec (tail:N|head:N|grep:PAT|fuzzy:Q)").surface(SurfaceMode::Shell),
    vl!(&["-C"], "<N>", Some("1"), "Context lines for --grep / --fuzzy view").surface(SurfaceMode::Shell),
    sw!(&["-i"], "Case-insensitive --grep view").surface(SurfaceMode::Shell),
    sw!(&["-F"], "Fixed-string --grep view").surface(SurfaceMode::Shell),
    sw!(&["-E"], "Regex --grep view").surface(SurfaceMode::Shell),
    vl!(&["--view-limit"], "<N>", None, "Max matches for --grep / --fuzzy view").surface(SurfaceMode::Shell),
];

const HEAD_TAIL_FLAGS: &[FlagDef] = &[
    vl!(&["-n", "--lines"], "<N>", Some("20"), "Number of lines to show (also accepts -nN or -N)"),
    sw!(&["--line-numbers"], "Prefix each line with 1-based line numbers", &["--line-number"]),
    sw!(&["-q", "--quiet"], "Suppress file headers compatibility switch", &["--silent", "-v", "--verbose"]).surface(SurfaceMode::Shell),
];

cmd!(CMD_CTX, "ctx", "Read", "Workspace snapshot (directory tree and optional symbol map)", "hush ctx [options] [path]",
    flags: &[vl!(&["-d", "--depth"], "<N>", Some("2"), "Directory tree depth", &["--max-depth"]), vl!(&["-n", "--max-entries"], "<N>", Some("120"), "Max tree entries"), sw!(&["--no-map"], "Omit code symbol skeleton map")],
    examples: &["hush ctx", "hush ctx -d 3 src", "hush ctx --no-map ."],
    notes: "1-call workspace overview (directory tree + multi-language symbol map); start here before running multiple ls/find calls.");

cmd!(CMD_MAP, "map", "Read", "Multi-language code symbol skeleton with line ranges", "hush map [options] [path]",
    flags: &[vl!(&["--max-files"], "<N>", Some("80"), "Max source files to scan"), vl!(&["--max-symbols"], "<N>", Some("40"), "Max symbols per file")],
    examples: &["hush map", "hush map src --max-files 40"],
    notes: "Lists functions, classes, structs, and namespaces with exact line ranges; pair with `cat path:start-end` to read only target code.");

cmd!(CMD_TREE, "tree", "Read", "Compact indented directory tree with file sizes", "hush tree [options] [path...]",
    flags: &[
        vl!(&["-d", "--depth", "-L"], "<N>", Some("3"), "Max traversal depth", &["--max-depth"]),
        vl!(&["-n", "--limit"], "<N>", Some("200"), "Max entries to display"),
        sw!(&["-a", "--all"], "Include hidden files and directories"),
        sw!(&["-D", "--dirs-only"], "Show directories only"),
        sw!(&["--noreport"], "GNU tree compatibility switch", &["-f", "-C", "--dirsfirst"]).surface(SurfaceMode::Shell),
    ],
    examples: &["hush tree -d 2", "hush tree --dirs-only src", "hush tree src tests"]);

cmd!(CMD_LS, "ls", "Read", "List directory entries with type, size, and mtime", "hush ls [options] [path...]",
    flags: &[
        vl!(&["-d", "--depth"], "<N>", Some("1"), "Listing depth", &["--max-depth"]),
        vl!(&["-n", "--limit"], "<N>", Some("500"), "Max entries"),
        sw!(&["-a", "--all"], "Include hidden entries", &["-A", "--almost-all", "-la", "-al"]),
        sw!(&["-R", "--recursive"], "List subdirectories recursively"),
        sw!(&["-l"], "GNU ls compatibility switches", &["-h", "--human-readable", "-1", "-F", "--classify", "-S", "-t", "-r"]).surface(SurfaceMode::Shell),
    ],
    examples: &["hush ls", "hush ls -la src tests", "hush ls -R src"]);

cmd!(CMD_FIND, "find", "Read", "Find files/dirs by glob, substring, or fuzzy query", "hush find [options] [pat] [path...]",
    flags: &[
        vl!(&["--name"], "<PAT>", None, "Glob or case-insensitive substring pattern", &["-name", "-iname"]),
        vl!(&["-q", "--fuzzy"], "<QUERY>", None, "Fuzzy filename query"),
        vl!(&["-t", "--type"], "<file|dir>", None, "Filter by type: file (f) or dir (d)", &["-type"]),
        vl!(&["-d", "--depth"], "<N>", Some("20"), "Max depth (default 20, hard cap 64)", &["-maxdepth", "--max-depth"]),
        vl!(&["-n", "--limit"], "<N>", Some("200"), "Max matches"),
        sw!(&["-a", "--all"], "Include hidden files/dirs and .gitignore entries"),
        sw!(&["-print"], "GNU find compatibility switch", &["-print0"]).surface(SurfaceMode::Shell),
    ],
    examples: &["hush find \"*.rs\" src", "hush find src tests -type f", "hush find -t d -d 2 ."],
    notes: "Supports positional glob/substring (hush find \"*.rs\" src) and fuzzy matching (-q/--fuzzy).");

cmd!(CMD_GREP, "grep", "Read", "Search file contents with symbol-aware pure chunks", "hush grep [flags] <pattern> [path...]",
    flags: &[
        vl!(&["-e", "--regexp"], "<PAT>", None, "Search pattern (optional explicit form)"),
        sw!(&["-i", "--ignore-case"], "Case-insensitive search"),
        sw!(&["-F", "--literal"], "Literal substring search (disable regex)", &["--fixed-strings"]),
        sw!(&["-w", "--word-regexp"], "Match whole words only"),
        sw!(&["-l", "--files-with-matches"], "Print matching file paths only"),
        sw!(&["-c", "--count"], "Print match count per matching file"),
        sw!(&["-n", "--line-number"], "Include line numbers (always enabled)").surface(SurfaceMode::Shell),
        sw!(&["-r", "--recursive"], "GNU grep compatibility switches (recursive & regex enabled by default)", &["-R", "-E", "--extended-regexp", "-I", "-H", "--with-filename", "--no-heading"]).surface(SurfaceMode::Shell),
        vl!(&["-g", "--glob"], "<PAT>", None, "Filter files by glob (e.g. \"*.rs\")", &["--include"]),
        vl!(&["-k", "--symbol-kind"], "<KIND>", Some("all"), "Symbol kind filter: all|def|ref or language kind/alias (e.g. fn, struct, class, ns, method; omit -C to enable)", &["--kind"]),
        vl!(&["-C", "--context"], "<N>", Some("1"), "Context lines before & after match"),
        vl!(&["-A", "--after-context"], "<N>", Some("0"), "Context lines after match"),
        vl!(&["-B", "--before-context"], "<N>", Some("0"), "Context lines before match"),
        vl!(&["-m", "--limit"], "<N>", Some("200"), "Max matching lines"),
        vl!(&["-d", "--depth"], "<N>", Some("20"), "Max directory traversal depth (hard cap 64)", &["--max-depth"]),
        sw!(&["-a", "--all"], "Include hidden files/dirs and .gitignore entries"),
        sw!(&["--unescape"], "Decode \\uXXXX / \\u{X..X} escapes in pattern").surface(SurfaceMode::Shell),
    ],
    examples: &["hush grep \"fn main\" src tests", "hush grep -rn \"foo\" src", "hush grep -k fn compute src", "hush grep -g \"*.rs\" -A 3 \"pub struct\" src"],
    notes: "Auto-expands enclosing function/class chunks; use -k def|ref|fn|struct|class|ns to filter by symbol kind; ERE regex (use '|' not '\\|'); use `--` before patterns starting with `-`; use `--unescape` for \\uXXXX.");

cmd!(CMD_CAT, "cat", "Read", "Read file(s) or line slices with git-chunk headers", "hush cat [options] <file[:start-end]> [...]",
    flags: &[
        vl!(&["-s", "--start-line"], "<N>", None, "1-based start line", &["--start"]), vl!(&["-e", "--end-line"], "<N>", None, "1-based inclusive end line", &["--end"]),
        sw!(&["-n", "--line-numbers"], "Prefix each line with line numbers", &["--line-number"]),
        sw!(&["--plain"], "Omit per-line numbers (default)", &["--no-line-numbers"]).surface(SurfaceMode::Shell),
    ],
    examples: &["hush cat src/main.rs:1-80", "hush cat -n src/cli.rs:100-140", "hush cat Cargo.toml src/lib.rs"],
    notes: "Supports inline `:start-end` slices (e.g. cat -n app.rs:40-90) and multiple files in a single call; prefer `map` or `grep` before reading large files.");

cmd!(CMD_HEAD, "head", "Read", "Show the first N lines of file(s)", "hush head [options] [file...]", flags: HEAD_TAIL_FLAGS, examples: &["hush head -n 40 Cargo.toml", "hush head -40 a.rs b.rs", "cat app.log | head -n 20"], notes: "Defaults to 20 lines; reads stdin when no file is given; supports -N shorthand and raw pipe/redirect output.");
cmd!(CMD_TAIL, "tail", "Read", "Show the last N lines of file(s)", "hush tail [options] [file...]", flags: HEAD_TAIL_FLAGS, examples: &["hush tail -n 50 app.log", "hush tail -40 a.rs b.rs", "cat app.log | tail -n 30"], notes: "Defaults to 20 lines; reads stdin when no file is given; supports -N shorthand and raw pipe/redirect output.");
cmd!(CMD_STAT, "stat", "Read", "Show file/directory metadata (type, size, mtime)", "hush stat [--sha256] <path>",
    flags: &[sw!(&["--sha256"], "Compute and print file SHA-256 hash")],
    examples: &["hush stat Cargo.toml", "hush stat --sha256 Cargo.toml"]);
cmd!(CMD_WHICH, "which", "Read", "Locate executable(s) on PATH", "hush which <cmd> [cmd...]", flags: &[], examples: &["hush which git cargo pwsh"]);
cmd!(CMD_SYSINFO, "sysinfo", "Read", "Show host OS, arch, shell, cwd, and hush version", "hush sysinfo", flags: &[], examples: &["hush sysinfo", "hush --json sysinfo"], unknown: UnknownFlagMode::Ignore);

cmd!(CMD_WRITE, "write", "Edit", "Atomically create or overwrite a file (from --content or stdin)", "hush write [options] <path>",
    flags: &[
        vl!(&["--content"], "<TEXT>", None, "Inline file content (reads stdin if omitted)"),
        vl!(&["--eol"], "<keep|crlf|lf>", Some("keep"), "Line ending mode (keep preserves existing file EOL)"),
        vl!(&["--sha256"], "<HASH>", None, "Optimistic lock: fail if existing sha256 differs"),
        sw!(&["--allow-empty"], "Allow writing 0 bytes when reading from empty stdin").surface(SurfaceMode::Shell),
        sw!(&["--backup"], "Save a `.bak` copy before overwriting"),
        sw!(&["--unescape"], "Decode \\uXXXX / \\u{X..X} escapes in content/stdin").surface(SurfaceMode::Shell),
    ],
    examples: &["hush write --content \"hello\\n\" notes.txt", "echo \"hi\" | hush write notes.txt", "hush --unescape write --content '\\u201chi\\u201d' notes.txt"],
    notes: "Reads UTF-8 from --content or stdin (pass --allow-empty for 0-byte stdin); use --unescape or `hush --from-json` for ASCII-safe Unicode transport.");

cmd!(CMD_EDIT, "edit", "Edit", "Edit a UTF-8 file by string replace or line range (preserves CRLF/LF)", "hush edit [options] <path>",
    flags: &[
        vl!(&["--mode"], "<replace|lines>", Some("replace"), "Edit mode"),
        vl!(&["--old-text"], "<TEXT>", None, "Text to find (replace mode)", &["--old", "--old-str", "--old-string"]),
        vl!(&["--new-text"], "<TEXT>", None, "Replacement text (replace mode)", &["--new", "--new-str", "--new-string"]),
        sw!(&["--all", "--replace-all"], "Replace all occurrences (replace mode)"),
        vl!(&["--edits"], "<ARRAY>", None, "Atomic batch of string replacements [{old_text, new_text, replace_all?}] (applied sequentially in memory; all must match before writing)").surface(SurfaceMode::Mcp),
        vl!(&["--start-line"], "<N>", None, "1-based start line (lines mode)", &["--start"]),
        vl!(&["--end-line"], "<N>", None, "1-based inclusive end line (lines mode)", &["--end"]),
        vl!(&["--content"], "<TEXT>", None, "Replacement lines (lines mode)", &["--text"]),
        vl!(&["--sha256"], "<HASH>", None, "Optimistic lock against current file sha256"),
        sw!(&["--dry-run"], "Preview diff only"),
        sw!(&["--diff"], "Return full unified diff on success (default false: returns compact status line; always shown when dry_run=true)").surface(SurfaceMode::Mcp),
        sw!(&["--stat"], "Print compact change summary instead of full hunks").surface(SurfaceMode::Shell),
        sw!(&["--quiet", "-q"], "Suppress diff output on success").surface(SurfaceMode::Shell),
        sw!(&["--backup"], "Save a `.bak` copy before writing"),
        sw!(&["--unescape"], "Decode \\uXXXX / \\u{X..X} escapes in --old-text/--new-text/--content").surface(SurfaceMode::Shell),
    ],
    examples: &["hush edit --old-text \"foo\" --new-text \"bar\" src/main.rs", "hush edit --mode lines --start-line 10 --end-line 12 --content \"let x = 1;\" src/main.rs", "hush --unescape edit --old-text '\\u201cold\\u201d' --new-text '\\u201cnew\\u201d' doc.md"],
    notes: "Supports UTF-8 text files; use --unescape or `hush --from-json` for Unicode escapes & multi-line edits.");

cmd!(CMD_RM, "rm", "Edit", "Delete files, directories, or symlinks safely", "hush rm <path> [path...]", flags: &[], examples: &["hush rm temp.txt build_tmp/"], unknown: UnknownFlagMode::Ignore, notes: "Deletes directories recursively by default; POSIX flags like -r/-f are accepted and ignored.");
cmd!(CMD_CP, "cp", "Edit", "Copy a file or directory recursively", "hush cp <src> <dst>", flags: &[], examples: &["hush cp config.example.toml config.toml"], unknown: UnknownFlagMode::Ignore, notes: "Copies directories recursively by default; POSIX flags like -r/-a are accepted and ignored.");
cmd!(CMD_MV, "mv", "Edit", "Move or rename a file or directory", "hush mv <src> <dst>", flags: &[], examples: &["hush mv old_name.rs new_name.rs"], unknown: UnknownFlagMode::Ignore, notes: "POSIX flags like -f/-n are accepted and ignored.");
cmd!(CMD_MKDIR, "mkdir", "Edit", "Create one or more directories (including parents)", "hush mkdir <path> [path...]", flags: &[], examples: &["hush mkdir src/utils tests/fixtures"], unknown: UnknownFlagMode::Ignore, notes: "Creates parent directories automatically (like `mkdir -p`); POSIX flags like -p are accepted and ignored.");

cmd!(CMD_RUN, "run", "Exec", "Run any shell command with 3-layer denoising, JS filters & history archive", "hush [global-options] run <command...>\n  hush [global-options] <any-shell-command...>",
    flags: &[
        sw!(&["--background"], "Run in background and return job_id (manage via jobs builtin)").surface(SurfaceMode::Mcp),
        vl!(&["--wait-sec"], "<sec>", None, "Wait up to N seconds (0-30); if still running, detach to background and return job_id").surface(SurfaceMode::Mcp),
    ],
    examples: &["hush cargo test", "hush --grep error cargo build", "hush --full run git log -n 5"], aliases: &["exec"], unknown: UnknownFlagMode::Positional, notes: "Global options must appear BEFORE the command name.");

cmd!(CMD_HISTORY, "history", "Meta", "Query archived full command outputs by history_id", "hush history <list|tail|head|grep|cat|full> [options] [history_id[:start-end]]",
    flags: &[
        vl!(&["-n", "--lines"], "<N>", None, "Line count (tail/head default 80)"),
        vl!(&["-s", "--start-line"], "<N>", Some("1"), "1-based start line (cat)", &["--start"]), vl!(&["-e", "--end-line"], "<N>", None, "1-based inclusive end line (cat)", &["--end"]),
        vl!(&["-C", "--context"], "<N>", Some("1"), "Context lines (grep)"), vl!(&["-m", "--limit"], "<N>", Some("100"), "Max matches (grep) or list limit (list, default 20)"),
        sw!(&["-i", "--ignore-case"], "Case-insensitive search (grep)"), sw!(&["-F", "--literal"], "Literal substring search (disable regex) (grep)", &["--fixed-strings"]),
        sw!(&["--line-numbers"], "Prefix each line with line numbers (tail/head/cat/full)").surface(SurfaceMode::Shell),
        sw!(&["--full"], "Verbatim output without chunk headers (full)").surface(SurfaceMode::Shell),
    ],
    examples: &["hush history list -n 10", "hush history grep -i error <history_id>", "hush history cat <history_id>:100-160"],
    notes: "Use `history cat <id>:100-160` (same `:start-end` slice syntax as `cat`); bare `<history_id>` defaults to `tail 80`.");

cmd!(CMD_STATS, "stats", "Meta", "Show bytes/calls/token savings table over recent days", "hush stats [options]",
    flags: &[vl!(&["-d", "--days"], "<N>", Some("7"), "Lookback window in days"), sw!(&["--json"], "Emit JSON statistics").surface(SurfaceMode::Shell)],
    examples: &["hush stats", "hush stats -d 30", "hush stats --json"], unknown: UnknownFlagMode::Ignore);

cmd!(CMD_FEEDBACK, "feedback", "Meta", "Append an issue/suggestion note to ~/.hush/feedback.jsonl", "hush feedback \"<message>\"  (or pipe via stdin)", flags: &[], examples: &["hush feedback \"cargo.js hid panic backtrace\""], unknown: UnknownFlagMode::Positional);

cmd!(CMD_CD, "cd", "Meta", "Set session working directory", "cd <dir>",
    flags: &[], examples: &["cd src", "cd ..", "cd /abs/path/inside/root"],
    notes: "Updates the default working directory for subsequent commands in this MCP session (validated against sandbox policy).",
    surface: SurfaceMode::Mcp);

cmd!(CMD_JOBS, "jobs", "Meta", "Manage MCP background jobs", "jobs list\n  jobs status <job_id> [--wait-sec <0-30>]\n  jobs kill <job_id>",
    flags: &[
        vl!(&["--wait-sec"], "<sec>", Some("0"), "Long-poll wait seconds for job completion (0-30)"),
    ],
    examples: &["jobs list", "jobs status job_1 --wait-sec 10", "jobs kill job_1"],
    notes: "Use exec(..., background=true) or wait_sec to launch background jobs; alias `jobs wait <id>` matches `jobs status <id>`.",
    surface: SurfaceMode::Mcp);

cmd!(CMD_INIT, "init", "Meta", "Print agent rules & MCP setup commands (and install example.js filter)", "hush init [--dry-run]",
    flags: &[sw!(&["--dry-run"], "Print setup guide only")],
    examples: &["hush init", "hush init --dry-run", "hush --json init"],
    unknown: UnknownFlagMode::Ignore,
    notes: "Print-only setup guide: copy & paste the rules and MCP snippet to your Agent.",
    surface: SurfaceMode::Shell);

cmd!(CMD_FILTER, "filter", "Meta", "Test or install custom QuickJS output filter scripts", "hush filter test <script.js> [options]\n  hush filter install <script.js> [--local]",
    flags: &[
        vl!(&["--cmd"], "<CMD>", None, "Simulated command string (filter test)"), vl!(&["--exit"], "<N>", Some("0"), "Simulated exit code (filter test)"),
        vl!(&["-i", "--input"], "<FILE>", None, "Read raw output from file instead of stdin (filter test)"),
        sw!(&["--local"], "Install into ./.hush/filters/ instead of ~/.hush/filters/ (filter install)"),
    ],
    examples: &["hush filter test mytool.js --cmd \"mytool build\" -i sample.log", "hush filter install mytool.js --local"],
    unknown: UnknownFlagMode::Ignore, notes: "Filter priority: .hush/filters/*.js > ~/.hush/filters/*.js > embedded.",
    surface: SurfaceMode::Shell);

cmd!(CMD_MCP, "mcp", "Meta", "Start stdio / Streamable HTTP MCP server or manage OAuth clients",
    "hush mcp [options]\n  hush mcp --http <addr> [options]\n  hush mcp clients <list|revoke <id|all>> [--store <path>]",
    flags: &[
        vl!(&["--root"], "<dir>", None, "Hard workspace sandbox root (default: cwd)"),
        vl!(&["--default-cwd"], "<dir>", None, "Initial session working directory inside --root", &["--cwd"]),
        sw!(&["--readonly"], "Disable write & external exec commands (allow read-only builtins only)"),
        sw!(&["--debug"], "Record per-session structured debug JSONL logs (raw/filtered/final text & errors) to ~/.hush/debug/"),
        vl!(&["--max-chars"], "<N>", Some("16384"), "Default per-tool / per-step inline character budget"),
        vl!(&["--max-total-chars"], "<N>", Some("0"), "Max total chars per MCP tool call (0 = unlimited)"),
        vl!(&["--exec-allow"], "<rules>", None, "Comma-separated allowed command prefixes/regexes"), vl!(&["--exec-deny"], "<rules>", None, "Comma-separated denied command prefixes/regexes"),
        vl!(&["--http"], "<addr>", None, "Bind Streamable HTTP on <addr>"), sw!(&["--oauth"], "Enable OAuth 2.1 Authorization Server"),
        vl!(&["--public-url"], "<url>", None, "Public base URL (https:// required for non-loopback)"), vl!(&["--tls-cert"], "<file>", None, "TLS certificate PEM"),
        vl!(&["--tls-key"], "<file>", None, "TLS private key PEM"), sw!(&["--trust-reverse-proxy"], "Allow HTTP behind TLS-terminating reverse proxy"),
        vl!(&["--oidc-issuer"], "<url>", None, "External OIDC issuer URL (alias: --oauth-issuer)"), vl!(&["--oidc-jwks-url"], "<url>", None, "External OIDC JWKS URL"),
        vl!(&["--oidc-audience"], "<aud>", None, "Expected JWT audience (alias: --oauth-audience)"), vl!(&["--oauth-allow-sub"], "<subs>", None, "Comma-separated allowed JWT subjects"),
        sw!(&["--no-initial-handshake"], "Start with pairing window closed"), vl!(&["--handshake-ttl"], "<secs>", Some("120"), "Pairing window TTL in seconds"),
        vl!(&["--allow-origin"], "<origin>", None, "Additional allowed Origin header"), vl!(&["--rate-limit"], "<rpm>", Some("120"), "Max requests per minute per client IP"),
        vl!(&["--max-concurrent"], "<N>", Some("16"), "Max concurrent tool executions"), vl!(&["--store"], "<path>", None, "Custom authorized clients store path"),
        sw!(&["--no-repl"], "Disable interactive stdin REPL in HTTP mode"),
    ],
    examples: &["hush mcp --root C:\\work\\repo", "hush mcp --http 127.0.0.1:8787 --oauth", "hush mcp clients list"], unknown: UnknownFlagMode::Ignore,
    notes: "Pass `cwd` (absolute or relative to --root) on tool calls when working in a subdirectory of --root.",
    surface: SurfaceMode::Shell);

cmd!(CMD_TOUCH, "touch", "Edit", "Create empty files or update modification time", "hush touch [-c] <path...>",
    flags: &[sw!(&["-c", "--no-create"], "Do not create files that do not exist")],
    examples: &["hush touch fresh.txt", "hush touch -c existing.txt"]);
cmd!(CMD_WC, "wc", "Read", "Count lines, words, and bytes from files or stdin", "hush wc [-l] [-w] [-c] [file...]",
    flags: &[
        sw!(&["-l"], "Count lines"),
        sw!(&["-w"], "Count words"),
        sw!(&["-c"], "Count bytes"),
    ],
    examples: &["hush wc -l src/shell.rs", "cat list.txt | wc -l"],
    notes: "Only -l, -w, -c are supported (other GNU wc flags are ignored).");
cmd!(CMD_SORT, "sort", "Read", "Sort lines from files or stdin", "hush sort [-r] [-u] [-f] [file...]",
    flags: &[
        sw!(&["-r"], "Reverse sort order"),
        sw!(&["-u"], "Output unique lines only"),
        sw!(&["-f"], "Case-insensitive sort"),
    ],
    examples: &["hush sort -u list.txt", "cat list.txt | sort -r"],
    notes: "Only -r, -u, -f are supported (GNU flags like -n/-k/-t are not supported and ignored).");
cmd!(CMD_UNIQ, "uniq", "Read", "Collapse adjacent duplicate lines from file or stdin", "hush uniq [-c] [-i] [file]",
    flags: &[
        sw!(&["-c"], "Prefix lines by the number of occurrences"),
        sw!(&["-i"], "Ignore case when comparing"),
    ],
    examples: &["cat list.txt | sort | uniq -c"],
    notes: "Only -c, -i are supported and at most one file (or stdin) is read (GNU flags like -d/-u are ignored).");
cmd!(CMD_ECHO, "echo", "Read", "Write arguments to stdout", "hush echo [-n] [text...]",
    flags: &[sw!(&["-n"], "Do not output trailing newline")],
    examples: &["hush echo hello world", "hush echo -n ok"]);
cmd!(CMD_PWD, "pwd", "Read", "Print current working directory", "hush pwd",
    flags: &[],
    examples: &["hush pwd"]);

cmd!(CMD_AGENT_GUIDE, "agent-guide", "Meta", "Print the embedded evergreen AGENT_USAGE.md guide", "hush agent-guide", flags: &[], examples: &["hush agent-guide"], unknown: UnknownFlagMode::Ignore, surface: SurfaceMode::Shell);
cmd!(CMD_STATUS, "status", "Meta", "Show hush health status and host environment info", "hush status", flags: &[], examples: &["hush status", "hush --json health"], aliases: &["health"], unknown: UnknownFlagMode::Ignore);
cmd!(CMD_VERSION, "version", "Meta", "Print hush version and edition (http / stdio)", "hush version | hush --version", flags: &[], examples: &["hush --version", "hush --json version"], aliases: &["-v", "--version"], unknown: UnknownFlagMode::Ignore, surface: SurfaceMode::Shell);
cmd!(CMD_HELP, "help", "Meta", "Show global help or detailed help for a specific command", "hush help [command]\n  hush <command> --help", flags: &[], examples: &["hush --help", "hush help init", "hush grep --help"], aliases: &["-h", "--help"], unknown: UnknownFlagMode::Positional);

pub const COMMANDS: &[&CommandSpec] = &[
    &CMD_CTX, &CMD_MAP, &CMD_TREE, &CMD_LS, &CMD_FIND, &CMD_GREP, &CMD_CAT, &CMD_HEAD, &CMD_TAIL,
    &CMD_STAT, &CMD_WHICH, &CMD_SYSINFO, &CMD_WC, &CMD_SORT, &CMD_UNIQ, &CMD_ECHO, &CMD_PWD,
    &CMD_WRITE, &CMD_EDIT, &CMD_RM, &CMD_CP, &CMD_MV, &CMD_MKDIR, &CMD_TOUCH,
    &CMD_RUN, &CMD_HISTORY, &CMD_STATS, &CMD_FEEDBACK, &CMD_CD, &CMD_JOBS,
    &CMD_INIT, &CMD_FILTER, &CMD_MCP, &CMD_AGENT_GUIDE, &CMD_STATUS, &CMD_VERSION, &CMD_HELP,
];

pub fn find_command(name: &str) -> Option<&'static CommandSpec> {
    find_command_for(name, false)
}

pub fn find_command_for(name: &str, include_mcp: bool) -> Option<&'static CommandSpec> {
    COMMANDS.iter().copied().find(|s| {
        (s.surface.supports_shell() || (include_mcp && s.surface.supports_mcp()))
            && (s.name.eq_ignore_ascii_case(name) || s.aliases.iter().any(|a| a.eq_ignore_ascii_case(name)))
    })
}

pub fn is_help_flag(args: &[String]) -> bool {
    for a in args { if a == "--" { return false; } if a == "-h" || a == "--help" { return true; } }
    false
}

fn format_flag_table(flags: &[FlagDef]) -> String {
    let shell_flags: Vec<&FlagDef> = flags.iter().filter(|f| f.surface.supports_shell()).collect();
    let labels: Vec<String> = shell_flags.iter().map(|f| f.format_label()).collect();
    let w = labels.iter().map(|l| l.len()).max().unwrap_or(0).clamp(12, 34);
    let mut out = String::new();
    for (flag, label) in shell_flags.iter().zip(&labels) {
        match flag.default {
            Some(def) => out.push_str(&format!("  {:<w$}  {} (default: {})\n", label, flag.help, def, w = w)),
            None => out.push_str(&format!("  {:<w$}  {}\n", label, flag.help, w = w)),
        }
    }
    out
}

pub fn format_global_help() -> String {
    let mut out = format!(
        "hush {} — Cross-Language Agent-Native Local Shell\n\nUsage:\n  hush [global-options] <command> [args...]\n  hush [global-options] <any-shell-command...>\n  hush help <command> | hush <command> --help\n\nGlobal Options:\n{}",
        CLI_VERSION, format_flag_table(GLOBAL_FLAGS)
    );
    out.push_str(
        "\nHush Shortcuts (prefer these first — save turns & tokens):\n\
         \x20 ctx                   1-call workspace snapshot (directory tree + symbol map)\n\
         \x20 map <path>            symbol outline with exact line ranges (fn/struct/class/ns)\n\
         \x20 grep -k def|ref       symbol-aware search (auto-expands matching code blocks)\n\
         \x20 cat <path>:<s-e>      inline line-range slice (e.g. cat -n src/a.rs:10-60)\n\
         \x20 history               inspect archived full output of filtered/truncated runs\n"
    );
    out.push_str("\nBuilt-in Commands (flags differ from GNU/Linux — you MUST run `hush <command> --help` before first use of each builtin):\n");
    for cat in ["Read", "Edit", "Exec", "Meta"] {
        out.push_str(&format!("\n  [{}]\n", cat));
        for s in COMMANDS.iter().copied().filter(|s| s.surface.supports_shell() && s.category == cat) {
            let lbl = if s.aliases.is_empty() { s.name.to_string() } else { format!("{} ({})", s.name, s.aliases.join(", ")) };
            out.push_str(&format!("    {:<20} {}\n", lbl, s.summary));
        }
    }
    out.push_str("\nFilters (priority-ordered chain, native embedded + QuickJS custom):\n  .hush/filters/*.js > ~/.hush/filters/*.js > embedded (fallbacks: builtin.js, default.js)\n  Use `hush filter --help` to test or install custom filters.\n");
    out
}

pub fn format_mcp_help() -> String {
    format!(
        "hush {} — Built-in Commands\n\
         Note: builtin flags differ from GNU/Linux — you MUST run [\"<cmd>\", \"--help\"] before first use of each builtin.\n\
         \n\
         Hush Shortcuts (prefer these first — save turns & tokens):\n\
         \x20 ctx              1-call workspace snapshot (tree + symbol map)\n\
         \x20 map <path>       symbol outline with line ranges (fn/struct/class/ns)\n\
         \x20 grep -k def|ref  symbol-aware search (auto-expands matching code blocks)\n\
         \x20 cat <p>:<s-e>    inline line-range slice (e.g. cat -n src/a.rs:10-60)\n\
         \x20 history          inspect archived full output of filtered/truncated runs\n\
         \n\
         Explore:  tree, ls, find, grep, cat, head, tail, stat\n\
         Text:     wc, sort, uniq, echo, pwd, which\n\
         Files:    rm, cp, mv, mkdir, touch  (use edit / write for code edits)\n\
         Meta:     cd, status, history, stats, jobs, feedback, help\n\
         External: any OS binary (git, cargo, pwsh, python, node...) via direct subprocess\n\
         \n\
         Operators in argv: &&, ||, ;, |, >, >>, 2>&1, 2>, KEY=VAL (set raw=true for literal argv)\n",
        CLI_VERSION
    )
}

pub fn format_command_help(spec: &CommandSpec) -> String {
    let mut out = format!("hush {} — {}\n", spec.name, spec.summary);
    if !spec.aliases.is_empty() { out.push_str(&format!("Aliases: {}\n", spec.aliases.join(", "))); }
    out.push_str(&format!("\nUsage:\n  {}\n", spec.usage));
    if !spec.notes.is_empty() { out.push_str(&format!("\nHush Extras:\n  {}\n", spec.notes)); }
    if spec.flags.iter().any(|f| f.surface.supports_shell()) {
        out.push_str(&format!("\nOptions:\n{}", format_flag_table(spec.flags)));
    }
    if !spec.examples.is_empty() {
        out.push_str("\nExamples:\n");
        for ex in spec.examples { out.push_str(&format!("  {}\n", ex)); }
    }
    out
}

/// Derive a single MCP JSON Schema property directly from a `FlagDef` in `args.rs`
/// so CLI help and MCP `tools/list` share one single source of truth.
pub fn mcp_prop_from_flag(flags: &[FlagDef], flag_name: &str, scope: Option<&str>) -> serde_json::Value {
    let flag = flags
        .iter()
        .find(|f| f.matches(flag_name))
        .unwrap_or_else(|| panic!("unknown CLI flag '{}' referenced by MCP schema", flag_name));
    assert!(
        flag.surface.supports_mcp(),
        "Shell-only flag '{}' cannot be exposed in MCP schema",
        flag_name
    );
    let mut obj = serde_json::Map::new();
    let ty = match flag.value {
        None => "boolean",
        Some("<ARRAY>") => "array",
        Some(v) if matches!(v, "<N>" | "<sec>" | "<secs>" | "<rpm>") => "integer",
        Some(_) => "string",
    };
    obj.insert("type".into(), serde_json::Value::String(ty.into()));
    if let Some(v) = flag.value {
        if v.starts_with('<') && v.ends_with('>') && v.contains('|') && !v.contains(' ') {
            let variants: Vec<serde_json::Value> = v[1..v.len() - 1]
                .split('|')
                .map(|s| serde_json::Value::String(s.into()))
                .collect();
            if !variants.is_empty() {
                obj.insert("enum".into(), serde_json::Value::Array(variants));
            }
        }
    }
    let mut desc = flag.help.to_string();
    if let Some(def) = flag.default {
        if !desc.contains("default") {
            desc.push_str(&format!(" (default {})", def));
        }
    }
    if let Some(sc) = scope {
        if !desc.contains(sc) {
            desc.push_str(&format!(" [{}]", sc));
        }
    }
    obj.insert("description".into(), serde_json::Value::String(desc));
    serde_json::Value::Object(obj)
}

/// Reject global CLI flags placed after a subcommand (e.g. `hush grep --json pat`).
pub fn check_misplaced_global(pre_sep_pos: &[String], subcmd: &str) -> Result<(), ApiError> {
    for tok in pre_sep_pos {
        let key = tok.split('=').next().unwrap_or(tok.as_str());
        if (GLOBAL_FLAGS.iter().any(|f| f.surface.supports_shell() && f.matches(key)) && key.starts_with("--")) || key == "--read-only" {
            return Err(ApiError::usage(format!("global option '{}' must precede the subcommand (e.g. `hush {} ... {} ...`)", tok, key, subcmd)));
        }
    }
    Ok(())
}
