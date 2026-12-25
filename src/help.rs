use crate::types::CLI_VERSION;

#[derive(Debug, Clone, Copy)]
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub category: &'static str,
    pub summary: &'static str,
    pub usage: &'static str,
    pub options: &'static [(&'static str, &'static str)],
    pub examples: &'static [&'static str],
    pub notes: &'static str,
}

const CATEGORIES: &[&str] = &["Read", "Edit", "Exec", "Meta"];

pub const COMMANDS: &[CommandSpec] = &[
    // ---- Read ----
    CommandSpec {
        name: "ctx",
        aliases: &[],
        category: "Read",
        summary: "Workspace snapshot (project type, key files, tree, optional symbol map)",
        usage: "lsh ctx [options] [path]",
        options: &[
            ("-d, --depth <N>", "Directory tree depth (default: 2)"),
            ("-n, --max-entries <N>", "Max tree entries (default: 120)"),
            ("--no-map", "Omit code symbol skeleton map"),
        ],
        examples: &["lsh ctx", "lsh ctx -d 3 src", "lsh ctx --no-map ."],
        notes: "",
    },
    CommandSpec {
        name: "map",
        aliases: &[],
        category: "Read",
        summary: "Multi-language code symbol skeleton with line ranges",
        usage: "lsh map [options] [path]",
        options: &[
            ("--max-files <N>", "Max source files to scan (default: 80)"),
            ("--max-symbols <N>", "Max symbols per file (default: 40)"),
        ],
        examples: &["lsh map", "lsh map src --max-files 40"],
        notes: "",
    },
    CommandSpec {
        name: "tree",
        aliases: &[],
        category: "Read",
        summary: "Compact indented directory tree with file sizes",
        usage: "lsh tree [options] [path]",
        options: &[
            ("-d, --depth, -L <N>", "Max traversal depth (default: 3)"),
            ("-n, --limit <N>", "Max entries to display (default: 200)"),
            ("-a, --all", "Include hidden files and directories"),
            ("-D, --dirs-only", "Show directories only"),
        ],
        examples: &["lsh tree -d 2", "lsh tree --dirs-only src"],
        notes: "",
    },
    CommandSpec {
        name: "ls",
        aliases: &[],
        category: "Read",
        summary: "List directory entries with type, size, and mtime",
        usage: "lsh ls [options] [path]",
        options: &[
            ("-d, --depth <N>", "Listing depth (default: 1)"),
            ("-n, --limit <N>", "Max entries (default: 500)"),
            ("-a, --all, -la", "Include hidden entries"),
        ],
        examples: &["lsh ls", "lsh ls -d 2 src"],
        notes: "",
    },
    CommandSpec {
        name: "find",
        aliases: &[],
        category: "Read",
        summary: "Find files/dirs by glob, substring, or fuzzy query",
        usage: "lsh find [options] [pattern] [path]",
        options: &[
            ("--name <PAT>", "Glob or case-insensitive substring pattern"),
            ("-q, --fuzzy <QUERY>", "Fuzzy filename query"),
            ("-t, --type <f|d>", "Filter by type: file (f) or dir (d)"),
            ("-d, --depth <N>", "Max depth (0 = unlimited)"),
            ("-n, --limit <N>", "Max matches (default: 200)"),
        ],
        examples: &[
            "lsh find \"*.rs\" src",
            "lsh find handler src",
            "lsh find -t d -d 2 .",
        ],
        notes: "",
    },
    CommandSpec {
        name: "grep",
        aliases: &[],
        category: "Read",
        summary: "Search file contents with default 1-line context & merged hunks",
        usage: "lsh grep [options] <pattern> [path]",
        options: &[
            ("-i, --ignore-case", "Case-insensitive search"),
            ("-F, --fixed-strings", "Literal substring search (disable regex)"),
            ("-l, --files-with-matches", "Print matching file paths only"),
            ("-g, --glob <PAT>", "Filter files by glob (e.g. \"*.rs\")"),
            ("-C, --context <N>", "Context lines before & after match (default: 1)"),
            ("-A, --after-context <N>", "Context lines after match"),
            ("-B, --before-context <N>", "Context lines before match"),
            ("-m, --limit <N>", "Max matching lines (default: 200)"),
            ("--", "End of flags (treat remaining tokens as pattern/path)"),
        ],
        examples: &[
            "lsh grep \"fn main\" src",
            "lsh grep -i -C 0 TODO .",
            "lsh grep -g \"*.rs\" -A 3 \"pub struct\" src",
        ],
        notes: "Specifying -A or -B without -C sets default symmetric context to 0.",
    },
    CommandSpec {
        name: "cat",
        aliases: &[],
        category: "Read",
        summary: "Read file(s) or line slices with git-chunk headers",
        usage: "lsh cat [options] <file[:start-end]> [...]",
        options: &[
            ("-s, --start <N>", "1-based start line"),
            ("-e, --end <N>", "1-based inclusive end line"),
            ("-n, --line-numbers", "Prefix each line with line numbers"),
            ("--plain, --no-line-numbers", "Omit per-line numbers (default)"),
        ],
        examples: &[
            "lsh cat src/main.rs:1-80",
            "lsh cat -n src/cli.rs:100-140",
            "lsh cat Cargo.toml src/lib.rs",
        ],
        notes: "Supports multiple files and inline `:start-end` slices in a single call.",
    },
    CommandSpec {
        name: "head",
        aliases: &[],
        category: "Read",
        summary: "Show the first N lines of a file",
        usage: "lsh head [-n N] [--line-numbers] <file>",
        options: &[
            ("-n, --lines <N>", "Number of lines to show (default: 20)"),
            ("--line-numbers", "Prefix each line with 1-based line numbers"),
        ],
        examples: &["lsh head -n 40 Cargo.toml", "lsh head --line-numbers src/lib.rs"],
        notes: "",
    },
    CommandSpec {
        name: "tail",
        aliases: &[],
        category: "Read",
        summary: "Show the last N lines of a file",
        usage: "lsh tail [-n N] [--line-numbers] <file>",
        options: &[
            ("-n, --lines <N>", "Number of lines to show (default: 20)"),
            ("--line-numbers", "Prefix each line with 1-based line numbers"),
        ],
        examples: &["lsh tail -n 50 app.log", "lsh tail --line-numbers src/cli.rs"],
        notes: "",
    },
    CommandSpec {
        name: "stat",
        aliases: &[],
        category: "Read",
        summary: "Show file/directory metadata (type, size, mtime, sha256)",
        usage: "lsh stat <path>",
        options: &[],
        examples: &["lsh stat Cargo.toml"],
        notes: "",
    },
    CommandSpec {
        name: "which",
        aliases: &[],
        category: "Read",
        summary: "Locate executable(s) on PATH",
        usage: "lsh which <cmd> [cmd...]",
        options: &[],
        examples: &["lsh which git cargo pwsh"],
        notes: "",
    },
    CommandSpec {
        name: "sysinfo",
        aliases: &[],
        category: "Read",
        summary: "Show host OS, arch, shell, cwd, and lsh version",
        usage: "lsh sysinfo",
        options: &[],
        examples: &["lsh sysinfo", "lsh --json sysinfo"],
        notes: "",
    },
    // ---- Edit ----
    CommandSpec {
        name: "write",
        aliases: &[],
        category: "Edit",
        summary: "Atomically create or overwrite a file (from --content or stdin)",
        usage: "lsh write [options] <path>",
        options: &[
            ("--content <TEXT>", "File content (reads stdin if omitted)"),
            ("--sha256 <HASH>", "Optimistic lock: fail if existing file sha256 differs"),
            ("--backup", "Save a `.bak` copy before overwriting"),
        ],
        examples: &[
            "lsh write --content \"hello\\n\" notes.txt",
            "echo \"hi\" | lsh write notes.txt",
        ],
        notes: "",
    },
    CommandSpec {
        name: "edit",
        aliases: &[],
        category: "Edit",
        summary: "Edit a UTF-8 file by string replace or line range (preserves CRLF/LF)",
        usage: "lsh edit [--mode replace|lines] [options] <path>",
        options: &[
            ("--mode <replace|lines>", "Edit mode (default: replace)"),
            ("--old <TEXT>", "Text to find (replace mode)"),
            ("--new <TEXT>", "Replacement text (replace mode)"),
            ("--all, --replace-all", "Replace all occurrences (replace mode)"),
            ("--start <N>", "1-based start line (lines mode)"),
            ("--end <N>", "1-based inclusive end line (lines mode)"),
            ("--content <TEXT>", "Replacement lines (lines mode)"),
            ("--sha256 <HASH>", "Optimistic lock against current file sha256"),
            ("--dry-run", "Preview diff without modifying the file"),
            ("--backup", "Save a `.bak` copy before writing"),
        ],
        examples: &[
            "lsh edit --old \"foo\" --new \"bar\" src/main.rs",
            "lsh edit --mode lines --start 10 --end 12 --content \"let x = 1;\" src/main.rs",
        ],
        notes: "Refuses to edit non-UTF-8 / binary files to avoid data corruption.",
    },
    CommandSpec {
        name: "rm",
        aliases: &[],
        category: "Edit",
        summary: "Delete file(s) or directories (unlinks symlinks safely; blocks roots)",
        usage: "lsh rm <path> [path...]",
        options: &[],
        examples: &["lsh rm temp.txt build_tmp/"],
        notes: "Refuses to delete filesystem root, sandbox root, or current working directory.",
    },
    CommandSpec {
        name: "cp",
        aliases: &[],
        category: "Edit",
        summary: "Copy a file or directory recursively",
        usage: "lsh cp <src> <dst>",
        options: &[],
        examples: &["lsh cp config.example.toml config.toml"],
        notes: "Blocks copying a directory into itself and skips directory symlinks.",
    },
    CommandSpec {
        name: "mv",
        aliases: &[],
        category: "Edit",
        summary: "Move or rename a file or directory",
        usage: "lsh mv <src> <dst>",
        options: &[],
        examples: &["lsh mv old_name.rs new_name.rs"],
        notes: "",
    },
    CommandSpec {
        name: "mkdir",
        aliases: &[],
        category: "Edit",
        summary: "Create one or more directories (including parents)",
        usage: "lsh mkdir <path> [path...]",
        options: &[],
        examples: &["lsh mkdir src/utils tests/fixtures"],
        notes: "",
    },
    CommandSpec {
        name: "patch",
        aliases: &[],
        category: "Edit",
        summary: "Atomically validate (`git apply --check`) and apply a unified diff",
        usage: "lsh patch [options] [patch-file]",
        options: &[
            ("-f, --file <PATH>", "Read unified diff from file (else stdin)"),
            ("--dry-run, --check", "Validate patch without modifying files"),
            ("-R, --reverse", "Apply patch in reverse"),
            ("-3, --3way", "Fall back to 3-way merge"),
            ("-p <N>", "Strip N leading path components (default: 1)"),
        ],
        examples: &["lsh patch --dry-run fix.diff", "git diff | lsh patch -R"],
        notes: "",
    },
    // ---- Exec ----
    CommandSpec {
        name: "batch",
        aliases: &[],
        category: "Exec",
        summary: "Run multiple @directive steps (or JSON array) in one call",
        usage: "lsh batch [options] [\"@step1\" \"@step2\" ...]  (or pipe via stdin)",
        options: &[
            ("--full", "Bypass per-step JS filters and 16K cap"),
            ("--max-chars <N>", "Override per-step inline character budget"),
            ("--json", "Emit structured JSON step results"),
        ],
        examples: &[
            "lsh batch \"@ctx\" \"@grep TODO src\" \"@cat Cargo.toml:1-30\"",
            "printf \"@tree -d 2\\n@test\\n\" | lsh batch",
        ],
        notes: "Supported @ops: @ctx, @map, @tree, @ls, @find, @grep, @cat, @stat, @which, @sysinfo, @history, @build, @test, @run.\nRead-only steps continue on error; mutating/exec steps stop on first failure.",
    },
    CommandSpec {
        name: "check",
        aliases: &[],
        category: "Exec",
        summary: "Run one or more shell test cases in parallel and summarize pass/fail",
        usage: "lsh check [\"label::command\" | \"command\"] ...",
        options: &[],
        examples: &["lsh check \"fmt::cargo fmt --check\" \"test::cargo test\""],
        notes: "",
    },
    CommandSpec {
        name: "build",
        aliases: &[],
        category: "Exec",
        summary: "Auto-detect project type and run its build command with denoising",
        usage: "lsh build [extra-args...]",
        options: &[],
        examples: &["lsh build", "lsh build --release"],
        notes: "",
    },
    CommandSpec {
        name: "test",
        aliases: &[],
        category: "Exec",
        summary: "Auto-detect project type and run its test command with denoising",
        usage: "lsh test [extra-args...]",
        options: &[],
        examples: &["lsh test", "lsh test core_tests"],
        notes: "",
    },
    CommandSpec {
        name: "run",
        aliases: &["exec"],
        category: "Exec",
        summary: "Run any shell command with 3-layer denoising, JS filters & history archive",
        usage: "lsh [global-options] run <command...>\n  lsh [global-options] <any-shell-command...>",
        options: &[
            ("(global) --full", "Bypass JS filters and 16K cap"),
            ("(global) --timeout <sec>", "Command timeout in seconds"),
            ("(global) --shell <name>", "Shell override (auto|pwsh|powershell|cmd|bash|sh)"),
            ("(global) --tail/--head/--grep/--fuzzy", "First-call output view"),
        ],
        examples: &[
            "lsh cargo test",
            "lsh --grep error cargo build",
            "lsh --full run git log -n 5",
        ],
        notes: "Global options must appear BEFORE the command name.",
    },
    // ---- Meta ----
    CommandSpec {
        name: "history",
        aliases: &[],
        category: "Meta",
        summary: "Query archived full command outputs by history_id",
        usage: "lsh history <list|tail|head|grep|cat|full> [options] [history_id]",
        options: &[
            ("list [-n N]", "List recent archived outputs (default: 20)"),
            ("tail [-n N] [-n|--line-numbers] <id>", "Last N lines (default: 80)"),
            ("head [-n N] [--line-numbers] <id>", "First N lines (default: 80)"),
            ("grep [-i] [-F] [-E] [-C N] [-m N] <pat> <id>", "Search archived output"),
            ("cat [-s N] [-e N] [-n] <id>", "Read line slice [start..=end]"),
            ("full [-n] [--full] <id>", "Print full archived output"),
        ],
        examples: &[
            "lsh history list -n 10",
            "lsh history grep -i error <history_id>",
            "lsh history cat -s 100 -e 160 <history_id>",
        ],
        notes: "Passing a bare `<history_id>` defaults to `tail 80`.",
    },
    CommandSpec {
        name: "stats",
        aliases: &[],
        category: "Meta",
        summary: "Show bytes/calls/token savings table over recent days",
        usage: "lsh stats [options]",
        options: &[
            ("-d, --days <N>", "Lookback window in days (default: 7)"),
            ("--json", "Emit JSON statistics"),
        ],
        examples: &["lsh stats", "lsh stats -d 30", "lsh stats --json"],
        notes: "",
    },
    CommandSpec {
        name: "feedback",
        aliases: &[],
        category: "Meta",
        summary: "Append an issue/suggestion note to ~/.lsh/feedback.jsonl",
        usage: "lsh feedback \"<message>\"  (or pipe via stdin)",
        options: &[],
        examples: &["lsh feedback \"cargo.js hid panic backtrace\""],
        notes: "",
    },
    CommandSpec {
        name: "init",
        aliases: &[],
        category: "Meta",
        summary: "Install or print the evergreen lsh agent rule card",
        usage: "lsh init [--target <agent>] [--dry-run]\n  lsh init [antigravity|claude|cursor|codex|gemini|print] [--dry-run]",
        options: &[
            ("-t, --target <AGENT>", "Target agent rule file (default: print)"),
            ("--dry-run", "Preview destination path & content without writing"),
        ],
        examples: &[
            "lsh init --target codex",
            "lsh init --target cursor --dry-run",
            "lsh init claude",
            "lsh init print",
        ],
        notes: "Targets:\n  print        Print rule card to stdout (default)\n  codex        ./AGENTS.md\n  cursor       ./.cursor/rules/lsh.mdc\n  claude       ~/.claude/CLAUDE.md\n  gemini       ~/.gemini/GEMINI.md\n  antigravity  ~/.gemini/config/rules/lsh.md",
    },
    CommandSpec {
        name: "filter",
        aliases: &[],
        category: "Meta",
        summary: "Test or install custom QuickJS output filter scripts",
        usage: "lsh filter test <script.js> --cmd \"<cmd>\" [--exit N] [--input <file>]\n  lsh filter install <script.js> [--local]",
        options: &[
            ("--cmd <CMD>", "Simulated command string (filter test)"),
            ("--exit <N>", "Simulated exit code (filter test, default: 0)"),
            ("-i, --input <FILE>", "Read raw output from file instead of stdin (filter test)"),
            ("--local", "Install into ./.lsh/filters/ instead of ~/.lsh/filters/"),
        ],
        examples: &[
            "lsh filter test mytool.js --cmd \"mytool build\" -i sample.log",
            "lsh filter install mytool.js --local",
        ],
        notes: "Filter priority: .lsh/filters/*.js > ~/.lsh/filters/*.js > embedded.",
    },
    CommandSpec {
        name: "mcp",
        aliases: &[],
        category: "Meta",
        summary: "Start stdio / Streamable HTTP MCP server or manage OAuth clients",
        usage: "lsh mcp [options]\n  lsh mcp --http <addr> [options]\n  lsh mcp clients <list|revoke <id|all>> [--store <path>]",
        options: &[
            ("--root <dir>", "Hard workspace sandbox root (default: cwd)"),
            ("--readonly", "Hide & reject lsh_patch and lsh_run"),
            ("--exec-allow <rules>", "Comma-separated allowed command prefixes/regexes"),
            ("--exec-deny <rules>", "Comma-separated denied command prefixes/regexes"),
            ("--http <addr>", "Bind Streamable HTTP on <addr>"),
            ("--oauth", "Enable OAuth 2.1 Authorization Server"),
            ("--public-url <url>", "Public base URL (https:// required for non-loopback)"),
            ("--tls-cert / --tls-key", "TLS certificate & private key PEM"),
            ("--trust-reverse-proxy", "Allow HTTP behind TLS-terminating reverse proxy"),
            ("--oidc-issuer / --oidc-jwks-url / --oidc-audience", "External OIDC JWT verification"),
            ("--oauth-allow-sub <subs>", "Comma-separated allowed JWT subjects"),
            ("--no-initial-handshake", "Start with pairing window closed"),
            ("--handshake-ttl <secs>", "Pairing window TTL in seconds (default: 120)"),
            ("--allow-origin <origin>", "Additional allowed Origin header"),
            ("--rate-limit <rpm>", "Max requests per minute per client IP (default: 120)"),
            ("--max-concurrent <n>", "Max concurrent tool executions (default: 16)"),
            ("--store <path>", "Custom authorized clients store path"),
            ("--no-repl", "Disable interactive stdin REPL in HTTP mode"),
        ],
        examples: &[
            "lsh mcp --root C:\\work\\repo",
            "lsh mcp --http 127.0.0.1:8787 --oauth",
            "lsh mcp clients list",
        ],
        notes: "",
    },
    CommandSpec {
        name: "agent-guide",
        aliases: &[],
        category: "Meta",
        summary: "Print the embedded evergreen AGENT_USAGE.md guide",
        usage: "lsh agent-guide",
        options: &[],
        examples: &["lsh agent-guide"],
        notes: "",
    },
    CommandSpec {
        name: "status",
        aliases: &["health"],
        category: "Meta",
        summary: "Show lsh health status and host environment info",
        usage: "lsh status",
        options: &[],
        examples: &["lsh status", "lsh --json health"],
        notes: "",
    },
    CommandSpec {
        name: "version",
        aliases: &["-v", "--version"],
        category: "Meta",
        summary: "Print lsh version and edition (mcp / nomcp)",
        usage: "lsh version | lsh --version",
        options: &[],
        examples: &["lsh --version", "lsh --json version"],
        notes: "",
    },
    CommandSpec {
        name: "help",
        aliases: &["-h", "--help"],
        category: "Meta",
        summary: "Show global help or detailed help for a specific command",
        usage: "lsh help [command]\n  lsh <command> --help",
        options: &[],
        examples: &["lsh --help", "lsh help init", "lsh grep --help"],
        notes: "",
    },
];

