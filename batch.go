package main

import (
	"encoding/json"
	"fmt"
	"net/http"
	"os"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"time"
	"unicode/utf8"
)

type BatchEditPair struct {
	Old        string `json:"old,omitempty"`
	New        string `json:"new,omitempty"`
	OldString  string `json:"old_string,omitempty"`
	NewString  string `json:"new_string,omitempty"`
	ReplaceAll bool   `json:"replace_all,omitempty"`
}

type BatchStep struct {
	Op              string            `json:"op"`
	ContinueOnError bool              `json:"continue_on_error,omitempty"`
	// File ops
	Path        string          `json:"path,omitempty"`
	Paths       []string        `json:"paths,omitempty"`
	Src         string          `json:"src,omitempty"`
	Dst         string          `json:"dst,omitempty"`
	Names       []string        `json:"names,omitempty"`
	Args        []string        `json:"args,omitempty"`
	Root        string          `json:"root,omitempty"`
	Depth       int             `json:"depth,omitempty"`
	MaxChars    int             `json:"max_chars,omitempty"`
	Start       int             `json:"start,omitempty"`
	End         int             `json:"end,omitempty"`
	LineNumbers bool            `json:"line_numbers,omitempty"`
	Pattern     string          `json:"pattern,omitempty"`
	Fuzzy       string          `json:"fuzzy,omitempty"`
	Type        string          `json:"type,omitempty"`
	Hidden      bool            `json:"hidden,omitempty"`
	Exclude     string          `json:"exclude,omitempty"`
	Regex       bool            `json:"regex,omitempty"`
	IgnoreCase  bool            `json:"ignore_case,omitempty"`
	FilesOnly   bool            `json:"files_only,omitempty"`
	Context     int             `json:"context,omitempty"`
	Glob        string          `json:"glob,omitempty"`
	Limit       int             `json:"limit,omitempty"`
	Content     string          `json:"content,omitempty"`
	Encoding    string          `json:"encoding,omitempty"`
	EOL         string          `json:"eol,omitempty"`
	Mode        string          `json:"mode,omitempty"`
	Old         string          `json:"old,omitempty"`
	New         string          `json:"new,omitempty"`
	OldString   string          `json:"old_string,omitempty"`
	NewString   string          `json:"new_string,omitempty"`
	ReplaceAll  bool            `json:"replace_all,omitempty"`
	Patch       string          `json:"patch,omitempty"`
	Edits       []BatchEditPair `json:"edits,omitempty"`
	Permanent   bool            `json:"permanent,omitempty"`
	// Shell ops
	Cmd        any               `json:"cmd,omitempty"`
	Command    any               `json:"command,omitempty"`
	Exe        string            `json:"exe,omitempty"`
	Cwd        string            `json:"cwd,omitempty"`
	Shell      string            `json:"shell,omitempty"`
	Env        map[string]string `json:"env,omitempty"`
	View       string            `json:"view,omitempty"`
	ViewOpts   *ViewOptions      `json:"-"`
	Full       bool              `json:"full,omitempty"`
	Raw        bool              `json:"raw,omitempty"`
	TimeoutSec int               `json:"timeout_sec,omitempty"`
	Cases      []CheckCase       `json:"cases,omitempty"`
}

type BatchStepResult struct {
	Index      int    `json:"index"`
	Op         string `json:"op"`
	OK         bool   `json:"ok"`
	DurationMs int64  `json:"duration_ms,omitempty"`
	RawBytes   int    `json:"raw_bytes,omitempty"`
	Truncated  bool   `json:"truncated,omitempty"`
	HistoryID  string `json:"history_id,omitempty"`
	Summary    string `json:"summary"`
	Output     string `json:"output,omitempty"`
	Error      string `json:"error,omitempty"`
}

func cmdBatch(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("batch")
	specFlag := fs.String("steps", "", "")
	fileFlag := fs.String("file", "", "")
	fullFlag := fs.Bool("full", false, "")
	noTruncFlag := fs.Bool("no-truncate", false, "")
	maxCharsFlag := fs.Int("max-chars", 0, "")
	jsonFlag := fs.Bool("json", false, "")
	if err := parseFlags(fs, args); err != nil {
		return failError(c, usageErr("batch: %v", err))
	}
	effOpts := GlobalOptions{}
	if opts != nil {
		effOpts = *opts
	}
	if *fullFlag || *noTruncFlag {
		effOpts.FullOutput = true
	}
	if *maxCharsFlag > 0 {
		effOpts.MaxChars = *maxCharsFlag
	}
	jsonMode := c.JSONMode || *jsonFlag
	restArgs := fs.Args()
	if *specFlag == "" && *fileFlag == "" && len(restArgs) > 1 {
		restArgs = []string{strings.Join(restArgs, "\n")}
	}
	raw, err := readJSONInput(*specFlag, *fileFlag, restArgs, "batch")
	if err != nil {
		return failError(c, err)
	}
	steps, err := parseBatchInput(raw)
	if err != nil {
		return failError(c, err)
	}
	start := time.Now()
	results, allOK := executeBatch(c, &effOpts, steps)
	durMs := time.Since(start).Milliseconds()

	rawBytes := 0
	for _, r := range results {
		if r.RawBytes > 0 {
			rawBytes += r.RawBytes
		} else {
			rawBytes += len(r.Output)
		}
	}
	formatted := formatBatchResultsWithOptions(results, len(steps), &effOpts)
	anyFiltered := false
	for _, r := range results {
		if r.Truncated || (r.RawBytes > len(r.Output)) {
			anyFiltered = true
			break
		}
	}
	recordStatsEventWithMeta(opts, "batch", rawBytes, len(formatted), len(steps), anyFiltered)

	if jsonMode {
		anyTrunc := false
		for _, r := range results {
			if r.Truncated {
				anyTrunc = true
				break
			}
		}
		printJSON(map[string]any{
			"ok":            allOK,
			"duration_ms":   durMs,
			"raw_bytes":     rawBytes,
			"emitted_bytes": len(formatted),
			"truncated":     anyTrunc,
			"steps":         results,
		})
	} else {
		fmt.Fprint(os.Stdout, formatted)
	}
	if !allOK {
		return 1
	}
	return 0
}

