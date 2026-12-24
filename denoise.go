package main

import (
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"unicode/utf8"
)

// FilterRule defines a declarative Layer-2 denoising rule (loaded from .lsh.toml, ~/.lsh/filters/*.toml, or built-ins).
type FilterRule struct {
	Name      string
	Match     string
	Script    string
	TimeoutMs int
	Drop      []string
	Summary   []string
	Error     []string
	MaxLines  int
	SourceDir string

	reMatch   *regexp.Regexp
	reDrop    []*regexp.Regexp
	reSummary []*regexp.Regexp
	reError   []*regexp.Regexp
}

type DenoiseResult struct {
	Text          string
	Summary       string
	RawLines      int
	EmittedLines  int
	Truncated     bool
	RuleName      string
	FilterWarning string
}

var (
	reANSI         = regexp.MustCompile(`\x1b\[[0-9;?]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b[@-Z\\-_]`)
	reDiagColon    = regexp.MustCompile(`^(.+?):(\d+):(?:(\d+):)?\s*(error|warning|note|fatal error):\s*(.+)$`)
	reDiagParen    = regexp.MustCompile(`^(.+?)\((\d+)(?:,(\d+))?\):\s*(error|warning)\s+([A-Z0-9]+):\s*(.+)$`)
	reWarnCode     = regexp.MustCompile(`(?i)(?:\bwarning\s+([A-Z]{1,5}\d{3,6}|-W[A-Za-z0-9_-]+)\b|warning\[([A-Za-z0-9_-]+)\]|\b(CS\d{4}|MSB\d{4}|NU\d{4}|TS\d{4,5})\b\s*:)`)
	reGenericErr   = regexp.MustCompile(`(?i)(\berror\b|\bfail(ed|ure)?\b|\bexception\b|\btraceback\b|\bpanic\b|\bfatal\b|^\s*---\s*FAIL\b)`)
	reGenericStats = regexp.MustCompile(`(?i)(passed!|failed!|total tests:|tests run:|test result:|tests?\s+passed|tests?\s+failed|build succeeded|build failed|\bok\s+\S+\s+\d|\b\d+\s+passed|\b\d+\s+failed|finished\s+` + "`?" + `[a-z]+` + "`?" + `\s+target|built\s+target|successfully\s+built)`)
)

func compileFilterRule(r FilterRule) FilterRule {
	if r.Match != "" {
		r.reMatch, _ = regexp.Compile(r.Match)
	}
	for _, p := range r.Drop {
		if re, err := regexp.Compile(p); err == nil {
			r.reDrop = append(r.reDrop, re)
		}
	}
	for _, p := range r.Summary {
		if re, err := regexp.Compile(p); err == nil {
			r.reSummary = append(r.reSummary, re)
		}
	}
	for _, p := range r.Error {
		if re, err := regexp.Compile(p); err == nil {
			r.reError = append(r.reError, re)
		}
	}
	return r
}

func loadFilterRuleTiers(cwd string) (projectRules, userRules []FilterRule) {
	if projFile := findProjectLshToml(cwd); projFile != "" {
		if b, err := os.ReadFile(projFile); err == nil {
			if rules, perr := parseFilterTOML(string(b)); perr == nil {
				projDir := filepath.Dir(projFile)
				for _, r := range rules {
					r.SourceDir = projDir
					projectRules = append(projectRules, compileFilterRule(r))
				}
			}
		}
	}

	if home, err := os.UserHomeDir(); err == nil && home != "" {
		glob := filepath.Join(home, ".lsh", "filters", "*.toml")
		if files, gerr := filepath.Glob(glob); gerr == nil {
			sort.Strings(files)
			for _, f := range files {
				if b, rerr := os.ReadFile(f); rerr == nil {
					if rules, perr := parseFilterTOML(string(b)); perr == nil {
						fDir := filepath.Dir(f)
						for _, r := range rules {
							r.SourceDir = fDir
							userRules = append(userRules, compileFilterRule(r))
						}
					}
				}
			}
		}
	}

	return projectRules, userRules
}

// loadFilterRules loads rules in priority order: project .lsh.toml -> ~/.lsh/filters/*.toml.
func loadFilterRules(cwd string) []FilterRule {
	proj, user := loadFilterRuleTiers(cwd)
	var ordered []FilterRule
	seen := map[string]bool{}
	addRules := func(rules []FilterRule) {
		for _, r := range rules {
			key := strings.ToLower(strings.TrimSpace(r.Name))
			if key != "" && seen[key] {
				continue
			}
			if key != "" {
				seen[key] = true
			}
			ordered = append(ordered, r)
		}
	}
	addRules(proj)
	addRules(user)
	return ordered
}

