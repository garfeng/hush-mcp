package main

import (
	"errors"
	"flag"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
)

func isHelpErr(err error) bool {
	return errors.Is(err, flag.ErrHelp)
}

// resolveRemotePath joins opts.Cwd with a relative path so `--cwd` works on all fs commands
// (ls, cat, grep, find, write, edit, rm, ctx, map, batch) identically to local lsh.
func resolveRemotePath(cwd, p string) string {
	cwd = strings.TrimSpace(cwd)
	if cwd == "" {
		return p
	}
	p = strings.TrimSpace(p)
	if p == "" || p == "." {
		return cwd
	}
	if isRemoteAbsPath(p) {
		return p
	}
	sep := `\`
	if !strings.Contains(cwd, `\`) && strings.Contains(cwd, "/") {
		sep = "/"
	}
	return strings.TrimRight(cwd, `/\`) + sep + strings.TrimLeft(p, `/\`)
}

func isRemoteAbsPath(p string) bool {
	if len(p) >= 2 && p[1] == ':' && ((p[0] >= 'A' && p[0] <= 'Z') || (p[0] >= 'a' && p[0] <= 'z')) {
		return true
	}
	return strings.HasPrefix(p, `/`) || strings.HasPrefix(p, `\`)
}

func newFlagSet(name string) *flag.FlagSet {
	fs := flag.NewFlagSet(name, flag.ContinueOnError)
	fs.SetOutput(io.Discard)
	return fs
}

// parseFlags accepts flags either before or after positional arguments (GNU-style interspersed),
// so commands like `lmcp write file --content text` and `lmcp cat file --start 1` work for models.
func parseFlags(fs *flag.FlagSet, args []string) error {
	flags := make([]string, 0, len(args))
	positional := make([]string, 0, len(args))
	for i := 0; i < len(args); i++ {
		a := args[i]
		if a == "--" {
			positional = append(positional, args[i+1:]...)
			break
		}
		if len(a) > 1 && a[0] == '-' {
			name := strings.TrimPrefix(strings.TrimPrefix(a, "-"), "-")
			hasInline := false
			if eq := strings.IndexByte(name, '='); eq >= 0 {
				name = name[:eq]
				hasInline = true
			}
			if name == "h" || name == "help" {
				return flag.ErrHelp
			}
			if f := fs.Lookup(name); f != nil {
				flags = append(flags, a)
				if !hasInline {
					if bf, ok := f.Value.(interface{ IsBoolFlag() bool }); !ok || !bf.IsBoolFlag() {
						if i+1 < len(args) {
							i++
							flags = append(flags, args[i])
						}
					}
				}
				continue
			}
		}
		positional = append(positional, a)
	}
	if len(positional) > 0 {
		flags = append(flags, "--")
		flags = append(flags, positional...)
	}
	return fs.Parse(flags)
}

func callData(c *Client, method, apiPath string, body any) (map[string]any, error) {
	var data map[string]any
	status, env, raw, err := c.do(method, apiPath, body, &data)
	if err != nil {
		return nil, err
	}
	// A Yellow-tier operation returns 202 pending_approval after the sync window; poll
	// the approval and use the background operation result once approved (or fail on deny/timeout).
	if status == http.StatusAccepted && env != nil && env.Ok && env.ApprovalID != "" {
		return waitApprovalExec(c, env.ApprovalID)
	}
	if status != http.StatusOK || env == nil || !env.Ok {
		return nil, errorFromEnvelope(status, env, raw)
	}
	if data == nil {
		data = map[string]any{}
	}
	return data, nil
}

func printGrepData(data map[string]any, withPath bool) {
	matches, _ := data["matches"].([]any)
	for _, it := range matches {
		m, _ := it.(map[string]any)
		rel := getString(m, "relative_path")
		before, _ := m["context_before"].([]any)
		after, _ := m["context_after"].([]any)
		for _, b := range before {
			bm, _ := b.(map[string]any)
			printGrepLine(rel, bm, withPath, "-")
		}
		printGrepLine(rel, m, withPath, ":")
		for _, a := range after {
			am, _ := a.(map[string]any)
			printGrepLine(rel, am, withPath, "-")
		}
	}
}

func printGrepLine(rel string, m map[string]any, withPath bool, sep string) {
	text := getString(m, "text")
	if withPath {
		relPath := getString(m, "relative_path")
		if relPath == "" {
			relPath = getString(m, "path")
		}
		if relPath == "" {
			relPath = rel
		}
		if ln, ok := getNumber(m, "line_number"); ok {
			fmt.Fprintf(os.Stdout, "%s%s%d%s%s\n", relPath, sep, int(ln), sep, text)
			return
		}
		fmt.Fprintf(os.Stdout, "%s%s%s\n", relPath, sep, text)
		return
	}
	if ln, ok := getNumber(m, "line_number"); ok {
		fmt.Fprintf(os.Stdout, "%d%s%s\n", int(ln), sep, text)
		return
	}
	fmt.Fprintln(os.Stdout, text)
}

func usageErr(format string, a ...any) error {
	return fmt.Errorf("%w: %s", errUsage, fmt.Sprintf(format, a...))
}

func isTruthyEnv(v string) bool {
	switch strings.ToLower(strings.TrimSpace(v)) {
	case "1", "true", "yes", "on":
		return true
	}
	return false
}

const (
	cmdHandshake    = "handshake"
	cmdHealth       = "health"
	cmdCatName      = "cat"
	cmdHeadName     = "head"
	cmdTailName     = "tail"
	cmdGrepName     = "grep"
	cmdLsName       = "ls"
	cmdTreeName     = "tree"
	cmdFindName     = "find"
	cmdWriteName    = "write"
	cmdEditName     = "edit"
	cmdPatchName    = "patch"
	cmdRmName       = "rm"
	cmdCpName       = "cp"
	cmdCopyName     = "copy"
	cmdMvName       = "mv"
	cmdMoveName     = "move"
	cmdMkdirName    = "mkdir"
	cmdStatName     = "stat"
	cmdWhichName    = "which"
	cmdSysinfoName  = "sysinfo"
	cmdCtxName      = "ctx"
	cmdSnapshotName = "snapshot"
	cmdMapName      = "map"
	cmdBuildName    = "build"
	cmdTestName     = "test"
	cmdCheckName    = "check"
	cmdVerifyName   = "verify"
	cmdBatchName    = "batch"
	cmdDoName       = "do"
)

type builtinCmdSpec struct {
	Handler      func(c *Client, opts *GlobalOptions, args []string) int
	ReadOnlySafe bool
}

var builtinRegistry map[string]builtinCmdSpec

func init() {
	buildSpec := builtinCmdSpec{Handler: func(c *Client, opts *GlobalOptions, args []string) int {
		return cmdProjectBuildOrTest(c, opts, cmdBuildName, args)
	}}
	testSpec := builtinCmdSpec{Handler: func(c *Client, opts *GlobalOptions, args []string) int {
		return cmdProjectBuildOrTest(c, opts, cmdTestName, args)
	}}
	ctxSpec := builtinCmdSpec{Handler: cmdCtx, ReadOnlySafe: true}
	cpSpec := builtinCmdSpec{Handler: cmdCp}
	mvSpec := builtinCmdSpec{Handler: cmdMv}
	checkSpec := builtinCmdSpec{Handler: cmdCheck}
	batchSpec := builtinCmdSpec{Handler: cmdBatch, ReadOnlySafe: true}

	builtinRegistry = map[string]builtinCmdSpec{
		cmdHandshake:    {Handler: cmdHandshakeHandler, ReadOnlySafe: true},
		cmdHealth:       {Handler: cmdHealthHandler, ReadOnlySafe: true},
		cmdCatName:      {Handler: cmdCat, ReadOnlySafe: true},
		cmdHeadName:     {Handler: cmdHead, ReadOnlySafe: true},
		cmdTailName:     {Handler: cmdTail, ReadOnlySafe: true},
		cmdGrepName:     {Handler: cmdGrep, ReadOnlySafe: true},
		cmdLsName:       {Handler: cmdLs, ReadOnlySafe: true},
		cmdTreeName:     {Handler: cmdTree, ReadOnlySafe: true},
		cmdFindName:     {Handler: cmdFind, ReadOnlySafe: true},
		cmdWriteName:    {Handler: cmdWrite},
		cmdEditName:     {Handler: cmdEdit},
		cmdPatchName:    {Handler: cmdPatch},
		cmdRmName:       {Handler: cmdRm},
		cmdCpName:       cpSpec,
		cmdCopyName:     cpSpec,
		cmdMvName:       mvSpec,
		cmdMoveName:     mvSpec,
		cmdMkdirName:    {Handler: cmdMkdir},
		cmdStatName:     {Handler: cmdStat, ReadOnlySafe: true},
		cmdWhichName:    {Handler: cmdWhich, ReadOnlySafe: true},
		cmdSysinfoName:  {Handler: cmdSysinfo, ReadOnlySafe: true},
		cmdCtxName:      ctxSpec,
		cmdSnapshotName: ctxSpec,
		cmdMapName:      {Handler: cmdMap, ReadOnlySafe: true},
		cmdBuildName:    buildSpec,
		cmdTestName:     testSpec,
		cmdCheckName:    checkSpec,
		cmdVerifyName:   checkSpec,
		cmdBatchName:    batchSpec,
		cmdDoName:       batchSpec,
	}
}

func cmdHandshakeHandler(c *Client, _ *GlobalOptions, _ []string) int {
	c.emit(c.HandshakeInfo, func(data map[string]any) {
		srv := getMap(data, "server")
		limits := getMap(data, "limits")
		fmt.Fprintf(os.Stdout, "handshake_id=%s protocol_version=%v server=%s/%s max_inline_chars=%v\n",
			getString(data, "handshake_id"), data["protocol_version"], getString(srv, "name"), getString(srv, "version"),
			limits["max_inline_chars"])
	})
	return 0
}

func cmdHealthHandler(c *Client, _ *GlobalOptions, _ []string) int {
	data, err := callData(c, http.MethodGet, "/api/v1/health", nil)
	if err != nil {
		return failError(c, err)
	}
	c.emit(data, func(d map[string]any) {
		fmt.Fprintf(os.Stdout, "status=%s version=%s bind=%s:%v paused=%v\n",
			getString(d, "status"), getString(d, "version"), getString(d, "bind_address"), d["port"], getBool(d, "paused"))
	})
	return 0
}

func runBuiltin(c *Client, opts *GlobalOptions, cmd string, args []string) (bool, int) {
	spec, ok := builtinRegistry[cmd]
	if !ok {
		return false, 0
	}
	if opts != nil && opts.ReadOnly && !spec.ReadOnlySafe {
		return true, failError(c, &APIError{Code: "READONLY_MODE", Message: fmt.Sprintf("command %q is blocked in --readonly mode", cmd)})
	}
	return true, spec.Handler(c, opts, args)
}

func cmdCat(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("cat")
	start := fs.Int("start", 0, "")
	end := fs.Int("end", 0, "")
	lineNums := fs.Bool("n", false, "")
	fs.BoolVar(lineNums, "line-numbers", false, "")
	if err := parseFlags(fs, args); err != nil {
		if isHelpErr(err) {
			fmt.Println("usage: lsh [options] cat [-n] [--start N] [--end N] <path[:start-end] ...>")
			return 0
		}
		return failError(c, usageErr("cat: %v", err))
	}
	rest := mergeSplitPathSlices(fs.Args())
	if len(rest) == 0 {
		return failError(c, usageErr("usage: lsh [options] cat [-n] [--start N] [--end N] <path[:start-end] ...>"))
	}
	if len(rest) == 1 {
		fp, st, en, sliced := parsePathLineSlice(rest[0])
		if !sliced {
			st, en = *start, *end
		}
		body := map[string]any{"path": resolveRemotePath(opts.Cwd, fp)}
		if st > 0 {
			body["start_line"] = st
		}
		if en > 0 {
			body["end_line"] = en
		}
		data, err := callData(c, http.MethodPost, "/api/v1/fs/read", body)
		if err != nil {
			return failError(c, err)
		}
		c.emit(data, func(d map[string]any) {
			content := getString(d, "content")
			if sliced {
				lines := 0
				if n, ok := getNumber(d, "total_lines"); ok {
					lines = int(n)
				}
				stL := st
				if stL <= 0 {
					stL = 1
				}
				enL := en
				if enL <= 0 || enL > lines {
					enL = lines
				}
				fmt.Fprintf(os.Stdout, "=== %s:%d-%d (%dL total) ===\n", fp, stL, enL, lines)
				fmt.Fprint(os.Stdout, addLineNumbers(content, stL))
				return
			}
			if *lineNums {
				s := 1
				if st > 0 {
					s = st
				}
				fmt.Fprint(os.Stdout, addLineNumbers(content, s))
				return
			}
			fmt.Fprint(os.Stdout, content)
		})
		return 0
	}
	results := make([]map[string]any, 0, len(rest))
	for i, rawPath := range rest {
		fp, st, en, sliced := parsePathLineSlice(rawPath)
		if !sliced {
			st, en = *start, *end
		}
		body := map[string]any{"path": resolveRemotePath(opts.Cwd, fp)}
		if st > 0 {
			body["start_line"] = st
		}
		if en > 0 {
			body["end_line"] = en
		}
		data, err := callData(c, http.MethodPost, "/api/v1/fs/read", body)
		if err != nil {
			return failError(c, err)
		}
		results = append(results, data)
		if !c.JSONMode {
			if i > 0 {
				fmt.Fprintln(os.Stdout)
			}
			lines := 0
			if n, ok := getNumber(data, "total_lines"); ok {
				lines = int(n)
			}
			if sliced {
				stL := st
				if stL <= 0 {
					stL = 1
				}
				enL := en
				if enL <= 0 || enL > lines {
					enL = lines
				}
				fmt.Fprintf(os.Stdout, "=== %s:%d-%d (%dL total) ===\n", fp, stL, enL, lines)
			} else {
				fmt.Fprintf(os.Stdout, "=== %s (%dL) ===\n", fp, lines)
			}
			content := getString(data, "content")
			if *lineNums || sliced {
				s := 1
				if st > 0 {
					s = st
				}
				fmt.Fprint(os.Stdout, addLineNumbers(content, s))
			} else {
				fmt.Fprint(os.Stdout, content)
				if content != "" && !strings.HasSuffix(content, "\n") {
					fmt.Fprintln(os.Stdout)
				}
			}
		}
	}
	if c.JSONMode {
		printJSON(results)
	}
	return 0
}

func cmdHead(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("head")
	nFlag := fs.Int("n", -1, "")
	linesFlag := fs.Int("lines", -1, "")
	if err := parseFlags(fs, args); err != nil {
		return failError(c, usageErr("head: %v", err))
	}
	rest := fs.Args()
	if len(rest) != 1 {
		return failError(c, usageErr("usage: lsh [options] head [-n N] <file> (use `lsh history head <history_id>` for local history)"))
	}
	n := 50
	if *nFlag > 0 {
		n = *nFlag
	} else if *linesFlag > 0 {
		n = *linesFlag
	}
	data, err := callData(c, http.MethodPost, "/api/v1/fs/read", map[string]any{"path": resolveRemotePath(opts.Cwd, rest[0]), "start_line": 1, "end_line": n})
	if err != nil {
		return failError(c, err)
	}
	c.emit(data, func(d map[string]any) { fmt.Fprint(os.Stdout, getString(d, "content")) })
	return 0
}

func cmdTail(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("tail")
	nFlag := fs.Int("n", -1, "")
	linesFlag := fs.Int("lines", -1, "")
	if err := parseFlags(fs, args); err != nil {
		return failError(c, usageErr("tail: %v", err))
	}
	rest := fs.Args()
	if len(rest) != 1 {
		return failError(c, usageErr("usage: lsh [options] tail [-n N] <file> (use `lsh history tail <history_id>` for local history)"))
	}
	n := 50
	if *nFlag > 0 {
		n = *nFlag
	} else if *linesFlag > 0 {
		n = *linesFlag
	}
	target := rest[0]

	// Workspace file: discover total_lines with a 1-line read, then fetch only the last N lines.
	probe, err := callData(c, http.MethodPost, "/api/v1/fs/read", map[string]any{"path": target, "start_line": 1, "end_line": 1})
	if err != nil {
		return failError(c, err)
	}
	total := 0
	if f, ok := getNumber(probe, "total_lines"); ok {
		total = int(f)
	}
	if total == 0 {
		if c.TextMode {
			return 0
		}
		c.emit(probe, nil)
		return 0
	}
	startLine := 1
	if total > n {
		startLine = total - n + 1
	}
	data, err := callData(c, http.MethodPost, "/api/v1/fs/read", map[string]any{"path": target, "start_line": startLine, "end_line": total})
	if err != nil {
		return failError(c, err)
	}
	c.emit(data, func(d map[string]any) { fmt.Fprint(os.Stdout, getString(d, "content")) })
	return 0
}

func cmdGrep(c *Client, opts *GlobalOptions, args []string) int {
	normArgs := make([]string, 0, len(args))
	afterDash := false
	for i := 0; i < len(args); i++ {
		if !afterDash && args[i] == "--" {
			afterDash = true
			normArgs = append(normArgs, "--")
			continue
		}
		if !afterDash && args[i] == "-n" {
			if i+2 < len(args) && args[i+1] != "--" {
				if _, err := strconv.Atoi(args[i+1]); err == nil {
					normArgs = append(normArgs, "--limit", args[i+1])
					i++
					continue
				}
			}
			continue
		}
		normArgs = append(normArgs, args[i])
	}

	fs := newFlagSet("grep")
	ignoreCase := fs.Bool("i", false, "")
	regexFlag := fs.Bool("E", false, "")
	fs.BoolVar(regexFlag, "regex", false, "")
	fixedFlag := fs.Bool("F", false, "")
	filesOnly := fs.Bool("l", false, "")
	fs.BoolVar(filesOnly, "files-with-matches", false, "")
	patternFlag := fs.String("e", "", "")
	fs.StringVar(patternFlag, "regexp", "", "")
	contextFlag := fs.Int("C", 0, "")
	fs.IntVar(contextFlag, "context", 0, "")
	globFlag := fs.String("g", "", "")
	fs.StringVar(globFlag, "glob", "", "")
	limit := fs.Int("limit", 100, "")
	fs.IntVar(limit, "m", 100, "")
	if err := parseFlags(fs, normArgs); err != nil {
		if isHelpErr(err) {
			fmt.Println("usage: lsh [options] grep [-i] [-E] [-F] [-l] [-n] [-C N] [-g glob] [--limit N] [-e pat | --] <pattern> [dir|file]")
			return 0
		}
		return failError(c, usageErr("grep: %v", err))
	}
	rest := fs.Args()
	pattern := *patternFlag
	root := "."
	if pattern != "" {
		if len(rest) >= 1 {
			root = rest[0]
		}
	} else {
		if len(rest) == 0 {
			return failError(c, usageErr("usage: lsh [options] grep [-i] [-E] [-F] [-l] [-C N] [--limit N] [-e pat | --] <pattern> [dir|file]"))
		}
		pattern = rest[0]
		if len(rest) >= 2 {
			root = rest[1]
		}
	}
	useRegex := !*fixedFlag
	_ = *regexFlag
	if *ignoreCase {
		if !useRegex {
			pattern = "(?i)" + regexp.QuoteMeta(pattern)
			useRegex = true
		} else if !strings.HasPrefix(pattern, "(?i)") {
			pattern = "(?i)" + pattern
		}
	}
	grepBody := map[string]any{
		"root": resolveRemotePath(opts.Cwd, root), "pattern": pattern, "is_regex": useRegex,
		"context_lines": *contextFlag, "max_results": *limit,
	}
	if g := strings.TrimSpace(*globFlag); g != "" {
		grepBody["file_glob"] = g
	}
	data, err := callData(c, http.MethodPost, "/api/v1/fs/grep", grepBody)
	if err != nil {
		return failError(c, err)
	}
	if g := strings.TrimSpace(*globFlag); g != "" {
		if matches, ok := data["matches"].([]any); ok {
			filtered := make([]any, 0, len(matches))
			for _, it := range matches {
				m, _ := it.(map[string]any)
				rel := firstNonEmpty(getString(m, "relative_path"), getString(m, "path"))
				base := filepath.Base(rel)
				ok1, _ := filepath.Match(strings.ToLower(g), strings.ToLower(base))
				ok2, _ := filepath.Match(strings.ToLower(g), strings.ToLower(filepath.ToSlash(rel)))
				if ok1 || ok2 {
					filtered = append(filtered, it)
				}
			}
			data["matches"] = filtered
		}
	}
	c.emit(data, func(d map[string]any) {
		if *filesOnly {
			seen := map[string]bool{}
			matches, _ := d["matches"].([]any)
			for _, it := range matches {
				m, _ := it.(map[string]any)
				rel := firstNonEmpty(getString(m, "relative_path"), getString(m, "path"))
				if rel != "" && !seen[rel] {
					seen[rel] = true
					fmt.Fprintln(os.Stdout, rel)
				}
			}
			return
		}
		printGrepData(d, true)
	})
	return 0
}

func cmdLs(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("ls")
	depth := fs.Int("depth", 1, "")
	hidden := fs.Bool("hidden", false, "")
	limit := fs.Int("limit", 1000, "")
	if err := parseFlags(fs, args); err != nil {
		if isHelpErr(err) {
			fmt.Println("usage: lsh [options] ls [--depth N] [--hidden] [--limit N] [dir]")
			return 0
		}
		return failError(c, usageErr("ls: %v", err))
	}
	rest := fs.Args()
	body := map[string]any{"max_depth": *depth, "include_hidden": *hidden, "max_results": *limit}
	if len(rest) > 0 {
		body["path"] = resolveRemotePath(opts.Cwd, rest[0])
	} else if opts.Cwd != "" {
		body["path"] = opts.Cwd
	}
	data, err := callData(c, http.MethodPost, "/api/v1/fs/list", body)
	if err != nil {
		return failError(c, err)
	}
	c.emit(data, func(d map[string]any) {
		entries, _ := d["entries"].([]any)
		for _, it := range entries {
			e, _ := it.(map[string]any)
			rel := getString(e, "relative_path")
			if getString(e, "type") == "directory" && !strings.HasSuffix(rel, "/") {
				rel += "/"
			}
			fmt.Fprintln(os.Stdout, rel)
		}
	})
	return 0
}

func cmdFind(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("find")
	root := fs.String("root", "", "")
	fs.StringVar(root, "path", "", "")
	name := fs.String("name", "", "")
	fuzzy := fs.String("fuzzy", "", "")
	entryType := fs.String("type", "file", "")
	fs.StringVar(entryType, "t", "file", "")
	maxDepth := fs.Int("max-depth", 0, "")
	fs.IntVar(maxDepth, "d", 0, "")
	includeHidden := fs.Bool("hidden", false, "")
	exclude := fs.String("exclude", "", "")
	limit := fs.Int("limit", 200, "")
	if err := parseFlags(fs, args); err != nil {
		if isHelpErr(err) {
			fmt.Println("usage: lsh [options] find [--fuzzy Q] [--name GLOB] [-t file|dir|any] [-d N] [--hidden] [--exclude GLOB] [--limit N] [glob] [dir]")
			return 0
		}
		return failError(c, usageErr("find: %v", err))
	}
	rest := fs.Args()
	body := map[string]any{
		"max_results":    *limit,
		"type":           *entryType,
		"include_hidden": *includeHidden,
	}
	if *maxDepth > 0 {
		body["max_depth"] = *maxDepth
	}
	if strings.TrimSpace(*fuzzy) != "" {
		body["fuzzy"] = strings.TrimSpace(*fuzzy)
	}
	if strings.TrimSpace(*exclude) != "" {
		body["exclude_globs"] = strings.Split(*exclude, ",")
	}
	pattern := strings.TrimSpace(*name)
	dirArg := *root
	if len(rest) == 1 {
		if pattern == "" && strings.TrimSpace(*fuzzy) == "" {
			pattern = rest[0]
		} else if dirArg == "" {
			dirArg = rest[0]
		}
	} else if len(rest) >= 2 {
		if pattern == "" {
			pattern = rest[0]
		}
		if dirArg == "" {
			dirArg = rest[1]
		}
	}
	if pattern != "" {
		body["name"] = pattern
	}
	if dirArg != "" {
		body["path"] = resolveRemotePath(opts.Cwd, dirArg)
	} else if opts.Cwd != "" {
		body["path"] = opts.Cwd
	}
	data, err := callData(c, http.MethodPost, "/api/v1/fs/find", body)
	if err != nil {
		return failError(c, err)
	}
	c.emit(data, func(d map[string]any) {
		matches, _ := d["matches"].([]any)
		for _, it := range matches {
			m, _ := it.(map[string]any)
			rel := getString(m, "relative_path")
			if getString(m, "type") == "dir" {
				rel += "/"
			}
			fmt.Fprintln(os.Stdout, rel)
		}
	})
	return 0
}

func stdinIsPipe() bool {
	st, err := os.Stdin.Stat()
	if err != nil {
		return false
	}
	return (st.Mode() & os.ModeCharDevice) == 0
}

func readFileArg(file string) (string, error) {
	b, err := os.ReadFile(file)
	if err != nil {
		return "", fmt.Errorf("cannot read %s: %w", file, err)
	}
	return string(b), nil
}

func cmdWrite(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("write")
	encoding := fs.String("encoding", "", "")
	eol := fs.String("eol", "", "")
	backup := fs.Bool("backup", false, "")
	sha := fs.String("sha256", "", "")
	contentFlag := fs.String("content", "", "")
	fromStdin := fs.Bool("stdin", false, "")
	if err := parseFlags(fs, args); err != nil {
		if isHelpErr(err) {
			fmt.Println("usage: lsh [options] write [--encoding E] [--eol E] [--backup] [--sha256 H] [--content TEXT | --stdin] <path>")
			return 0
		}
		return failError(c, usageErr("write: %v", err))
	}
	rest := fs.Args()
	if len(rest) != 1 {
		return failError(c, usageErr("usage: lsh [options] write [--encoding E] [--eol E] [--backup] [--sha256 H] [--content TEXT | --stdin] <path>"))
	}
	contentSet := false
	fs.Visit(func(f *flag.Flag) {
		if f.Name == "content" {
			contentSet = true
		}
	})
	content := *contentFlag
	if *fromStdin || !contentSet {
		b, err := io.ReadAll(os.Stdin)
		if err != nil {
			return failError(c, fmt.Errorf("failed to read content from stdin: %w", err))
		}
		content = string(b)
	}
	body := map[string]any{"path": resolveRemotePath(opts.Cwd, rest[0]), "content": content}
	if *encoding != "" {
		body["encoding"] = *encoding
	}
	if *eol != "" {
		body["eol"] = *eol
	}
	if *backup {
		body["backup"] = true
	}
	if *sha != "" {
		body["expected_sha256"] = *sha
	}
	data, err := callData(c, http.MethodPost, "/api/v1/fs/write", body)
	if err != nil {
		return failError(c, err)
	}
	c.emit(data, func(d map[string]any) { fmt.Fprintln(os.Stdout, getString(d, "sha256")) })
	return 0
}

func cmdEdit(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("edit")
	mode := fs.String("mode", "replace", "")
	sha := fs.String("sha256", "", "")
	dryRun := fs.Bool("dry-run", false, "")
	backup := fs.Bool("backup", false, "")
	oldStr := fs.String("old", "", "")
	newStr := fs.String("new", "", "")
	oldFile := fs.String("old-file", "", "")
	newFile := fs.String("new-file", "", "")
	replaceAll := fs.Bool("replace-all", false, "")
	fs.BoolVar(replaceAll, "all", false, "")
	start := fs.Int("start", -1, "")
	end := fs.Int("end", -1, "")
	contentFlag := fs.String("content", "", "")
	contentFile := fs.String("content-file", "", "")
	patchFlag := fs.String("patch", "", "")
	patchFile := fs.String("patch-file", "", "")
	if err := parseFlags(fs, args); err != nil {
		if isHelpErr(err) {
			fmt.Println("usage: lsh [options] edit [--old A --new B [--all]] [--mode replace|lines|patch] <path>")
			return 0
		}
		return failError(c, usageErr("edit: %v", err))
	}
	rest := fs.Args()
	if len(rest) != 1 {
		return failError(c, usageErr("usage: lsh [options] edit --mode replace|lines|patch [mode flags] <path>"))
	}
	setFlags := map[string]bool{}
	fs.Visit(func(f *flag.Flag) { setFlags[f.Name] = true })

	body := map[string]any{"path": resolveRemotePath(opts.Cwd, rest[0]), "mode": strings.ToLower(*mode)}
	if *sha != "" {
		body["expected_sha256"] = *sha
	}
	if *dryRun {
		body["dry_run"] = true
	}
	if *backup {
		body["backup"] = true
	}

	switch strings.ToLower(*mode) {
	case "replace":
		oldValue := *oldStr
		if *oldFile != "" {
			v, err := readFileArg(*oldFile)
			if err != nil {
				return failError(c, err)
			}
			oldValue = v
		}
		newValue := *newStr
		if *newFile != "" {
			v, err := readFileArg(*newFile)
			if err != nil {
				return failError(c, err)
			}
			newValue = v
		}
		body["old_string"] = oldValue
		body["new_string"] = newValue
		if *replaceAll {
			body["replace_all"] = true
		}
	case "lines":
		if *start < 1 || *end < *start {
			return failError(c, usageErr("edit --mode lines requires --start N --end N (1-based inclusive)"))
		}
		newValue := *contentFlag
		if *contentFile != "" {
			v, err := readFileArg(*contentFile)
			if err != nil {
				return failError(c, err)
			}
			newValue = v
		} else if !setFlags["content"] && stdinIsPipe() {
			b, _ := io.ReadAll(os.Stdin)
			newValue = string(b)
		}
		body["start_line"] = *start
		body["end_line"] = *end
		body["new_content"] = newValue
	case "patch":
		patchValue := *patchFlag
		if *patchFile != "" {
			v, err := readFileArg(*patchFile)
			if err != nil {
				return failError(c, err)
			}
			patchValue = v
		} else if !setFlags["patch"] && stdinIsPipe() {
			b, _ := io.ReadAll(os.Stdin)
			patchValue = string(b)
		}
		body["patch"] = patchValue
	default:
		return failError(c, usageErr("edit --mode must be replace, lines or patch"))
	}

	data, err := callData(c, http.MethodPost, "/api/v1/fs/edit", body)
	if err != nil {
		if !c.JSONMode {
			if ctxOut := formatEditNearbyContext(err); ctxOut != "" {
				fmt.Fprintln(os.Stderr, ctxOut)
			}
		}
		return failError(c, err)
	}
	c.emit(data, func(d map[string]any) {
		if getBool(d, "dry_run") {
			fmt.Fprintln(os.Stdout, "dry_run=true (no file written)")
		}
		if diff := getString(d, "diff"); diff != "" {
			fmt.Fprint(os.Stdout, diff)
		} else if !getBool(d, "changed") {
			fmt.Fprintln(os.Stdout, "no changes")
		}
	})
	return 0
}

func cmdRm(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("rm")
	permanent := fs.Bool("permanent", false, "")
	// Accept common recursive/force flags gracefully: fs/delete already deletes directories recursively.
	_ = fs.Bool("r", false, "")
	_ = fs.Bool("R", false, "")
	_ = fs.Bool("recursive", false, "")
	_ = fs.Bool("f", false, "")
	_ = fs.Bool("force", false, "")
	_ = fs.Bool("rf", false, "")
	_ = fs.Bool("fr", false, "")
	if err := parseFlags(fs, args); err != nil {
		return failError(c, usageErr("rm: %v", err))
	}
	rest := fs.Args()
	if len(rest) == 0 {
		return failError(c, usageErr("usage: lsh [options] rm [--permanent] [-r] [-f] <path> [path...]"))
	}
	var results []map[string]any
	for _, target := range rest {
		data, err := callData(c, http.MethodPost, "/api/v1/fs/delete", map[string]any{
			"path": resolveRemotePath(opts.Cwd, target), "to_recycle_bin": !*permanent,
		})
		if err != nil {
			return failError(c, err)
		}
		results = append(results, data)
		if !c.JSONMode {
			fmt.Fprintln(os.Stdout, "removed: "+getString(data, "path"))
		}
	}
	if c.JSONMode {
		if len(results) == 1 {
			printJSON(results[0])
		} else {
			printJSON(results)
		}
	}
	return 0
}
