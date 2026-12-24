package main

import (
	"bytes"
	"context"
	"fmt"
	"io"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
)

func cmdTree(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("tree")
	depth := fs.Int("depth", 4, "")
	fs.IntVar(depth, "d", 4, "")
	dirsOnly := fs.Bool("dirs-only", false, "")
	includeHidden := fs.Bool("hidden", false, "")
	limit := fs.Int("limit", 400, "")
	if err := parseFlags(fs, args); err != nil {
		if isHelpErr(err) {
			fmt.Println("usage: lsh [options] tree [--depth N] [--dirs-only] [--hidden] [--limit N] [dir]")
			return 0
		}
		return failError(c, usageErr("tree: %v", err))
	}
	dir := "."
	if fs.NArg() > 0 {
		dir = fs.Arg(0)
	}
	body := map[string]any{
		"path":           resolveRemotePath(opts.Cwd, dir),
		"max_depth":      *depth,
		"dirs_only":      *dirsOnly,
		"include_hidden": *includeHidden,
		"max_entries":    *limit,
	}
	data, err := callData(c, http.MethodPost, "/api/v1/fs/tree", body)
	if err != nil {
		return failError(c, err)
	}
	c.emit(data, func(d map[string]any) {
		fmt.Fprint(os.Stdout, getString(d, "tree"))
	})
	return 0
}

func (c *Client) localFsTree(req map[string]any) (any, *APIError, int) {
	root := c.resolveLocalPath(firstNonEmpty(getString(req, "path"), "."))
	info, err := os.Stat(root)
	if err != nil || !info.IsDir() {
		return nil, &APIError{Code: "PATH_NOT_DIRECTORY", Message: "Directory not found: " + root}, http.StatusBadRequest
	}
	maxDepth := localInt(req, "max_depth", 4)
	if maxDepth < 1 {
		maxDepth = 1
	} else if maxDepth > 12 {
		maxDepth = 12
	}
	maxEntries := localInt(req, "max_entries", 400)
	if maxEntries < 10 {
		maxEntries = 10
	} else if maxEntries > 2000 {
		maxEntries = 2000
	}
	includeHidden := getBool(req, "include_hidden")
	dirsOnly := getBool(req, "dirs_only")

	var sb strings.Builder
	sb.WriteString(filepath.Base(root))
	sb.WriteString("/\n")

	dirs := 0
	files := 0
	entries := 0
	truncated := false

	var walk func(dir string, prefix string, depth int)
	walk = func(dir string, prefix string, depth int) {
		if truncated {
			return
		}
		children, err := os.ReadDir(dir)
		if err != nil {
			return
		}
		filtered := make([]os.DirEntry, 0, len(children))
		for _, ch := range children {
			name := ch.Name()
			if !includeHidden && strings.HasPrefix(name, ".") {
				continue
			}
			if ch.IsDir() && localIgnoredDirs[strings.ToLower(name)] {
				continue
			}
			if dirsOnly && !ch.IsDir() {
				continue
			}
			filtered = append(filtered, ch)
		}
		sort.Slice(filtered, func(i, j int) bool {
			return strings.ToLower(filtered[i].Name()) < strings.ToLower(filtered[j].Name())
		})

		for idx, ch := range filtered {
			if entries >= maxEntries {
				truncated = true
				return
			}
			entries++
			isLast := idx == len(filtered)-1
			branch := "├─ "
			childPrefix := prefix + "│  "
			if isLast {
				branch = "└─ "
				childPrefix = prefix + "   "
			}
			if ch.IsDir() {
				dirs++
				sb.WriteString(prefix)
				sb.WriteString(branch)
				sb.WriteString(ch.Name())
				sb.WriteString("/\n")
				if depth < maxDepth {
					walk(filepath.Join(dir, ch.Name()), childPrefix, depth+1)
				}
			} else {
				files++
				var sz int64
				if fi, err := ch.Info(); err == nil {
					sz = fi.Size()
				}
				sb.WriteString(prefix)
				sb.WriteString(branch)
				sb.WriteString(ch.Name())
				sb.WriteString(" (")
				sb.WriteString(formatTreeSize(sz))
				sb.WriteString(")\n")
			}
		}
	}
	walk(root, "", 1)

	res := map[string]any{
		"path":      root,
		"max_depth": maxDepth,
		"dirs":      dirs,
		"files":     files,
		"tree":      sb.String(),
	}
	if truncated {
		res["truncated"] = true
	}
	return res, nil, http.StatusOK
}

