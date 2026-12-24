package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"net/http"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"sync"
	"time"
)

var localIgnoredDirs = map[string]bool{
	".git":         true,
	".hg":          true,
	".svn":         true,
	".vs":          true,
	".idea":        true,
	".vscode":      true,
	"node_modules": true,
	"bin":          true,
	"obj":          true,
	"dist":         true,
	"target":       true,
	"__pycache__":  true,
	".venv":        true,
	"venv":         true,
	"packages":     true,
}

type localJobStore struct {
	mu   sync.Mutex
	jobs map[string]map[string]any
}

func newLocalJobStore() *localJobStore {
	return &localJobStore{jobs: map[string]map[string]any{}}
}

func (c *Client) localBaseCwd() string {
	if strings.TrimSpace(c.LocalCwd) != "" {
		if abs, err := filepath.Abs(c.LocalCwd); err == nil {
			return abs
		}
		return c.LocalCwd
	}
	if wd, err := os.Getwd(); err == nil {
		return wd
	}
	return "."
}

func (c *Client) resolveLocalPath(p string) string {
	base := c.localBaseCwd()
	p = strings.TrimSpace(p)
	if p == "" || p == "." {
		return base
	}
	clean := filepath.FromSlash(p)
	if filepath.IsAbs(clean) {
		return filepath.Clean(clean)
	}
	return filepath.Clean(filepath.Join(base, clean))
}

func (c *Client) resolveLocalPathChecked(p string) (string, *APIError) {
	resolved := c.resolveLocalPath(p)
	if strings.TrimSpace(c.SandboxRoot) == "" {
		return resolved, nil
	}
	checked, err := validateSandboxPath(c.SandboxRoot, resolved)
	if err != nil {
		return "", &APIError{Code: "SANDBOX_VIOLATION", Message: err.Error()}
	}
	return checked, nil
}

func localRelSlash(base, full string) string {
	rel, err := filepath.Rel(base, full)
	if err != nil {
		return filepath.ToSlash(full)
	}
	return filepath.ToSlash(rel)
}

func localShouldSkipDir(name string, includeHidden bool) bool {
	if localIgnoredDirs[strings.ToLower(name)] {
		return true
	}
	if !includeHidden && strings.HasPrefix(name, ".") && name != "." && name != ".." {
		return true
	}
	return false
}

// doLocal executes any /api/v1/* operation directly in-process with zero network/daemon overhead.
func (c *Client) doLocal(method, apiPath string, body any, out any) (int, *Envelope, []byte, error) {
	reqID, _ := newRandomHistoryID()
	c.LastRequestID = reqID

	var reqMap map[string]any
	if body != nil {
		b, err := json.Marshal(body)
		if err != nil {
			return 0, nil, nil, err
		}
		_ = json.Unmarshal(b, &reqMap)
	}
	if reqMap == nil {
		reqMap = map[string]any{}
	}

	var data any
	var apiErr *APIError
	status := http.StatusOK

	switch {
	case apiPath == "/api/v1/handshake":
		data = map[string]any{
			"handshake_id":     "hs_local",
			"protocol_version": handshakeProtocol,
			"server":           map[string]any{"name": "lsh-local", "version": cliVersion},
			"capabilities":     []string{"handshake", "fs", "batch", "exec_check", "shell", "local"},
			"limits":           map[string]any{"default_shell": "pwsh", "max_inline_chars": 65536},
		}
	case apiPath == "/api/v1/health":
		data = map[string]any{
			"status":        "ok",
			"mode":          "local",
			"version":       cliVersion,
			"allowed_roots": []string{c.localBaseCwd()},
		}
	case apiPath == "/api/v1/fs/list":
		data, apiErr, status = c.localFsList(reqMap)
	case apiPath == "/api/v1/fs/tree":
		data, apiErr, status = c.localFsTree(reqMap)
	case apiPath == "/api/v1/fs/find", apiPath == "/api/v1/fs/search":
		data, apiErr, status = c.localFsFind(reqMap)
	case apiPath == "/api/v1/fs/grep":
		data, apiErr, status = c.localFsGrep(reqMap)
	case apiPath == "/api/v1/fs/read":
		data, apiErr, status = c.localFsRead(reqMap)
	case apiPath == "/api/v1/fs/write":
		data, apiErr, status = c.localFsWrite(reqMap)
	case apiPath == "/api/v1/fs/edit":
		data, apiErr, status = c.localFsEdit(reqMap)
	case apiPath == "/api/v1/fs/delete":
		data, apiErr, status = c.localFsDelete(reqMap)
	case apiPath == "/api/v1/fs/copy":
		data, apiErr, status = c.localFsCopy(reqMap)
	case apiPath == "/api/v1/fs/move":
		data, apiErr, status = c.localFsMove(reqMap)
	case apiPath == "/api/v1/fs/mkdir":
		data, apiErr, status = c.localFsMkdir(reqMap)
	case apiPath == "/api/v1/fs/stat":
		data, apiErr, status = c.localFsStat(reqMap)
	case apiPath == "/api/v1/sys/which":
		data, apiErr, status = c.localSysWhich(reqMap)
	case apiPath == "/api/v1/sysinfo":
		data, apiErr, status = c.localSysInfo()
	case apiPath == "/api/v1/batch":
		data, apiErr, status = c.localFsBatch(reqMap)
	case apiPath == "/api/v1/exec/check":
		data, apiErr, status = c.localExecCheck(reqMap)
	case apiPath == "/api/v1/shell/exec":
		data, apiErr, status = c.localShellExec(reqMap)
	case apiPath == "/api/v1/shell/start":
		data, apiErr, status = c.localShellStart(reqMap)
	case apiPath == "/api/v1/shell/status":
		data, apiErr, status = c.localShellStatus(reqMap)
	default:
		status = http.StatusNotFound
		apiErr = &APIError{Code: "NOT_SUPPORTED_LOCAL", Message: fmt.Sprintf("endpoint %s is not supported in local mode", apiPath)}
	}

	env := &Envelope{Ok: apiErr == nil, Error: apiErr, RequestID: reqID}
	if apiErr == nil && data != nil {
		rawData, _ := json.Marshal(data)
		env.Data = rawData
		if out != nil {
			_ = json.Unmarshal(rawData, out)
		}
	}
	rawEnv, _ := json.Marshal(env)
	return status, env, rawEnv, nil
}

