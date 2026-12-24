package main

import (
	"fmt"
	"net/http"
	"path/filepath"
	"regexp"
	"sort"
	"strconv"
	"strings"
)

type errorLocation struct {
	File string
	Line int
}

var (
	// C# / MSBuild: src/DevTask/Program.cs(42,5): error CS1002: ...
	reErrMSBuild = regexp.MustCompile(`([A-Za-z0-9_./\\:-]+\.(?:cs|fs|vb|cpp|c|h|hpp|ts|tsx|js|jsx))\((\d+)(?:,\d+)?\)\s*:\s*(?:error|fatal error)\b`)
	// Go / Rust / TypeScript / GCC: client/lmcp/batch.go:120:14: ...
	reErrColon = regexp.MustCompile(`([A-Za-z0-9_./\\:-]+\.(?:go|rs|ts|tsx|js|jsx|py|java|kt|cpp|c|h|cs)):(\d+)(?::\d+)?\s*:`)
	// Python traceback: File "app.py", line 18
	reErrPython = regexp.MustCompile(`File "([^"]+\.py)", line (\d+)`)
	// MSBuild output line: DevTask -> C:\...\bin\Release\net8.0\DevTask.dll
	reMSBuildArtifact = regexp.MustCompile(`(?m)^\s*[^\r\n]+\s+->\s+([^\r\n]+\.(?:dll|exe))\s*$`)
)

// extractBuiltTargetFromOutput parses build stdout for the produced runnable artifact
// (e.g. MSBuild `Project -> path\to\App.dll`) so a subsequent `@check` needs no explicit command.
func extractBuiltTargetFromOutput(output string) []string {
	matches := reMSBuildArtifact.FindAllStringSubmatch(strings.ReplaceAll(output, "\r\n", "\n"), -1)
	if len(matches) == 0 {
		return nil
	}
	// Prefer non-test artifact, otherwise last emitted artifact.
	chosen := ""
	for _, m := range matches {
		p := strings.TrimSpace(m[1])
		if p == "" {
			continue
		}
		if !strings.Contains(strings.ToLower(filepath.Base(p)), "test") {
			chosen = p
		} else if chosen == "" {
			chosen = p
		}
	}
	if chosen == "" {
		return nil
	}
	if strings.EqualFold(filepath.Ext(chosen), ".dll") {
		return []string{"dotnet", chosen}
	}
	return []string{chosen}
}

// detectBuiltTarget locates a built runnable artifact in the workspace when `@check` has no explicit command.
// Note: /api/v1/fs/search ignores bin/, so we find project manifests via fs/list and inspect <projDir>/bin/{Release,Debug} directly.
func detectBuiltTarget(c *Client) ([]string, error) {
	data, err := callData(c, http.MethodPost, "/api/v1/fs/list", map[string]any{
		"max_depth":      4,
		"include_hidden": false,
		"max_results":    300,
	})
	if err != nil {
		return nil, usageErr("check: could not auto-detect built target; pass command after `@check <cmd>`")
	}
	rawEntries, _ := data["entries"].([]any)
	var projDirs []string
	seenDir := map[string]bool{}
	for _, it := range rawEntries {
		m, _ := it.(map[string]any)
		if getString(m, "type") != "file" {
			continue
		}
		rel := getString(m, "relative_path")
		if strings.EqualFold(filepath.Ext(rel), ".csproj") && !strings.Contains(strings.ToLower(rel), "test") {
			dir := filepath.Dir(rel)
			if !seenDir[dir] {
				seenDir[dir] = true
				projDirs = append(projDirs, dir)
			}
		}
	}
	sort.Strings(projDirs)

	for _, dir := range projDirs {
		for _, cfg := range []string{"Release", "Debug"} {
			binPath := filepath.ToSlash(filepath.Join(dir, "bin", cfg))
			bdata, berr := callData(c, http.MethodPost, "/api/v1/fs/list", map[string]any{
				"path":           binPath,
				"max_depth":      3,
				"include_hidden": false,
				"max_results":    100,
			})
			if berr != nil {
				continue
			}
			if target := pickDllFromList(binPath, bdata); len(target) > 0 {
				return target, nil
			}
		}
	}
	return nil, usageErr("check: could not auto-detect built target; pass command after `@check <cmd>`")
}