// unmarshalForgivingJSON tries standard json.Unmarshal first; if it fails (e.g. a model
// put raw newlines/tabs inside a JSON string literal), it escapes bare control chars inside
// quoted strings and retries once.
func unmarshalForgivingJSON(raw []byte, dst any) error {
	if err := json.Unmarshal(raw, dst); err == nil {
		return nil
	}
	sanitized := sanitizeJSONControlChars(string(raw))
	return json.Unmarshal([]byte(sanitized), dst)
}

func sanitizeJSONControlChars(s string) string {
	var sb strings.Builder
	sb.Grow(len(s) + 32)
	inStr := false
	esc := false
	for i := 0; i < len(s); i++ {
		c := s[i]
		if inStr {
			if esc {
				sb.WriteByte(c)
				esc = false
				continue
			}
			switch c {
			case '\\':
				sb.WriteByte(c)
				esc = true
			case '"':
				sb.WriteByte(c)
				inStr = false
			case '\n':
				sb.WriteString(`\n`)
			case '\r':
				sb.WriteString(`\r`)
			case '\t':
				sb.WriteString(`\t`)
			default:
				sb.WriteByte(c)
			}
		} else {
			if c == '"' {
				inStr = true
			}
			sb.WriteByte(c)
		}
	}
	return sb.String()
}

func parseBatchSteps(raw string) ([]BatchStep, error) {
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return nil, usageErr("batch: empty input")
	}
	if strings.HasPrefix(trimmed, "[") {
		var steps []BatchStep
		if err := unmarshalForgivingJSON([]byte(trimmed), &steps); err != nil {
			return nil, usageErr("batch: invalid JSON array: %v", err)
		}
		if len(steps) == 0 {
			return nil, usageErr("batch: steps array is empty")
		}
		return steps, nil
	}
	var wrapper struct {
		Steps []BatchStep `json:"steps"`
	}
	if err := unmarshalForgivingJSON([]byte(trimmed), &wrapper); err != nil {
		return nil, usageErr("batch: invalid JSON (expected array of steps or {\"steps\":[...]}): %v", err)
	}
	if len(wrapper.Steps) == 0 {
		return nil, usageErr("batch: steps array is empty")
	}
	return wrapper.Steps, nil
}

type batchExecState struct {
	lastBuiltTarget []string
}

const (
	opCtx      = "ctx"
	opSnapshot = "snapshot"
	opMap      = "map"
	opBuild    = "build"
	opTest     = "test"
	opLs       = "ls"
	opCat      = "cat"
	opRead     = "read"
	opGrep     = "grep"
	opTree     = "tree"
	opFind     = "find"
	opStat     = "stat"
	opWhich    = "which"
	opSysinfo  = "sysinfo"
	opHistory  = "history"
	opRun      = "run"
	opExec     = "exec"
	opShell    = "shell"
	opWrite    = "write"
	opEdit     = "edit"
	opRm       = "rm"
	opDelete   = "delete"
	opCp       = "cp"
	opCopy     = "copy"
	opMv       = "mv"
	opMove     = "move"
	opMkdir    = "mkdir"
	opCheck    = "check"
	opVerify   = "verify"
)

type batchOpHandler func(c *Client, opts *GlobalOptions, idx int, op string, s BatchStep, state *batchExecState) BatchStepResult

type batchOpSpec struct {
	ReadOnly bool
	Run      batchOpHandler
}

var batchOpRegistry map[string]batchOpSpec

func init() {
	ctxSpec := batchOpSpec{ReadOnly: true, Run: batchOpCtx}
	catSpec := batchOpSpec{ReadOnly: true, Run: batchOpCat}
	buildTestSpec := batchOpSpec{ReadOnly: false, Run: batchOpBuildOrTest}
	runSpec := batchOpSpec{ReadOnly: false, Run: batchOpRun}
	disabledSpec := batchOpSpec{ReadOnly: false, Run: batchOpDisabled}

	batchOpRegistry = map[string]batchOpSpec{
		opCtx:      ctxSpec,
		opSnapshot: ctxSpec,
		opMap:      {ReadOnly: true, Run: batchOpMap},
		opBuild:    buildTestSpec,
		opTest:     buildTestSpec,
		opLs:       {ReadOnly: true, Run: batchOpLs},
		opCat:      catSpec,
		opRead:     catSpec,
		opGrep:     {ReadOnly: true, Run: batchOpGrep},
		opTree:     {ReadOnly: true, Run: batchOpTree},
		opFind:     {ReadOnly: true, Run: batchOpFind},
		opStat:     {ReadOnly: true, Run: batchOpStat},
		opWhich:    {ReadOnly: true, Run: batchOpWhich},
		opSysinfo:  {ReadOnly: true, Run: batchOpSysinfo},
		opHistory:  {ReadOnly: true, Run: batchOpHistory},
		opRun:      runSpec,
		opExec:     runSpec,
		opShell:    runSpec,
		opWrite:    disabledSpec,
		opEdit:     disabledSpec,
		opRm:       disabledSpec,
		opDelete:   disabledSpec,
		opCp:       disabledSpec,
		opCopy:     disabledSpec,
		opMv:       disabledSpec,
		opMove:     disabledSpec,
		opMkdir:    disabledSpec,
		opCheck:    disabledSpec,
		opVerify:   disabledSpec,
	}
}