func localInt(req map[string]any, key string, fallback int) int {
	if n, ok := getNumber(req, key); ok {
		return int(n)
	}
	return fallback
}

func formatTreeSize(b int64) string {
	switch {
	case b >= 1024*1024:
		return fmt.Sprintf("%.1fMB", float64(b)/(1024*1024))
	case b >= 1024:
		return fmt.Sprintf("%.1fKB", float64(b)/1024)
	default:
		return fmt.Sprintf("%dB", b)
	}
}

func (c *Client) localFsFind(req map[string]any) (any, *APIError, int) {
	root := c.resolveLocalPath(firstNonEmpty(getString(req, "path"), getString(req, "root"), "."))
	info, err := os.Stat(root)
	if err != nil || !info.IsDir() {
		return nil, &APIError{Code: "PATH_NOT_DIRECTORY", Message: "Root is not a directory: " + root}, http.StatusBadRequest
	}
	rawPattern := strings.TrimSpace(firstNonEmpty(getString(req, "name"), getString(req, "glob_pattern")))
	if rawPattern != "" && !strings.ContainsAny(rawPattern, "*?[]") {
		rawPattern = "*" + rawPattern + "*"
	}
	var globRe = localGlobToRegexp(rawPattern)
	if rawPattern == "" {
		globRe = nil
	}
	matchFullPath := strings.Contains(strings.ReplaceAll(rawPattern, "\\", "/"), "/")

	fuzzyQuery := strings.TrimSpace(getString(req, "fuzzy"))
	var fuzzyTokens []string
	if fuzzyQuery != "" {
		fuzzyTokens = strings.Fields(fuzzyQuery)
	}

	typeRaw := strings.ToLower(strings.TrimSpace(getString(req, "type")))
	if typeRaw == "" {
		typeRaw = "file"
	}
	if typeRaw != "file" && typeRaw != "dir" && typeRaw != "any" {
		return nil, &APIError{Code: "INVALID_TYPE", Message: "type must be 'file', 'dir', or 'any'"}, http.StatusBadRequest
	}
	includeFiles := typeRaw == "file" || typeRaw == "any"
	includeDirs := typeRaw == "dir" || typeRaw == "any"

	maxDepth := localInt(req, "max_depth", 0)
	if maxDepth < 0 {
		maxDepth = 0
	} else if maxDepth > 50 {
		maxDepth = 50
	}
	includeHidden := getBool(req, "include_hidden")
	maxResults := localInt(req, "max_results", 200)
	if maxResults < 1 {
		maxResults = 1
	} else if maxResults > 5000 {
		maxResults = 5000
	}
	excludes := stringSlice(req["exclude_globs"])
	excludeMatch := func(name, rel string) bool {
		for _, exc := range excludes {
			re := localGlobToRegexp(exc)
			if re.MatchString(rel) || re.MatchString(name) {
				return true
			}
		}
		return false
	}

	type findHit struct {
		path    string
		rel     string
		isDir   bool
		size    int64
		modTime string
		score   int
	}
	var hits []findHit
	truncated := false
	scanned := 0
	const fuzzyScanCap = 20000

	type queueItem struct {
		dir   string
		depth int
	}
	queue := []queueItem{{dir: root, depth: 1}}
	for len(queue) > 0 && !truncated {
		item := queue[0]
		queue = queue[1:]
		children, err := os.ReadDir(item.dir)
		if err != nil {
			continue
		}
		sort.Slice(children, func(i, j int) bool {
			return strings.ToLower(children[i].Name()) < strings.ToLower(children[j].Name())
		})
		for _, ch := range children {
			name := ch.Name()
			if !includeHidden && strings.HasPrefix(name, ".") {
				continue
			}
			full := filepath.Join(item.dir, name)
			isDir := ch.IsDir()
			if isDir && localIgnoredDirs[strings.ToLower(name)] {
				continue
			}
			if isDir && (maxDepth == 0 || item.depth < maxDepth) {
				queue = append(queue, queueItem{dir: full, depth: item.depth + 1})
			}

			rel, err := filepath.Rel(root, full)
			if err != nil {
				rel = name
			}
			rel = filepath.ToSlash(rel)
			if len(excludes) > 0 && excludeMatch(name, rel) {
				continue
			}
			if (isDir && !includeDirs) || (!isDir && !includeFiles) {
				continue
			}
			if globRe != nil {
				target := name
				if matchFullPath {
					target = rel
				}
				if !globRe.MatchString(target) {
					continue
				}
			}

			score := 0
			if len(fuzzyTokens) > 0 {
				scanned++
				if scanned > fuzzyScanCap {
					truncated = true
					break
				}
				score = scoreFuzzyPath(name, rel, fuzzyTokens)
				if score <= 0 {
					continue
				}
			} else if len(hits) >= maxResults {
				truncated = true
				break
			}

			var sz int64
			mod := ""
			if fi, err := ch.Info(); err == nil {
				if !isDir {
					sz = fi.Size()
				}
				mod = fi.ModTime().UTC().Format("2006-01-02T15:04:05Z")
			}
			hits = append(hits, findHit{path: full, rel: rel, isDir: isDir, size: sz, modTime: mod, score: score})
		}
	}

	if len(fuzzyTokens) > 0 {
		sort.Slice(hits, func(i, j int) bool {
			if hits[i].score != hits[j].score {
				return hits[i].score > hits[j].score
			}
			if len(hits[i].rel) != len(hits[j].rel) {
				return len(hits[i].rel) < len(hits[j].rel)
			}
			return strings.ToLower(hits[i].rel) < strings.ToLower(hits[j].rel)
		})
		if len(hits) > maxResults {
			hits = hits[:maxResults]
			truncated = true
		}
	}

	matches := make([]map[string]any, 0, len(hits))
	for _, h := range hits {
		m := map[string]any{
			"path":          h.path,
			"relative_path": h.rel,
			"modified_utc":  h.modTime,
		}
		if h.isDir {
			m["type"] = "dir"
		} else {
			m["size"] = h.size
		}
		if len(fuzzyTokens) > 0 {
			m["score"] = h.score
		}
		matches = append(matches, m)
	}
	res := map[string]any{
		"root":    root,
		"count":   len(matches),
		"matches": matches,
	}
	if rawPattern != "" {
		res["glob_pattern"] = rawPattern
	}
	if fuzzyQuery != "" {
		res["fuzzy"] = fuzzyQuery
	}
	if typeRaw != "file" {
		res["type"] = typeRaw
	}
	if truncated {
		res["truncated"] = true
	}
	return res, nil, http.StatusOK
}