func pickDllFromList(prefix string, data map[string]any) []string {
	entries, _ := data["entries"].([]any)
	var candidates []string
	for _, it := range entries {
		m, _ := it.(map[string]any)
		if getString(m, "type") != "file" {
			continue
		}
		rel := getString(m, "relative_path")
		if rel == "" || !strings.EqualFold(filepath.Ext(rel), ".dll") {
			continue
		}
		lower := strings.ToLower(rel)
		if strings.Contains(lower, "/ref/") || strings.Contains(lower, "\\ref\\") || strings.HasPrefix(lower, "ref/") {
			continue
		}
		base := strings.ToLower(filepath.Base(rel))
		if strings.HasPrefix(base, "system.") || strings.HasPrefix(base, "microsoft.") || strings.Contains(base, "test") {
			continue
		}
		full := filepath.ToSlash(filepath.Join(prefix, rel))
		candidates = append(candidates, full)
	}
	sort.Strings(candidates)
	if len(candidates) > 0 {
		return []string{"dotnet", candidates[0]}
	}
	return nil
}

// detectProjectHint inspects a file list and returns a 1-line project summary (no extra HTTP call).
func detectProjectHint(files []string) string {
	var sln, csproj, gomod, cargo, pkg, py string
	for _, f := range files {
		base := strings.ToLower(filepath.Base(f))
		ext := strings.ToLower(filepath.Ext(base))
		switch {
		case ext == ".sln" && sln == "":
			sln = f
		case ext == ".csproj" && csproj == "":
			csproj = f
		case base == "go.mod" && gomod == "":
			gomod = f
		case base == "cargo.toml" && cargo == "":
			cargo = f
		case base == "package.json" && pkg == "":
			pkg = f
		case (base == "pyproject.toml" || base == "requirements.txt") && py == "":
			py = f
		}
	}
	switch {
	case sln != "":
		return "dotnet " + sln
	case csproj != "":
		return "dotnet " + csproj
	case gomod != "":
		return "go " + gomod
	case cargo != "":
		return "cargo " + cargo
	case pkg != "":
		return "node " + pkg
	case py != "":
		return "python " + py
	default:
		return ""
	}
}

// extractErrorLocations parses unique file:line locations from compiler/test error output (up to maxLocs).
func extractErrorLocations(output string, maxLocs int) []errorLocation {
	if maxLocs <= 0 {
		maxLocs = 3
	}
	var locs []errorLocation
	seen := map[string]bool{}
	add := func(file string, lineStr string) {
		if len(locs) >= maxLocs {
			return
		}
		ln, err := strconv.Atoi(lineStr)
		if err != nil || ln <= 0 {
			return
		}
		file = strings.TrimSpace(file)
		if file == "" {
			return
		}
		key := fmt.Sprintf("%s:%d", strings.ToLower(file), ln)
		if seen[key] {
			return
		}
		seen[key] = true
		locs = append(locs, errorLocation{File: file, Line: ln})
	}
	for _, rawLine := range strings.Split(strings.ReplaceAll(output, "\r\n", "\n"), "\n") {
		if m := reErrMSBuild.FindStringSubmatch(rawLine); m != nil {
			add(m[1], m[2])
			continue
		}
		if m := reErrPython.FindStringSubmatch(rawLine); m != nil {
			add(m[1], m[2])
			continue
		}
		if m := reErrColon.FindStringSubmatch(rawLine); m != nil {
			add(m[1], m[2])
		}
	}
	return locs
}

// fetchErrorSourceContext automatically fetches ±4 lines of numbered source around each failing file:line
// so the model can fix compiler/test errors in the NEXT call without wasting a turn on `lmcp cat`.
func fetchErrorSourceContext(c *Client, output string) string {
	if c == nil {
		return ""
	}
	locs := extractErrorLocations(output, 3)
	if len(locs) == 0 {
		return ""
	}
	var sb strings.Builder
	for _, loc := range locs {
		start := loc.Line - 4
		if start < 1 {
			start = 1
		}
		end := loc.Line + 4
		data, err := callData(c, http.MethodPost, "/api/v1/fs/read", map[string]any{
			"path": loc.File, "start_line": start, "end_line": end,
		})
		if err != nil {
			continue
		}
		content := getString(data, "content")
		if content == "" {
			continue
		}
		sb.WriteString(fmt.Sprintf("\n--- %s:%d ---\n", loc.File, loc.Line))
		lines := strings.Split(strings.TrimSuffix(strings.ReplaceAll(content, "\r\n", "\n"), "\n"), "\n")
		for idx, l := range lines {
			ln := start + idx
			mark := " "
			if ln == loc.Line {
				mark = ">"
			}
			sb.WriteString(fmt.Sprintf("%s%d|%s\n", mark, ln, l))
		}
	}
	return strings.TrimRight(sb.String(), "\n")
}

