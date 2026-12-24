package main

import (
	"fmt"
	"regexp"
	"sort"
	"strconv"
	"strings"
	"unicode"
)

// ViewOptions lets the Agent request compressed output in the FIRST CLI invocation
// (tail / head / grep / fuzzy) so no second round-trip with repeated context is needed.
type ViewOptions struct {
	Mode       string // "", "tail", "head", "grep", "fuzzy"
	Lines      int
	Pattern    string
	Fuzzy      string
	Regex      bool
	Fixed      bool
	IgnoreCase bool
	Context    int // -1 = mode default
	Limit      int // 0 = mode default
}

func (v *ViewOptions) active() bool { return v.Mode != "" }

func parseViewSpec(spec string) (ViewOptions, error) {
	spec = strings.TrimSpace(spec)
	idx := strings.IndexAny(spec, ":=")
	if idx < 0 {
		return ViewOptions{}, usageErr("--view expects tail:N | head:N | grep:PATTERN | fuzzy:TEXT")
	}
	mode := strings.ToLower(strings.TrimSpace(spec[:idx]))
	rest := strings.TrimSpace(spec[idx+1:])
	v := ViewOptions{Mode: mode, Context: -1}
	switch mode {
	case "tail", "head":
		n, err := strconv.Atoi(rest)
		if err != nil || n <= 0 {
			return ViewOptions{}, usageErr("--view %s expects a positive line count", mode)
		}
		v.Lines = n
	case "grep":
		if rest == "" {
			return ViewOptions{}, usageErr("--view grep expects a non-empty pattern")
		}
		v.Pattern = rest
	case "fuzzy":
		if rest == "" {
			return ViewOptions{}, usageErr("--view fuzzy expects non-empty text")
		}
		v.Fuzzy = rest
	default:
		return ViewOptions{}, usageErr("unknown --view mode %q (expected tail, head, grep, fuzzy)", mode)
	}
	return v, nil
}

var viewErrorKeywords = []string{"error", "failed", "fail", "failure", "exception", "fatal", "panic", "traceback", "失败", "错误", "异常"}

var fuzzySynonymGroups = []struct {
	Keys  []string
	Terms []string
}{
	{[]string{"error", "errors", "err", "fail", "failed", "failure", "失败", "错误", "报错", "异常", "崩溃"},
		[]string{"error", "failed", "fail", "failure", "exception", "fatal", "panic", "traceback", "失败", "错误", "异常"}},
	{[]string{"warning", "warnings", "warn", "警告"}, []string{"warning", "warn", "警告"}},
	{[]string{"test", "tests", "testing", "测试", "用例"}, []string{"test", "tests", "passed", "failed", "测试", "用例", "通过", "失败"}},
	{[]string{"build", "compile", "编译", "生成"}, []string{"build", "compile", "error", "warning", "编译", "生成", "cs", "msb"}},
	{[]string{"timeout", "超时"}, []string{"timeout", "timed out", "超时"}},
	{[]string{"stack", "trace", "堆栈", "堆栈跟踪"}, []string{"stack", "trace", "at ", "堆栈"}},
	{[]string{"pass", "passed", "通过"}, []string{"passed", "pass", "通过"}},
}

var fuzzyStopWords = map[string]bool{
	"the": true, "a": true, "an": true, "and": true, "or": true, "of": true, "to": true, "in": true,
	"find": true, "show": true, "please": true, "lines": true, "line": true, "only": true, "with": true,
	"for": true, "from": true, "this": true, "that": true, "is": true, "are": true, "me": true,
	"找出": true, "显示": true, "查看": true, "一下": true, "相关": true, "内容": true, "信息": true,
}

func fuzzyTerms(query string) []string {
	lower := strings.ToLower(query)
	seen := map[string]bool{}
	var terms []string
	add := func(term string) {
		term = strings.TrimSpace(strings.ToLower(term))
		if term == "" || fuzzyStopWords[term] || seen[term] {
			return
		}
		seen[term] = true
		terms = append(terms, term)
	}

	// Split into runs of letters/digits (CJK included), plus ASCII words inside runs separated by punctuation.
	runs := strings.FieldsFunc(lower, func(r rune) bool {
		return !(unicode.IsLetter(r) || unicode.IsDigit(r))
	})
	for _, run := range runs {
		if fuzzyStopWords[run] {
			continue
		}
		isASCII := true
		for _, r := range run {
			if r > unicode.MaxASCII {
				isASCII = false
				break
			}
		}
		if isASCII {
			if len(run) >= 2 {
				add(run)
			}
		} else {
			rs := []rune(run)
			if len(rs) >= 2 {
				add(run)
			}
			if len(rs) >= 3 {
				for i := 0; i+1 < len(rs); i++ {
					add(string(rs[i : i+2]))
				}
			}
		}
		for _, grp := range fuzzySynonymGroups {
			for _, key := range grp.Keys {
				if strings.Contains(lower, key) {
					for _, t := range grp.Terms {
						add(t)
					}
					break
				}
			}
		}
	}
	if len(terms) == 0 {
		// No usable terms: fall back to universal error/failure keywords.
		for _, t := range []string{"error", "failed", "fail", "exception", "warning", "失败", "错误", "警告"} {
			add(t)
		}
	}
	return terms
}