pub fn find_command(name: &str) -> Option<&'static CommandSpec> {
    let lower = name.to_ascii_lowercase();
    COMMANDS.iter().find(|spec| {
        spec.name == lower || spec.aliases.iter().any(|&alias| alias == lower)
    })
}

/// True if `-h` or `--help` appears in `args` before any `--` sentinel.
pub fn is_help_flag(args: &[String]) -> bool {
    for a in args {
        if a == "--" {
            return false;
        }
        if a == "-h" || a == "--help" {
            return true;
        }
    }
    false
}

pub fn format_global_help() -> String {
    let mut out = format!(
        "lsh {} — Cross-Language Agent-Native Local Shell\n\
\n\
Usage:\n\
  lsh [global-options] <command> [args...]\n\
  lsh [global-options] <any-shell-command...>\n\
  lsh help <command> | lsh <command> --help\n\
\n\
Global Options:\n\
  --cwd <dir>            Working directory\n\
  --full                 Bypass JS filters and 16K cap (raw output)\n\
  --max-chars <N>        Override inline output budget (default 16384)\n\
  --readonly             Disable mutating filesystem & shell commands\n\
  --json                 Structured JSON output\n\
  --shell <name>         Shell (auto|pwsh|powershell|cmd|bash|sh)\n\
  --env KEY=VAL          Extra environment variable\n\
  --timeout <sec>        Command timeout in seconds\n\
  --history-dir <dir>    Override offline history directory\n\
  --tail N | --head N | --grep PAT | --fuzzy Q | --view SPEC\n\
\n\
Built-in Commands (run `lsh <command> --help` for options & examples):\n",
        CLI_VERSION
    );

    for &cat in CATEGORIES {
        out.push_str(&format!("\n  [{}]\n", cat));
        for spec in COMMANDS.iter().filter(|s| s.category == cat) {
            let label = if spec.aliases.is_empty() {
                spec.name.to_string()
            } else {
                format!("{} ({})", spec.name, spec.aliases.join(", "))
            };
            out.push_str(&format!("    {:<20} {}\n", label, spec.summary));
        }
    }

    out.push_str(
        "\nFilters (priority-ordered QuickJS chain, embedded defaults):\n\
  .lsh/filters/*.js > ~/.lsh/filters/*.js > embedded (fallbacks: builtin.js, default.js)\n\
  Use `lsh filter --help` to test or install custom filters.\n",
    );
    out
}

pub fn format_command_help(spec: &CommandSpec) -> String {
    let mut out = format!("lsh {} — {}\n", spec.name, spec.summary);
    if !spec.aliases.is_empty() {
        out.push_str(&format!("Aliases: {}\n", spec.aliases.join(", ")));
    }
    out.push_str(&format!("\nUsage:\n  {}\n", spec.usage));

    if !spec.options.is_empty() {
        out.push_str("\nOptions:\n");
        let max_w = spec
            .options
            .iter()
            .map(|(f, _)| f.len())
            .max()
            .unwrap_or(0)
            .clamp(12, 34);
        for (flag, desc) in spec.options {
            out.push_str(&format!("  {:<width$}  {}\n", flag, desc, width = max_w));
        }
    }

    if !spec.notes.is_empty() {
        out.push_str(&format!("\nNotes:\n{}\n", spec.notes));
    }

    if !spec.examples.is_empty() {
        out.push_str("\nExamples:\n");
        for ex in spec.examples {
            out.push_str(&format!("  {}\n", ex));
        }
    }

    out
}