// detectProjectCommand auto-discovers the build or test command for the workspace so models never
// waste turns guessing `.csproj` paths or build invocations.
func detectProjectCommand(c *Client, kind string, extraArgs string) ([]string, error) {
	data, err := callData(c, http.MethodPost, "/api/v1/fs/list", map[string]any{
		"max_depth":      4,
		"include_hidden": false,
		"max_results":    300,
	})
	if err != nil {
		return nil, err
	}
	rawEntries, _ := data["entries"].([]any)
	var files []string
	for _, it := range rawEntries {
		m, _ := it.(map[string]any)
		if getString(m, "type") == "file" {
			files = append(files, getString(m, "relative_path"))
		}
	}
	sort.Strings(files)

	extra := splitShellWords(extraArgs)

	// 1) .NET (.sln or .csproj)
	var slns, csprojs []string
	for _, f := range files {
		ext := strings.ToLower(filepath.Ext(f))
		if ext == ".sln" {
			slns = append(slns, f)
		} else if ext == ".csproj" {
			csprojs = append(csprojs, f)
		}
	}
	if len(slns) > 0 || len(csprojs) > 0 {
		target := ""
		if len(slns) > 0 {
			target = slns[0]
		} else if len(csprojs) == 1 {
			target = csprojs[0]
		} else {
			// Prefer non-test project for build, test project for test
			for _, p := range csprojs {
				isTest := strings.Contains(strings.ToLower(p), "test")
				if (kind == "test" && isTest) || (kind == "build" && !isTest) {
					target = p
					break
				}
			}
			if target == "" {
				target = csprojs[0]
			}
		}
		if kind == "test" {
			cmd := []string{"dotnet", "test", target, "-c", "Release", "--nologo", "--verbosity", "minimal"}
			return append(cmd, extra...), nil
		}
		cmd := []string{"dotnet", "build", target, "-c", "Release", "-nologo"}
		return append(cmd, extra...), nil
	}

	// 2) Go
	for _, f := range files {
		if strings.ToLower(filepath.Base(f)) == "go.mod" {
			if kind == "test" {
				return append([]string{"go", "test", "./..."}, extra...), nil
			}
			return append([]string{"go", "build", "./..."}, extra...), nil
		}
	}
	// 3) Rust
	for _, f := range files {
		if strings.ToLower(filepath.Base(f)) == "cargo.toml" {
			if kind == "test" {
				return append([]string{"cargo", "test"}, extra...), nil
			}
			return append([]string{"cargo", "build"}, extra...), nil
		}
	}
	// 4) Node / npm
	for _, f := range files {
		if strings.ToLower(filepath.Base(f)) == "package.json" {
			if kind == "test" {
				return append([]string{"npm", "test"}, extra...), nil
			}
			return append([]string{"npm", "run", "build"}, extra...), nil
		}
	}
	// 5) Python
	for _, f := range files {
		b := strings.ToLower(filepath.Base(f))
		if b == "pyproject.toml" || b == "pytest.ini" || b == "requirements.txt" {
			if kind == "test" {
				return append([]string{"pytest", "-q"}, extra...), nil
			}
			return append([]string{"python", "-m", "compileall", "-q", "."}, extra...), nil
		}
	}
	return nil, usageErr("could not auto-detect project type for `%s`; pass explicit command via `lsh <cmd>`", kind)
}

func cmdProjectBuildOrTest(c *Client, opts *GlobalOptions, kind string, args []string) int {
	cmdArgs, err := detectProjectCommand(c, kind, strings.Join(args, " "))
	if err != nil {
		return failError(c, err)
	}
	return runWrappedShell(c, opts, cmdArgs)
}