func isReadOnlyBatchOp(op string) bool {
	spec, ok := batchOpRegistry[strings.ToLower(strings.TrimSpace(op))]
	return ok && spec.ReadOnly
}

func executeBatch(c *Client, opts *GlobalOptions, steps []BatchStep) ([]BatchStepResult, bool) {
	results := make([]BatchStepResult, 0, len(steps))
	state := &batchExecState{}
	allOK := true
	for i, step := range steps {
		res := runSingleBatchStep(c, opts, i+1, step, state)
		results = append(results, res)
		if !res.OK {
			allOK = false
			if !step.ContinueOnError && !isReadOnlyBatchOp(step.Op) {
				break
			}
		}
	}
	return results, allOK
}

func runSingleBatchStep(c *Client, opts *GlobalOptions, idx int, s BatchStep, state *batchExecState) BatchStepResult {
	stepStart := time.Now()
	op := strings.ToLower(strings.TrimSpace(s.Op))
	if opts != nil && opts.ReadOnly && !isReadOnlyBatchOp(op) {
		return BatchStepResult{
			Index:      idx,
			Op:         op,
			Error:      fmt.Sprintf("READONLY_MODE: batch op %q is blocked in --readonly mode", op),
			DurationMs: time.Since(stepStart).Milliseconds(),
		}
	}
	spec, ok := batchOpRegistry[op]
	if !ok {
		return BatchStepResult{
			Index: idx,
			Op:    op,
			Error: fmt.Sprintf("unknown batch op %q (supported: ctx, map, tree, ls, find, cat, grep, stat, which, sysinfo, history, run, build, test)", s.Op),
		}
	}
	return spec.Run(c, opts, idx, op, s, state)
}

func batchOpCtx(c *Client, opts *GlobalOptions, idx int, op string, s BatchStep, _ *batchExecState) BatchStepResult {
	res := BatchStepResult{Index: idx, Op: op}
	text, _, err := runCtx(c, resolveRemotePath(opts.Cwd, s.Path), s.Depth, s.MaxChars, defaultCtxMaxFileChars, false, s.LineNumbers)
	if err != nil {
		res.Error = err.Error()
		return res
	}
	res.OK = true
	res.Summary = "ctx OK"
	res.Output = text
	return res
}

func batchOpMap(c *Client, opts *GlobalOptions, idx int, op string, s BatchStep, _ *batchExecState) BatchStepResult {
	res := BatchStepResult{Index: idx, Op: op}
	text, _, err := runMap(c, resolveRemotePath(opts.Cwd, s.Path), s.Depth, defaultMapMaxFiles, s.MaxChars)
	if err != nil {
		res.Error = err.Error()
		return res
	}
	res.OK = true
	res.Summary = "map OK"
	res.Output = text
	return res
}

func batchOpBuildOrTest(c *Client, opts *GlobalOptions, idx int, op string, s BatchStep, state *batchExecState) BatchStepResult {
	res := BatchStepResult{Index: idx, Op: op}
	extra := ""
	if str, ok := s.Cmd.(string); ok {
		extra = str
	}
	cmdArgs, err := detectProjectCommand(c, op, extra)
	if err != nil {
		res.Error = err.Error()
		return res
	}
	sCopy := s
	sCopy.Op = opRun
	sCopy.Cmd = cmdArgs
	return runBatchShellStep(c, opts, idx, sCopy, state, op == opBuild)
}

func batchOpLs(c *Client, opts *GlobalOptions, idx int, op string, s BatchStep, _ *batchExecState) BatchStepResult {
	res := BatchStepResult{Index: idx, Op: op}
	depth := s.Depth
	if depth <= 0 {
		depth = 1
	}
	body := map[string]any{"max_depth": depth, "include_hidden": false, "max_results": 500}
	if p := resolveRemotePath(opts.Cwd, s.Path); p != "" {
		body["path"] = p
	}
	data, err := callData(c, http.MethodPost, "/api/v1/fs/list", body)
	if err != nil {
		res.Error = err.Error()
		return res
	}
	var sb strings.Builder
	entries, _ := data["entries"].([]any)
	for _, it := range entries {
		e, _ := it.(map[string]any)
		rel := getString(e, "relative_path")
		if getString(e, "type") == "directory" && !strings.HasSuffix(rel, "/") {
			rel += "/"
		}
		sb.WriteString(rel)
		sb.WriteByte('\n')
	}
	res.OK = true
	res.Summary = fmt.Sprintf("ls (%d entries)", len(entries))
	res.Output = sb.String()
	return res
}