func scoreFuzzyPath(fileName, relPath string, tokens []string) int {
	total := 0
	ext := filepath.Ext(fileName)
	nameNoExt := strings.TrimSuffix(fileName, ext)
	for _, tok := range tokens {
		s := scoreFuzzyToken(fileName, nameNoExt, relPath, tok)
		if s <= 0 {
			return 0
		}
		total += s
	}
	return total
}

func scoreFuzzyToken(fileName, nameNoExt, relPath, token string) int {
	fnL := strings.ToLower(fileName)
	neL := strings.ToLower(nameNoExt)
	rpL := strings.ToLower(relPath)
	tL := strings.ToLower(token)

	if fnL == tL || neL == tL {
		return 200
	}
	if strings.HasPrefix(fnL, tL) {
		bonus := 20 - len(fileName)
		if bonus < 0 {
			bonus = 0
		}
		return 120 + bonus
	}
	if idx := strings.Index(fnL, tL); idx >= 0 {
		boundary := 0
		if isFuzzyWordBoundary(fileName, idx) {
			boundary = 20
		}
		bonus := 20 - idx
		if bonus < 0 {
			bonus = 0
		}
		return 80 + boundary + bonus
	}
	if sub := scoreFuzzySubsequence(fileName, token); sub > 0 {
		pen := len(fileName) / 4
		if pen > 20 {
			pen = 20
		}
		return 30 + sub - pen
	}
	if idx := strings.Index(rpL, tL); idx >= 0 {
		bonus := 0
		if isFuzzyWordBoundary(relPath, idx) {
			bonus = 10
		}
		return 45 + bonus
	}
	if sub := scoreFuzzySubsequence(relPath, token); sub > 0 {
		return 10 + sub
	}
	return 0
}