// --------------------------------------------------------------------------- Local FS operations

func (c *Client) localFsList(req map[string]any) (any, *APIError, int) {
	root, sErr := c.resolveLocalPathChecked(getString(req, "path"))
	if sErr != nil {
		return nil, sErr, http.StatusForbidden
	}
	maxDepth := 1
	if n, ok := getNumber(req, "max_depth"); ok && int(n) > 0 {
		maxDepth = int(n)
	}
	includeHidden := getBool(req, "include_hidden")
	maxResults := 500
	if n, ok := getNumber(req, "max_results"); ok && int(n) > 0 {
		maxResults = int(n)
	}

	info, err := os.Stat(root)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, &APIError{Code: "PATH_NOT_FOUND", Message: fmt.Sprintf("Path does not exist: %s", root)}, http.StatusNotFound
		}
		return nil, &APIError{Code: "FS_ERROR", Message: err.Error()}, http.StatusInternalServerError
	}
	if !info.IsDir() {
		return map[string]any{
			"entries": []map[string]any{{"relative_path": filepath.Base(root), "type": "file", "size_bytes": info.Size()}},
		}, nil, http.StatusOK
	}

	// If caller explicitly targets a bin/obj/dist directory, don't filter it out.
	lowerRoot := strings.ToLower(filepath.ToSlash(root))
	explicitBuildDir := strings.Contains(lowerRoot, "/bin/") || strings.HasSuffix(lowerRoot, "/bin") ||
		strings.Contains(lowerRoot, "/obj/") || strings.HasSuffix(lowerRoot, "/obj")

	var entries []map[string]any
	_ = filepath.WalkDir(root, func(p string, d fs.DirEntry, werr error) error {
		if werr != nil || p == root {
			return nil
		}
		rel, rerr := filepath.Rel(root, p)
		if rerr != nil {
			return nil
		}
		relS := filepath.ToSlash(rel)
		depth := strings.Count(relS, "/") + 1
		name := d.Name()
		if d.IsDir() {
			if !explicitBuildDir && localShouldSkipDir(name, includeHidden) {
				return filepath.SkipDir
			}
			if !includeHidden && strings.HasPrefix(name, ".") {
				return filepath.SkipDir
			}
			if len(entries) < maxResults {
				entries = append(entries, map[string]any{"relative_path": relS, "type": "directory"})
			}
			if depth >= maxDepth {
				return filepath.SkipDir
			}
			return nil
		}
		if !includeHidden && strings.HasPrefix(name, ".") {
			return nil
		}
		if len(entries) >= maxResults {
			return fs.SkipAll
		}
		sz := int64(0)
		if fi, ferr := d.Info(); ferr == nil {
			sz = fi.Size()
		}
		entries = append(entries, map[string]any{"relative_path": relS, "type": "file", "size_bytes": sz})
		return nil
	})
	sort.Slice(entries, func(i, j int) bool {
		return getString(entries[i], "relative_path") < getString(entries[j], "relative_path")
	})
	return map[string]any{"entries": entries}, nil, http.StatusOK
}

func (c *Client) localFsSearch(req map[string]any) (any, *APIError, int) {
	root, sErr := c.resolveLocalPathChecked(getString(req, "root"))
	if sErr != nil {
		return nil, sErr, http.StatusForbidden
	}
	glob := getString(req, "glob_pattern")
	if glob == "" {
		glob = "*"
	}
	limit := 200
	if n, ok := getNumber(req, "max_results"); ok && int(n) > 0 {
		limit = int(n)
	}
	glob = filepath.ToSlash(glob)
	hasSlash := strings.Contains(glob, "/")
	re := localGlobToRegexp(glob)

	var matches []map[string]any
	err := filepath.WalkDir(root, func(p string, d fs.DirEntry, werr error) error {
		if werr != nil || p == root {
			return nil
		}
		if d.IsDir() {
			if localShouldSkipDir(d.Name(), false) {
				return filepath.SkipDir
			}
			return nil
		}
		rel := localRelSlash(root, p)
		target := filepath.Base(rel)
		if hasSlash {
			target = rel
		}
		if re.MatchString(target) {
			matches = append(matches, map[string]any{"relative_path": rel, "path": p})
			if len(matches) >= limit {
				return fs.SkipAll
			}
		}
		return nil
	})
	if err != nil {
		return nil, &APIError{Code: "FS_ERROR", Message: err.Error()}, http.StatusInternalServerError
	}
	sort.Slice(matches, func(i, j int) bool {
		return getString(matches[i], "relative_path") < getString(matches[j], "relative_path")
	})
	return map[string]any{"matches": matches}, nil, http.StatusOK
}