func batchOpCat(c *Client, opts *GlobalOptions, idx int, op string, s BatchStep, _ *batchExecState) BatchStepResult {
	res := BatchStepResult{Index: idx, Op: op}
		paths := mergeSplitPathSlices(s.Paths)
		if len(paths) == 0 && s.Path != "" {
			paths = []string{s.Path}
		}
		if len(paths) == 0 {
			res.Error = "cat requires path or paths"
			return res
		}
		type catSpec struct {
			raw       string
			path      string
			startLine int
			endLine   int
			sliced    bool
		}
		specs := make([]catSpec, 0, len(paths))
		for _, p := range paths {
			fp, st, en, sliced := parsePathLineSlice(p)
			if !sliced {
				st, en = s.Start, s.End
			}
			specs = append(specs, catSpec{raw: p, path: resolveRemotePath(opts.Cwd, fp), startLine: st, endLine: en, sliced: sliced || st > 0 || en > 0})
		}

		// Try single-RTT /api/v1/batch when reading >1 file/slice, falling back to /api/v1/fs/read.
		resultsData := make([]map[string]any, len(specs))
		usedBatch := false
		if len(specs) > 1 {
			ops := make([]map[string]any, 0, len(specs))
			for _, sp := range specs {
				op := map[string]any{"op": "read", "path": sp.path}
				if sp.startLine > 0 {
					op["start_line"] = sp.startLine
				}
				if sp.endLine > 0 {
					op["end_line"] = sp.endLine
				}
				ops = append(ops, op)
			}
			var bdata map[string]any
			status, env, _, berr := c.do(http.MethodPost, "/api/v1/batch", map[string]any{
				"steps":     ops,
				"fail_fast": true,
			}, &bdata)
			if berr == nil && status == http.StatusOK && env != nil && env.Ok && bdata != nil {
				rawRes, _ := bdata["results"].([]any)
				allBatchOK := true
				needIndividualFallback := false
				var batchErr string
				for i, it := range rawRes {
					if i >= len(specs) {
						break
					}
					rm, _ := it.(map[string]any)
					if !getBool(rm, "ok") {
						errMap := getMap(rm, "error")
						msg := getString(errMap, "message")
						if strings.Contains(msg, "OUTSIDE_ALLOWED_ROOT") || strings.Contains(msg, "requires approval") {
							needIndividualFallback = true
							allBatchOK = false
							break
						}
						batchErr = fmt.Sprintf("%s: %s", specs[i].raw, msg)
						allBatchOK = false
						break
					}
					resultsData[i] = getMap(rm, "data")
				}
				if allBatchOK && len(rawRes) == len(specs) {
					usedBatch = true
				} else if !needIndividualFallback && batchErr != "" {
					res.Error = batchErr
					return res
				}
			}
		}
		if !usedBatch {
			for i, sp := range specs {
				body := map[string]any{"path": sp.path}
				if sp.startLine > 0 {
					body["start_line"] = sp.startLine
				}
				if sp.endLine > 0 {
					body["end_line"] = sp.endLine
				}
				data, err := callData(c, http.MethodPost, "/api/v1/fs/read", body)
				if err != nil {
					res.Error = fmt.Sprintf("%s: %v", sp.raw, err)
					return res
				}
				resultsData[i] = data
			}
		}

		fileBlocks := make([]string, 0, len(specs))
		for _, sp := range specs {
			data := resultsData[len(fileBlocks)]
			var fb strings.Builder
			lines := 0
			if n, ok := getNumber(data, "total_lines"); ok {
				lines = int(n)
			}
			if sp.sliced {
				endLabel := fmt.Sprintf("%d", sp.endLine)
				if sp.endLine <= 0 {
					endLabel = fmt.Sprintf("%d", lines)
				}
				stLabel := sp.startLine
				if stLabel <= 0 {
					stLabel = 1
				}
				fb.WriteString(fmt.Sprintf("=== %s:%d-%s (%dL total) ===\n", sp.path, stLabel, endLabel, lines))
			} else {
				fb.WriteString(fmt.Sprintf("=== %s (%dL) ===\n", sp.path, lines))
			}
			content := getString(data, "content")
			if s.LineNumbers || sp.sliced {
				startLine := 1
				if sp.startLine > 0 {
					startLine = sp.startLine
				}
				fb.WriteString(addLineNumbers(content, startLine))
			} else {
				fb.WriteString(content)
				if content != "" && !strings.HasSuffix(content, "\n") {
					fb.WriteByte('\n')
				}
			}
			fileBlocks = append(fileBlocks, fb.String())
		}
		res.RawBytes = len(strings.Join(fileBlocks, "\n"))
		if len(fileBlocks) > 1 && (opts == nil || !opts.FullOutput) {
			maxInline := clientInlineChars
			if opts != nil && opts.MaxChars > 0 {
				maxInline = opts.MaxChars
			}
			if maxInline > 512 {
				var catTrunc bool
				fileBlocks, catTrunc = budgetOutputs(fileBlocks, maxInline-256)
				res.Truncated = catTrunc
			}
		}
		res.OK = true
		res.Summary = fmt.Sprintf("cat %s", strings.Join(paths, ", "))
		res.Output = strings.Join(fileBlocks, "\n")
		return res
}

func batchOpGrep(c *Client, opts *GlobalOptions, idx int, op string, s BatchStep, _ *batchExecState) BatchStepResult {
	res := BatchStepResult{Index: idx, Op: op}
		root := resolveRemotePath(opts.Cwd, firstNonEmpty(s.Root, s.Path, "."))
		limit := s.Limit
		if limit <= 0 {
			limit = 100
		}
		pat := s.Pattern
		useRegex := s.Regex
		if s.IgnoreCase {
			if !useRegex {
				pat = "(?i)" + regexp.QuoteMeta(pat)
				useRegex = true
			} else if !strings.HasPrefix(pat, "(?i)") {
				pat = "(?i)" + pat
			}
		}
		grepBody := map[string]any{
			"root": root, "pattern": pat, "is_regex": useRegex,
			"context_lines": s.Context, "max_results": limit,
		}
		if s.Glob != "" {
			grepBody["file_glob"] = s.Glob
		}
		data, err := callData(c, http.MethodPost, "/api/v1/fs/grep", grepBody)
		if err != nil {
			res.Error = err.Error()
			return res
		}
		var sb strings.Builder
		matches, _ := data["matches"].([]any)
		fallbackTag := ""
		if getBool(data, "literal_fallback") {
			fallbackTag = ", literal fallback: invalid regex"
		}
		if s.FilesOnly {
			seen := map[string]bool{}
			count := 0
			for _, it := range matches {
				m, _ := it.(map[string]any)
				rel := firstNonEmpty(getString(m, "relative_path"), getString(m, "path"))
				if rel != "" && !seen[rel] {
					seen[rel] = true
					count++
					sb.WriteString(rel)
					sb.WriteByte('\n')
				}
			}
			res.OK = true
			res.Summary = fmt.Sprintf("grep %q (%d files%s)", s.Pattern, count, fallbackTag)
			res.Output = sb.String()
			return res
		}
		for _, it := range matches {
			m, _ := it.(map[string]any)
			rel := getString(m, "relative_path")
			ln := 0
			if n, ok := getNumber(m, "line_number"); ok {
				ln = int(n)
			}
			sb.WriteString(fmt.Sprintf("%s:%d:%s\n", rel, ln, getString(m, "text")))
		}
		res.OK = true
		res.Summary = fmt.Sprintf("grep %q (%d matches%s)", s.Pattern, len(matches), fallbackTag)
		res.Output = sb.String()
		return res
}