func containsAnyFold(line string, keywords []string) bool {
	lower := strings.ToLower(line)
	for _, k := range keywords {
		if strings.Contains(lower, strings.ToLower(k)) {
			return true
		}
	}
	return false
}

func quoteHistoryArg(s string) string {
	return "'" + strings.ReplaceAll(s, "'", `'\''`) + "'"
}

func containsRegexMeta(s string) bool {
	return strings.ContainsAny(s, `^$.*+?[]()|\`)
}

func buildViewHistoryCommand(hash string, view ViewOptions) string {
	switch view.Mode {
	case "tail":
		return fmt.Sprintf("lsh history tail -n %d %s", view.Lines, hash)
	case "head":
		return fmt.Sprintf("lsh history head -n %d %s", view.Lines, hash)
	case "grep":
		parts := []string{"lsh history grep"}
		if view.Regex || (!view.Fixed && containsRegexMeta(view.Pattern)) {
			parts = append(parts, "-E")
		}
		if view.IgnoreCase {
			parts = append(parts, "-i")
		}
		ctxN := view.Context
		if ctxN < 0 {
			ctxN = 2
		}
		parts = append(parts, "-C", strconv.Itoa(ctxN), quoteHistoryArg(view.Pattern), hash)
		return strings.Join(parts, " ")
	case "fuzzy":
		terms := fuzzyTerms(view.Fuzzy)
		term := ""
		if len(terms) > 0 {
			term = terms[0]
		}
		if term == "" {
			return "lsh history full " + hash
		}
		return fmt.Sprintf("lsh history grep -C 1 %s %s", quoteHistoryArg(term), hash)
	}
	return "lsh history tail -n 80 " + hash
}

// buildClientView computes the requested compressed view over the COMPLETE raw output received
// from the server, before inline 1K truncation.
func buildClientView(raw string, view ViewOptions) (string, map[string]any) {
	lines := splitHistoryLines(raw)
	meta := map[string]any{
		"mode":        view.Mode,
		"total_lines": len(lines),
	}

	switch view.Mode {
	case "tail":
		n := view.Lines
		if n < 1 {
			n = 50
		}
		if n > 2000 {
			n = 2000
		}
		start := len(lines) - n
		if start < 0 {
			start = 0
		}
		selected := lines[start:]
		meta["lines_requested"] = n
		meta["lines_returned"] = len(selected)
		meta["lines_start"] = 0
		if len(lines) > 0 {
			meta["lines_start"] = start + 1
		}
		return joinViewLines(selected), meta

	case "head":
		n := view.Lines
		if n < 1 {
			n = 50
		}
		if n > 2000 {
			n = 2000
		}
		if n > len(lines) {
			n = len(lines)
		}
		meta["lines_requested"] = view.Lines
		meta["lines_returned"] = n
		meta["has_more"] = len(lines) > n
		return joinViewLines(lines[:n]), meta

	case "grep":
		ctxN := view.Context
		if ctxN < 0 {
			ctxN = 2
		}
		if ctxN > 5 {
			ctxN = 5
		}
		limit := view.Limit
		if limit <= 0 {
			limit = 30
		}
		if limit > 200 {
			limit = 200
		}
		useRegex := !view.Fixed
		var re *regexp.Regexp
		if useRegex {
			pattern := view.Pattern
			if view.IgnoreCase && !strings.HasPrefix(pattern, "(?i)") {
				pattern = "(?i)" + pattern
			}
			compiled, err := regexp.Compile(pattern)
			if err != nil {
				meta["error"] = "invalid regular expression: " + err.Error()
				return fmt.Sprintf("(view:grep: invalid regex %q: %v; use -F for literal match)\n", view.Pattern, err), meta
			}
			re = compiled
		}
		needle := strings.ToLower(view.Pattern)
		var matchIdx []int
		totalMatches := 0
		for i, line := range lines {
			matched := false
			if re != nil {
				matched = re.MatchString(line)
			} else if view.IgnoreCase {
				matched = strings.Contains(strings.ToLower(line), needle)
			} else {
				matched = strings.Contains(line, view.Pattern)
			}
			if matched {
				totalMatches++
				if len(matchIdx) < limit {
					matchIdx = append(matchIdx, i)
				}
			}
		}
		meta["pattern"] = view.Pattern
		meta["is_regex"] = useRegex
		meta["ignore_case"] = view.IgnoreCase
		meta["context_lines"] = ctxN
		meta["limit"] = limit
		meta["matched_lines"] = totalMatches
		meta["returned_matches"] = len(matchIdx)
		meta["truncated_matches"] = totalMatches > len(matchIdx)
		if len(matchIdx) == 0 {
			if view.Fixed && containsRegexMeta(view.Pattern) {
				return fmt.Sprintf("(view:grep: 0 literal matches for %q; drop -F to match as regex)\n", view.Pattern), meta
			}
			return fmt.Sprintf("(view:grep: 0 matches for %q)\n", view.Pattern), meta
		}
		return renderNumberedRanges(lines, matchIdx, ctxN), meta

	case "fuzzy":
		ctxN := view.Context
		if ctxN < 0 {
			ctxN = 1
		}
		if ctxN > 3 {
			ctxN = 3
		}
		limit := view.Limit
		if limit <= 0 {
			limit = 12
		}
		if limit > 60 {
			limit = 60
		}
		terms := fuzzyTerms(view.Fuzzy)
		errorQuery := false
		qLower := strings.ToLower(view.Fuzzy)
		for _, k := range append(append([]string{}, viewErrorKeywords...), "警告", "warning") {
			if strings.Contains(qLower, strings.ToLower(k)) {
				errorQuery = strings.Contains(qLower, strings.ToLower(k)) && k != "warning" && k != "警告"
				break
			}
		}
		type scored struct {
			idx   int
			score int
		}
		var candidates []scored
		for i, line := range lines {
			lower := strings.ToLower(line)
			score := 0
			for _, term := range terms {
				if strings.Contains(lower, term) {
					score += 3
				}
			}
			if errorQuery && containsAnyFold(line, viewErrorKeywords) {
				score += 2
			}
			if score > 0 {
				candidates = append(candidates, scored{i, score})
			}
		}
		sort.SliceStable(candidates, func(i, j int) bool {
			if candidates[i].score != candidates[j].score {
				return candidates[i].score > candidates[j].score
			}
			return candidates[i].idx < candidates[j].idx
		})
		meta["query"] = view.Fuzzy
		meta["terms"] = terms
		meta["context_lines"] = ctxN
		meta["limit"] = limit
		meta["matched_lines"] = len(candidates)
		if len(candidates) == 0 {
			meta["returned_matches"] = 0
			return fmt.Sprintf("(view:fuzzy: 0 matches for %q)\n", view.Fuzzy), meta
		}
		if len(candidates) > limit {
			candidates = candidates[:limit]
		}
		selected := make([]int, 0, len(candidates))
		for _, c := range candidates {
			selected = append(selected, c.idx)
		}
		sort.Ints(selected)
		meta["returned_matches"] = len(selected)
		meta["truncated_matches"] = len(candidates) >= limit && len(lines) > limit
		return renderNumberedRanges(lines, selected, ctxN), meta
	}
	return raw, meta
}

func joinViewLines(lines []string) string {
	if len(lines) == 0 {
		return ""
	}
	return strings.Join(lines, "\n") + "\n"
}

// renderNumberedRanges renders selected match lines as "N: text" and context lines as "N- text",
// preserving original line order and merging overlapping context windows.
func renderNumberedRanges(lines []string, matchIdx []int, ctxN int) string {
	kind := map[int]byte{} // 'M' or 'C'
	for _, idx := range matchIdx {
		kind[idx] = 'M'
	}
	isMatch := make(map[int]bool, len(matchIdx))
	for _, idx := range matchIdx {
		isMatch[idx] = true
	}
	for _, idx := range matchIdx {
		for j := idx - ctxN; j <= idx+ctxN; j++ {
			if j < 0 || j >= len(lines) {
				continue
			}
			if !isMatch[j] {
				if _, exists := kind[j]; !exists {
					kind[j] = 'C'
				}
			}
		}
	}
	indexes := make([]int, 0, len(kind))
	for idx := range kind {
		indexes = append(indexes, idx)
	}
	sort.Ints(indexes)
	var sb strings.Builder
	for _, idx := range indexes {
		sep := ": "
		if kind[idx] == 'C' {
			sep = "- "
		}
		sb.WriteString(strconv.Itoa(idx + 1))
		sb.WriteString(sep)
		sb.WriteString(lines[idx])
		sb.WriteByte('\n')
	}
	return sb.String()
}
