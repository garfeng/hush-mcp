package main

import (
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
)

const (
	defaultMapDepth    = 5
	defaultMapMaxFiles = 80
	defaultMapMaxChars = 10000
)

type MapSymbol struct {
	Line int    `json:"line"`
	Text string `json:"text"`
}

type MapFileEntry struct {
	Path    string      `json:"path"`
	Lines   int         `json:"lines"`
	Symbols []MapSymbol `json:"symbols,omitempty"`
}

var (
	reSymCSharpType = regexp.MustCompile(`^\s*(?:(?:public|private|protected|internal|static|sealed|abstract|partial|readonly|ref|file)\s+)*(?:namespace|class|struct|record|interface|enum)\s+[A-Za-z_][\w.<>,\s:]*`)
	reSymCSharpMeth = regexp.MustCompile(`^\s*(?:(?:public|private|protected|internal|static|virtual|override|abstract|async|extern|unsafe|new|partial|readonly)\s+)+[A-Za-z_][\w<>,.\[\]?\s]*\s+[A-Za-z_]\w*\s*(?:<[^>]+>)?\s*\([^;]*$`)
	reSymGo         = regexp.MustCompile(`^(?:package\s+\w+|type\s+[A-Za-z_]\w*\s+(?:struct|interface|func|\S+)|func\s+(?:\([^)]*\)\s*)?[A-Za-z_]\w*\s*(?:\[[^\]]+\])?\s*\([^)]*\).*)$`)
	reSymPy         = regexp.MustCompile(`^\s*(?:class\s+[A-Za-z_]\w*.*:|(?:async\s+)?def\s+[A-Za-z_]\w*\s*\([^)]*\).*:)`)
	reSymTS         = regexp.MustCompile(`^\s*(?:export\s+)?(?:default\s+)?(?:abstract\s+)?(?:async\s+)?(?:class|interface|type|enum|function)\s+[A-Za-z_]\w*.*`)
	reSymRust       = regexp.MustCompile(`^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?(?:unsafe\s+)?(?:fn|struct|enum|trait|impl|mod|type)\s+[A-Za-z_]\w*.*`)
)

func cmdMap(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("map")
	depth := fs.Int("depth", defaultMapDepth, "")
	maxFiles := fs.Int("max-files", defaultMapMaxFiles, "")
	maxChars := fs.Int("max-chars", defaultMapMaxChars, "")
	if err := parseFlags(fs, args); err != nil {
		return failError(c, usageErr("map: %v", err))
	}
	target := opts.Cwd
	if fs.NArg() > 0 {
		target = resolveRemotePath(opts.Cwd, fs.Arg(0))
	}
	text, entries, err := runMap(c, target, *depth, *maxFiles, *maxChars)
	if err != nil {
		return failError(c, err)
	}
	if c.JSONMode {
		printJSON(map[string]any{"files": entries})
		return 0
	}
	fmt.Fprint(os.Stdout, text)
	return 0
}

func runMap(c *Client, target string, depth, maxFiles, maxChars int) (string, []MapFileEntry, error) {
	if depth <= 0 {
		depth = defaultMapDepth
	}
	if maxFiles <= 0 {
		maxFiles = defaultMapMaxFiles
	}
	if maxChars <= 0 {
		maxChars = defaultMapMaxChars
	}
	body := map[string]any{"max_depth": depth, "include_hidden": false, "max_results": 1000}
	if target != "" {
		body["path"] = target
	}
	data, err := callData(c, http.MethodPost, "/api/v1/fs/list", body)
	if err != nil {
		return "", nil, err
	}

	rawEntries, _ := data["entries"].([]any)
	var srcFiles []string
	var docFiles []string
	for _, it := range rawEntries {
		m, _ := it.(map[string]any)
		if getString(m, "type") != "file" {
			continue
		}
		rel := getString(m, "relative_path")
		if isMappableSourceFile(rel) {
			srcFiles = append(srcFiles, rel)
		} else if ctxFilePriority(rel) <= 2 {
			docFiles = append(docFiles, rel)
		}
	}
	sort.Strings(srcFiles)
	sort.Strings(docFiles)

	if len(srcFiles) > maxFiles {
		srcFiles = srcFiles[:maxFiles]
	}

	// Read all source files in a single server /api/v1/batch round-trip if available, falling back to /api/v1/fs/read.
	contents := readFilesFast(c, target, srcFiles)

	var sb strings.Builder
	if len(docFiles) > 0 {
		sb.WriteString("docs/manifests: " + strings.Join(docFiles, ", ") + "\n")
	}

	entries := make([]MapFileEntry, 0, len(srcFiles))
	budget := maxChars
	omitted := 0
	for _, rel := range srcFiles {
		content, ok := contents[rel]
		if !ok {
			continue
		}
		lines := strings.Split(strings.ReplaceAll(content, "\r\n", "\n"), "\n")
		syms := extractFileSymbols(rel, lines)
		entry := MapFileEntry{Path: rel, Lines: len(lines), Symbols: syms}
		entries = append(entries, entry)

		var block strings.Builder
		block.WriteString(fmt.Sprintf("%s (%dL)\n", rel, len(lines)))
		for _, s := range syms {
			block.WriteString(fmt.Sprintf("  L%d: %s\n", s.Line, s.Text))
		}
		chunk := block.String()
		if len([]rune(chunk)) > budget {
			omitted++
			continue
		}
		budget -= len([]rune(chunk))
		sb.WriteString(chunk)
	}
	if omitted > 0 {
		sb.WriteString(fmt.Sprintf("... (+%d more files omitted; pass a subdirectory to `lsh map <dir>`)\n", omitted))
	}
	return sb.String(), entries, nil
}