func localGlobToRegexp(glob string) *regexp.Regexp {
	var sb strings.Builder
	sb.WriteString("(?i)^")
	for i := 0; i < len(glob); i++ {
		ch := glob[i]
		switch ch {
		case '*':
			if i+1 < len(glob) && glob[i+1] == '*' {
				if i+2 < len(glob) && glob[i+2] == '/' {
					sb.WriteString("(?:.*/)?")
					i += 2
				} else {
					sb.WriteString(".*")
					i++
				}
			} else {
				sb.WriteString("[^/]*")
			}
		case '?':
			sb.WriteString("[^/]")
		case '.', '+', '(', ')', '|', '^', '$', '{', '}', '[', ']', '\\':
			sb.WriteByte('\\')
			sb.WriteByte(ch)
		default:
			sb.WriteByte(ch)
		}
	}
	sb.WriteByte('$')
	return regexp.MustCompile(sb.String())
}

func (c *Client) localFsGrep(req map[string]any) (any, *APIError, int) {
	root, sErr := c.resolveLocalPathChecked(getString(req, "root"))
	if sErr != nil {
		return nil, sErr, http.StatusForbidden
	}
	pattern := getString(req, "pattern")
	isRegex := getBool(req, "is_regex")
	fileGlob := strings.TrimSpace(getString(req, "file_glob"))
	ctxLines := 0
	if n, ok := getNumber(req, "context_lines"); ok && int(n) > 0 {
		ctxLines = int(n)
	}
	limit := 100
	if n, ok := getNumber(req, "max_results"); ok && int(n) > 0 {
		limit = int(n)
	}
	if pattern == "" {
		return nil, &APIError{Code: "PATTERN_REQUIRED", Message: "pattern is required"}, http.StatusBadRequest
	}

	var pathGlobFiles []string
	var extraGlob string
	fi, serr := os.Stat(root)
	if serr != nil && strings.ContainsAny(root, "*?[") {
		dir := filepath.Dir(root)
		base := filepath.Base(root)
		if !strings.ContainsAny(dir, "*?[") {
			if dfi, derr := os.Stat(dir); derr == nil && dfi.IsDir() {
				root = dir
				fi = dfi
				serr = nil
				if fileGlob == "" {
					fileGlob = base
				} else {
					extraGlob = base
				}
			}
		} else if matched, gerr := filepath.Glob(root); gerr == nil {
			for _, m := range matched {
				if mfi, merr := os.Stat(m); merr == nil && !mfi.IsDir() {
					pathGlobFiles = append(pathGlobFiles, m)
				}
			}
			root = dir
			for strings.ContainsAny(root, "*?[") {
				parent := filepath.Dir(root)
				if parent == root {
					break
				}
				root = parent
			}
			if dfi, derr := os.Stat(root); derr == nil {
				fi = dfi
				serr = nil
			}
		}
	}
	if serr != nil {
		if os.IsNotExist(serr) {
			return nil, &APIError{Code: "PATH_NOT_FOUND", Message: fmt.Sprintf("Path does not exist: %s", root)}, http.StatusNotFound
		}
		return nil, &APIError{Code: "FS_ERROR", Message: serr.Error()}, http.StatusInternalServerError
	}

	var re *regexp.Regexp
	literalFallback := false
	literalIgnoreCase := false
	if isRegex {
		var err error
		re, err = regexp.Compile(pattern)
		if err != nil {
			isRegex = false
			literalFallback = true
			if strings.HasPrefix(pattern, "(?i)") {
				pattern = strings.TrimPrefix(pattern, "(?i)")
				literalIgnoreCase = true
			}
		}
	}

	// Fast path: use rg --json when installed and no context lines or multi-glob files are requested
	// (when ctxLines > 0, use native Go fallback so context_before/context_after are populated).
	if ctxLines == 0 && len(pathGlobFiles) == 0 && extraGlob == "" {
		if rgPath, err := exec.LookPath("rg"); err == nil {
			if matches, ok := localRunRipgrepJSON(rgPath, root, fi.IsDir(), pattern, isRegex, literalIgnoreCase, fileGlob, ctxLines, limit); ok {
				res := map[string]any{"matches": matches}
				if literalFallback {
					res["literal_fallback"] = true
				}
				return res, nil, http.StatusOK
			}
		}
	}

	matchGlob := func(g, rel, name string) bool {
		if g == "" {
			return true
		}
		lg := strings.ToLower(g)
		ok1, _ := filepath.Match(lg, strings.ToLower(name))
		ok2, _ := filepath.Match(lg, strings.ToLower(filepath.ToSlash(rel)))
		return ok1 || ok2
	}

	// Native Go multi-core fallback
	var files []string
	if len(pathGlobFiles) > 0 {
		for _, p := range pathGlobFiles {
			rel := localRelSlash(root, p)
			if matchGlob(fileGlob, rel, filepath.Base(p)) {
				files = append(files, p)
			}
		}
		sort.Strings(files)
	} else if !fi.IsDir() {
		files = []string{root}
	} else {
		_ = filepath.WalkDir(root, func(p string, d fs.DirEntry, werr error) error {
			if werr != nil || p == root {
				return nil
			}
			if d.IsDir() {
				if localShouldSkipDir(d.Name(), false) {
					return filepath.SkipDir
				}
				return nil
			}
			rel := localRelSlash(root, p)
			if !matchGlob(fileGlob, rel, d.Name()) || !matchGlob(extraGlob, rel, d.Name()) {
				return nil
			}
			if fileGlob != "" || extraGlob != "" || isCtxTextCandidate(d.Name()) {
				files = append(files, p)
			}
			return nil
		})
		sort.Strings(files)
	}

	lowerPat := ""
	if literalIgnoreCase {
		lowerPat = strings.ToLower(pattern)
	}

	workers := runtime.NumCPU()
	if workers > 8 {
		workers = 8
	}
	if workers < 1 {
		workers = 1
	}
	jobs := make(chan string, len(files))
	for _, f := range files {
		jobs <- f
	}
	close(jobs)

	var mu sync.Mutex
	var matches []map[string]any
	var wg sync.WaitGroup

	for w := 0; w < workers; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for fp := range jobs {
				mu.Lock()
				full := len(matches) >= limit
				mu.Unlock()
				if full {
					return
				}
				raw, rerr := os.ReadFile(fp)
				if rerr != nil || len(raw) > 8*1024*1024 || bytes.IndexByte(raw[:localMinInt(len(raw), 4096)], 0) >= 0 {
					continue
				}
				lines := strings.Split(strings.ReplaceAll(strings.ReplaceAll(string(raw), "\r\n", "\n"), "\r", "\n"), "\n")
				rel := localRelSlash(root, fp)
				if !fi.IsDir() {
					rel = filepath.Base(fp)
				}
				for idx, l := range lines {
					hit := false
					if re != nil {
						hit = re.MatchString(l)
					} else if literalIgnoreCase {
						hit = strings.Contains(strings.ToLower(l), lowerPat)
					} else {
						hit = strings.Contains(l, pattern)
					}
					if !hit {
						continue
					}
					var before, after []map[string]any
					for k := localMaxInt(0, idx-ctxLines); k < idx; k++ {
						before = append(before, map[string]any{"line_number": k + 1, "text": lines[k]})
					}
					for k := idx + 1; k <= localMinInt(len(lines)-1, idx+ctxLines); k++ {
						after = append(after, map[string]any{"line_number": k + 1, "text": lines[k]})
					}
					entry := map[string]any{
						"relative_path": rel,
						"path":          fp,
						"line_number":   idx + 1,
						"text":          l,
					}
					if len(before) > 0 {
						entry["context_before"] = before
					}
					if len(after) > 0 {
						entry["context_after"] = after
					}
					mu.Lock()
					if len(matches) < limit {
						matches = append(matches, entry)
					}
					mu.Unlock()
				}
			}
		}()
	}
	wg.Wait()
	res := map[string]any{"matches": matches}
	if literalFallback {
		res["literal_fallback"] = true
	}
	return res, nil, http.StatusOK
}

