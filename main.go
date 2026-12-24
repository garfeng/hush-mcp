package main

import (
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"strconv"
	"strings"
)

type GlobalOptions struct {
	TextMode    bool
	FullOutput  bool
	ReadOnly    bool
	MaxChars    int
	Shell       string
	Cwd         string
	Filter      string
	JobTimeout  int
	Sync        bool
	Env         []string
	HistoryDir  string
	View        ViewOptions
	JSONMode    bool
	ShowHelp    bool
	ShowVersion bool
}

func main() {
	os.Exit(run(os.Args[1:]))
}

const (
	topCmdHelp       = "help"
	topCmdVersion    = "version"
	topCmdAgentGuide = "agent-guide"
	topCmdStatus     = "status"
	topCmdInit       = "init"
	topCmdStats      = "stats"
	topCmdFilter     = "filter"
	topCmdMCP        = "mcp"
	topCmdExec       = "exec"
	topCmdRun        = "run"
)

var topLevelRegistry map[string]func(opts *GlobalOptions, args []string) int

func init() {
	topLevelRegistry = map[string]func(opts *GlobalOptions, args []string) int{
		topCmdHelp:       func(*GlobalOptions, []string) int { printUsage(); return 0 },
		topCmdVersion:    func(*GlobalOptions, []string) int { fmt.Printf("lsh %s (local)\n", cliVersion); return 0 },
		topCmdAgentGuide: func(*GlobalOptions, []string) int { printAgentGuide(); return 0 },
		topCmdStatus:     func(opts *GlobalOptions, _ []string) int { return cmdStatus(opts) },
		topCmdInit:       cmdInit,
		topCmdStats:      cmdStats,
		topCmdFilter:     cmdFilter,
		topCmdMCP:        cmdMCP,
	}
}

func run(args []string) int {
	opts, rest, err := parseGlobal(args)
	if err != nil {
		printError(nil, err)
		return 2
	}
	if opts.ShowHelp {
		printUsage()
		return 0
	}
	if opts.ShowVersion {
		fmt.Printf("lsh %s (local)\n", cliVersion)
		return 0
	}
	if len(rest) == 0 {
		printQuickHelp()
		return 0
	}
	cmd := rest[0]
	if handler, ok := topLevelRegistry[cmd]; ok {
		return handler(opts, rest[1:])
	}

	if handled, code := tryRunLocalHistory(opts, cmd, rest[1:]); handled {
		return code
	}

	c := NewLocalClient(opts.Cwd, opts.TextMode, opts.JSONMode)

	if cmd == topCmdExec || cmd == topCmdRun {
		if opts.ReadOnly {
			return failError(c, &APIError{Code: "READONLY_MODE", Message: fmt.Sprintf("command %q is blocked in --readonly mode", cmd)})
		}
		return runWrappedShell(c, opts, rest[1:])
	}
	if handled, code := runBuiltin(c, opts, cmd, rest[1:]); handled {
		return code
	}
	if opts.ReadOnly {
		return failError(c, &APIError{Code: "READONLY_MODE", Message: fmt.Sprintf("shell command %q is blocked in --readonly mode", cmd)})
	}
	// Any unrecognized command (dotnet, git, pwsh, npm, ...) is appended to the shell bridge request.
	return runWrappedShell(c, opts, rest)
}

func cmdStatus(opts *GlobalOptions) int {
	c := NewLocalClient(opts.Cwd, opts.TextMode, opts.JSONMode)
	cwd := c.localBaseCwd()
	if opts.JSONMode {
		printJSON(map[string]any{"mode": "local", "cwd": cwd, "version": cliVersion})
	} else {
		fmt.Printf("mode: local (cwd=%s)\n", cwd)
	}
	return 0
}