func findProjectLshToml(cwd string) string {
	dir := cwd
	if dir == "" {
		dir, _ = os.Getwd()
	}
	abs, err := filepath.Abs(dir)
	if err != nil {
		return ""
	}
	home, _ := os.UserHomeDir()
	for {
		if home != "" && strings.EqualFold(abs, filepath.Clean(home)) {
			break
		}
		cand := filepath.Join(abs, ".lsh.toml")
		if fi, err := os.Stat(cand); err == nil && !fi.IsDir() {
			return cand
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
	return ""
}

// parseFilterTOML parses a lightweight subset of TOML for [[filter]] / [filter] sections.
func parseFilterTOML(raw string) ([]FilterRule, error) {
	norm := strings.ReplaceAll(strings.ReplaceAll(raw, "\r\n", "\n"), "\r", "\n")
	lines := strings.Split(norm, "\n")
	var rules []FilterRule
	var cur *FilterRule

	flush := func() {
		if cur != nil && (cur.Match != "" || cur.Name != "") {
			rules = append(rules, *cur)
		}
		cur = nil
	}

	for i := 0; i < len(lines); i++ {
		line := stripTOMLComment(lines[i])
		trimmed := strings.TrimSpace(line)
		if trimmed == "" {
			continue
		}
		if trimmed == "[[filter]]" || trimmed == "[filter]" {
			flush()
			cur = &FilterRule{}
			continue
		}
		if strings.HasPrefix(trimmed, "[") {
			flush()
			continue
		}
		if cur == nil {
			cur = &FilterRule{}
		}
		eq := strings.IndexByte(trimmed, '=')
		if eq <= 0 {
			continue
		}
		key := strings.TrimSpace(trimmed[:eq])
		val := strings.TrimSpace(trimmed[eq+1:])
		if strings.HasPrefix(val, "[") && !hasClosingBracket(val) {
			var sb strings.Builder
			sb.WriteString(val)
			for i+1 < len(lines) {
				i++
				next := strings.TrimSpace(stripTOMLComment(lines[i]))
				sb.WriteByte(' ')
				sb.WriteString(next)
				if hasClosingBracket(sb.String()) {
					break
				}
			}
			val = sb.String()
		}
		switch key {
		case "name":
			cur.Name = parseTOMLString(val)
		case "match":
			cur.Match = parseTOMLString(val)
		case "script":
			cur.Script = parseTOMLString(val)
		case "timeout_ms":
			if n, err := strconv.Atoi(strings.TrimSpace(val)); err == nil && n > 0 {
				cur.TimeoutMs = n
			}
		case "drop":
			cur.Drop = parseTOMLStringArray(val)
		case "summary":
			cur.Summary = parseTOMLStringArray(val)
		case "error":
			cur.Error = parseTOMLStringArray(val)
		case "max_lines":
			if n, err := strconv.Atoi(strings.TrimSpace(val)); err == nil && n > 0 {
				cur.MaxLines = n
			}
		}
	}
	flush()
	return rules, nil
}

func stripTOMLComment(s string) string {
	inQuote := byte(0)
	for i := 0; i < len(s); i++ {
		ch := s[i]
		if inQuote != 0 {
			if ch == '\\' && inQuote == '"' && i+1 < len(s) {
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
		if ch == '#' {
			return s[:i]
		}
	}
	return s
}

func hasClosingBracket(s string) bool {
	inQuote := byte(0)
	for i := 0; i < len(s); i++ {
		ch := s[i]
		if inQuote != 0 {
			if ch == '\\' && inQuote == '"' && i+1 < len(s) {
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
		if ch == ']' {
			return true
		}
	}
	return false
}

func parseTOMLString(val string) string {
	v := strings.TrimSpace(val)
	if len(v) >= 2 && v[0] == '\'' && v[len(v)-1] == '\'' {
		return v[1 : len(v)-1]
	}
	if len(v) >= 2 && v[0] == '"' && v[len(v)-1] == '"' {
		if unq, err := strconv.Unquote(v); err == nil {
			return unq
		}
		return v[1 : len(v)-1]
	}
	return v
}

func parseTOMLStringArray(val string) []string {
	v := strings.TrimSpace(val)
	if strings.HasPrefix(v, "[") && strings.HasSuffix(v, "]") {
		v = v[1 : len(v)-1]
	}
	var out []string
	var cur strings.Builder
	inQuote := byte(0)
	for i := 0; i < len(v); i++ {
		ch := v[i]
		if inQuote != 0 {
			if ch == '\\' && inQuote == '"' && i+1 < len(v) {
				cur.WriteByte(ch)
				i++
				cur.WriteByte(v[i])
				continue
			}
			cur.WriteByte(ch)
			if ch == inQuote {
				inQuote = 0
				out = append(out, parseTOMLString(cur.String()))
				cur.Reset()
			}
			continue
		}
		if ch == '"' || ch == '\'' {
			inQuote = ch
			cur.WriteByte(ch)
		}
	}
	return out
}

func matchFilterRule(commandText string, rules []FilterRule) *FilterRule {
	for i := range rules {
		if rules[i].reMatch != nil && rules[i].reMatch.MatchString(commandText) {
			return &rules[i]
		}
	}
	return nil
}

// --------------------------------------------------------------------------- Layer 1: Generic Cleanup

func stripANSI(s string) string {
	return reANSI.ReplaceAllString(s, "")
}

func cleanCarriageReturns(s string) string {
	s = strings.ReplaceAll(s, "\r\n", "\n")
	if !strings.ContainsRune(s, '\r') {
		return s
	}
	rawLines := strings.Split(s, "\n")
	for i, line := range rawLines {
		if !strings.ContainsRune(line, '\r') {
			continue
		}
		parts := strings.Split(line, "\r")
		kept := ""
		for j := len(parts) - 1; j >= 0; j-- {
			if strings.TrimSpace(parts[j]) != "" {
				kept = parts[j]
				break
			}
		}
		rawLines[i] = kept
	}
	return strings.Join(rawLines, "\n")
}

func relativizeWorkspacePaths(s, cwd string) string {
	if cwd == "" {
		return s
	}
	abs, err := filepath.Abs(cwd)
	if err != nil || len(abs) < 4 {
		return s
	}
	slashPrefix := strings.TrimRight(filepath.ToSlash(abs), "/") + "/"
	backPrefix := strings.TrimRight(filepath.FromSlash(abs), `\/`) + string(filepath.Separator)

	if runtime.GOOS == "windows" {
		reSlash := regexp.MustCompile(`(?i)` + regexp.QuoteMeta(slashPrefix))
		s = reSlash.ReplaceAllString(s, "")
		if backPrefix != slashPrefix {
			reBack := regexp.MustCompile(`(?i)` + regexp.QuoteMeta(backPrefix))
			s = reBack.ReplaceAllString(s, "")
		}
		return s
	}
	s = strings.ReplaceAll(s, slashPrefix, "")
	if backPrefix != slashPrefix {
		s = strings.ReplaceAll(s, backPrefix, "")
	}
	return s
}

func collapseBlankAndRepeatedLines(lines []string) []string {
	var out []string
	prev := ""
	repeatCount := 0
	blankRun := 0

	flushRepeat := func() {
		if repeatCount > 1 && len(out) > 0 {
			out[len(out)-1] = fmt.Sprintf("%s (×%d)", out[len(out)-1], repeatCount)
		}
		repeatCount = 0
	}

	for _, l := range lines {
		trimmed := strings.TrimRight(l, " \t")
		if trimmed == "" {
			flushRepeat()
			prev = ""
			blankRun++
			if blankRun <= 1 && len(out) > 0 {
				out = append(out, "")
			}
			continue
		}
		blankRun = 0
		if trimmed == prev {
			repeatCount++
			continue
		}
		flushRepeat()
		prev = trimmed
		repeatCount = 1
		out = append(out, trimmed)
	}
	flushRepeat()
	for len(out) > 0 && out[len(out)-1] == "" {
		out = out[:len(out)-1]
	}
	return out
}

func aggregateWarnings(lines []string) []string {
	type warnInfo struct {
		count    int
		firstLoc string
		firstIdx int
	}
	seen := map[string]*warnInfo{}
	lineCode := make([]string, len(lines))

	for i, l := range lines {
		m := reWarnCode.FindStringSubmatch(l)
		if m == nil {
			continue
		}
		code := firstNonEmpty(m[1], m[2], m[3])
		if code == "" {
			continue
		}
		lineCode[i] = code
		if info, ok := seen[code]; ok {
			info.count++
		} else {
			loc := extractDiagnosticLoc(l)
			if loc == "" {
				loc = truncateShort(strings.TrimSpace(l), 70)
			}
			seen[code] = &warnInfo{count: 1, firstLoc: loc, firstIdx: i}
		}
	}

	var out []string
	for i, l := range lines {
		code := lineCode[i]
		if code != "" {
			info := seen[code]
			if info.count >= 2 {
				if i == info.firstIdx {
					out = append(out, fmt.Sprintf("warning %s × %d (first: %s)", code, info.count, info.firstLoc))
				}
				continue
			}
		}
		out = append(out, l)
	}
	return out
}

func extractDiagnosticLoc(line string) string {
	if m := reDiagColon.FindStringSubmatch(line); m != nil {
		return fmt.Sprintf("%s:%s", strings.TrimSpace(m[1]), m[2])
	}
	if m := reDiagParen.FindStringSubmatch(line); m != nil {
		return fmt.Sprintf("%s:%s", strings.TrimSpace(m[1]), m[2])
	}
	return ""
}

func matchesAnyRegex(line string, res []*regexp.Regexp) bool {
	for _, re := range res {
		if re.MatchString(line) {
			return true
		}
	}
	return false
}

func formatDenoiseTruncHint(rawLines int, historyID string) string {
	if historyID == "" {
		return ""
	}
	return fmt.Sprintf(`[truncated %dL -> lsh history grep -C 2 "error" %s | lsh history tail -n 80 %s]`, rawLines, historyID, historyID)
}

// denoiseCommandOutput runs the 3-layer denoising pipeline over combined command output.
func denoiseCommandOutput(commandText, rawOutput, cwd string, exitCode int, durationMs int64, historyID string) DenoiseResult {
	return denoiseCommandOutputWithStreams(commandText, rawOutput, "", cwd, exitCode, durationMs, historyID, clientInlineChars)
}

// denoiseCommandOutputWithStreams implements First-Match-Wins filtering:
//  1. Project .lsh.toml (script or declarative) -> Project .lsh/filters/*.js
//  2. User ~/.lsh/filters/*.toml (script or declarative) -> User ~/.lsh/filters/*.js
//  3. Built-in rules & generic 3-layer denoiser (fallback when no custom filter matches or JS returns null/errors).
func denoiseCommandOutputWithStreams(commandText, rawStdout, rawStderr, cwd string, exitCode int, durationMs int64, historyID string, maxInlineChars int) DenoiseResult {
	if maxInlineChars <= 0 {
		maxInlineChars = clientInlineChars
	}
	rawCombined := combineClientOutput(rawStdout, rawStderr)
	projRules, userRules := loadFilterRuleTiers(cwd)

	var jsWarning string
	tryJSFile := func(scriptPath string, timeoutMs int, requireMatchFn bool, ruleName string) (DenoiseResult, bool) {
		jsCtx := buildJSFilterContext(commandText, rawStdout, rawStderr, cwd, exitCode)
		out := runJSFilterFile(scriptPath, jsCtx, timeoutMs, requireMatchFn)
		if out.Err != nil {
			jsWarning = fmt.Sprintf("filter %s fallback: %v", filepath.Base(scriptPath), out.Err)
			return DenoiseResult{}, false
		}
		if !out.Matched {
			return DenoiseResult{}, false
		}
		rawLines := countNonEmptyLines(jsCtx.Stdout) + countNonEmptyLines(jsCtx.Stderr)
		text := out.Text
		truncated := false
		if utf8.RuneCountInString(text) > maxInlineChars {
			text, _ = truncateHeadTail(text, maxInlineChars)
			truncated = true
			if historyID != "" {
				text = strings.TrimRight(text, "\n") + "\n" + formatDenoiseTruncHint(rawLines, historyID)
			}
		}
		emittedLines := countNonEmptyLines(text)
		durLabel := formatDurationMs(durationMs)
		statusWord := "OK"
		if exitCode != 0 {
			statusWord = fmt.Sprintf("FAILED (exit=%d)", exitCode)
		}
		name := firstNonEmpty(ruleName, "js:"+filepath.Base(scriptPath))
		summary := fmt.Sprintf("%s [%s, %s, %dL -> %dL]", statusWord, name, durLabel, rawLines, emittedLines)
		if out.Summary != "" {
			summary = fmt.Sprintf("%s [%s, %s]: %s", statusWord, name, durLabel, out.Summary)
		}
		return DenoiseResult{
			Text:         text,
			Summary:      summary,
			RawLines:     rawLines,
			EmittedLines: emittedLines,
			Truncated:    truncated,
			RuleName:     name,
		}, true
	}

	var matchedDeclarative *FilterRule
	checkTomlTier := func(rules []FilterRule) (DenoiseResult, bool) {
		for i := range rules {
			r := &rules[i]
			if r.reMatch != nil && !r.reMatch.MatchString(commandText) {
				continue
			}
			if r.reMatch == nil && r.Script == "" {
				continue
			}
			if r.Script != "" {
				sp := resolveRuleScriptPath(*r)
				if res, ok := tryJSFile(sp, r.TimeoutMs, r.reMatch == nil, r.Name); ok {
					return res, true
				}
				// JS returned null or errored -> allow fallback
				continue
			}
			matchedDeclarative = r
			return DenoiseResult{}, false
		}
		return DenoiseResult{}, false
	}

	// Tier 1: Project .lsh.toml -> Project .lsh/filters/*.js
	if res, ok := checkTomlTier(projRules); ok {
		return res
	}
	if matchedDeclarative == nil {
		for _, jsPath := range discoverProjectJSScripts(cwd) {
			if res, ok := tryJSFile(jsPath, defaultJSFilterTimeoutMs, true, ""); ok {
				return res
			}
		}
	}

	// Tier 2: User ~/.lsh/filters/*.toml -> User ~/.lsh/filters/*.js
	if matchedDeclarative == nil {
		if res, ok := checkTomlTier(userRules); ok {
			return res
		}
	}
	if matchedDeclarative == nil {
		for _, jsPath := range discoverUserJSScripts() {
			if res, ok := tryJSFile(jsPath, defaultJSFilterTimeoutMs, true, ""); ok {
				return res
			}
		}
	}

	// Tier 3: Universal generic denoiser (no language-specific rules built-in)
	rule := matchedDeclarative

	cleaned := stripANSI(cleanCarriageReturns(rawCombined))
	cleaned = relativizeWorkspacePaths(cleaned, cwd)

	var rawLinesList []string
	if cleaned != "" {
		rawLinesList = strings.Split(strings.TrimSuffix(cleaned, "\n"), "\n")
	}
	rawLines := len(rawLinesList)

	ruleName := ""
	maxLines := 50
	if rule != nil {
		ruleName = rule.Name
		if rule.MaxLines > 0 {
			maxLines = rule.MaxLines
		}
	}

	// Apply Layer-2 drop rules, then Layer-1 blank/repeat collapsing and warning aggregation.
	filtered := make([]string, 0, len(rawLinesList))
	for _, l := range rawLinesList {
		if rule != nil && matchesAnyRegex(l, rule.reDrop) {
			continue
		}
		filtered = append(filtered, l)
	}
	filtered = collapseBlankAndRepeatedLines(filtered)
	filtered = aggregateWarnings(filtered)

	var kept []string
	if exitCode == 0 {
		// Exit 0: keep rule summary lines + generic stats + trailing context if short/needed.
		var summaries []string
		for _, l := range filtered {
			if (rule != nil && matchesAnyRegex(l, rule.reSummary)) || reGenericStats.MatchString(l) || strings.HasPrefix(l, "warning ") {
				summaries = append(summaries, l)
			}
		}
		if len(summaries) > 0 {
			kept = summaries
			// Append up to 2 trailing lines if not already included.
			tailStart := len(filtered) - 2
			if tailStart < 0 {
				tailStart = 0
			}
			for _, tl := range filtered[tailStart:] {
				if tl != "" && !containsString(kept, tl) {
					kept = append(kept, tl)
				}
			}
		} else {
			// No explicit summary matched: keep up to 8 trailing lines (or all if <= 12 lines).
			if len(filtered) <= 12 {
				kept = filtered
			} else {
				kept = filtered[len(filtered)-8:]
			}
		}
		if len(kept) > maxLines {
			kept = kept[len(kept)-maxLines:]
		}
	} else {
		// Exit != 0: Error-focus mode using Layer 2 error rules + Layer 3 diagnostics + generic error anchors.
		anchors := make([]bool, len(filtered))
		anyAnchor := false
		for i, l := range filtered {
			if (rule != nil && matchesAnyRegex(l, rule.reError)) ||
				reDiagColon.MatchString(l) ||
				reDiagParen.MatchString(l) ||
				reGenericErr.MatchString(l) {
				anchors[i] = true
				anyAnchor = true
			}
		}
		if anyAnchor {
			include := make([]bool, len(filtered))
			for i, isAnchor := range anchors {
				if !isAnchor {
					continue
				}
				lo := i - 2
				if lo < 0 {
					lo = 0
				}
				hi := i + 3
				if hi >= len(filtered) {
					hi = len(filtered) - 1
				}
				for j := lo; j <= hi; j++ {
					include[j] = true
				}
			}
			omitted := 0
			for i, l := range filtered {
				if include[i] {
					if omitted > 0 && len(kept) > 0 {
						kept = append(kept, fmt.Sprintf("... [%d lines omitted] ...", omitted))
					}
					omitted = 0
					kept = append(kept, l)
				} else {
					omitted++
				}
				if len(kept) >= maxLines {
					break
				}
			}
		} else {
			// Fallback to last 20 lines if no anchor matched.
			start := 0
			if len(filtered) > 20 {
				start = len(filtered) - 20
			}
			kept = filtered[start:]
		}
	}

	emittedLines := len(kept)
	truncated := emittedLines < rawLines || utf8.RuneCountInString(rawCombined) > maxInlineChars

	statusWord := "OK"
	if exitCode != 0 {
		statusWord = fmt.Sprintf("FAILED (exit=%d)", exitCode)
	}
	durLabel := formatDurationMs(durationMs)
	summary := fmt.Sprintf("%s (%s, %dL -> %dL)", statusWord, durLabel, rawLines, emittedLines)
	if ruleName != "" {
		summary = fmt.Sprintf("%s [%s, %s, %dL -> %dL]", statusWord, ruleName, durLabel, rawLines, emittedLines)
	}

	var out strings.Builder
	if jsWarning != "" {
		out.WriteString("[warn: ")
		out.WriteString(jsWarning)
		out.WriteString("]\n")
	}
	for _, l := range kept {
		out.WriteString(l)
		out.WriteByte('\n')
	}
	if truncated && historyID != "" {
		out.WriteString(formatDenoiseTruncHint(rawLines, historyID))
		out.WriteByte('\n')
	}
	if rule == nil && (truncated || emittedLines < rawLines) {
		out.WriteString(formatGenericFilterHint(commandText, historyID))
		out.WriteByte('\n')
	}

	return DenoiseResult{
		Text:          strings.TrimRight(out.String(), "\n"),
		Summary:       summary,
		RawLines:      rawLines,
		EmittedLines:  emittedLines,
		Truncated:     truncated,
		RuleName:      ruleName,
		FilterWarning: jsWarning,
	}
}

func formatGenericFilterHint(commandText, historyID string) string {
	sugName := strings.ReplaceAll(normalizeStatsCommandName(commandText), " ", "-")
	if sugName == "" {
		sugName = "custom"
	}
	if historyID != "" {
		return fmt.Sprintf("[generic filter: no custom rule matched -> lsh history full %s (or --full) for raw output; write .lsh/filters/%s.js for tailored filtering]", historyID, sugName)
	}
	return fmt.Sprintf("[generic filter: no custom rule matched -> pass --full for raw output; write .lsh/filters/%s.js for tailored filtering]", sugName)
}

func formatDurationMs(durationMs int64) string {
	if durationMs >= 1000 {
		return fmt.Sprintf("%.1fs", float64(durationMs)/1000.0)
	}
	return fmt.Sprintf("%dms", durationMs)
}

func detectMisplacedViewFlagHint(commandText string, exitCode int) string {
	if exitCode == 0 {
		return ""
	}
	words := splitShellWords(commandText)
	for i := 1; i < len(words); i++ {
		w := words[i]
		if eq := strings.IndexByte(w, '='); eq >= 0 {
			w = w[:eq]
		}
		switch w {
		case "--tail", "--head", "--full", "--no-truncate", "--max-chars":
			return "hint: lsh view flags must come before the wrapped command"
		}
	}
	return ""
}

func containsString(slice []string, target string) bool {
	for _, s := range slice {
		if s == target {
			return true
		}
	}
	return false
}
