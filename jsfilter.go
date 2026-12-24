package main

import (
	"crypto/sha256"
	"encoding/hex"
	"fmt"
	"io"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"

	"github.com/grafana/sobek"
)

const defaultJSFilterTimeoutMs = 50

type JSFilterContext struct {
	Cmd       string   `json:"cmd"`
	Args      []string `json:"args"`
	ExitCode  int      `json:"exit_code"`
	Stdout    string   `json:"stdout"`
	Stderr    string   `json:"stderr"`
	RawStdout string   `json:"raw_stdout"`
	RawStderr string   `json:"raw_stderr"`
	Lines     []string `json:"lines"`
	Cwd       string   `json:"cwd"`
}

type JSFilterOutcome struct {
	Matched    bool
	Text       string
	Summary    string
	Err        error
	DurationMs int64
	HasMatchFn bool
	MatchFnOK  bool
}

type cachedJSProgram struct {
	key  string
	prog *sobek.Program
}

var (
	jsProgCacheMu sync.RWMutex
	jsProgCache   = map[string]cachedJSProgram{}
)

func compileJSProgramCached(name, src, cacheKey string) (*sobek.Program, error) {
	if cacheKey != "" {
		jsProgCacheMu.RLock()
		if entry, ok := jsProgCache[cacheKey]; ok && entry.prog != nil {
			jsProgCacheMu.RUnlock()
			return entry.prog, nil
		}
		jsProgCacheMu.RUnlock()
	}

	prog, err := sobek.Compile(name, src, false)
	if err != nil {
		return nil, err
	}

	if cacheKey != "" {
		jsProgCacheMu.Lock()
		jsProgCache[cacheKey] = cachedJSProgram{key: cacheKey, prog: prog}
		jsProgCacheMu.Unlock()
	}
	return prog, nil
}

func loadJSFileCached(scriptPath string) (*sobek.Program, error) {
	abs, err := filepath.Abs(scriptPath)
	if err != nil {
		return nil, err
	}
	info, err := os.Stat(abs)
	if err != nil {
		return nil, err
	}
	cacheKey := fmt.Sprintf("%s|%d|%d", abs, info.ModTime().UnixNano(), info.Size())

	jsProgCacheMu.RLock()
	if entry, ok := jsProgCache[cacheKey]; ok && entry.prog != nil {
		jsProgCacheMu.RUnlock()
		return entry.prog, nil
	}
	jsProgCacheMu.RUnlock()

	raw, err := os.ReadFile(abs)
	if err != nil {
		return nil, err
	}
	return compileJSProgramCached(filepath.Base(abs), string(raw), cacheKey)
}

func buildJSContextObject(ctx JSFilterContext) map[string]any {
	args := ctx.Args
	if args == nil {
		args = []string{}
	}
	lines := ctx.Lines
	if lines == nil {
		lines = []string{}
	}
	return map[string]any{
		"cmd":        ctx.Cmd,
		"args":       args,
		"exit_code":  ctx.ExitCode,
		"stdout":     ctx.Stdout,
		"stderr":     ctx.Stderr,
		"raw_stdout": ctx.RawStdout,
		"raw_stderr": ctx.RawStderr,
		"lines":      lines,
		"cwd":        ctx.Cwd,
	}
}