func parseGlobal(args []string) (*GlobalOptions, []string, error) {
	opts := &GlobalOptions{
		JobTimeout: -1,
		ReadOnly:    isTruthyEnv(os.Getenv("LSH_READONLY")),
		Filter:      firstNonEmpty(os.Getenv("LSH_FILTER"), os.Getenv("LMCP_FILTER")),
		Shell:       firstNonEmpty(os.Getenv("LSH_SHELL"), os.Getenv("LMCP_SHELL")),
		Cwd:         firstNonEmpty(os.Getenv("LSH_CWD"), os.Getenv("LMCP_CWD")),
		HistoryDir:  firstNonEmpty(os.Getenv("LSH_HISTORY_DIR"), os.Getenv("LMCP_HISTORY_DIR")),
		View:        ViewOptions{Context: -1},
	}
	setView := func(v ViewOptions) error {
		if opts.View.Mode != "" {
			return usageErr("only one of --view/--tail/--head/--grep/--fuzzy may be specified")
		}
		// Preserve modifier flags (-E/-F/-i/-C/--view-limit) that appeared before the view flag.
		v.Regex = v.Regex || opts.View.Regex
		v.Fixed = v.Fixed || opts.View.Fixed
		v.IgnoreCase = v.IgnoreCase || opts.View.IgnoreCase
		if v.Context < 0 {
			v.Context = opts.View.Context
		}
		if v.Limit == 0 {
			v.Limit = opts.View.Limit
		}
		opts.View = v
		return nil
	}
	i := 0
	for i < len(args) {
		a := args[i]
		if a == "--" {
			i++
			break
		}
		if a == "-" || !strings.HasPrefix(a, "-") {
			break
		}
		name, inlineVal, hasInline := a, "", false
		if eq := strings.IndexByte(a, '='); eq >= 0 {
			name, inlineVal, hasInline = a[:eq], a[eq+1:], true
		}
		needValue := func() (string, error) {
			if hasInline {
				return inlineVal, nil
			}
			i++
			if i >= len(args) {
				return "", usageErr("option %s requires a value", name)
			}
			return args[i], nil
		}
		switch name {
		case "-h", "--help":
			opts.ShowHelp = true
		case "-v", "--version":
			opts.ShowVersion = true
		case "--text", "--raw":
			opts.TextMode = true
			opts.JSONMode = false
		case "--full", "--no-truncate":
			opts.FullOutput = true
		case "--readonly", "--read-only":
			opts.ReadOnly = true
		case "--max-chars":
			v, err := needValue()
			if err != nil {
				return nil, nil, err
			}
			n, err := strconv.Atoi(v)
			if err != nil || n <= 0 {
				return nil, nil, usageErr("--max-chars requires a positive integer")
			}
			opts.MaxChars = n
		case "--json":
			opts.TextMode = false
			opts.JSONMode = true
		case "--sync":
			opts.Sync = true
		case "--cwd":
			v, err := needValue()
			if err != nil {
				return nil, nil, err
			}
			opts.Cwd = v
		case "--history-dir":
			v, err := needValue()
			if err != nil {
				return nil, nil, err
			}
			opts.HistoryDir = v
		case "--view":
			v, err := needValue()
			if err != nil {
				return nil, nil, err
			}
			parsed, err := parseViewSpec(v)
			if err != nil {
				return nil, nil, err
			}
			if err := setView(parsed); err != nil {
				return nil, nil, err
			}
		case "--tail", "--head":
			v, err := needValue()
			if err != nil {
				return nil, nil, err
			}
			n, err := strconv.Atoi(v)
			if err != nil || n <= 0 {
				return nil, nil, usageErr("%s requires a positive line count", name)
			}
			if err := setView(ViewOptions{Mode: strings.TrimPrefix(name, "--"), Lines: n, Context: -1}); err != nil {
				return nil, nil, err
			}
		case "--grep":
			v, err := needValue()
			if err != nil {
				return nil, nil, err
			}
			if v == "" {
				return nil, nil, usageErr("--grep requires a non-empty pattern")
			}
			if err := setView(ViewOptions{Mode: "grep", Pattern: v, Context: -1}); err != nil {
				return nil, nil, err
			}
		case "--fuzzy":
			v, err := needValue()
			if err != nil {
				return nil, nil, err
			}
			if strings.TrimSpace(v) == "" {
				return nil, nil, usageErr("--fuzzy requires non-empty search text")
			}
			if err := setView(ViewOptions{Mode: "fuzzy", Fuzzy: v, Context: -1}); err != nil {
				return nil, nil, err
			}
		case "-E", "--grep-regex":
			opts.View.Regex = true
			opts.View.Fixed = false
		case "-F", "--fixed-strings":
			opts.View.Fixed = true
			opts.View.Regex = false
		case "-i", "--ignore-case":
			opts.View.IgnoreCase = true
		case "-C", "--context":
			v, err := needValue()
			if err != nil {
				return nil, nil, err
			}
			n, err := strconv.Atoi(v)
			if err != nil || n < 0 || n > 5 {
				return nil, nil, usageErr("--context must be an integer between 0 and 5")
			}
			opts.View.Context = n
		case "--view-limit":
			v, err := needValue()
			if err != nil {
				return nil, nil, err
			}
			n, err := strconv.Atoi(v)
			if err != nil || n <= 0 {
				return nil, nil, usageErr("--view-limit must be a positive integer")
			}
			opts.View.Limit = n
		case "--shell":
			v, err := needValue()
			if err != nil {
				return nil, nil, err
			}
			opts.Shell = v
		case "--filter":
			v, err := needValue()
			if err != nil {
				return nil, nil, err
			}
			opts.Filter = v
		case "--env":
			v, err := needValue()
			if err != nil {
				return nil, nil, err
			}
			opts.Env = append(opts.Env, v)
		case "--job-timeout", "--timeout":
			v, err := needValue()
			if err != nil {
				return nil, nil, err
			}
			n, err := strconv.Atoi(v)
			if err != nil || n < 0 {
				return nil, nil, usageErr("--job-timeout must be a non-negative integer (seconds)")
			}
			opts.JobTimeout = n
		default:
			return nil, nil, usageErr("unknown global option %s (put `--` before a command that starts with '-')", name)
		}
		i++
	}
	if opts.View.Mode == "" && (opts.View.Regex || opts.View.Fixed || opts.View.IgnoreCase || opts.View.Context >= 0 || opts.View.Limit > 0) {
		return nil, nil, usageErr("-E/--grep-regex, -F/--fixed-strings, -i/--ignore-case, -C/--context and --view-limit require --grep/--fuzzy/--view")
	}
	if opts.View.Mode == "grep" {
		if opts.View.Context < 0 {
			opts.View.Context = 2
		}
	} else if opts.View.Mode == "fuzzy" {
		if opts.View.Context < 0 {
			opts.View.Context = 1
		}
	}
	return opts, args[i:], nil
}