func scoreFuzzySubsequence(text, query string) int {
	tR := []rune(strings.ToLower(text))
	qR := []rune(strings.ToLower(query))
	qi := 0
	score := 0
	prev := -2
	for ti := 0; ti < len(tR) && qi < len(qR); ti++ {
		if tR[ti] != qR[qi] {
			continue
		}
		score += 2
		if ti == prev+1 {
			score += 8
		}
		if isFuzzyWordBoundary(text, ti) {
			score += 6
		}
		prev = ti
		qi++
	}
	if qi == len(qR) {
		return score
	}
	return 0
}

func isFuzzyWordBoundary(text string, idx int) bool {
	if idx <= 0 {
		return true
	}
	if idx >= len(text) {
		return false
	}
	prev := text[idx-1]
	curr := text[idx]
	return prev == '/' || prev == '\\' || prev == '_' || prev == '-' || prev == '.' || prev == ' ' ||
		(prev >= 'a' && prev <= 'z' && curr >= 'A' && curr <= 'Z')
}

var knownBatchDirectives = []string{
	"@ctx", "@map", "@tree", "@ls", "@find", "@cat", "@read", "@grep",
	"@stat", "@which", "@sysinfo", "@history", "@run", "@exec", "@build", "@test",
}

// cmdPatch applies a unified diff atomically using `git apply --check` followed by `git apply`.
// Works in both git repositories and plain directories (as long as `git` is installed).
func cmdPatch(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("patch")
	fileFlag := fs.String("file", "", "")
	fs.StringVar(fileFlag, "f", "", "")
	patchFlag := fs.String("patch", "", "")
	dryRun := fs.Bool("dry-run", false, "")
	fs.BoolVar(dryRun, "check", false, "")
	reverse := fs.Bool("reverse", false, "")
	fs.BoolVar(reverse, "R", false, "")
	threeWay := fs.Bool("3way", false, "")
	fs.BoolVar(threeWay, "3", false, "")
	strip := fs.Int("p", -1, "")
	if err := parseFlags(fs, args); err != nil {
		if isHelpErr(err) {
			fmt.Println("usage: lsh [options] patch [--dry-run|--check] [-R|--reverse] [--3way] [-p N] [--file <diff> | --patch <diff> | stdin]")
			return 0
		}
		return failError(c, usageErr("patch: %v", err))
	}

	patchContent := *patchFlag
	if *fileFlag != "" {
		b, err := os.ReadFile(resolveRemotePath(opts.Cwd, *fileFlag))
		if err != nil {
			return failError(c, fmt.Errorf("patch: cannot read %s: %w", *fileFlag, err))
		}
		patchContent = string(b)
	} else if patchContent == "" && fs.NArg() == 1 {
		b, err := os.ReadFile(resolveRemotePath(opts.Cwd, fs.Arg(0)))
		if err != nil {
			return failError(c, fmt.Errorf("patch: cannot read %s: %w", fs.Arg(0), err))
		}
		patchContent = string(b)
	} else if patchContent == "" && stdinIsPipe() {
		b, err := io.ReadAll(os.Stdin)
		if err != nil {
			return failError(c, fmt.Errorf("patch: failed reading stdin: %w", err))
		}
		patchContent = string(b)
	}
	if strings.TrimSpace(patchContent) == "" {
		return failError(c, usageErr("patch: empty diff input (pass --file <diff>, --patch <diff>, or pipe unified diff to stdin)"))
	}

	gitBin, err := exec.LookPath("git")
	if err != nil {
		return failError(c, &APIError{Code: "GIT_NOT_FOUND", Message: "git executable not found on PATH (required for `lsh patch`)"})
	}

	cwd := c.localBaseCwd()
	baseArgs := []string{"apply", "--whitespace=nowarn"}
	if *reverse {
		baseArgs = append(baseArgs, "--reverse")
	}
	if *threeWay {
		baseArgs = append(baseArgs, "--3way")
	}
	if *strip >= 0 {
		baseArgs = append(baseArgs, "-p"+strconv.Itoa(*strip))
	}

	runGitApply := func(extra ...string) (string, string, error) {
		cmdArgs := append(append([]string{}, baseArgs...), extra...)
		cmdArgs = append(cmdArgs, "-")
		cmd := exec.Command(gitBin, cmdArgs...)
		cmd.Dir = cwd
		cmd.Stdin = strings.NewReader(patchContent)
		var outBuf, errBuf bytes.Buffer
		cmd.Stdout = &outBuf
		cmd.Stderr = &errBuf
		runErr := cmd.Run()
		return strings.TrimSpace(outBuf.String()), strings.TrimSpace(errBuf.String()), runErr
	}

	// 1. Atomic preflight check (no files modified if any hunk fails).
	if _, stderr, err := runGitApply("--check"); err != nil {
		msg := firstNonEmpty(stderr, err.Error())
		return failError(c, &APIError{
			Code:    "PATCH_CHECK_FAILED",
			Message: "patch check failed (no files modified): " + msg,
		})
	}

	statOut, _, _ := runGitApply("--stat")
	if *dryRun {
		data := map[string]any{"ok": true, "dry_run": true, "applied": false, "stat": statOut}
		c.emit(data, func(d map[string]any) {
			fmt.Fprintln(os.Stdout, "patch check OK (dry_run=true, no files modified)")
			if statOut != "" {
				fmt.Fprintln(os.Stdout, statOut)
			}
		})
		return 0
	}

	// 2. Apply atomically.
	if _, stderr, err := runGitApply(); err != nil {
		msg := firstNonEmpty(stderr, err.Error())
		return failError(c, &APIError{
			Code:    "PATCH_APPLY_FAILED",
			Message: "git apply failed: " + msg,
		})
	}

	data := map[string]any{"ok": true, "dry_run": false, "applied": true, "stat": statOut}
	c.emit(data, func(d map[string]any) {
		fmt.Fprintln(os.Stdout, "patch applied OK")
		if statOut != "" {
			fmt.Fprintln(os.Stdout, statOut)
		}
	})
	return 0
}