func runJSFilterProgram(prog *sobek.Program, ctx JSFilterContext, timeoutMs int, requireMatchFn bool) (out JSFilterOutcome) {
	start := time.Now()
	defer func() {
		out.DurationMs = time.Since(start).Milliseconds()
		if r := recover(); r != nil {
			out.Matched = false
			out.Err = fmt.Errorf("js filter panic: %v", r)
		}
	}()

	if timeoutMs <= 0 {
		timeoutMs = defaultJSFilterTimeoutMs
	}

	vm := sobek.New()
	timer := time.AfterFunc(time.Duration(timeoutMs)*time.Millisecond, func() {
		vm.Interrupt("filter timeout")
	})
	defer timer.Stop()

	// Pure-computation host helpers only (zero IO: no fs/net/os/exec/require).
	_ = vm.Set("lsh", map[string]any{
		"relpath": func(p string) string {
			return relativizeWorkspacePaths(p, ctx.Cwd)
		},
		"stripAnsi": func(s string) string {
			return stripANSI(s)
		},
	})

	if _, err := vm.RunProgram(prog); err != nil {
		out.Err = err
		return out
	}

	ctxObj := buildJSContextObject(ctx)
	if matchVal := vm.Get("match"); matchVal != nil && !sobek.IsUndefined(matchVal) && !sobek.IsNull(matchVal) {
		if matchFn, ok := sobek.AssertFunction(matchVal); ok {
			out.HasMatchFn = true
			mRes, err := matchFn(sobek.Undefined(), vm.ToValue(ctxObj))
			if err != nil {
				out.Err = err
				return out
			}
			out.MatchFnOK = mRes.ToBoolean()
			if requireMatchFn && !out.MatchFnOK {
				return out
			}
		} else if requireMatchFn {
			return out
		}
	} else if requireMatchFn {
		return out
	}

	filterVal := vm.Get("filter")
	if filterVal == nil || sobek.IsUndefined(filterVal) || sobek.IsNull(filterVal) {
		out.Err = fmt.Errorf("js filter does not define filter(ctx)")
		return out
	}
	filterFn, ok := sobek.AssertFunction(filterVal)
	if !ok {
		out.Err = fmt.Errorf("filter is not a function")
		return out
	}

	resVal, err := filterFn(sobek.Undefined(), vm.ToValue(ctxObj))
	if err != nil {
		out.Err = err
		return out
	}
	if resVal == nil || sobek.IsUndefined(resVal) || sobek.IsNull(resVal) {
		return out
	}

	switch v := resVal.Export().(type) {
	case string:
		out.Matched = true
		out.Text = v
	case map[string]any:
		textRaw, hasText := v["text"]
		if !hasText || textRaw == nil {
			return out
		}
		out.Matched = true
		out.Text = fmt.Sprint(textRaw)
		if sumRaw, hasSum := v["summary"]; hasSum && sumRaw != nil {
			out.Summary = fmt.Sprint(sumRaw)
		}
	default:
		out.Matched = true
		out.Text = resVal.String()
	}
	return out
}

func runJSFilterFile(scriptPath string, ctx JSFilterContext, timeoutMs int, requireMatchFn bool) JSFilterOutcome {
	prog, err := loadJSFileCached(scriptPath)
	if err != nil {
		return JSFilterOutcome{Err: err}
	}
	return runJSFilterProgram(prog, ctx, timeoutMs, requireMatchFn)
}

func runJSFilterSource(name, src string, ctx JSFilterContext, timeoutMs int, requireMatchFn bool) JSFilterOutcome {
	sum := sha256.Sum256([]byte(src))
	prog, err := compileJSProgramCached(name, src, "src:"+hex.EncodeToString(sum[:]))
	if err != nil {
		return JSFilterOutcome{Err: err}
	}
	return runJSFilterProgram(prog, ctx, timeoutMs, requireMatchFn)
}

func discoverProjectJSScripts(cwd string) []string {
	dir := cwd
	if dir == "" {
		dir, _ = os.Getwd()
	}
	abs, err := filepath.Abs(dir)
	if err != nil {
		return nil
	}
	home, _ := os.UserHomeDir()
	for {
		if home != "" && strings.EqualFold(abs, filepath.Clean(home)) {
			break
		}
		candDir := filepath.Join(abs, ".lsh", "filters")
		if fi, err := os.Stat(candDir); err == nil && fi.IsDir() {
			if files, gerr := filepath.Glob(filepath.Join(candDir, "*.js")); gerr == nil {
				sort.Strings(files)
				return files
			}
		}
		if _, err := os.Stat(filepath.Join(abs, ".git")); err == nil {
			break
		}
		parent := filepath.Dir(abs)
		if parent == abs {
			break
		}
		abs = parent
	}
	return nil
}

func discoverUserJSScripts() []string {
	home, err := os.UserHomeDir()
	if err != nil || home == "" {
		return nil
	}
	files, err := filepath.Glob(filepath.Join(home, ".lsh", "filters", "*.js"))
	if err != nil {
		return nil
	}
	sort.Strings(files)
	return files
}

func resolveRuleScriptPath(r FilterRule) string {
	if strings.TrimSpace(r.Script) == "" {
		return ""
	}
	if filepath.IsAbs(r.Script) {
		return r.Script
	}
	if r.SourceDir != "" {
		return filepath.Join(r.SourceDir, r.Script)
	}
	return r.Script
}

