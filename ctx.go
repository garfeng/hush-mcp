package main

import (
	"fmt"
	"net/http"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

const (
	defaultCtxDepth        = 3
	defaultCtxMaxChars     = 10000
	defaultCtxMaxFileChars = 5000
)

type ctxEntry struct {
	RelPath string
	Type    string
	Size    int64
}

type ctxFileResult struct {
	Path    string `json:"path"`
	Lines   int    `json:"lines"`
	Content string `json:"content,omitempty"`
	Omitted string `json:"omitted,omitempty"`
}

func cmdCtx(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("ctx")
	depth := fs.Int("depth", defaultCtxDepth, "")
	maxChars := fs.Int("max-chars", defaultCtxMaxChars, "")
	maxFileChars := fs.Int("max-file-chars", defaultCtxMaxFileChars, "")
	noFiles := fs.Bool("no-files", false, "")
	lineNums := fs.Bool("n", false, "")
	fs.BoolVar(lineNums, "line-numbers", false, "")
	if err := parseFlags(fs, args); err != nil {
		return failError(c, usageErr("ctx: %v", err))
	}
	rest := fs.Args()
	target := opts.Cwd
	if len(rest) > 0 {
		target = resolveRemotePath(opts.Cwd, rest[0])
	}
	text, payload, err := runCtx(c, target, *depth, *maxChars, *maxFileChars, *noFiles, *lineNums)
	if err != nil {
		return failError(c, err)
	}
	if c.JSONMode {
		printJSON(payload)
		return 0
	}
	fmt.Fprint(os.Stdout, text)
	return 0
}

func runCtx(c *Client, target string, depth, maxChars, maxFileChars int, noFiles, lineNums bool) (string, map[string]any, error) {
	if depth <= 0 {
		depth = defaultCtxDepth
	}
	if maxChars <= 0 {
		maxChars = defaultCtxMaxChars
	}
	if maxFileChars <= 0 {
		maxFileChars = defaultCtxMaxFileChars
	}
	body := map[string]any{
		"max_depth":      depth,
		"include_hidden": false,
		"max_results":    500,
	}
	if target != "" {
		body["path"] = target
	}
	data, err := callData(c, http.MethodPost, "/api/v1/fs/list", body)
	if err != nil {
		return "", nil, err
	}

	rawEntries, _ := data["entries"].([]any)
	entries := make([]ctxEntry, 0, len(rawEntries))
	for _, it := range rawEntries {
		m, _ := it.(map[string]any)
		rel := getString(m, "relative_path")
		if rel == "" {
			continue
		}
		sz := int64(0)
		if n, ok := getNumber(m, "size_bytes"); ok {
			sz = int64(n)
		}
		entries = append(entries, ctxEntry{
			RelPath: rel,
			Type:    getString(m, "type"),
			Size:    sz,
		})
	}

	var sb strings.Builder
	treeList := make([]string, 0, len(entries))
	fileOnlyList := make([]string, 0, len(entries))
	fileCandidates := make([]ctxEntry, 0, len(entries))
	for _, e := range entries {
		p := e.RelPath
		if e.Type == "directory" {
			if !strings.HasSuffix(p, "/") {
				p += "/"
			}
			treeList = append(treeList, p)
		} else {
			treeList = append(treeList, p)
			fileOnlyList = append(fileOnlyList, p)
			if isCtxTextCandidate(p) {
				fileCandidates = append(fileCandidates, e)
			}
		}
	}
	if len(fileOnlyList) <= 15 {
		sb.WriteString("files: " + strings.Join(fileOnlyList, ", ") + "\n")
	} else {
		sb.WriteString("=== FILES ===\n")
		for _, p := range fileOnlyList {
			sb.WriteString(p)
			sb.WriteByte('\n')
		}
	}
	if hint := detectProjectHint(fileOnlyList); hint != "" {
		sb.WriteString("project: " + hint + "\n")
	}

	filesOut := make([]ctxFileResult, 0, len(fileCandidates))
	if !noFiles && len(fileCandidates) > 0 {
		sort.SliceStable(fileCandidates, func(i, j int) bool {
			pi := ctxFilePriority(fileCandidates[i].RelPath)
			pj := ctxFilePriority(fileCandidates[j].RelPath)
			if pi != pj {
				return pi < pj
			}
			return fileCandidates[i].RelPath < fileCandidates[j].RelPath
		})

		budget := maxChars
		var readablePaths []string
		for _, fc := range fileCandidates {
			if fc.Size <= int64(maxFileChars*4) {
				readablePaths = append(readablePaths, fc.RelPath)
			}
		}
		preloaded := readFilesFast(c, target, readablePaths)

		var mapFallback strings.Builder
		mapBudget := 3500
		for _, fc := range fileCandidates {
			content, ok := preloaded[fc.RelPath]
			if !ok {
				if fc.Size > int64(maxFileChars*4) {
					filesOut = append(filesOut, ctxFileResult{Path: fc.RelPath, Omitted: fmt.Sprintf("too large (%dB)", fc.Size)})
				} else {
					filesOut = append(filesOut, ctxFileResult{Path: fc.RelPath, Omitted: "unreadable"})
				}
				continue
			}
			lines := strings.Count(strings.ReplaceAll(content, "\r\n", "\n"), "\n") + 1
			if content == "" {
				lines = 0
			}
			charLen := len([]rune(content))
			if charLen > maxFileChars || charLen > budget {
				reason := "budget exceeded"
				if charLen > maxFileChars {
					reason = fmt.Sprintf("%d chars > max-file-chars", charLen)
				}
				filesOut = append(filesOut, ctxFileResult{Path: fc.RelPath, Lines: lines, Omitted: reason})
				// Hybrid mode: attach skeletal symbols for omitted code files so 1 ctx call works on large repos too.
				if isMappableSourceFile(fc.RelPath) && mapBudget > 100 {
					syms := extractFileSymbols(fc.RelPath, strings.Split(strings.ReplaceAll(content, "\r\n", "\n"), "\n"))
					if len(syms) > 0 {
						var mb strings.Builder
						mb.WriteString(fmt.Sprintf("%s (%dL)\n", fc.RelPath, lines))
						for _, s := range syms {
							mb.WriteString(fmt.Sprintf("  L%d: %s\n", s.Line, s.Text))
						}
						chunk := mb.String()
						if len([]rune(chunk)) <= mapBudget {
							mapBudget -= len([]rune(chunk))
							mapFallback.WriteString(chunk)
						}
					}
				}
				continue
			}
			budget -= charLen
			filesOut = append(filesOut, ctxFileResult{Path: fc.RelPath, Lines: lines, Content: content})
			sb.WriteString(fmt.Sprintf("\n=== %s (%dL) ===\n", fc.RelPath, lines))
			if lineNums {
				sb.WriteString(addLineNumbers(content, 1))
			} else {
				sb.WriteString(content)
				if !strings.HasSuffix(content, "\n") {
					sb.WriteByte('\n')
				}
			}
		}
		if mapFallback.Len() > 0 {
			sb.WriteString("\n=== MAP (omitted code) ===\n")
			sb.WriteString(mapFallback.String())
		}
		var omitted []string
		for _, f := range filesOut {
			if f.Omitted != "" {
				omitted = append(omitted, fmt.Sprintf("%s (%s)", f.Path, f.Omitted))
			}
		}
		if len(omitted) > 0 {
			sb.WriteString("\n=== OMITTED ===\n")
			sb.WriteString(strings.Join(omitted, ", "))
			sb.WriteByte('\n')
		}
	}

	payload := map[string]any{
		"tree":  treeList,
		"files": filesOut,
	}
	return sb.String(), payload, nil
}

func ctxFilePriority(relPath string) int {
	base := strings.ToLower(filepath.Base(relPath))
	ext := strings.ToLower(filepath.Ext(base))
	switch {
	case base == "readme.md" || base == "readme.txt" || base == "readme" || base == "agents.md" || base == "spec.md":
		return 1
	case ext == ".csproj" || ext == ".sln" || base == "go.mod" || base == "package.json" || base == "cargo.toml" || base == "pyproject.toml" || base == "makefile":
		return 2
	case ext == ".cs" || ext == ".go" || ext == ".py" || ext == ".ts" || ext == ".tsx" || ext == ".js" || ext == ".jsx" || ext == ".rs" || ext == ".java" || ext == ".cpp" || ext == ".c" || ext == ".h":
		return 3
	case ext == ".json" || ext == ".yaml" || ext == ".yml" || ext == ".toml" || ext == ".xml" || ext == ".md":
		return 4
	default:
		return 5
	}
}

func isCtxTextCandidate(relPath string) bool {
	base := strings.ToLower(filepath.Base(relPath))
	if strings.HasPrefix(base, ".env") {
		return false
	}
	ext := strings.ToLower(filepath.Ext(base))
	switch ext {
	case ".exe", ".dll", ".pdb", ".bin", ".obj", ".o", ".a", ".so", ".dylib",
		".png", ".jpg", ".jpeg", ".gif", ".ico", ".bmp", ".webp", ".svg",
		".zip", ".tar", ".gz", ".7z", ".rar", ".pdf", ".db", ".sqlite", ".lock",
		".woff", ".woff2", ".ttf", ".otf", ".mp3", ".mp4", ".wav":
		return false
	}
	return true
}

func addLineNumbers(content string, startLine int) string {
	if content == "" {
		return ""
	}
	lines := strings.Split(strings.TrimSuffix(strings.ReplaceAll(content, "\r\n", "\n"), "\n"), "\n")
	var sb strings.Builder
	for i, line := range lines {
		sb.WriteString(fmt.Sprintf("%d|%s\n", startLine+i, line))
	}
	return sb.String()
}