func isMappableSourceFile(rel string) bool {
	ext := strings.ToLower(filepath.Ext(rel))
	switch ext {
	case ".cs", ".go", ".py", ".ts", ".tsx", ".js", ".jsx", ".rs", ".java", ".kt", ".cpp", ".cc", ".c", ".h", ".hpp":
		return true
	}
	return false
}

func extractFileSymbols(rel string, lines []string) []MapSymbol {
	ext := strings.ToLower(filepath.Ext(rel))
	var syms []MapSymbol
	for idx, raw := range lines {
		line := strings.TrimRight(raw, " \t\r")
		trimmed := strings.TrimSpace(line)
		if trimmed == "" || strings.HasPrefix(trimmed, "//") || strings.HasPrefix(trimmed, "#") || strings.HasPrefix(trimmed, "*") || strings.HasPrefix(trimmed, "/*") {
			continue
		}
		matched := false
		switch ext {
		case ".cs", ".java", ".kt":
			if reSymCSharpType.MatchString(line) || (reSymCSharpMeth.MatchString(line) && !strings.HasPrefix(trimmed, "if ") && !strings.HasPrefix(trimmed, "for ") && !strings.HasPrefix(trimmed, "foreach ") && !strings.HasPrefix(trimmed, "while ") && !strings.HasPrefix(trimmed, "switch ") && !strings.HasPrefix(trimmed, "catch ") && !strings.HasPrefix(trimmed, "return ") && !strings.HasPrefix(trimmed, "new ")) {
				matched = true
			}
		case ".go":
			matched = reSymGo.MatchString(line)
		case ".py":
			matched = reSymPy.MatchString(line)
		case ".ts", ".tsx", ".js", ".jsx":
			matched = reSymTS.MatchString(line)
		case ".rs":
			matched = reSymRust.MatchString(line)
		default:
			matched = reSymCSharpType.MatchString(line) || reSymGo.MatchString(line)
		}
		if matched {
			sig := strings.TrimSpace(strings.TrimSuffix(trimmed, "{"))
			sig = truncateShort(sig, 110)
			syms = append(syms, MapSymbol{Line: idx + 1, Text: sig})
		}
	}
	return syms
}

// readFilesFast tries server-side POST /api/v1/batch for 1-RTT multi-file reads,
// and gracefully falls back to individual /api/v1/fs/read calls on older servers.
func readFilesFast(c *Client, target string, relPaths []string) map[string]string {
	out := make(map[string]string, len(relPaths))
	if len(relPaths) == 0 {
		return out
	}
	resolve := func(rel string) string {
		if target != "" && target != "." {
			return filepath.Join(target, rel)
		}
		return rel
	}
	if len(relPaths) > 1 {
		ops := make([]map[string]any, 0, len(relPaths))
		for _, rel := range relPaths {
			ops = append(ops, map[string]any{"op": "read", "path": resolve(rel)})
		}
		var data map[string]any
		status, env, _, err := c.do(http.MethodPost, "/api/v1/batch", map[string]any{
			"steps":     ops,
			"fail_fast": false,
		}, &data)
		if err == nil && status == http.StatusOK && env != nil && env.Ok && data != nil {
			results, _ := data["results"].([]any)
			for i, it := range results {
				if i >= len(relPaths) {
					break
				}
				rm, _ := it.(map[string]any)
				if getBool(rm, "ok") {
					if d := getMap(rm, "data"); d != nil {
						out[relPaths[i]] = getString(d, "content")
					}
				}
			}
			return out
		}
	}
	for _, rel := range relPaths {
		fdata, err := callData(c, http.MethodPost, "/api/v1/fs/read", map[string]any{"path": resolve(rel)})
		if err == nil {
			out[rel] = getString(fdata, "content")
		}
	}
	return out
}
