package main

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
)

const lshCompactRuleBody = `# lsh (Agent-Native Local Shell)
Use ` + "`lsh`" + ` for fast local exploration, multi-step batching, and denoised build/test output.
1. ` + "`lsh ctx [dir]`" + ` — project tree + key files (auto-includes skeletal ` + "`map`" + ` on large repos).
2. Batch read/exec in 1 call via stdin (` + "`@' ... '@ | lsh batch`" + ` or ` + "`lsh batch \"@ls src\" \"@grep foo src\"`" + `):
` + "```text" + `
@tree src -d 2
@find Config -t file src
@grep -i -l "Handler" src/App*.cs
@cat src/A.cs:1-120 src/B.cs:80-200
@run --tail 80 python scripts/stats.py
@build
@test
` + "```" + `
- Read-only steps continue on error and share the 16K per-step budget; ` + "`@ls`" + ` defaults to depth 1.
- ` + "`@grep`" + ` supports path globs (` + "`dir/Foo*.cs`" + `) and auto-falls back to literal on invalid regex; ` + "`@find`" + ` bare words match substrings.
- Build/test/run output is auto-denoised; pass ` + "`--full`" + ` (before or after ` + "`batch`" + `) for raw output, or use ` + "`lsh history tail|grep|full <id>`" + `.
- Custom filters: ` + "`.lsh/filters/*.js`" + ` / ` + "`.lsh.toml`" + ` or ` + "`~/.lsh/filters/`" + ` (test: ` + "`lsh filter test <js>`" + `, install: ` + "`lsh filter install <js|toml>`" + `).
- Atomic edits: ` + "`lsh patch [--dry-run] [--file diff | stdin]`" + ` (or host native edit tools).`

const (
	targetAntigravity = "antigravity"
	targetCursor      = "cursor"
	targetClaude      = "claude"
	targetCodex       = "codex"
	targetGemini      = "gemini"
	targetPrint       = "print"
)

type initTargetSpec struct {
	Prefix      string
	Suffix      string
	MergeMarked bool
	ResolvePath func(cwd string) (string, error)
}

var initTargetRegistry map[string]initTargetSpec

func init() {
	homeJoin := func(parts ...string) func(string) (string, error) {
		return func(string) (string, error) {
			home, _ := os.UserHomeDir()
			if home == "" {
				return "", fmt.Errorf("cannot resolve user home directory")
			}
			all := append([]string{home}, parts...)
			return filepath.Join(all...), nil
		}
	}
	cwdJoin := func(parts ...string) func(string) (string, error) {
		return func(cwd string) (string, error) {
			base := cwd
			if base == "" {
				base, _ = os.Getwd()
			}
			all := append([]string{base}, parts...)
			return filepath.Join(all...), nil
		}
	}
	markedSpec := func(resolve func(string) (string, error)) initTargetSpec {
		return initTargetSpec{
			Prefix:      "<!-- lsh:start -->\n",
			Suffix:      "\n<!-- lsh:end -->\n",
			MergeMarked: true,
			ResolvePath: resolve,
		}
	}

	initTargetRegistry = map[string]initTargetSpec{
		targetAntigravity: {
			Prefix:      "---\ntrigger: always_on\n---\n\n",
			Suffix:      "\n",
			ResolvePath: homeJoin(".gemini", "config", "rules", "lsh.md"),
		},
		targetCursor: {
			Prefix:      "---\ndescription: lsh agent-native shell workflow\nalwaysApply: true\n---\n\n",
			Suffix:      "\n",
			ResolvePath: cwdJoin(".cursor", "rules", "lsh.mdc"),
		},
		targetClaude: markedSpec(homeJoin(".claude", "CLAUDE.md")),
		targetCodex:  markedSpec(cwdJoin("AGENTS.md")),
		targetGemini: markedSpec(homeJoin(".gemini", "GEMINI.md")),
		targetPrint: {
			Suffix:      "\n",
			ResolvePath: func(string) (string, error) { return "(stdout)", nil },
		},
	}
}

func buildInitRuleContent(target string) (string, bool) {
	spec, ok := initTargetRegistry[target]
	if !ok {
		return "", false
	}
	return spec.Prefix + lshCompactRuleBody + spec.Suffix, spec.MergeMarked
}

func resolveInitTargetPath(target, cwd string) (string, error) {
	spec, ok := initTargetRegistry[target]
	if !ok {
		return "", usageErr("unknown --target %q (supported: claude, cursor, codex, antigravity, gemini, print)", target)
	}
	return spec.ResolvePath(cwd)
}

func mergeMarkedSection(existing, markedBlock string) string {
	const startTag = "<!-- lsh:start -->"
	const endTag = "<!-- lsh:end -->"
	sIdx := strings.Index(existing, startTag)
	eIdx := strings.Index(existing, endTag)
	if sIdx >= 0 && eIdx > sIdx {
		before := strings.TrimRight(existing[:sIdx], "\r\n")
		after := strings.TrimLeft(existing[eIdx+len(endTag):], "\r\n")
		var sb strings.Builder
		if before != "" {
			sb.WriteString(before)
			sb.WriteString("\n\n")
		}
		sb.WriteString(strings.TrimRight(markedBlock, "\r\n"))
		sb.WriteByte('\n')
		if after != "" {
			sb.WriteByte('\n')
			sb.WriteString(after)
			if !strings.HasSuffix(after, "\n") {
				sb.WriteByte('\n')
			}
		}
		return sb.String()
	}
	trimmed := strings.TrimRight(existing, "\r\n")
	if trimmed == "" {
		return markedBlock
	}
	return trimmed + "\n\n" + markedBlock
}

func cmdInit(opts *GlobalOptions, args []string) int {
	fs := newFlagSet("init")
	targetFlag := fs.String("target", "print", "")
	dryRun := fs.Bool("dry-run", false, "")
	if err := parseFlags(fs, args); err != nil {
		if isHelpErr(err) {
			fmt.Println("usage: lsh init --target <claude|cursor|codex|antigravity|gemini|print> [--dry-run]")
			return 0
		}
		printError(nil, usageErr("init: %v", err))
		return 2
	}
	target := strings.ToLower(strings.TrimSpace(*targetFlag))
	if target == "" && fs.NArg() > 0 {
		target = strings.ToLower(strings.TrimSpace(fs.Arg(0)))
	}
	content, mergeMode := buildInitRuleContent(target)
	if content == "" {
		printError(nil, usageErr("unknown --target %q (supported: claude, cursor, codex, antigravity, gemini, print)", target))
		return 2
	}
	if target == "print" {
		fmt.Fprint(os.Stdout, content)
		return 0
	}
	cwd := ""
	if opts != nil {
		cwd = opts.Cwd
	}
	path, err := resolveInitTargetPath(target, cwd)
	if err != nil {
		printError(nil, err)
		return 1
	}

	finalContent := content
	if mergeMode {
		if existing, rerr := os.ReadFile(path); rerr == nil {
			finalContent = mergeMarkedSection(string(existing), content)
		}
	}

	if *dryRun {
		fmt.Fprintf(os.Stdout, "target: %s\npath: %s\nlines: %d\n---\n%s",
			target, path, countNonEmptyLines(content), content)
		return 0
	}

	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		printError(nil, err)
		return 1
	}
	if err := os.WriteFile(path, []byte(finalContent), 0o644); err != nil {
		printError(nil, err)
		return 1
	}
	fmt.Fprintf(os.Stdout, "initialized %s rule -> %s (%d lines)\n", target, path, countNonEmptyLines(content))
	return 0
}