func buildJSFilterContext(commandText, rawStdout, rawStderr, cwd string, exitCode int) JSFilterContext {
	cleanOut := stripANSI(cleanCarriageReturns(rawStdout))
	cleanErr := stripANSI(cleanCarriageReturns(rawStderr))
	combinedClean := combineClientOutput(cleanOut, cleanErr)
	var lines []string
	if combinedClean != "" {
		lines = strings.Split(strings.TrimSuffix(combinedClean, "\n"), "\n")
	}
	fields := splitShellWords(commandText)
	var args []string
	if len(fields) > 1 {
		args = fields[1:]
	}
	return JSFilterContext{
		Cmd:       commandText,
		Args:      args,
		ExitCode:  exitCode,
		Stdout:    cleanOut,
		Stderr:    cleanErr,
		RawStdout: rawStdout,
		RawStderr: rawStderr,
		Lines:     lines,
		Cwd:       cwd,
	}
}

// --------------------------------------------------------------------------- `lsh filter test`

const (
	filterSubTest    = "test"
	filterSubInstall = "install"
)

var filterSubcommandRegistry map[string]func(opts *GlobalOptions, args []string) int

func init() {
	filterSubcommandRegistry = map[string]func(opts *GlobalOptions, args []string) int{
		filterSubTest:    cmdFilterTest,
		filterSubInstall: cmdFilterInstall,
	}
}

func cmdFilter(opts *GlobalOptions, args []string) int {
	if len(args) == 0 || args[0] == "-h" || args[0] == "--help" || args[0] == "help" {
		fmt.Println("usage: lsh filter <test|install> ...")
		fmt.Println("  lsh filter test <script.js> [--cmd \"dotnet build\"] [--exit-code 1] [--file sample.log] [--timeout-ms 50]")
		fmt.Println("  lsh filter install [file.js|file.toml...] [--from <dir>] [--force]")
		return 0
	}
	sub := strings.ToLower(strings.TrimSpace(args[0]))
	handler, ok := filterSubcommandRegistry[sub]
	if !ok {
		printError(nil, usageErr("unknown filter subcommand %q (expected: test, install)", sub))
		return 2
	}
	return handler(opts, args[1:])
}

func resolveFilterInstallSource(fromFlag, cwd string) (string, error) {
	if strings.TrimSpace(fromFlag) != "" {
		dir := resolveRemotePath(cwd, fromFlag)
		if fi, err := os.Stat(dir); err == nil && fi.IsDir() {
			return dir, nil
		}
		return "", fmt.Errorf("filter source directory not found: %s", dir)
	}
	var candidates []string
	if exe, err := os.Executable(); err == nil && exe != "" {
		candidates = append(candidates, filepath.Join(filepath.Dir(exe), "filters"))
	}
	baseCwd := cwd
	if baseCwd == "" {
		baseCwd, _ = os.Getwd()
	}
	if baseCwd != "" {
		candidates = append(candidates,
			filepath.Join(baseCwd, "filters"),
			filepath.Join(baseCwd, "client", "lsh", "filters"),
		)
	}
	for _, c := range candidates {
		if fi, err := os.Stat(c); err == nil && fi.IsDir() {
			if matches, gerr := filepath.Glob(filepath.Join(c, "*.js")); gerr == nil && len(matches) > 0 {
				return c, nil
			}
		}
	}
	return "", fmt.Errorf("no bundled filters/*.js found (tried exe-dir/filters and cwd/filters; pass --from <dir>)")
}