func batchOpTree(c *Client, opts *GlobalOptions, idx int, op string, s BatchStep, _ *batchExecState) BatchStepResult {
	res := BatchStepResult{Index: idx, Op: op}
		depth := s.Depth
		if depth <= 0 {
			depth = 4
		}
		body := map[string]any{
			"path":      resolveRemotePath(opts.Cwd, firstNonEmpty(s.Path, s.Root, ".")),
			"max_depth": depth,
			"dirs_only": s.Mode == "dirs",
		}
		data, err := callData(c, http.MethodPost, "/api/v1/fs/tree", body)
		if err != nil {
			res.Error = err.Error()
			return res
		}
		res.OK = true
		res.Summary = fmt.Sprintf("tree %s (depth=%d)", firstNonEmpty(s.Path, "."), depth)
		res.Output = getString(data, "tree")
		return res
}

func batchOpFind(c *Client, opts *GlobalOptions, idx int, op string, s BatchStep, _ *batchExecState) BatchStepResult {
	res := BatchStepResult{Index: idx, Op: op}
		limit := s.Limit
		if limit <= 0 {
			limit = 200
		}
		body := map[string]any{
			"max_results":    limit,
			"include_hidden": s.Hidden,
		}
		if s.Pattern != "" {
			body["name"] = s.Pattern
		}
		if strings.TrimSpace(s.Fuzzy) != "" {
			body["fuzzy"] = strings.TrimSpace(s.Fuzzy)
		}
		if strings.TrimSpace(s.Type) != "" {
			body["type"] = strings.TrimSpace(s.Type)
		}
		if s.Depth > 0 {
			body["max_depth"] = s.Depth
		}
		if strings.TrimSpace(s.Exclude) != "" {
			body["exclude_globs"] = strings.Split(strings.TrimSpace(s.Exclude), ",")
		}
		if r := resolveRemotePath(opts.Cwd, firstNonEmpty(s.Root, s.Path)); r != "" {
			body["path"] = r
		}
		data, err := callData(c, http.MethodPost, "/api/v1/fs/find", body)
		if err != nil {
			res.Error = err.Error()
			return res
		}
		var sb strings.Builder
		matches, _ := data["matches"].([]any)
		for _, it := range matches {
			m, _ := it.(map[string]any)
			rel := getString(m, "relative_path")
			if getString(m, "type") == "dir" {
				rel += "/"
			}
			sb.WriteString(rel)
			sb.WriteByte('\n')
		}
		label := firstNonEmpty(s.Fuzzy, s.Pattern, "*")
		res.OK = true
		res.Summary = fmt.Sprintf("find %q (%d matches)", label, len(matches))
		res.Output = sb.String()
		return res
}

func batchOpDisabled(_ *Client, _ *GlobalOptions, idx int, op string, _ BatchStep, _ *batchExecState) BatchStepResult {
	return BatchStepResult{
		Index: idx,
		Op:    op,
		Error: fmt.Sprintf("batch op %q is disabled (batch is single-line read/exec only; use host native write/edit, `lsh patch`, or single-shot `lsh %s`)", op, op),
	}
}

func batchOpStat(c *Client, opts *GlobalOptions, idx int, op string, s BatchStep, _ *batchExecState) BatchStepResult {
	res := BatchStepResult{Index: idx, Op: op}
		paths := s.Paths
		if len(paths) == 0 && s.Path != "" {
			paths = []string{s.Path}
		}
		if len(paths) == 0 {
			res.Error = "stat requires path or paths"
			return res
		}
		var sb strings.Builder
		for _, p := range paths {
			data, err := callData(c, http.MethodPost, "/api/v1/fs/stat", map[string]any{
				"path": resolveRemotePath(opts.Cwd, p),
			})
			if err != nil {
				res.Error = fmt.Sprintf("stat %s: %v", p, err)
				return res
			}
			sb.WriteString(formatStatLine(p, data))
			sb.WriteByte('\n')
		}
		res.OK = true
		res.Summary = fmt.Sprintf("stat (%d)", len(paths))
		res.Output = sb.String()
		return res
}