// ---- output helpers --------------------------------------------------------

func (c *Client) emit(data map[string]any, textFn func(map[string]any)) {
	// Default (neither --text nor --json): concise plain/Markdown output for agents.
	// --json keeps the full structured object for scripts/tests/debugging.
	if c.JSONMode || textFn == nil {
		printJSON(data)
		return
	}
	textFn(data)
}

func printJSON(v any) {
	printJSONTo(os.Stdout, v)
}

func printJSONTo(w io.Writer, v any) {
	b, err := json.MarshalIndent(v, "", "  ")
	if err != nil {
		fmt.Fprintln(os.Stderr, "failed to encode JSON output:", err)
		return
	}
	fmt.Fprintln(w, string(b))
}

func failError(c *Client, err error) int {
	printError(c, err)
	if errors.Is(err, errUsage) {
		return 2
	}
	return 1
}

func printError(c *Client, err error) {
	jsonMode := c != nil && c.JSONMode
	var ae *APIError
	if errors.As(err, &ae) {
		if jsonMode {
			printJSONTo(os.Stderr, map[string]any{"ok": false, "error": ae})
		} else {
			fmt.Fprintf(os.Stderr, "error %s: %s\n", ae.Code, ae.Message)
			if ae.Hint != "" {
				fmt.Fprintln(os.Stderr, "hint:", ae.Hint)
			}
		}
		return
	}
	if jsonMode {
		printJSONTo(os.Stderr, map[string]any{"ok": false, "error": map[string]any{"code": "CLI_ERROR", "message": err.Error()}})
	} else {
		fmt.Fprintln(os.Stderr, "error:", err)
	}
}