// executePatchCapture applies a unified diff atomically without writing to os.Stdout,
// validating all target paths against sandboxRoot when non-empty.
func executePatchCapture(ctx context.Context, cwd, sandboxRoot, patchContent string, dryRun, reverse, threeWay bool, strip int) (string, error) {
	if strings.TrimSpace(patchContent) == "" {
		return "", usageErr("patch: empty diff input")
	}
	if sandboxRoot != "" {
		var err error
		cwd, err = validateSandboxPath(sandboxRoot, cwd)
		if err != nil {
			return "", &APIError{Code: "SANDBOX_VIOLATION", Message: err.Error()}
		}
		if err := validateUnifiedDiffPaths(sandboxRoot, cwd, patchContent, strip); err != nil {
			return "", &APIError{Code: "SANDBOX_VIOLATION", Message: err.Error()}
		}
	}
	gitBin, err := exec.LookPath("git")
	if err != nil {
		return "", &APIError{Code: "GIT_NOT_FOUND", Message: "git executable not found on PATH (required for lsh_patch)"}
	}
	if ctx == nil {
		ctx = context.Background()
	}
	baseArgs := []string{"apply", "--whitespace=nowarn"}
	if reverse {
		baseArgs = append(baseArgs, "--reverse")
	}
	if threeWay {
		baseArgs = append(baseArgs, "--3way")
	}
	if strip >= 0 {
		baseArgs = append(baseArgs, "-p"+strconv.Itoa(strip))
	}
	runGit := func(extra ...string) (string, string, error) {
		cmdArgs := append(append([]string{}, baseArgs...), extra...)
		cmdArgs = append(cmdArgs, "-")
		cmd := exec.CommandContext(ctx, gitBin, cmdArgs...)
		cmd.Dir = cwd
		cmd.Env = sanitizeSubprocessEnv(os.Environ())
		cmd.Stdin = strings.NewReader(patchContent)
		var outBuf, errBuf bytes.Buffer
		cmd.Stdout = &outBuf
		cmd.Stderr = &errBuf
		runErr := cmd.Run()
		return strings.TrimSpace(outBuf.String()), strings.TrimSpace(errBuf.String()), runErr
	}
	if _, stderr, err := runGit("--check"); err != nil {
		msg := firstNonEmpty(stderr, err.Error())
		return "", &APIError{Code: "PATCH_CHECK_FAILED", Message: "patch check failed (no files modified): " + msg}
	}
	statOut, _, _ := runGit("--stat")
	if dryRun {
		if statOut != "" {
			return "patch check OK (dry_run=true, no files modified)\n" + statOut + "\n", nil
		}
		return "patch check OK (dry_run=true, no files modified)\n", nil
	}
	if _, stderr, err := runGit(); err != nil {
		msg := firstNonEmpty(stderr, err.Error())
		return "", &APIError{Code: "PATCH_APPLY_FAILED", Message: "git apply failed: " + msg}
	}
	if statOut != "" {
		return "patch applied OK\n" + statOut + "\n", nil
	}
	return "patch applied OK\n", nil
}