func batchOpWhich(c *Client, _ *GlobalOptions, idx int, op string, s BatchStep, _ *batchExecState) BatchStepResult {
	res := BatchStepResult{Index: idx, Op: op}
		names := s.Names
		if len(names) == 0 && s.Path != "" {
			names = []string{s.Path}
		}
		if len(names) == 0 {
			res.Error = "which requires at least one command name"
			return res
		}
		data, err := callData(c, http.MethodPost, "/api/v1/sys/which", map[string]any{"names": names})
		if err != nil {
			res.Error = err.Error()
			return res
		}
		var sb strings.Builder
		results, _ := data["results"].([]any)
		for _, it := range results {
			m, _ := it.(map[string]any)
			p := getString(m, "path")
			if p == "" {
				p = "not found"
			}
			sb.WriteString(fmt.Sprintf("%s: %s\n", getString(m, "name"), p))
		}
		res.OK = true
		res.Summary = fmt.Sprintf("which %s", strings.Join(names, ", "))
		res.Output = sb.String()
		return res
}

func batchOpSysinfo(c *Client, _ *GlobalOptions, idx int, op string, _ BatchStep, _ *batchExecState) BatchStepResult {
	res := BatchStepResult{Index: idx, Op: op}
		data, err := callData(c, http.MethodGet, "/api/v1/sysinfo", nil)
		if err != nil {
			res.Error = err.Error()
			return res
		}
		res.OK = true
		res.Summary = "sysinfo OK"
		res.Output = formatSysInfo(data)
		return res
}

func batchOpHistory(_ *Client, opts *GlobalOptions, idx int, op string, s BatchStep, _ *batchExecState) BatchStepResult {
	res := BatchStepResult{Index: idx, Op: op}
		oldStdout := os.Stdout
		rPipe, wPipe, err := os.Pipe()
		if err != nil {
			res.Error = err.Error()
			return res
		}
		os.Stdout = wPipe
		_, code := tryRunLocalHistory(opts, "history", s.Args)
		_ = wPipe.Close()
		os.Stdout = oldStdout
		var outBuf strings.Builder
		buf := make([]byte, 4096)
		for {
			n, rerr := rPipe.Read(buf)
			if n > 0 {
				outBuf.Write(buf[:n])
			}
			if rerr != nil {
				break
			}
		}
		_ = rPipe.Close()
		res.OK = code == 0
		res.Summary = fmt.Sprintf("history %s", strings.Join(s.Args, " "))
		res.Output = outBuf.String()
		if !res.OK {
			res.Error = fmt.Sprintf("history exit=%d", code)
		}
		return res
}

func batchOpRun(c *Client, opts *GlobalOptions, idx int, _ string, s BatchStep, state *batchExecState) BatchStepResult {
	return runBatchShellStep(c, opts, idx, s, state, false)
}

func extractCmdArgs(v any) ([]string, error) {
	switch x := v.(type) {
	case string:
		if strings.TrimSpace(x) == "" {
			return nil, usageErr("run step: cmd is empty")
		}
		return []string{x}, nil
	case []any:
		if len(x) == 0 {
			return nil, usageErr("run step: cmd array is empty")
		}
		out := make([]string, 0, len(x))
		for _, it := range x {
			out = append(out, fmt.Sprint(it))
		}
		return out, nil
	case []string:
		if len(x) == 0 {
			return nil, usageErr("run step: cmd array is empty")
		}
		return x, nil
	default:
		return nil, usageErr("run step requires 'cmd' (string or string array)")
	}
}