// printQuickHelp is shown when lsh is invoked with no arguments at all.
func printQuickHelp() {
	fmt.Print(`lsh ` + cliVersion + ` - Pure Local Agent Shell (quick help)

Run:       lsh [options] <command> [args...]
Examples:  lsh --cwd D:\Proj dotnet build -c Release
           lsh --cwd D:\Proj --tail 80 dotnet build
           lsh --cwd D:\Proj --grep "error CS" -E -C 2 dotnet build
           lsh --cwd D:\Proj --fuzzy "failed tests errors" dotnet test
           lsh --cwd D:\Proj --view "tail:80" dotnet build
Options (before command): --full (disable denoising/truncation), --readonly, --max-chars N,
           --shell pwsh|powershell|cmd, --job-timeout SEC, --env K=V, --text, --json
Batch/Cfg: lsh batch [--full] [--json] (stdin @directives) | lsh init --target <agent>
           lsh filter test|install ... | lsh stats [--days N] [--json]
MCP:       lsh mcp [--readonly] [--root DIR] | lsh mcp --http <addr> --root <dir> --public-url <https://...>
           lsh mcp clients [list | revoke <client_id|all>]
Files:     lsh tree [dir] | ls [path] | find [--fuzzy Q] [-t file|dir|any] [-d N] [glob] [dir]
           lsh cat <file[:start-end]> | head -n N <file> | tail -n N <file> | grep [-i] [-l] [-F] <pattern> <dir>
           lsh patch [--dry-run] [-R] [--file diff] (atomic git apply) | rm/cp/mv/mkdir
Truncated: head+tail kept with omission count + history_id; read local history OFFLINE:
           lsh history tail -n 80 <history_id> | lsh history grep -C 2 "pattern" <history_id> | lsh history full <history_id>
More:      lsh agent-guide   (short usage card for LLM agents)
           lsh --help        (full reference)    lsh status
`)
}

