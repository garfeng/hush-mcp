package main

import (
	"fmt"
	"strconv"
	"strings"
)

// parseBatchInput accepts BOTH:
//   1) Single-line plain-text DSL starting with `@` directives (@ctx, @map, @tree, @ls, @find, @cat, @grep, @stat, @which, @sysinfo, @history, @run, @build, @test)
//   2) JSON array `[...]` or `{"steps":[...]}`
// Batch is intentionally read/exec only (no multi-line @write/@edit/@end blocks or batch mutations).
func parseBatchInput(raw string) ([]BatchStep, error) {
	raw = strings.TrimPrefix(raw, "\uFEFF")
	trimmed := strings.TrimSpace(raw)
	if trimmed == "" {
		return nil, usageErr("batch: empty input")
	}
	if strings.HasPrefix(trimmed, "[") || strings.HasPrefix(trimmed, "{") {
		return parseBatchSteps(trimmed)
	}
	return parseBatchDSL(raw)
}

func parseBatchDSL(raw string) ([]BatchStep, error) {
	norm := strings.ReplaceAll(strings.ReplaceAll(raw, "\r\n", "\n"), "\r", "\n")
	lines := strings.Split(norm, "\n")
	var steps []BatchStep
	var preflightErrs []string

	for i := 0; i < len(lines); i++ {
		line := strings.TrimSpace(lines[i])
		if line == "" || strings.HasPrefix(line, "#") || strings.HasPrefix(line, "//") {
			continue
		}
		if !strings.HasPrefix(line, "@") {
			preflightErrs = append(preflightErrs, fmt.Sprintf("line %d: expected @directive (e.g. @tree, @find, @grep, @cat, @run, @build, @test), got %q", i+1, truncateShort(line, 60)))
			continue
		}
		directive, rest := splitDirective(line)

		// Support multi-line quoted arguments in @run/@exec (e.g. git commit -m "line1\nline2").
		if (directive == "@run" || directive == "@exec") && hasUnclosedQuote(line) {
			var joined strings.Builder
			joined.WriteString(line)
			for i+1 < len(lines) && hasUnclosedQuote(joined.String()) {
				i++
				joined.WriteByte('\n')
				joined.WriteString(lines[i])
			}
			if hasUnclosedQuote(joined.String()) {
				preflightErrs = append(preflightErrs, fmt.Sprintf("line %d (%s): unclosed quote in command", i+1, directive))
				continue
			}
			line = joined.String()
			directive, rest = splitDirective(line)
		}

		// Reject inline `; @directive` chaining on non-shell directives.
		if directive != "@run" && directive != "@exec" {
			if inlineDir := detectInlineSemicolonDirective(rest); inlineDir != "" {
				preflightErrs = append(preflightErrs, fmt.Sprintf("line %d: multiple @directives on one line are not supported (found \"; %s\"); put each @directive on its own line", i+1, inlineDir))
				continue
			}
		}

		switch directive {
		case "@write", "@edit", "@check":
			startLine := i + 1
			// Skip any following non-@ body lines and a matching closing @end so an unsupported
			// legacy block produces a single clear preflight error instead of cascading noise.
			j := i + 1
			for j < len(lines) {
				nextTrim := strings.TrimSpace(lines[j])
				if strings.HasPrefix(nextTrim, "@") {
					if d, _ := splitDirective(nextTrim); d == "@end" {
						j++
					}
					break
				}
				j++
			}
			skippedNote := ""
			if j > i+1 {
				skippedNote = fmt.Sprintf(" (skipped block lines %d-%d)", startLine, j)
				i = j - 1
			}
			if directive == "@check" {
				preflightErrs = append(preflightErrs, fmt.Sprintf("line %d: @check is not supported in batch (run `lsh check ...` directly)%s", startLine, skippedNote))
			} else {
				preflightErrs = append(preflightErrs, fmt.Sprintf("line %d: %s is not supported in batch (batch is single-line read/exec only; use host native write/edit or `lsh patch`)%s", startLine, directive, skippedNote))
			}

		case "@end":
			preflightErrs = append(preflightErrs, fmt.Sprintf("line %d: @end is not supported in batch (batch is single-line read/exec only; use host native write/edit or `lsh patch`)", i+1))

		case "@rm", "@delete", "@cp", "@copy", "@mv", "@move", "@mkdir":
			cmdName := strings.TrimPrefix(directive, "@")
			preflightErrs = append(preflightErrs, fmt.Sprintf("line %d: %s is not supported in batch (batch is read/exec only; run `lsh %s ...` directly)", i+1, directive, cmdName))

		case "@run", "@exec":
			step, err := parseRunDirective(rest)
			if err != nil {
				preflightErrs = append(preflightErrs, fmt.Sprintf("line %d (%s): %v", i+1, directive, err))
				continue
			}
			steps = append(steps, step)

		case "@build":
			steps = append(steps, BatchStep{Op: "build", Cmd: rest})

		case "@test":
			steps = append(steps, BatchStep{Op: "test", Cmd: rest})

		case "@ctx":
			steps = append(steps, BatchStep{Op: "ctx", Path: rest})

		case "@map":
			steps = append(steps, BatchStep{Op: "map", Path: rest})

		case "@tree":
			parts := splitShellWords(rest)
			depth := 4
			dirsOnly := false
			var pos []string
			for pi := 0; pi < len(parts); pi++ {
				switch parts[pi] {
				case "--depth", "-d":
					if pi+1 < len(parts) {
						if n, err := strconv.Atoi(parts[pi+1]); err == nil && n > 0 {
							depth = n
						}
						pi++
					}
				case "--dirs-only":
					dirsOnly = true
				default:
					pos = append(pos, parts[pi])
				}
			}
			treePath := ""
			if len(pos) > 0 {
				treePath = pos[0]
			}
			mode := ""
			if dirsOnly {
				mode = "dirs"
			}
			steps = append(steps, BatchStep{Op: "tree", Path: treePath, Depth: depth, Mode: mode})

		case "@ls":
			parts := splitShellWords(rest)
			depth := 0
			var pos []string
			for pi := 0; pi < len(parts); pi++ {
				switch parts[pi] {
				case "--depth", "-d":
					if pi+1 < len(parts) {
						if n, err := strconv.Atoi(parts[pi+1]); err == nil && n > 0 {
							depth = n
						}
						pi++
					}
					continue
				}
				if strings.HasPrefix(parts[pi], "--depth=") {
					if n, err := strconv.Atoi(strings.TrimPrefix(parts[pi], "--depth=")); err == nil && n > 0 {
						depth = n
						continue
					}
				}
				pos = append(pos, parts[pi])
			}
			lsPath := ""
			if len(pos) > 0 {
				lsPath = pos[0]
			}
			steps = append(steps, BatchStep{Op: "ls", Path: lsPath, Depth: depth})

		case "@stat":
			parts := splitShellWords(rest)
			if len(parts) == 0 {
				preflightErrs = append(preflightErrs, fmt.Sprintf("line %d: @stat requires at least one <path>", i+1))
				continue
			}
			steps = append(steps, BatchStep{Op: "stat", Paths: parts})

		case "@which":
			parts := splitShellWords(rest)
			if len(parts) == 0 {
				preflightErrs = append(preflightErrs, fmt.Sprintf("line %d: @which requires at least one <command>", i+1))
				continue
			}
			steps = append(steps, BatchStep{Op: "which", Names: parts})

		case "@sysinfo":
			steps = append(steps, BatchStep{Op: "sysinfo"})

		case "@history":
			steps = append(steps, BatchStep{Op: "history", Args: splitShellWords(rest)})

		case "@find":
			parts := splitShellWords(rest)
			findPath := ""
			findName := ""
			findFuzzy := ""
			findType := "file"
			findDepth := 0
			findHidden := false
			findExclude := ""
			findLimit := 0
			var pos []string
			afterDash := false
			for pi := 0; pi < len(parts); pi++ {
				if !afterDash && parts[pi] == "--" {
					afterDash = true
					continue
				}
				if !afterDash {
					tok := parts[pi]
					switch tok {
					case "--root", "--path":
						if pi+1 < len(parts) {
							findPath = parts[pi+1]
							pi++
						}
						continue
					case "--name":
						if pi+1 < len(parts) {
							findName = parts[pi+1]
							pi++
						}
						continue
					case "--fuzzy":
						if pi+1 < len(parts) {
							findFuzzy = parts[pi+1]
							pi++
						}
						continue
					case "--type", "-t":
						if pi+1 < len(parts) {
							findType = parts[pi+1]
							pi++
						}
						continue
					case "--max-depth", "-d":
						if pi+1 < len(parts) {
							if n, err := strconv.Atoi(parts[pi+1]); err == nil && n > 0 {
								findDepth = n
							}
							pi++
						}
						continue
					case "--hidden":
						findHidden = true
						continue
					case "--exclude":
						if pi+1 < len(parts) {
							findExclude = parts[pi+1]
							pi++
						}
						continue
					case "--limit", "-m":
						if pi+1 < len(parts) {
							if n, err := strconv.Atoi(parts[pi+1]); err == nil && n > 0 {
								findLimit = n
							}
							pi++
						}
						continue
					}
					switch {
					case strings.HasPrefix(tok, "--root="):
						findPath = strings.TrimPrefix(tok, "--root=")
						continue
					case strings.HasPrefix(tok, "--path="):
						findPath = strings.TrimPrefix(tok, "--path=")
						continue
					case strings.HasPrefix(tok, "--name="):
						findName = strings.TrimPrefix(tok, "--name=")
						continue
					case strings.HasPrefix(tok, "--fuzzy="):
						findFuzzy = strings.TrimPrefix(tok, "--fuzzy=")
						continue
					case strings.HasPrefix(tok, "--type="):
						findType = strings.TrimPrefix(tok, "--type=")
						continue
					case strings.HasPrefix(tok, "--max-depth="):
						if n, err := strconv.Atoi(strings.TrimPrefix(tok, "--max-depth=")); err == nil && n > 0 {
							findDepth = n
						}
						continue
					case strings.HasPrefix(tok, "--exclude="):
						findExclude = strings.TrimPrefix(tok, "--exclude=")
						continue
					case strings.HasPrefix(tok, "--limit="):
						if n, err := strconv.Atoi(strings.TrimPrefix(tok, "--limit=")); err == nil && n > 0 {
							findLimit = n
						}
						continue
					}
				}
				pos = append(pos, parts[pi])
			}
			pat := strings.TrimSpace(findName)
			root := findPath
			if len(pos) == 1 {
				if pat == "" && strings.TrimSpace(findFuzzy) == "" {
					pat = pos[0]
				} else if root == "" {
					root = pos[0]
				}
			} else if len(pos) >= 2 {
				if pat == "" {
					pat = pos[0]
				}
				if root == "" {
					root = pos[1]
				}
			}
			if root == "" {
				root = "."
			}
			steps = append(steps, BatchStep{
				Op:      "find",
				Pattern: pat,
				Fuzzy:   strings.TrimSpace(findFuzzy),
				Type:    findType,
				Depth:   findDepth,
				Hidden:  findHidden,
				Exclude: strings.TrimSpace(findExclude),
				Limit:   findLimit,
				Root:    root,
			})

		case "@cat", "@read":
			paths := splitShellWords(rest)
			if len(paths) == 0 {
				preflightErrs = append(preflightErrs, fmt.Sprintf("line %d: @cat requires at least one path", i+1))
				continue
			}
			steps = append(steps, BatchStep{Op: "cat", Paths: paths})

		case "@grep":
			parts := splitShellWords(rest)
			ctxLines := 0
			limit := 0
			globFilter := ""
			ignoreCase := false
			isRegex := true
			filesOnly := false
			patternFlag := ""
			var pos []string
			afterDash := false
			for pi := 0; pi < len(parts); pi++ {
				if !afterDash && parts[pi] == "--" {
					afterDash = true
					continue
				}
				if !afterDash {
					switch parts[pi] {
					case "-i":
						ignoreCase = true
						continue
					case "-E":
						isRegex = true
						continue
					case "-F":
						isRegex = false
						continue
					case "-l", "--files-with-matches":
						filesOnly = true
						continue
					case "-e", "--regexp":
						if pi+1 < len(parts) {
							patternFlag = parts[pi+1]
							pi++
						}
						continue
					case "-C", "--context":
						if pi+1 < len(parts) {
							if n, err := strconv.Atoi(parts[pi+1]); err == nil && n >= 0 {
								ctxLines = n
							}
							pi++
						}
						continue
					case "-n":
						// GNU grep -n means line numbers (already printed). Only treat `-n N` as --limit
						// when N is a positive integer AND there are still remaining args after it.
						if pi+2 < len(parts) && parts[pi+1] != "--" {
							if n, err := strconv.Atoi(parts[pi+1]); err == nil && n > 0 {
								limit = n
								pi++
							}
						}
						continue
					case "-m", "--limit":
						if pi+1 < len(parts) {
							if n, err := strconv.Atoi(parts[pi+1]); err == nil && n > 0 {
								limit = n
							}
							pi++
						}
						continue
					case "-g", "--glob":
						if pi+1 < len(parts) {
							globFilter = parts[pi+1]
							pi++
						}
						continue
					}
					if strings.HasPrefix(parts[pi], "-C") && len(parts[pi]) > 2 {
						if n, err := strconv.Atoi(parts[pi][2:]); err == nil && n >= 0 {
							ctxLines = n
							continue
						}
					}
					if strings.HasPrefix(parts[pi], "-n") && len(parts[pi]) > 2 {
						if n, err := strconv.Atoi(parts[pi][2:]); err == nil && n > 0 {
							limit = n
							continue
						}
					}
				}
				pos = append(pos, parts[pi])
			}
			pat := patternFlag
			root := "."
			if pat != "" {
				if len(pos) >= 1 {
					root = pos[0]
				}
			} else {
				if len(pos) < 1 {
					return nil, usageErr("batch line %d: @grep requires <pattern> [root]", i+1)
				}
				pat = pos[0]
				if len(pos) >= 2 {
					root = pos[1]
				}
			}
			steps = append(steps, BatchStep{Op: "grep", Pattern: pat, Root: root, Regex: isRegex, IgnoreCase: ignoreCase, FilesOnly: filesOnly, Context: ctxLines, Glob: globFilter, Limit: limit})

		default:
			suggs := suggestClosestDirective(directive)
			if len(suggs) > 0 {
				preflightErrs = append(preflightErrs, fmt.Sprintf("line %d: unknown directive %q (did you mean: %s?)", i+1, directive, strings.Join(suggs, ", ")))
			} else {
				preflightErrs = append(preflightErrs, fmt.Sprintf("line %d: unknown directive %q", i+1, directive))
			}
		}
	}
	if len(preflightErrs) > 0 {
		return nil, usageErr("batch preflight found %d error(s); no steps executed:\n- %s", len(preflightErrs), strings.Join(preflightErrs, "\n- "))
	}
	if len(steps) == 0 {
		return nil, usageErr("batch: script contains no steps")
	}
	return steps, nil
}