func suggestClosestDirective(input string) []string {
	low := strings.ToLower(strings.TrimSpace(input))
	if low == "" {
		return nil
	}
	type scored struct {
		name string
		dist int
	}
	maxDist := len(low) / 2
	if maxDist < 2 {
		maxDist = 2
	}
	var cands []scored
	for _, d := range knownBatchDirectives {
		dist := levenshtein(low, d)
		if dist <= maxDist || strings.Contains(d, low) {
			cands = append(cands, scored{name: d, dist: dist})
		}
	}
	sort.Slice(cands, func(i, j int) bool {
		if cands[i].dist != cands[j].dist {
			return cands[i].dist < cands[j].dist
		}
		return cands[i].name < cands[j].name
	})
	limit := 3
	if len(cands) < limit {
		limit = len(cands)
	}
	out := make([]string, limit)
	for i := 0; i < limit; i++ {
		out[i] = cands[i].name
	}
	return out
}

func levenshtein(a, b string) int {
	ra := []rune(a)
	rb := []rune(b)
	dp := make([][]int, len(ra)+1)
	for i := range dp {
		dp[i] = make([]int, len(rb)+1)
		dp[i][0] = i
	}
	for j := range dp[0] {
		dp[0][j] = j
	}
	for i := 1; i <= len(ra); i++ {
		for j := 1; j <= len(rb); j++ {
			cost := 1
			if ra[i-1] == rb[j-1] {
				cost = 0
			}
			m := dp[i-1][j] + 1
			if dp[i][j-1]+1 < m {
				m = dp[i][j-1] + 1
			}
			if dp[i-1][j-1]+cost < m {
				m = dp[i-1][j-1] + cost
			}
			dp[i][j] = m
		}
	}
	return dp[len(ra)][len(rb)]
}