func localRunRipgrepJSON(rgPath, root string, isDir bool, pattern string, isRegex, literalIgnoreCase bool, fileGlob string, ctxLines, limit int) ([]map[string]any, bool) {
	rgArgs := []string{"--json"}
	if !isRegex {
		rgArgs = append(rgArgs, "-F")
	}
	if literalIgnoreCase {
		rgArgs = append(rgArgs, "-i")
	}
	if ctxLines > 0 {
		rgArgs = append(rgArgs, "-C", strconv.Itoa(ctxLines))
	}
	if !isDir {
		rgArgs = append(rgArgs, "--no-ignore", "--hidden")
	} else {
		lowerRoot := strings.ToLower(filepath.ToSlash(root))
		if strings.Contains(lowerRoot, "/node_modules") || strings.Contains(lowerRoot, "/.cache") || strings.Contains(lowerRoot, "/.local") {
			rgArgs = append(rgArgs, "--no-ignore", "--hidden")
		}
		for _, d := range []string{"!.git/*", "!bin/*", "!obj/*", "!node_modules/*", "!dist/*"} {
			rgArgs = append(rgArgs, "-g", d)
		}
		if fileGlob != "" {
			rgArgs = append(rgArgs, "-g", fileGlob)
		}
	}
	var cmd *exec.Cmd
	if isDir {
		rgArgs = append(rgArgs, "--", pattern, ".")
		cmd = exec.Command(rgPath, rgArgs...)
		cmd.Dir = root
	} else {
		rgArgs = append(rgArgs, "--", pattern, root)
		cmd = exec.Command(rgPath, rgArgs...)
	}
	var outBuf bytes.Buffer
	cmd.Stdout = &outBuf
	err := cmd.Run()
	if err != nil {
		if ee, ok := err.(*exec.ExitError); ok && ee.ExitCode() == 1 {
			return []map[string]any{}, true
		}
		return nil, false
	}

	var matches []map[string]any
	for _, line := range strings.Split(outBuf.String(), "\n") {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		var evt struct {
			Type string `json:"type"`
			Data struct {
				Path       struct{ Text string } `json:"path"`
				Lines      struct{ Text string } `json:"lines"`
				LineNumber int                   `json:"line_number"`
			} `json:"data"`
		}
		if json.Unmarshal([]byte(line), &evt) != nil || evt.Type != "match" {
			continue
		}
		rel := filepath.ToSlash(strings.TrimPrefix(strings.TrimPrefix(evt.Data.Path.Text, `.\`), "./"))
		if !isDir {
			rel = filepath.Base(root)
		}
		text := strings.TrimRight(evt.Data.Lines.Text, "\r\n")
		matches = append(matches, map[string]any{
			"relative_path": rel,
			"path":          evt.Data.Path.Text,
			"line_number":   evt.Data.LineNumber,
			"text":          text,
		})
		if len(matches) >= limit {
			break
		}
	}
	return matches, true
}

func (c *Client) localFsRead(req map[string]any) (any, *APIError, int) {
	full, sErr := c.resolveLocalPathChecked(getString(req, "path"))
	if sErr != nil {
		return nil, sErr, http.StatusForbidden
	}
	raw, err := os.ReadFile(full)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, &APIError{Code: "FILE_NOT_FOUND", Message: fmt.Sprintf("File does not exist: %s", full)}, http.StatusNotFound
		}
		return nil, &APIError{Code: "FS_ERROR", Message: err.Error()}, http.StatusInternalServerError
	}
	sum := sha256.Sum256(raw)
	shaHex := hex.EncodeToString(sum[:])

	trimmedRaw := bytes.TrimPrefix(raw, []byte{0xEF, 0xBB, 0xBF})
	eol := "lf"
	if bytes.Contains(trimmedRaw, []byte("\r\n")) {
		eol = "crlf"
	}
	norm := strings.ReplaceAll(strings.ReplaceAll(string(trimmedRaw), "\r\n", "\n"), "\r", "\n")
	if norm == "" {
		return map[string]any{"path": full, "content": "", "total_lines": 0, "sha256": shaHex, "eol": eol}, nil, http.StatusOK
	}
	lines := strings.Split(strings.TrimSuffix(norm, "\n"), "\n")
	total := len(lines)

	st := 0
	if n, ok := getNumber(req, "start_line"); ok {
		st = int(n)
	}
	en := 0
	if n, ok := getNumber(req, "end_line"); ok {
		en = int(n)
	}
	content := norm
	if st > 0 || en > 0 {
		if st <= 0 {
			st = 1
		}
		if st > total {
			return nil, &APIError{
				Code:    "LINE_OUT_OF_RANGE",
				Message: fmt.Sprintf("start_line %d is beyond total_lines %d", st, total),
				Hint:    "Call cat without line arguments first to inspect total_lines.",
			}, http.StatusBadRequest
		}
		if en <= 0 || en > total {
			en = total
		}
		if en < st {
			return nil, &APIError{Code: "LINE_OUT_OF_RANGE", Message: fmt.Sprintf("end_line %d < start_line %d", en, st)}, http.StatusBadRequest
		}
		content = strings.Join(lines[st-1:en], "\n") + "\n"
	}
	return map[string]any{
		"path":        full,
		"content":     content,
		"total_lines": total,
		"sha256":      shaHex,
		"eol":         eol,
	}, nil, http.StatusOK
}

func (c *Client) localFsWrite(req map[string]any) (any, *APIError, int) {
	full, sErr := c.resolveLocalPathChecked(getString(req, "path"))
	if sErr != nil {
		return nil, sErr, http.StatusForbidden
	}
	content := getString(req, "content")
	eolReq := strings.ToLower(getString(req, "eol"))

	outText := content
	if existing, err := os.ReadFile(full); err == nil {
		norm := strings.ReplaceAll(strings.ReplaceAll(content, "\r\n", "\n"), "\r", "\n")
		if eolReq == "lf" || (eolReq == "" && !bytes.Contains(existing, []byte("\r\n")) && bytes.Contains(existing, []byte("\n"))) {
			outText = norm
		} else if eolReq == "crlf" || bytes.Contains(existing, []byte("\r\n")) {
			outText = strings.ReplaceAll(norm, "\n", "\r\n")
		}
	} else if eolReq == "lf" {
		outText = strings.ReplaceAll(strings.ReplaceAll(content, "\r\n", "\n"), "\r", "\n")
	} else if eolReq == "crlf" {
		norm := strings.ReplaceAll(strings.ReplaceAll(content, "\r\n", "\n"), "\r", "\n")
		outText = strings.ReplaceAll(norm, "\n", "\r\n")
	}

	data := []byte(outText)
	if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
		return nil, &APIError{Code: "WRITE_FAILED", Message: err.Error()}, http.StatusInternalServerError
	}
	tmp := full + ".lsh.tmp"
	if err := os.WriteFile(tmp, data, 0o644); err != nil {
		return nil, &APIError{Code: "WRITE_FAILED", Message: err.Error()}, http.StatusInternalServerError
	}
	if err := localRetryIO(func() error { return os.Rename(tmp, full) }); err != nil {
		_ = os.Remove(tmp)
		if werr := localRetryIO(func() error { return os.WriteFile(full, data, 0o644) }); werr != nil {
			return nil, &APIError{Code: "WRITE_FAILED", Message: werr.Error()}, http.StatusInternalServerError
		}
	}
	sum := sha256.Sum256(data)
	return map[string]any{
		"path":          full,
		"changed":       true,
		"bytes_written": len(data),
		"sha256":        hex.EncodeToString(sum[:]),
	}, nil, http.StatusOK
}

func (c *Client) localFsEdit(req map[string]any) (any, *APIError, int) {
	full, sErr := c.resolveLocalPathChecked(getString(req, "path"))
	if sErr != nil {
		return nil, sErr, http.StatusForbidden
	}
	oldStr := getString(req, "old_string")
	newStr := getString(req, "new_string")
	replaceAll := getBool(req, "replace_all")
	dryRun := getBool(req, "dry_run")

	if oldStr == "" {
		return nil, &APIError{Code: "OLD_STRING_REQUIRED", Message: "old_string must not be empty"}, http.StatusBadRequest
	}
	raw, err := os.ReadFile(full)
	if err != nil {
		if os.IsNotExist(err) {
			return nil, &APIError{Code: "FILE_NOT_FOUND", Message: fmt.Sprintf("File does not exist: %s", full)}, http.StatusNotFound
		}
		return nil, &APIError{Code: "FS_ERROR", Message: err.Error()}, http.StatusInternalServerError
	}
	hasBOM := bytes.HasPrefix(raw, []byte{0xEF, 0xBB, 0xBF})
	if hasBOM {
		raw = raw[3:]
	}
	text := string(raw)
	eol := "\n"
	if strings.Contains(text, "\r\n") {
		eol = "\r\n"
	}
	normText := strings.ReplaceAll(strings.ReplaceAll(text, "\r\n", "\n"), "\r", "\n")
	normOld := strings.ReplaceAll(strings.ReplaceAll(oldStr, "\r\n", "\n"), "\r", "\n")
	normNew := strings.ReplaceAll(strings.ReplaceAll(newStr, "\r\n", "\n"), "\r", "\n")

	var updated string
	count := strings.Count(normText, normOld)
	switch {
	case count == 1:
		updated = strings.Replace(normText, normOld, normNew, 1)
	case count > 1 && replaceAll:
		updated = strings.ReplaceAll(normText, normOld, normNew)
	case count > 1:
		return nil, &APIError{Code: "EDIT_MATCH_NOT_UNIQUE", Message: fmt.Sprintf("old_string matched %d locations; provide more context or pass --all", count)}, http.StatusConflict
	default:
		if res, ok, fcount := localTryTrimmedLineReplace(normText, normOld, normNew); ok {
			updated = res
		} else if fcount > 1 {
			return nil, &APIError{Code: "EDIT_MATCH_NOT_UNIQUE", Message: fmt.Sprintf("old_string matched %d locations (whitespace-trimmed)", fcount)}, http.StatusConflict
		} else {
			nearby := localBuildNearbyContext(normText, normOld)
			det, _ := json.Marshal(map[string]any{"match_count": 0, "nearby_context": nearby})
			return nil, &APIError{
				Code:    "EDIT_MATCH_NOT_FOUND",
				Message: fmt.Sprintf("old_string was not found in %s", full),
				Hint:    "Check nearby lines and retry.",
				Details: det,
			}, http.StatusBadRequest
		}
	}

	if eol == "\r\n" {
		updated = strings.ReplaceAll(updated, "\n", "\r\n")
	}
	var outBytes []byte
	if hasBOM {
		outBytes = append([]byte{0xEF, 0xBB, 0xBF}, []byte(updated)...)
	} else {
		outBytes = []byte(updated)
	}
	if !dryRun {
		if err := os.WriteFile(full, outBytes, 0o644); err != nil {
			return nil, &APIError{Code: "WRITE_FAILED", Message: err.Error()}, http.StatusInternalServerError
		}
	}
	sum := sha256.Sum256(outBytes)
	return map[string]any{
		"path":    full,
		"changed": updated != text,
		"dry_run": dryRun,
		"sha256":  hex.EncodeToString(sum[:]),
	}, nil, http.StatusOK
}

func localTryTrimmedLineReplace(normText, normOld, normNew string) (string, bool, int) {
	oldLines := strings.Split(normOld, "\n")
	hasNonEmpty := false
	for _, l := range oldLines {
		if strings.TrimSpace(l) != "" {
			hasNonEmpty = true
			break
		}
	}
	if !hasNonEmpty {
		return "", false, 0
	}
	fileLines := strings.Split(normText, "\n")
	if len(fileLines) < len(oldLines) {
		return "", false, 0
	}
	var matches []int
	for i := 0; i <= len(fileLines)-len(oldLines); i++ {
		ok := true
		for k := 0; k < len(oldLines); k++ {
			if strings.TrimSpace(fileLines[i+k]) != strings.TrimSpace(oldLines[k]) {
				ok = false
				break
			}
		}
		if ok {
			matches = append(matches, i)
		}
	}
	if len(matches) != 1 {
		return "", false, len(matches)
	}
	startIdx := matches[0]
	fileIndent, oldIndent := "", ""
	for k := 0; k < len(oldLines); k++ {
		if strings.TrimSpace(oldLines[k]) != "" {
			fileIndent = localLeadingWS(fileLines[startIdx+k])
			oldIndent = localLeadingWS(oldLines[k])
			break
		}
	}
	newLines := strings.Split(normNew, "\n")
	adjusted := make([]string, len(newLines))
	for idx, nl := range newLines {
		if strings.TrimSpace(nl) == "" {
			adjusted[idx] = ""
			continue
		}
		if oldIndent != "" && strings.HasPrefix(nl, oldIndent) {
			adjusted[idx] = fileIndent + nl[len(oldIndent):]
		} else if oldIndent == "" && fileIndent != "" {
			adjusted[idx] = fileIndent + nl
		} else {
			adjusted[idx] = nl
		}
	}
	out := make([]string, 0, len(fileLines)-len(oldLines)+len(adjusted))
	out = append(out, fileLines[:startIdx]...)
	out = append(out, adjusted...)
	out = append(out, fileLines[startIdx+len(oldLines):]...)
	return strings.Join(out, "\n"), true, 1
}

func localLeadingWS(s string) string {
	i := 0
	for i < len(s) && (s[i] == ' ' || s[i] == '\t') {
		i++
	}
	return s[:i]
}

func localBuildNearbyContext(normText, normOld string) []map[string]any {
	lines := strings.Split(strings.TrimSuffix(normText, "\n"), "\n")
	if len(lines) == 0 || (len(lines) == 1 && lines[0] == "") {
		return nil
	}
	needle := ""
	for _, l := range strings.Split(normOld, "\n") {
		if t := strings.TrimSpace(l); t != "" {
			needle = strings.ToLower(t)
			break
		}
	}
	bestIdx, bestScore := 0, 0
	if needle != "" {
		tokens := strings.Fields(needle)
		bigrams := map[string]struct{}{}
		r := []rune(needle)
		for i := 0; i+1 < len(r); i++ {
			bigrams[string(r[i:i+2])] = struct{}{}
		}
		for i, l := range lines {
			low := strings.ToLower(strings.TrimSpace(l))
			if low == "" {
				continue
			}
			score := 0
			for _, tok := range tokens {
				if len(tok) >= 2 && strings.Contains(low, tok) {
					score += 10
				}
			}
			for bg := range bigrams {
				if strings.Contains(low, bg) {
					score += 2
				}
			}
			minL := localMinInt(len(low), len(needle))
			pref := 0
			for pref < minL && low[pref] == needle[pref] {
				pref++
			}
			score += pref
			if score > bestScore {
				bestScore = score
				bestIdx = i
			}
		}
	}
	st := localMaxInt(0, bestIdx-2)
	en := localMinInt(len(lines)-1, bestIdx+3)
	out := make([]map[string]any, 0, en-st+1)
	for i := st; i <= en; i++ {
		out = append(out, map[string]any{"line_number": i + 1, "text": lines[i]})
	}
	return out
}

func (c *Client) localFsDelete(req map[string]any) (any, *APIError, int) {
	full, sErr := c.resolveLocalPathChecked(getString(req, "path"))
	if sErr != nil {
		return nil, sErr, http.StatusForbidden
	}
	if _, err := os.Stat(full); err != nil {
		if os.IsNotExist(err) {
			return nil, &APIError{Code: "PATH_NOT_FOUND", Message: fmt.Sprintf("Path does not exist: %s", full)}, http.StatusNotFound
		}
	}
	if err := os.RemoveAll(full); err != nil {
		return nil, &APIError{Code: "DELETE_FAILED", Message: err.Error()}, http.StatusInternalServerError
	}
	return map[string]any{"path": full, "deleted": true}, nil, http.StatusOK
}

func (c *Client) localFsBatch(req map[string]any) (any, *APIError, int) {
	rawSteps, _ := req["steps"].([]any)
	failFast := true
	if v, ok := req["fail_fast"].(bool); ok {
		failFast = v
	}
	results := make([]map[string]any, 0, len(rawSteps))
	allOk := true
	for i, it := range rawSteps {
		step, _ := it.(map[string]any)
		op := strings.ToLower(strings.TrimSpace(getString(step, "op")))
		var data any
		var aerr *APIError
		switch op {
		case "read":
			data, aerr, _ = c.localFsRead(step)
		case "list":
			data, aerr, _ = c.localFsList(step)
		case "search":
			data, aerr, _ = c.localFsSearch(step)
		case "grep":
			data, aerr, _ = c.localFsGrep(step)
		case "write":
			data, aerr, _ = c.localFsWrite(step)
		case "edit":
			data, aerr, _ = c.localFsEdit(step)
		case "delete":
			data, aerr, _ = c.localFsDelete(step)
		default:
			aerr = &APIError{Code: "BATCH_UNKNOWN_OP", Message: fmt.Sprintf("Unsupported batch op %q", op)}
		}
		if aerr != nil {
			allOk = false
			results = append(results, map[string]any{"index": i, "op": op, "ok": false, "error": map[string]any{"code": aerr.Code, "message": aerr.Message}})
			if failFast {
				break
			}
		} else {
			results = append(results, map[string]any{"index": i, "op": op, "ok": true, "data": data})
		}
	}
	return map[string]any{"all_ok": allOk, "results": results}, nil, http.StatusOK
}

// --------------------------------------------------------------------------- Local Parallel Check & Shell Exec

func (c *Client) localExecCheck(req map[string]any) (any, *APIError, int) {
	fileName := strings.TrimSpace(getString(req, "file"))
	if fileName == "" {
		return nil, &APIError{Code: "FILE_REQUIRED", Message: "file is required"}, http.StatusBadRequest
	}
	cwd := c.resolveLocalPath(getString(req, "cwd"))
	timeoutMs := 15000
	if n, ok := getNumber(req, "timeout_ms"); ok && int(n) > 0 {
		timeoutMs = int(n)
	}
	var prefixArgs []string
	if pa, ok := req["prefix_args"].([]any); ok {
		for _, a := range pa {
			prefixArgs = append(prefixArgs, fmt.Sprint(a))
		}
	}
	rawCases, _ := req["cases"].([]any)
	if len(rawCases) == 0 {
		return nil, &APIError{Code: "CASES_REQUIRED", Message: "cases must not be empty"}, http.StatusBadRequest
	}
	baseEnv := getMap(req, "env")

	workers := runtime.NumCPU()
	if workers > 8 {
		workers = 8
	}
	if workers < 1 {
		workers = 1
	}
	outcomes := make([]map[string]any, len(rawCases))
	sem := make(chan struct{}, workers)
	var wg sync.WaitGroup

	for i, it := range rawCases {
		cm, _ := it.(map[string]any)
		wg.Add(1)
		go func(idx int, caseMap map[string]any) {
			defer wg.Done()
			sem <- struct{}{}
			defer func() { <-sem }()

			ctx, cancel := context.WithTimeout(context.Background(), time.Duration(timeoutMs)*time.Millisecond)
			defer cancel()

			allArgs := make([]string, 0, len(prefixArgs)+4)
			allArgs = append(allArgs, prefixArgs...)
			if ca, ok := caseMap["args"].([]any); ok {
				for _, a := range ca {
					allArgs = append(allArgs, fmt.Sprint(a))
				}
			}
			cmd := exec.CommandContext(ctx, fileName, allArgs...)
			cmd.Dir = cwd
			caseEnv := getMap(caseMap, "env")
			if len(baseEnv) > 0 || len(caseEnv) > 0 {
				env := os.Environ()
				for k, v := range baseEnv {
					env = append(env, fmt.Sprintf("%s=%v", k, v))
				}
				for k, v := range caseEnv {
					env = append(env, fmt.Sprintf("%s=%v", k, v))
				}
				cmd.Env = env
			}
			var outBuf, errBuf bytes.Buffer
			cmd.Stdout = &outBuf
			cmd.Stderr = &errBuf
			rerr := cmd.Run()

			o := map[string]any{"i": idx, "exit": 0, "out": outBuf.String(), "err": errBuf.String()}
			if errors.Is(ctx.Err(), context.DeadlineExceeded) {
				o["exit"] = 124
				o["timed_out"] = true
			} else if rerr != nil {
				if ee, ok := rerr.(*exec.ExitError); ok {
					o["exit"] = ee.ExitCode()
				} else {
					o["exit"] = 127
					o["error"] = rerr.Error()
				}
			}
			outcomes[idx] = o
		}(i, cm)
	}
	wg.Wait()
	return map[string]any{"outcomes": outcomes}, nil, http.StatusOK
}

func (c *Client) localShellExec(req map[string]any) (any, *APIError, int) {
	command := strings.TrimSpace(getString(req, "command"))
	if command == "" {
		return nil, &APIError{Code: "COMMAND_REQUIRED", Message: "command is required"}, http.StatusBadRequest
	}
	if c.ExecPolicy != nil {
		if err := c.ExecPolicy.Check(command); err != nil {
			return nil, &APIError{Code: "EXEC_DENIED", Message: err.Error()}, http.StatusForbidden
		}
	}
	cwd, sErr := c.resolveLocalPathChecked(getString(req, "cwd"))
	if sErr != nil {
		return nil, sErr, http.StatusForbidden
	}
	shell := strings.ToLower(strings.TrimSpace(getString(req, "shell")))
	timeoutSec := 120
	if n, ok := getNumber(req, "timeout_sec"); ok && int(n) > 0 {
		timeoutSec = int(n)
	}
	parentCtx := c.Ctx
	if parentCtx == nil {
		parentCtx = context.Background()
	}
	ctx, cancel := context.WithTimeout(parentCtx, time.Duration(timeoutSec)*time.Second)
	defer cancel()

	var cmd *exec.Cmd
	if runtime.GOOS != "windows" {
		if shell == "" || shell == "pwsh" || shell == "powershell" || shell == "cmd" {
			if _, err := exec.LookPath("bash"); err == nil {
				shell = "bash"
			} else {
				shell = "sh"
			}
		}
		if shell == "bash" {
			cmd = exec.CommandContext(ctx, "bash", "-c", command)
		} else {
			cmd = exec.CommandContext(ctx, "sh", "-c", command)
		}
	} else {
		if shell == "" {
			if _, err := exec.LookPath("pwsh"); err == nil {
				shell = "pwsh"
			} else {
				shell = "powershell"
			}
		}
		switch shell {
		case "cmd":
			cmd = exec.CommandContext(ctx, "cmd.exe", "/d", "/s", "/c", "chcp 65001>nul & "+command)
		case "pwsh":
			wrapped := "[Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false); $OutputEncoding=[System.Text.UTF8Encoding]::new($false); $global:LASTEXITCODE=0; " +
				command + "; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE } elseif (-not $?) { exit 1 }"
			cmd = exec.CommandContext(ctx, "pwsh", "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", wrapped)
		default:
			wrapped := "[Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false); $OutputEncoding=[System.Text.UTF8Encoding]::new($false); $global:LASTEXITCODE=0; " +
				command + "; if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE } elseif (-not $?) { exit 1 }"
			cmd = exec.CommandContext(ctx, "powershell", "-NoLogo", "-NoProfile", "-NonInteractive", "-Command", wrapped)
		}
	}
	cmd.Dir = cwd
	envMap := getMap(req, "env")
	if c.ExtraCleanEnv || len(envMap) > 0 {
		baseEnv := os.Environ()
		if c.ExtraCleanEnv {
			baseEnv = sanitizeSubprocessEnv(baseEnv)
		}
		for k, v := range envMap {
			if v == nil {
				continue
			}
			baseEnv = append(baseEnv, fmt.Sprintf("%s=%v", k, v))
		}
		cmd.Env = baseEnv
	}
	var outBuf, errBuf bytes.Buffer
	cmd.Stdout = &outBuf
	cmd.Stderr = &errBuf
	err := cmd.Run()

	exitCode := 0
	timedOut := false
	if errors.Is(ctx.Err(), context.DeadlineExceeded) {
		exitCode = 124
		timedOut = true
	} else if errors.Is(ctx.Err(), context.Canceled) {
		exitCode = 130
	} else if err != nil {
		if ee, ok := err.(*exec.ExitError); ok {
			exitCode = ee.ExitCode()
		} else {
			exitCode = 127
		}
	}
	return map[string]any{
		"state":     "exited",
		"exit_code": exitCode,
		"stdout":    outBuf.String(),
		"stderr":    errBuf.String(),
		"timed_out": timedOut,
	}, nil, http.StatusOK
}

func (c *Client) localShellStart(req map[string]any) (any, *APIError, int) {
	data, aerr, status := c.localShellExec(req)
	if aerr != nil {
		return nil, aerr, status
	}
	id, _ := newRandomHistoryID()
	jobID := "local_" + id[:8]
	m, _ := data.(map[string]any)
	m["job_id"] = jobID
	if c.localJobs == nil {
		c.localJobs = newLocalJobStore()
	}
	c.localJobs.mu.Lock()
	c.localJobs.jobs[jobID] = m
	c.localJobs.mu.Unlock()
	return map[string]any{"job_id": jobID, "state": "exited"}, nil, http.StatusOK
}

func (c *Client) localShellStatus(req map[string]any) (any, *APIError, int) {
	jobID := getString(req, "job_id")
	if c.localJobs == nil {
		return nil, &APIError{Code: "JOB_NOT_FOUND", Message: "unknown local job " + jobID}, http.StatusNotFound
	}
	c.localJobs.mu.Lock()
	m, ok := c.localJobs.jobs[jobID]
	c.localJobs.mu.Unlock()
	if !ok {
		return nil, &APIError{Code: "JOB_NOT_FOUND", Message: "unknown local job " + jobID}, http.StatusNotFound
	}
	return m, nil, http.StatusOK
}

func localMinInt(a, b int) int {
	if a < b {
		return a
	}
	return b
}

func localMaxInt(a, b int) int {
	if a > b {
		return a
	}
	return b
}