func printUsage() {
	fmt.Print(`lsh ` + cliVersion + ` - Pure Local Agent Shell

QUICK START (give models the short card from "lsh agent-guide"):
  lsh --cwd D:\Proj dotnet build -c Release            run any command (one call)
  lsh --cwd D:\Proj --tail 80 dotnet build             first-call view: last 80 lines
  lsh --cwd D:\Proj --grep "error CS" -E -C 2 dotnet build
  lsh --cwd D:\Proj --fuzzy "failed tests errors" dotnet test
  lsh --cwd D:\Proj --view "tail:80" dotnet build      single-parameter view form
  lsh history grep -C 2 "CS8618" <history_id>          offline local history read
  (view options MUST come before the wrapped command)

Mode:
  Pure local in-process execution (no daemon, no remote pairing, no network).
  status                show local cwd and version
  --history-dir DIR     local history directory (env LSH_HISTORY_DIR / LMCP_HISTORY_DIR)

Output ownership:
  Commands run locally in-process. When output exceeds 16K characters (override with --max-chars N),
  the complete output is saved to local history and head+tail lines are returned with an explicit
  omission banner. Pass --full (or --no-truncate) to disable denoising and truncation completely.
  The follow-up history commands are local-only and offline.

First-call output view (ONE invocation, no second call needed; applies to wrapped shell commands):
  --full, --no-truncate  return complete raw output without denoising or truncation
  --readonly             read-only sandbox (also LSH_READONLY=1); blocks @run/@build/@test/patch/write/rm
  --max-chars N          override inline character cap (default 16384)
  --tail N               return the last N lines of the full output
  --head N               return the first N lines of the full output
  --grep PATTERN         return matching lines + context (default -C 2); add -E for regex, -i ignore case
  --fuzzy TEXT           deterministic fuzzy search over lines (keywords + error synonyms, ranked top matches)
  --view SPEC            single-parameter form: tail:N | head:N | grep:PATTERN | fuzzy:TEXT
  -E, --grep-regex       treat --grep pattern as a regular expression
  -i, --ignore-case      case-insensitive --grep / history grep
  -C, --context N        context lines for grep/fuzzy views (0-5)
  --view-limit N         maximum matching lines for grep/fuzzy views
      Examples:
        lsh --cwd D:\Proj --tail 80 dotnet build -c Release
        lsh --cwd D:\Proj --full python report.py
        lsh --cwd D:\Proj --grep "error CS|Failed" -E -C 2 dotnet test
        lsh --cwd D:\Proj --fuzzy "failed tests and compile errors" dotnet test
        lsh --cwd D:\Proj --view "grep:CS8618" dotnet build

Shell wrapping (default for any unknown command):
  [--shell pwsh|powershell|cmd] [--cwd DIR] [--filter raw|auto|strict] [--full] [--max-chars N]
  [--job-timeout SEC] [--env K=V] [--sync] <command> [args...]
      Examples:
        lsh --cwd D:\Proj dotnet test
        lsh --sync --shell pwsh "Write-Output 'hello'"
        lsh exec grep -n foo file.txt          (force shell even if name matches a built-in)

Local history commands (offline, operate on the local history files saved by the CLI):
  history tail [-n N] <history_id>             last N lines (default 50)
  history head [-n N] <history_id>             first N lines (default 50)
  history grep [-E] [-C N] [--limit N] <pattern> <history_id>
  history cat [--offset N --lines N] <history_id>
  history full <history_id>                    force the complete stored output
  history list                                 list local history entries
  Direct aliases also work: "lsh tail <history_id>", "lsh grep <pattern> <history_id>", "lsh head <history_id>",
  "lsh cat <history_id>", "lsh full <history_id>".

Built-in local commands:
  ctx [--depth N] [--max-chars N] [dir]          1-call workspace snapshot (tree + key files)
  map [--depth N] [--max-files N] [dir]          1-call skeletal symbol map (large repos)
  tree [-d N] [--dirs-only] [dir]                compact directory tree
  build / test [extra-args]                      auto-detect project build/test with error source context
  batch [--full] [--json] '<@script>'            1-call single-line read/exec pipeline (no batch writes)
  init --target <agent> [--dry-run]              inject compact rule (claude|cursor|codex|antigravity|gemini|print)
  stats [--days N] [--json]                      show token savings, turns saved, and top denoised commands
  mcp [--readonly] [--root DIR]                  run local stdio MCP server (5 orthogonal tools, zero network)
  mcp --http <addr> --root <dir> --public-url <https://...>  run remote Streamable HTTP MCP + OAuth 2.1 server
  mcp clients [list | revoke <client_id|all>]    list or revoke persisted MCP OAuth clients
  filter test <script.js> [--cmd C] [--exit-code N] [--file F]  test custom JS output filter
  filter install [file.js|file.toml...] [--from DIR] [--force]  install filters to ~/.lsh/filters/
  patch [--dry-run] [-R] [--3way] [--file F]     atomic unified diff apply via git apply (--check first)
  check '<json-spec>'                            1-call declarative test matrix (0 temp files)
  cat [--start N] [--end N] <file[:s-e]>         read file or line slice
  head [-n N] <file>                             first N lines (default 50)
  tail [-n N] <file>                             last N lines (default 50)
  grep [-i] [-l] [-F] [-C N] [--limit N] <pat> [dir|file]  regex by default (-F for literal)
  ls [--depth N] [--hidden] [--limit N] [path]   list directory
  find [--fuzzy Q] [-t file|dir|any] [-d N] [glob] [dir]   find files/dirs
  rm [--permanent] <path>...                     delete (Recycle Bin by default)

Output:
  Default = auto-denoised concise text for agents (First-Match-Wins: .lsh/filters/*.js / .lsh.toml -> ~/.lsh/filters/* -> generic denoiser):
      exit_code: N
      output: filtered | filtered_truncated | full | truncated
      <summary line> + <denoised output or fenced raw output with --full>
    File commands print plain content (cat/head/tail), paths (ls/find), matches (grep), diffs (edit).
  --text / --raw = bare command text only (no metadata/header); --json = full structured JSON (scripts/tests/debug).
  Shell commands exit with the wrapped command's exit code (124 on timeout, 137 if killed).
`)
}