func runBatchShellStep(c *Client, opts *GlobalOptions, idx int, s BatchStep, state *batchExecState, recordArtifact bool) BatchStepResult {
	res := BatchStepResult{Index: idx, Op: "run"}
	cmdVal := s.Cmd
	if cmdVal == nil {
		cmdVal = s.Command
	}
	cmdArgs, err := extractCmdArgs(cmdVal)
	if err != nil {
		res.Error = err.Error()
		return res
	}
	shell := effectiveShell(c, opts)
	if s.Shell != "" {
		shell = strings.ToLower(s.Shell)
	}
	commandText := buildCommandString(cmdArgs, shell)
	body := map[string]any{
		"command":     commandText,
		"filter_mode": "raw",
	}
	if s.Shell != "" {
		body["shell"] = shell
	}
	if cwd := firstNonEmpty(s.Cwd, opts.Cwd); cwd != "" {
		body["cwd"] = cwd
	}
	if len(s.Env) > 0 {
		envMap := make(map[string]any, len(s.Env))
		for k, v := range s.Env {
			envMap[k] = v
		}
		body["env"] = envMap
	}
	if s.TimeoutSec > 0 {
		body["timeout_sec"] = s.TimeoutSec
	} else if opts.JobTimeout >= 0 {
		body["timeout_sec"] = opts.JobTimeout
	}

	stepStart := time.Now()
	data, err := execShellRaw(c, opts, body)
	durationMs := time.Since(stepStart).Milliseconds()
	res.DurationMs = durationMs
	if err != nil {
		res.Error = err.Error()
		return res
	}
	if c.LastRequestID != "" {
		data["request_id"] = c.LastRequestID
	}
	exitCode := shellExitCode(data)
	rawStdout := getString(data, "stdout")
	rawStderr := getString(data, "stderr")
	stdoutLines := countNonEmptyLines(rawStdout)
	stderrLines := countNonEmptyLines(rawStderr)
	combined := combineShellOutput(data)
	res.RawBytes = len(combined)
	label := truncateShort(commandText, 60)

	stepOpts := *opts
	if s.Full {
		stepOpts.FullOutput = true
	}
	if s.MaxChars > 0 {
		stepOpts.MaxChars = s.MaxChars
	}
	if s.ViewOpts != nil && s.ViewOpts.active() {
		stepOpts.View = *s.ViewOpts
	} else if s.View != "" {
		if parsed, perr := parseViewSpec(s.View); perr == nil {
			stepOpts.View = parsed
		}
	}

	// Explicit view requested on this step
	if stepOpts.View.active() {
		_ = applyClientOutputPolicy(&stepOpts, data)
		res.OK = exitCode == 0
		res.Truncated = getBool(data, "truncated") || getBool(data, "client_truncated")
		res.HistoryID = getString(data, "history_id")
		truncTag := ""
		if res.Truncated {
			truncTag = ", truncated"
		}
		matchTag := ""
		if viewMeta := getMap(data, "view"); viewMeta != nil {
			if matched, ok := getNumber(viewMeta, "matched_lines"); ok && int(matched) == 0 {
				matchTag = ", 0 matches"
			}
		}
		res.Summary = fmt.Sprintf("run `%s`: exit=%d (stdout:%dL, stderr:%dL, view:%s%s%s)", label, exitCode, stdoutLines, stderrLines, stepOpts.View.Mode, matchTag, truncTag)
		out := strings.TrimSpace(getString(data, "stdout"))
		if hint := getString(data, "truncation_hint"); hint != "" {
			out += "\n[" + hint + "]"
		}
		res.Output = out
		if !res.OK && res.Output == "" {
			res.Error = fmt.Sprintf("exit=%d", exitCode)
		}
		return res
	}

	// Bypass denoising when --full, --raw, or explicit --max-chars is requested.
	if stepOpts.FullOutput || s.Raw || stepOpts.MaxChars > 0 {
		_ = applyClientOutputPolicy(&stepOpts, data)
		res.OK = exitCode == 0
		res.Truncated = getBool(data, "truncated") || getBool(data, "client_truncated")
		res.HistoryID = getString(data, "history_id")
		truncTag := ""
		if res.Truncated {
			truncTag = ", truncated"
		}
		res.Summary = fmt.Sprintf("run `%s`: exit=%d (stdout:%dL, stderr:%dL%s)", label, exitCode, stdoutLines, stderrLines, truncTag)
		out := strings.TrimSpace(combineShellOutput(data))
		if hint := getString(data, "truncation_hint"); hint != "" {
			out += "\n[" + hint + "]"
		}
		res.Output = out
		if !res.OK && out == "" {
			res.Error = fmt.Sprintf("exit=%d", exitCode)
		}
		return res
	}

	// Unified 3-layer denoising pipeline for @run / @build / @test
	if exitCode == 0 && state != nil && (recordArtifact || strings.Contains(strings.ToLower(commandText), "build")) {
		if target := extractBuiltTargetFromOutput(combined); len(target) > 0 {
			state.lastBuiltTarget = target
		}
	}
	maxInline := clientInlineChars
	if stepOpts.MaxChars > 0 {
		maxInline = stepOpts.MaxChars
	}
	var historyID string
	if utf8.RuneCountInString(combined) > maxInline {
		if dir, herr := resolveHistoryDir(&stepOpts); herr == nil {
			if id, _, serr := saveHistoryWithID(dir, combined, getString(data, "request_id")); serr == nil {
				historyID = id
			}
		}
	}
	den := denoiseCommandOutputWithStreams(commandText, rawStdout, rawStderr, firstNonEmpty(s.Cwd, opts.Cwd), exitCode, durationMs, historyID, maxInline)
	if hint := detectMisplacedViewFlagHint(commandText, exitCode); hint != "" {
		if den.Text != "" {
			den.Text += "\n" + hint
		} else {
			den.Text = hint
		}
	}
	res.OK = exitCode == 0
	res.Truncated = den.Truncated
	res.HistoryID = historyID
	truncTag := ""
	if den.Truncated {
		truncTag = ", truncated"
	}
	if recordArtifact {
		res.Summary = fmt.Sprintf("run `%s`: %s", label, den.Summary)
	} else {
		res.Summary = fmt.Sprintf("run `%s`: %s%s", label, den.Summary, truncTag)
	}
	res.Output = den.Text
	if !res.OK && res.Output == "" {
		res.Error = fmt.Sprintf("exit=%d", exitCode)
	}
	return res
}

func countNonEmptyLines(s string) int {
	if s == "" {
		return 0
	}
	norm := strings.ReplaceAll(strings.ReplaceAll(s, "\r\n", "\n"), "\r", "\n")
	lines := strings.Split(norm, "\n")
	if len(lines) > 0 && lines[len(lines)-1] == "" {
		lines = lines[:len(lines)-1]
	}
	return len(lines)
}

// mergeSplitPathSlices merges PowerShell-split `"path":10-20` args (["path", ":10-20"]).
func mergeSplitPathSlices(paths []string) []string {
	merged := make([]string, 0, len(paths))
	for _, p := range paths {
		if len(merged) > 0 && strings.HasPrefix(p, ":") {
			if _, _, _, ok := parsePathLineSlice("xx" + p); ok {
				merged[len(merged)-1] = merged[len(merged)-1] + p
				continue
			}
		}
		merged = append(merged, p)
	}
	return merged
}

// parsePathLineSlice parses `path/to/file.cs:10-80`, `path/to/file.cs:10-`, or `path/to/file.cs:10`.
// Safe with Windows drive letters like `C:\foo\bar.cs:10-80`.
func parsePathLineSlice(raw string) (string, int, int, bool) {
	colon := strings.LastIndexByte(raw, ':')
	if colon <= 1 || colon == len(raw)-1 {
		return raw, 0, 0, false
	}
	suffix := raw[colon+1:]
	if dash := strings.IndexByte(suffix, '-'); dash >= 0 {
		left := suffix[:dash]
		right := suffix[dash+1:]
		st, err1 := strconv.Atoi(left)
		if err1 != nil || st <= 0 {
			return raw, 0, 0, false
		}
		if right == "" {
			return raw[:colon], st, 0, true
		}
		en, err2 := strconv.Atoi(right)
		if err2 != nil || en < st {
			return raw, 0, 0, false
		}
		return raw[:colon], st, en, true
	}
	st, err := strconv.Atoi(suffix)
	if err != nil || st <= 0 {
		return raw, 0, 0, false
	}
	return raw[:colon], st, st, true
}