func hasUnclosedQuote(s string) bool {
	inQuote := byte(0)
	for i := 0; i < len(s); i++ {
		ch := s[i]
		if inQuote != 0 {
			if ch == '\\' && inQuote == '"' && i+1 < len(s) && (s[i+1] == '"' || s[i+1] == '\\') {
				i++
				continue
			}
			if ch == inQuote {
				inQuote = 0
			}
			continue
		}
		if ch == '"' || ch == '\'' {
			inQuote = ch
		}
	}
	return inQuote != 0
}

func splitDirective(line string) (string, string) {
	idx := strings.IndexAny(line, " \t")
	if idx < 0 {
		return strings.ToLower(line), ""
	}
	return strings.ToLower(line[:idx]), strings.TrimSpace(line[idx+1:])
}

// detectInlineSemicolonDirective checks for unquoted `; @word` in a single-line batch directive,
// catching common shell-chaining mistakes like `@which python; @stat foo`.
func detectInlineSemicolonDirective(rest string) string {
	inQuote := byte(0)
	for i := 0; i < len(rest); i++ {
		ch := rest[i]
		if inQuote != 0 {
			if ch == '\\' && inQuote == '"' && i+1 < len(rest) {
				i++
				continue
			}
			if ch == inQuote {
				inQuote = 0
			}
			continue
		}
		if ch == '"' || ch == '\'' {
			inQuote = ch
			continue
		}
		if ch == ';' {
			j := i + 1
			for j < len(rest) && (rest[j] == ' ' || rest[j] == '\t') {
				j++
			}
			if j < len(rest) && rest[j] == '@' {
				k := j + 1
				for k < len(rest) && ((rest[k] >= 'a' && rest[k] <= 'z') || (rest[k] >= 'A' && rest[k] <= 'Z') || rest[k] == '_' || rest[k] == '-') {
					k++
				}
				if k > j+1 {
					return rest[j:k]
				}
			}
		}
	}
	return ""
}