func cmdFilterInstall(opts *GlobalOptions, args []string) int {
	fs := newFlagSet("filter install")
	fromFlag := fs.String("from", "", "")
	forceFlag := fs.Bool("force", false, "")
	if err := parseFlags(fs, args); err != nil {
		if isHelpErr(err) {
			fmt.Println("usage: lsh filter install [file.js|file.toml...] [--from <dir>] [--force]")
			return 0
		}
		printError(nil, usageErr("filter install: %v", err))
		return 2
	}
	cwd := ""
	if opts != nil {
		cwd = opts.Cwd
	}
	home, err := os.UserHomeDir()
	if err != nil || home == "" {
		printError(nil, fmt.Errorf("cannot resolve user home directory"))
		return 1
	}
	dstDir := filepath.Join(home, ".lsh", "filters")
	if err := os.MkdirAll(dstDir, 0o755); err != nil {
		printError(nil, err)
		return 1
	}

	var files []string
	srcLabel := ""
	if fs.NArg() > 0 {
		for _, arg := range fs.Args() {
			p := resolveRemotePath(cwd, arg)
			ext := strings.ToLower(filepath.Ext(p))
			if ext != ".js" && ext != ".toml" {
				printError(nil, usageErr("filter install: unsupported file %q (expected .js or .toml)", arg))
				return 2
			}
			fi, serr := os.Stat(p)
			if serr != nil || fi.IsDir() {
				printError(nil, fmt.Errorf("filter file not found: %s", p))
				return 1
			}
			files = append(files, p)
		}
		srcLabel = "args"
	} else {
		srcDir, serr := resolveFilterInstallSource(*fromFlag, cwd)
		if serr != nil {
			printError(nil, serr)
			return 1
		}
		jsFiles, _ := filepath.Glob(filepath.Join(srcDir, "*.js"))
		tomlFiles, _ := filepath.Glob(filepath.Join(srcDir, "*.toml"))
		files = append(files, jsFiles...)
		files = append(files, tomlFiles...)
		if len(files) == 0 {
			printError(nil, fmt.Errorf("no *.js or *.toml filter files found in %s", srcDir))
			return 1
		}
		sort.Strings(files)
		srcLabel = srcDir
	}

	installed, skipped := 0, 0
	for _, src := range files {
		dst := filepath.Join(dstDir, filepath.Base(src))
		if !*forceFlag {
			if _, serr := os.Stat(dst); serr == nil {
				skipped++
				continue
			}
		}
		b, rerr := os.ReadFile(src)
		if rerr != nil {
			printError(nil, rerr)
			return 1
		}
		if werr := os.WriteFile(dst, b, 0o644); werr != nil {
			printError(nil, werr)
			return 1
		}
		installed++
	}
	fmt.Fprintf(os.Stdout, "filters installed: %d, skipped (existing): %d -> %s (from %s)\n", installed, skipped, dstDir, srcLabel)
	return 0
}

func cmdFilterTest(opts *GlobalOptions, args []string) int {
	fs := newFlagSet("filter test")
	cmdFlag := fs.String("cmd", "test-command", "")
	exitFlag := fs.Int("exit-code", 0, "")
	fileFlag := fs.String("file", "", "")
	timeoutFlag := fs.Int("timeout-ms", defaultJSFilterTimeoutMs, "")
	if err := parseFlags(fs, args); err != nil {
		if isHelpErr(err) {
			fmt.Println("usage: lsh filter test <script.js> [--cmd \"dotnet build\"] [--exit-code 1] [--file sample.log] [--timeout-ms 50]")
			return 0
		}
		printError(nil, usageErr("filter test: %v", err))
		return 2
	}
	rest := fs.Args()
	if len(rest) == 0 {
		printError(nil, usageErr("filter test requires <script.js>"))
		return 2
	}
	cwd := ""
	if opts != nil {
		cwd = opts.Cwd
	}
	scriptPath := resolveRemotePath(cwd, rest[0])

	var rawInput string
	if *fileFlag != "" {
		b, err := os.ReadFile(resolveRemotePath(cwd, *fileFlag))
		if err != nil {
			printError(nil, err)
			return 1
		}
		rawInput = string(b)
	} else if stdinIsPipe() {
		b, err := io.ReadAll(os.Stdin)
		if err != nil {
			printError(nil, err)
			return 1
		}
		rawInput = string(b)
	}

	ctx := buildJSFilterContext(*cmdFlag, rawInput, "", cwd, *exitFlag)
	res := runJSFilterFile(scriptPath, ctx, *timeoutFlag, false)
	if res.Err != nil {
		printError(nil, fmt.Errorf("filter test failed (%dms): %w", res.DurationMs, res.Err))
		return 1
	}

	rawBytes := len(rawInput)
	emittedBytes := len(res.Text)
	savedPct := 0.0
	if rawBytes > 0 && rawBytes >= emittedBytes {
		savedPct = float64(rawBytes-emittedBytes) * 100.0 / float64(rawBytes)
	}
	fmt.Fprintf(os.Stdout, "script: %s\nmatched: %v (duration: %dms)\n", scriptPath, res.Matched, res.DurationMs)
	if res.HasMatchFn {
		fmt.Fprintf(os.Stdout, "match(ctx): %v\n", res.MatchFnOK)
	}
	fmt.Fprintf(os.Stdout, "bytes: %d -> %d (saved %.1f%%)\n", rawBytes, emittedBytes, savedPct)
	if res.Summary != "" {
		fmt.Fprintf(os.Stdout, "summary: %s\n", res.Summary)
	}
	if res.Matched {
		fmt.Fprintln(os.Stdout, "---")
		fmt.Fprintln(os.Stdout, res.Text)
	}
	return 0
}