func formatEditNearbyContext(err error) string {
	apiErr, ok := err.(*APIError)
	if !ok || apiErr == nil || len(apiErr.Details) == 0 {
		return ""
	}
	var details struct {
		NearbyContext []struct {
			LineNumber int    `json:"line_number"`
			Text       string `json:"text"`
		} `json:"nearby_context"`
	}
	if jerr := json.Unmarshal(apiErr.Details, &details); jerr != nil || len(details.NearbyContext) == 0 {
		return ""
	}
	var sb strings.Builder
	sb.WriteString("nearby lines:\n")
	for _, it := range details.NearbyContext {
		sb.WriteString(fmt.Sprintf("  %d|%s\n", it.LineNumber, it.Text))
	}
	return strings.TrimRight(sb.String(), "\n")
}

func combineShellOutput(data map[string]any) string {
	return combineClientOutput(getString(data, "stdout"), getString(data, "stderr"))
}

func saveHistoryIfLarge(opts *GlobalOptions, combined, reqID string) string {
	maxInline := clientInlineChars
	if opts != nil && opts.MaxChars > 0 {
		maxInline = opts.MaxChars
	}
	if len([]rune(combined)) <= maxInline {
		return ""
	}
	dir, err := resolveHistoryDir(opts)
	if err != nil {
		return ""
	}
	if id, _, err := saveHistoryWithID(dir, combined, reqID); err == nil {
		return "[" + formatTruncationHint(id) + "]"
	}
	return ""
}

func formatBatchResults(results []BatchStepResult, totalSteps int) string {
	return formatBatchResultsWithHeaders(results, totalSteps, nil)
}

func formatBatchResultsWithOptions(results []BatchStepResult, totalSteps int, opts *GlobalOptions) string {
	full := formatBatchResults(results, totalSteps)
	if opts != nil && opts.FullOutput {
		return full
	}
	maxInline := clientInlineChars
	if opts != nil && opts.MaxChars > 0 {
		maxInline = opts.MaxChars
	}
	if utf8.RuneCountInString(full) <= maxInline {
		return full
	}

	histHint := saveHistoryIfLarge(opts, full, "batch")
	overhead := formatBatchResultsWithHeaders(results, totalSteps, make([]string, len(results)))
	extra := 0
	if histHint != "" {
		extra = utf8.RuneCountInString(histHint) + 1
	}
	budget := maxInline - utf8.RuneCountInString(overhead) - extra - 16
	if budget < 400 {
		budget = 400
	}

	outputs := make([]string, len(results))
	for i, r := range results {
		outputs[i] = r.Output
	}
	budgeted, _ := budgetOutputs(outputs, budget)
	formatted := formatBatchResultsWithHeaders(results, totalSteps, budgeted)
	if histHint != "" {
		formatted += histHint + "\n"
	}
	return formatted
}

func formatBatchResultsWithHeaders(results []BatchStepResult, totalSteps int, overrideOutputs []string) string {
	var sb strings.Builder
	for i, r := range results {
		status := "OK"
		if !r.OK {
			status = "FAIL"
		}
		if r.Summary != "" {
			sb.WriteString(fmt.Sprintf("[%d] %s\n", r.Index, r.Summary))
		} else {
			sb.WriteString(fmt.Sprintf("[%d] %s: %s\n", r.Index, r.Op, status))
		}
		if r.Error != "" && !strings.Contains(r.Summary, r.Error) {
			sb.WriteString("  error: " + r.Error + "\n")
		}
		out := r.Output
		if overrideOutputs != nil {
			out = overrideOutputs[i]
		}
		if out != "" {
			sb.WriteString(out)
			if !strings.HasSuffix(out, "\n") {
				sb.WriteByte('\n')
			}
		}
	}
	if len(results) < totalSteps {
		sb.WriteString(fmt.Sprintf("[stopped early: %d/%d steps skipped]\n", totalSteps-len(results), totalSteps))
	}
	return sb.String()
}

// budgetOutputs distributes a character budget across multiple outputs using water-filling
// so short outputs stay intact and long outputs each keep their own head+tail instead of
// middle items being swallowed by a single global truncation.
func budgetOutputs(items []string, budget int) ([]string, bool) {
	total := 0
	var nonEmpty []int
	for i, s := range items {
		n := utf8.RuneCountInString(s)
		total += n
		if n > 0 {
			nonEmpty = append(nonEmpty, i)
		}
	}
	out := make([]string, len(items))
	copy(out, items)
	if total <= budget || len(nonEmpty) == 0 {
		return out, false
	}

	sort.Slice(nonEmpty, func(a, b int) bool {
		return utf8.RuneCountInString(items[nonEmpty[a]]) < utf8.RuneCountInString(items[nonEmpty[b]])
	})
	remaining := budget
	for k, idx := range nonEmpty {
		remCount := len(nonEmpty) - k
		fair := remaining / remCount
		n := utf8.RuneCountInString(items[idx])
		if n <= fair {
			remaining -= n
			continue
		}
		capChars := fair
		if capChars < 120 {
			capChars = 120
		}
		trunc, _ := truncateHeadTail(items[idx], capChars)
		out[idx] = trunc
		used := utf8.RuneCountInString(trunc)
		if used >= remaining {
			remaining = 0
		} else {
			remaining -= used
		}
	}
	return out, true
}