// parseRunDirective parses optional leading output/view flags on `@run` / `@exec`
// (--full, --no-truncate, --raw, --max-chars N, --tail N, --head N, --grep PAT,
// --fuzzy Q, --view SPEC, -E, -i, -C N, --view-limit N, --) while preserving
// the remaining shell command substring verbatim.
func parseRunDirective(rest string) (BatchStep, error) {
	rest = strings.TrimSpace(rest)
	if rest == "" {
		return BatchStep{}, fmt.Errorf("requires a command")
	}
	step := BatchStep{Op: "run"}
	view := ViewOptions{Context: -1}
	setView := func(v ViewOptions) error {
		if view.Mode != "" {
			return fmt.Errorf("only one of --view/--tail/--head/--grep/--fuzzy may be specified")
		}
		v.Regex = v.Regex || view.Regex
		v.Fixed = v.Fixed || view.Fixed
		v.IgnoreCase = v.IgnoreCase || view.IgnoreCase
		if v.Context < 0 {
			v.Context = view.Context
		}
		if v.Limit == 0 {
			v.Limit = view.Limit
		}
		view = v
		return nil
	}

	pos := 0
	for {
		tok, nextPos, ok := nextShellTokenWithOffset(rest, pos)
		if !ok {
			break
		}
		if tok == "--" {
			pos = nextPos
			break
		}
		if len(tok) <= 1 || tok[0] != '-' {
			break
		}
		name, inlineVal, hasInline := tok, "", false
		if eq := strings.IndexByte(tok, '='); eq >= 0 {
			name, inlineVal, hasInline = tok[:eq], tok[eq+1:], true
		}
		needVal := func() (string, error) {
			if hasInline {
				return inlineVal, nil
			}
			v, np, ok := nextShellTokenWithOffset(rest, nextPos)
			if !ok {
				return "", fmt.Errorf("option %s requires a value", name)
			}
			nextPos = np
			return v, nil
		}
		switch name {
		case "--full", "--no-truncate":
			step.Full = true
		case "--raw":
			step.Raw = true
		case "--max-chars":
			v, err := needVal()
			if err != nil {
				return BatchStep{}, err
			}
			n, err := strconv.Atoi(v)
			if err != nil || n <= 0 {
				return BatchStep{}, fmt.Errorf("--max-chars requires a positive integer")
			}
			step.MaxChars = n
		case "--view":
			v, err := needVal()
			if err != nil {
				return BatchStep{}, err
			}
			parsed, err := parseViewSpec(v)
			if err != nil {
				return BatchStep{}, err
			}
			if err := setView(parsed); err != nil {
				return BatchStep{}, err
			}
		case "--tail", "--head":
			v, err := needVal()
			if err != nil {
				return BatchStep{}, err
			}
			n, err := strconv.Atoi(v)
			if err != nil || n <= 0 {
				return BatchStep{}, fmt.Errorf("%s requires a positive line count", name)
			}
			if err := setView(ViewOptions{Mode: strings.TrimPrefix(name, "--"), Lines: n, Context: -1}); err != nil {
				return BatchStep{}, err
			}
		case "--grep":
			v, err := needVal()
			if err != nil {
				return BatchStep{}, err
			}
			if v == "" {
				return BatchStep{}, fmt.Errorf("--grep requires a non-empty pattern")
			}
			if err := setView(ViewOptions{Mode: "grep", Pattern: v, Context: -1}); err != nil {
				return BatchStep{}, err
			}
		case "--fuzzy":
			v, err := needVal()
			if err != nil {
				return BatchStep{}, err
			}
			if strings.TrimSpace(v) == "" {
				return BatchStep{}, fmt.Errorf("--fuzzy requires non-empty search text")
			}
			if err := setView(ViewOptions{Mode: "fuzzy", Fuzzy: v, Context: -1}); err != nil {
				return BatchStep{}, err
			}
		case "-E", "--grep-regex":
			view.Regex = true
			view.Fixed = false
		case "-F", "--fixed-strings":
			view.Fixed = true
			view.Regex = false
		case "-i", "--ignore-case":
			view.IgnoreCase = true
		case "-C", "--context":
			v, err := needVal()
			if err != nil {
				return BatchStep{}, err
			}
			n, err := strconv.Atoi(v)
			if err != nil || n < 0 || n > 5 {
				return BatchStep{}, fmt.Errorf("--context must be between 0 and 5")
			}
			view.Context = n
		case "--view-limit":
			v, err := needVal()
			if err != nil {
				return BatchStep{}, err
			}
			n, err := strconv.Atoi(v)
			if err != nil || n <= 0 {
				return BatchStep{}, fmt.Errorf("--view-limit must be a positive integer")
			}
			view.Limit = n
		default:
			// Unknown leading flag: stop option parsing and treat it as part of the shell command.
			goto doneFlags
		}
		pos = nextPos
	}
doneFlags:
	cmdStr := strings.TrimSpace(rest[pos:])
	if cmdStr == "" {
		return BatchStep{}, fmt.Errorf("requires a command after options")
	}
	if view.Mode == "" && (view.Regex || view.IgnoreCase || view.Context >= 0 || view.Limit > 0) {
		return BatchStep{}, fmt.Errorf("-E/-i/-C/--view-limit require --grep/--fuzzy/--view")
	}
	if view.Mode == "grep" && view.Context < 0 {
		view.Context = 2
	} else if view.Mode == "fuzzy" && view.Context < 0 {
		view.Context = 1
	}
	step.Cmd = cmdStr
	if view.active() {
		vCopy := view
		step.ViewOpts = &vCopy
	}
	return step, nil
}

func nextShellTokenWithOffset(s string, start int) (string, int, bool) {
	i := start
	for i < len(s) && (s[i] == ' ' || s[i] == '\t') {
		i++
	}
	if i >= len(s) {
		return "", i, false
	}
	var cur strings.Builder
	inQuote := byte(0)
	for i < len(s) {
		ch := s[i]
		if inQuote != 0 {
			if ch == '\\' && inQuote == '"' && i+1 < len(s) && (s[i+1] == '"' || s[i+1] == '\\') {
				i++
				cur.WriteByte(s[i])
				i++
				continue
			}
			if ch == inQuote {
				inQuote = 0
				i++
				continue
			}
			cur.WriteByte(ch)
			i++
			continue
		}
		if ch == '"' || ch == '\'' {
			inQuote = ch
			i++
			continue
		}
		if ch == ' ' || ch == '\t' {
			break
		}
		cur.WriteByte(ch)
		i++
	}
	return cur.String(), i, true
}

func splitShellWords(s string) []string {
	var words []string
	var cur strings.Builder
	inQuote := byte(0)
	hasToken := false
	for i := 0; i < len(s); i++ {
		ch := s[i]
		if inQuote != 0 {
			if ch == '\\' && inQuote == '"' && i+1 < len(s) && (s[i+1] == '"' || s[i+1] == '\\') {
				i++
				cur.WriteByte(s[i])
				continue
			}
			if ch == inQuote {
				inQuote = 0
				continue
			}
			cur.WriteByte(ch)
			continue
		}
		if ch == '"' || ch == '\'' {
			inQuote = ch
			hasToken = true
			continue
		}
		if ch == ' ' || ch == '\t' {
			if hasToken {
				words = append(words, cur.String())
				cur.Reset()
				hasToken = false
			}
			continue
		}
		cur.WriteByte(ch)
		hasToken = true
	}
	if hasToken {
		words = append(words, cur.String())
	}
	return words
}

func unquoteCompact(s string) string {
	s = strings.TrimSpace(s)
	if len(s) >= 2 && ((s[0] == '"' && s[len(s)-1] == '"') || (s[0] == '\'' && s[len(s)-1] == '\'')) {
		return s[1 : len(s)-1]
	}
	return s
}

func unescapeCompactText(s string) string {
	var sb strings.Builder
	sb.Grow(len(s))
	for i := 0; i < len(s); i++ {
		if s[i] == '\\' && i+1 < len(s) {
			switch s[i+1] {
			case 'n':
				sb.WriteByte('\n')
				i++
				continue
			case 'r':
				sb.WriteByte('\r')
				i++
				continue
			case 't':
				sb.WriteByte('\t')
				i++
				continue
			case '\\':
				sb.WriteByte('\\')
				i++
				continue
			case '"':
				sb.WriteByte('"')
				i++
				continue
			case '\'':
				sb.WriteByte('\'')
				i++
				continue
			}
		}
		sb.WriteByte(s[i])
	}
	return sb.String()
}
