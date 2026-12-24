package main

import (
	"crypto/rand"
	"fmt"
	"math/big"
	"os"
	"path/filepath"
	"regexp"
	"sort"
	"strings"
	"time"
	"unicode/utf8"
)

const (
	clientInlineChars  = 16384
	historyKeepAge     = 24 * time.Hour
	localHistorySubdir = "history"
)

const (
	historyIDLength   = 22
	historyIDAlphabet = "0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
)

// isHistoryID reports whether s is a 22-char base62 FriendlyID (UUID encoded in base62, case-sensitive).
func isHistoryID(s string) bool {
	if len(s) != historyIDLength {
		return false
	}
	for i := 0; i < len(s); i++ {
		c := s[i]
		if !((c >= '0' && c <= '9') || (c >= 'A' && c <= 'Z') || (c >= 'a' && c <= 'z')) {
			return false
		}
	}
	return true
}

// encodeUUIDBase62 encodes 16 big-endian UUID bytes into a fixed-width 22-character base62 FriendlyID.
func encodeUUIDBase62(uuid [16]byte) string {
	n := new(big.Int).SetBytes(uuid[:])
	base := big.NewInt(62)
	rem := new(big.Int)
	out := make([]byte, historyIDLength)
	for i := historyIDLength - 1; i >= 0; i-- {
		n.QuoRem(n, base, rem)
		out[i] = historyIDAlphabet[rem.Int64()]
	}
	return string(out)
}

// newRandomHistoryID generates a stateless 22-char base62 FriendlyID from a random UUIDv4.
func newRandomHistoryID() (string, error) {
	var uuid [16]byte
	if _, err := rand.Read(uuid[:]); err != nil {
		return "", err
	}
	uuid[6] = (uuid[6] & 0x0f) | 0x40 // RFC 4122 version 4
	uuid[8] = (uuid[8] & 0x3f) | 0x80 // RFC 4122 variant
	return encodeUUIDBase62(uuid), nil
}

func resolveHistoryDir(opts *GlobalOptions) (string, error) {
	dir := firstNonEmpty(opts.HistoryDir, os.Getenv("LSH_HISTORY_DIR"), os.Getenv("LMCP_HISTORY_DIR"))
	if dir == "" {
		cache, err := os.UserCacheDir()
		if err != nil || cache == "" {
			cache = os.TempDir()
		}
		dir = filepath.Join(cache, "lsh", localHistorySubdir)
	}
	abs, err := filepath.Abs(dir)
	if err != nil {
		return "", &APIError{Code: "HISTORY_DIR_INVALID", Message: fmt.Sprintf("invalid local history dir %q: %v", dir, err)}
	}
	return abs, nil
}

// historyRef recognizes local history references: a bare 6-char base62 history ID or "history:<id>".
func historyRef(arg string) (string, bool) {
	a := strings.TrimSpace(arg)
	if a == "" {
		return "", false
	}
	lower := strings.ToLower(a)
	for _, prefix := range []string{"history:", "h:"} {
		if strings.HasPrefix(lower, prefix) {
			ref := strings.TrimSpace(a[len(prefix):])
			if isHistoryID(ref) {
				return ref, true // base62 is case-sensitive: preserve the exact ID
			}
			return "", false
		}
	}
	if isHistoryID(a) {
		return a, true
	}
	return "", false
}

func scanHistoryRef(args []string) (string, bool) {
	for i := len(args) - 1; i >= 0; i-- {
		if ref, ok := historyRef(args[i]); ok {
			return ref, true
		}
	}
	return "", false
}

// scanExistingHistoryRef finds a history ID in args that actually exists in the local history dir.
// The existence check avoids confusing a 6-character file name such as README with a history ID.
func scanExistingHistoryRef(dir string, args []string) (string, bool) {
	for i := len(args) - 1; i >= 0; i-- {
		if ref, ok := historyRef(args[i]); ok && historyIDExists(dir, ref) {
			return ref, true
		}
	}
	return "", false
}

func cleanupOldHistory(dir string) {
	entries, err := os.ReadDir(dir)
	if err != nil {
		return
	}
	cutoff := time.Now().Add(-historyKeepAge)
	for _, e := range entries {
		if e.IsDir() || !isHistoryID(e.Name()) {
			continue
		}
		info, err := e.Info()
		if err != nil {
			continue
		}
		if info.ModTime().Before(cutoff) {
			_ = os.Remove(filepath.Join(dir, e.Name()))
		}
	}
}

// saveHistoryWithID stores the full output under the server-issued request ID when it is a valid
// 6-char base62 value. The bridge is a single resident process with an in-memory atomic counter, so
// concurrent CLI processes never race on a shared local counter file. If the preferred ID is missing
// or already taken, a random 6-char base62 ID is generated as a fallback.
func saveHistoryWithID(dir, text, preferredID string) (string, string, error) {
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return "", "", &APIError{Code: "HISTORY_WRITE_FAILED", Message: fmt.Sprintf("cannot create local history dir %s: %v", dir, err)}
	}
	cleanupOldHistory(dir)
	data := []byte(text)
	for attempt := 0; attempt < 5; attempt++ {
		historyID := preferredID
		if attempt > 0 || !isHistoryID(historyID) {
			var err error
			historyID, err = newRandomHistoryID()
			if err != nil {
				return "", "", &APIError{Code: "HISTORY_WRITE_FAILED", Message: fmt.Sprintf("cannot generate fallback history ID: %v", err)}
			}
		}
		full := filepath.Join(dir, historyID)
		f, err := os.OpenFile(full, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600)
		if err != nil {
			if os.IsExist(err) {
				continue
			}
			return "", "", &APIError{Code: "HISTORY_WRITE_FAILED", Message: fmt.Sprintf("cannot write local history file %s: %v", full, err)}
		}
		_, werr := f.Write(data)
		cerr := f.Close()
		if werr != nil || cerr != nil {
			_ = os.Remove(full)
			if werr == nil {
				werr = cerr
			}
			return "", "", &APIError{Code: "HISTORY_WRITE_FAILED", Message: fmt.Sprintf("cannot write local history file %s: %v", full, werr)}
		}
		return historyID, full, nil
	}
	return "", "", &APIError{Code: "HISTORY_WRITE_FAILED", Message: "could not allocate a unique local history ID"}
}

func saveHistory(dir, text string) (string, string, error) {
	return saveHistoryWithID(dir, text, "")
}

func historyIDExists(dir, ref string) bool {
	if _, ok := historyRef(ref); !ok {
		return false
	}
	info, err := os.Stat(filepath.Join(dir, ref))
	return err == nil && !info.IsDir()
}

func loadHistory(dir, ref string) (string, string, string, error) {
	hash, ok := historyRef(ref)
	if !ok {
		return "", "", "", &APIError{Code: "INVALID_HISTORY_FILE", Message: "history reference must be a 22-character base62 FriendlyID history_id"}
	}
	full := filepath.Join(dir, hash)
	b, err := os.ReadFile(full)
	if err != nil {
		if os.IsNotExist(err) {
			return "", "", "", &APIError{
				Code:    "HISTORY_ID_NOT_FOUND",
				Message: fmt.Sprintf("local history ID not found: %s", hash),
				Hint:    "History is kept on this client machine for 24 hours; rerun the command to regenerate it, or use `lsh history list` to see available history IDs.",
			}
		}
		return "", "", "", &APIError{Code: "HISTORY_READ_FAILED", Message: fmt.Sprintf("cannot read local history entry %s: %v", hash, err)}
	}
	return hash, full, string(b), nil
}

func splitHistoryLines(text string) []string {
	if text == "" {
		return nil
	}
	normalized := strings.ReplaceAll(text, "\r\n", "\n")
	normalized = strings.ReplaceAll(normalized, "\r", "\n")
	parts := strings.Split(normalized, "\n")
	if strings.HasSuffix(normalized, "\n") {
		parts = parts[:len(parts)-1]
	}
	return parts
}

func emitLocal(jsonMode bool, data map[string]any, textFn func(map[string]any)) {
	if jsonMode || textFn == nil {
		printJSON(data)
		return
	}
	textFn(data)
}

func localHistoryList(opts *GlobalOptions, args []string) int {
	if len(args) != 0 {
		printError(nil, usageErr("usage: lsh history list"))
		return 2
	}
	dir, err := resolveHistoryDir(opts)
	if err != nil {
		printError(nil, err)
		return 1
	}
	files := make([]map[string]any, 0)
	entries, _ := os.ReadDir(dir)
	type item struct {
		hash string
		path string
		size int64
		mod  time.Time
	}
	var items []item
	for _, e := range entries {
		if e.IsDir() || !isHistoryID(e.Name()) {
			continue
		}
		info, err := e.Info()
		if err != nil {
			continue
		}
		items = append(items, item{e.Name(), filepath.Join(dir, e.Name()), info.Size(), info.ModTime()})
	}
	sort.Slice(items, func(i, j int) bool { return items[i].mod.After(items[j].mod) })
	for _, it := range items {
		files = append(files, map[string]any{
			"history_id":   it.hash,
			"size_bytes":   it.size,
			"modified_utc": it.mod.UTC().Format(time.RFC3339),
			"history_tail": "lsh history tail -n 80 " + it.hash,
		})
	}
	data := map[string]any{"count": len(files), "files": files}
	emitLocal(opts.JSONMode, data, func(d map[string]any) {
		for _, f := range items {
			fmt.Fprintf(os.Stdout, "%s  %d  %s\n", f.hash, f.size, f.mod.Format(time.RFC3339))
		}
	})
	return 0
}

func localHistoryQuery(opts *GlobalOptions, mode string, args []string) int {
	dir, err := resolveHistoryDir(opts)
	if err != nil {
		printError(nil, err)
		return 1
	}

	var (
		target     string
		pattern    string
		regexF     bool
		ignoreCase bool
		ctxN       int
		limit      int
		offset     int
		count      int
	)

	switch mode {
	case "cat":
		fs := newFlagSet("history cat")
		start := fs.Int("start", -1, "")
		end := fs.Int("end", -1, "")
		offsetFlag := fs.Int("offset", -1, "")
		linesFlag := fs.Int("lines", -1, "")
		nFlag := fs.Int("n", -1, "")
		if err := parseFlags(fs, args); err != nil {
			printError(nil, usageErr("history cat: %v", err))
			return 2
		}
		rest := fs.Args()
		if len(rest) != 1 {
			printError(nil, usageErr("usage: lsh history cat [--offset N --lines N] <history_id>"))
			return 2
		}
		target = rest[0]
		offset = 0
		if *offsetFlag >= 0 {
			offset = *offsetFlag
		} else if *start > 0 {
			offset = *start - 1
		}
		count = 200
		if *nFlag > 0 {
			count = *nFlag
		} else if *linesFlag > 0 {
			count = *linesFlag
		} else if *start > 0 && *end >= *start {
			count = *end - *start + 1
		}
		if count > 5000 {
			count = 5000
		}
	case "head", "tail":
		fs := newFlagSet("history " + mode)
		nFlag := fs.Int("n", -1, "")
		linesFlag := fs.Int("lines", -1, "")
		if err := parseFlags(fs, args); err != nil {
			printError(nil, usageErr("history %s: %v", mode, err))
			return 2
		}
		rest := fs.Args()
		if len(rest) != 1 {
			printError(nil, usageErr("usage: lsh history %s [-n N] <history_id>", mode))
			return 2
		}
		target = rest[0]
		count = 50
		if *nFlag > 0 {
			count = *nFlag
		} else if *linesFlag > 0 {
			count = *linesFlag
		}
		if count > 2000 {
			count = 2000
		}
	case "grep":
		fs := newFlagSet("history grep")
		reFlag := fs.Bool("E", false, "")
		fs.BoolVar(reFlag, "regex", false, "")
		ignoreFlag := fs.Bool("i", false, "")
		fs.BoolVar(ignoreFlag, "ignore-case", false, "")
		ctxFlag := fs.Int("C", 0, "")
		fs.IntVar(ctxFlag, "context", 0, "")
		limFlag := fs.Int("limit", 20, "")
		if err := parseFlags(fs, args); err != nil {
			printError(nil, usageErr("history grep: %v", err))
			return 2
		}
		rest := fs.Args()
		if len(rest) != 2 {
			printError(nil, usageErr("usage: lsh history grep [-E] [-i] [-C N] [--limit N] <pattern> <history_id>"))
			return 2
		}
		pattern, target = rest[0], rest[1]
		regexF = *reFlag
		ignoreCase = *ignoreFlag
		ctxN = *ctxFlag
		limit = *limFlag
		if ctxN < 0 {
			ctxN = 0
		}
		if ctxN > 5 {
			ctxN = 5
		}
		if limit < 1 {
			limit = 20
		}
		if limit > 500 {
			limit = 500
		}
	case "full":
		fs := newFlagSet("history full")
		if err := parseFlags(fs, args); err != nil {
			printError(nil, usageErr("history full: %v", err))
			return 2
		}
		rest := fs.Args()
		if len(rest) != 1 {
			printError(nil, usageErr("usage: lsh history full <history_id>"))
			return 2
		}
		target = rest[0]
	default:
		printError(nil, usageErr("unknown history mode %q (expected cat, grep, head, tail, full, list)", mode))
		return 2
	}

	hash, _, text, err := loadHistory(dir, target)
	if err != nil {
		printError(nil, err)
		return 1
	}
	lines := splitHistoryLines(text)
	totalChars := utf8.RuneCountInString(text)

	data := map[string]any{
		"history_id":  hash,
		"mode":        mode,
		"total_lines": len(lines),
		"total_chars": totalChars,
		"raw_bytes":   len(text),
	}

	switch mode {
	case "cat":
		selected := make([]any, 0)
		for i := offset; i < len(lines) && len(selected) < count; i++ {
			selected = append(selected, map[string]any{"line_number": i + 1, "text": lines[i]})
		}
		data["offset"] = offset
		data["lines_requested"] = count
		data["count"] = len(selected)
		data["has_more"] = offset+len(selected) < len(lines)
		data["lines"] = selected
		emitLocal(opts.JSONMode, data, printLocalLines)
	case "head":
		n := count
		if n > len(lines) {
			n = len(lines)
		}
		selected := make([]any, 0, n)
		for i := 0; i < n; i++ {
			selected = append(selected, map[string]any{"line_number": i + 1, "text": lines[i]})
		}
		data["lines_requested"] = count
		data["count"] = len(selected)
		data["has_more"] = len(lines) > len(selected)
		data["lines"] = selected
		emitLocal(opts.JSONMode, data, printLocalLines)
	case "tail":
		start := len(lines) - count
		if start < 0 {
			start = 0
		}
		selected := make([]any, 0, len(lines)-start)
		for i := start; i < len(lines); i++ {
			selected = append(selected, map[string]any{"line_number": i + 1, "text": lines[i]})
		}
		data["lines_requested"] = count
		data["count"] = len(selected)
		if len(lines) == 0 {
			data["lines_start"] = 0
		} else {
			data["lines_start"] = start + 1
		}
		data["lines"] = selected
		emitLocal(opts.JSONMode, data, printLocalLines)
	case "grep":
		var re *regexp.Regexp
		if regexF {
			rePattern := pattern
			if ignoreCase && !strings.HasPrefix(rePattern, "(?i)") {
				rePattern = "(?i)" + rePattern
			}
			re, err = regexp.Compile(rePattern)
			if err != nil {
				printError(nil, &APIError{Code: "INVALID_REGEX", Message: fmt.Sprintf("invalid regular expression: %v", err)})
				return 1
			}
		}
		matches := make([]any, 0)
		truncated := false
		for i, line := range lines {
			matched := false
			if regexF {
				matched = re.MatchString(line)
			} else if ignoreCase {
				matched = strings.Contains(strings.ToLower(line), strings.ToLower(pattern))
			} else {
				matched = strings.Contains(line, pattern)
			}
			if !matched {
				continue
			}
			if len(matches) >= limit {
				truncated = true
				break
			}
			before := make([]any, 0)
			for j := i - ctxN; j < i; j++ {
				if j >= 0 {
					before = append(before, map[string]any{"line_number": j + 1, "text": lines[j]})
				}
			}
			after := make([]any, 0)
			for j := i + 1; j <= i+ctxN && j < len(lines); j++ {
				after = append(after, map[string]any{"line_number": j + 1, "text": lines[j]})
			}
			matches = append(matches, map[string]any{
				"line_number":    i + 1,
				"text":           line,
				"context_before": before,
				"context_after":  after,
			})
		}
		data["match_count"] = len(matches)
		data["truncated"] = truncated
		data["ignore_case"] = ignoreCase
		data["matches"] = matches
		emitLocal(opts.JSONMode, data, func(d map[string]any) { printGrepData(d, false) })
	case "full":
		data["content"] = text
		data["line_count"] = len(lines)
		emitLocal(opts.JSONMode, data, func(d map[string]any) { fmt.Fprint(os.Stdout, getString(d, "content")) })
	}
	return 0
}

func printLocalLines(data map[string]any) {
	items, _ := data["lines"].([]any)
	out := make([]string, 0, len(items))
	for _, it := range items {
		m, _ := it.(map[string]any)
		out = append(out, getString(m, "text"))
	}
	if len(out) > 0 {
		fmt.Fprintln(os.Stdout, strings.Join(out, "\n"))
	}
}

// queryHistoryCapture performs offline history slicing and returns compact text without writing to os.Stdout.
func queryHistoryCapture(opts *GlobalOptions, mode, historyID, pattern string, count, offset, ctxN, limit int, regexF, ignoreCase bool) (string, error) {
	mode = strings.ToLower(strings.TrimSpace(mode))
	if mode == "" {
		mode = "tail"
	}
	if count <= 0 {
		if mode == "cat" {
			count = 200
		} else {
			count = 80
		}
	}
	if offset < 0 {
		offset = 0
	}
	if ctxN < 0 {
		ctxN = 2
	}
	if limit <= 0 {
		limit = 200
	}
	dir, err := resolveHistoryDir(opts)
	if err != nil {
		return "", err
	}
	ref, ok := historyRef(historyID)
	if !ok {
		return "", &APIError{Code: "HISTORY_ID_INVALID", Message: fmt.Sprintf("invalid history_id %q", historyID)}
	}
	_, _, text, err := loadHistory(dir, ref)
	if err != nil {
		return "", err
	}
	lines := splitHistoryLines(text)

	switch mode {
	case "full":
		return text, nil
	case "cat":
		var sb strings.Builder
		for i := offset; i < len(lines) && i < offset+count; i++ {
			fmt.Fprintf(&sb, "%d|%s\n", i+1, lines[i])
		}
		if offset+count < len(lines) {
			fmt.Fprintf(&sb, "... (%d total lines; offset=%d, shown=%d)\n", len(lines), offset, count)
		}
		return sb.String(), nil
	case "head":
		n := count
		if n > len(lines) {
			n = len(lines)
		}
		var sb strings.Builder
		for i := 0; i < n; i++ {
			fmt.Fprintf(&sb, "%d|%s\n", i+1, lines[i])
		}
		if len(lines) > n {
			fmt.Fprintf(&sb, "... (%d more lines omitted of %d total)\n", len(lines)-n, len(lines))
		}
		return sb.String(), nil
	case "tail":
		start := len(lines) - count
		if start < 0 {
			start = 0
		}
		var sb strings.Builder
		if start > 0 {
			fmt.Fprintf(&sb, "... (%d earlier lines omitted of %d total)\n", start, len(lines))
		}
		for i := start; i < len(lines); i++ {
			fmt.Fprintf(&sb, "%d|%s\n", i+1, lines[i])
		}
		return sb.String(), nil
	case "grep":
		if pattern == "" {
			return "", usageErr("history grep requires a non-empty pattern")
		}
		var re *regexp.Regexp
		if regexF {
			rePat := pattern
			if ignoreCase && !strings.HasPrefix(rePat, "(?i)") {
				rePat = "(?i)" + rePat
			}
			re, err = regexp.Compile(rePat)
			if err != nil {
				return "", &APIError{Code: "INVALID_REGEX", Message: fmt.Sprintf("invalid regular expression: %v", err)}
			}
		}
		var sb strings.Builder
		matchCount := 0
		truncated := false
		for i, line := range lines {
			matched := false
			if regexF {
				matched = re.MatchString(line)
			} else if ignoreCase {
				matched = strings.Contains(strings.ToLower(line), strings.ToLower(pattern))
			} else {
				matched = strings.Contains(line, pattern)
			}
			if !matched {
				continue
			}
			if matchCount >= limit {
				truncated = true
				break
			}
			matchCount++
			if matchCount > 1 && ctxN > 0 {
				sb.WriteString("--\n")
			}
			for j := i - ctxN; j < i; j++ {
				if j >= 0 {
					fmt.Fprintf(&sb, "%d-%s\n", j+1, lines[j])
				}
			}
			fmt.Fprintf(&sb, "%d:%s\n", i+1, line)
			for j := i + 1; j <= i+ctxN && j < len(lines); j++ {
				fmt.Fprintf(&sb, "%d-%s\n", j+1, lines[j])
			}
		}
		if matchCount == 0 {
			return fmt.Sprintf("no matches for %q in history %s (%d lines)\n", pattern, ref, len(lines)), nil
		}
		if truncated {
			fmt.Fprintf(&sb, "... (truncated at %d matches)\n", limit)
		}
		return sb.String(), nil
	default:
		return "", usageErr("unsupported history mode %q (expected tail|head|grep|cat|full)", mode)
	}
}

// tryRunLocalHistory handles all history commands (and cat/head/tail/grep/full with a history ID reference)
// completely offline: no handshake, no HTTP request, no token needed.
func tryRunLocalHistory(opts *GlobalOptions, cmd string, args []string) (bool, int) {
	if cmd == "history" {
		if len(args) == 0 {
			printError(nil, usageErr("usage: lsh history cat|grep|head|tail|full|list ..."))
			return true, 2
		}
		mode := strings.ToLower(args[0])
		if mode == "list" {
			return true, localHistoryList(opts, args[1:])
		}
		return true, localHistoryQuery(opts, mode, args[1:])
	}
	switch cmd {
	case "cat", "head", "tail", "grep":
		if dir, err := resolveHistoryDir(opts); err == nil {
			if _, ok := scanExistingHistoryRef(dir, args); ok {
				return true, localHistoryQuery(opts, cmd, args)
			}
		}
	case "full":
		return true, localHistoryQuery(opts, "full", args)
	}
	return false, 0
}

// applyClientOutputPolicy runs on the client after a shell command response arrives:
//  1. if the combined raw message exceeds 1K Unicode characters it is saved locally under a random
//     6-character base62 history ID (so a follow-up read never needs the network);
//  2. if the first invocation requested a view (--tail/--head/--grep/--fuzzy/--view), that compressed
//     view is computed over the complete message immediately, so no second invocation is needed;
//  3. inline stdout is always capped at the last 1K characters and structured fields are added.
func applyClientOutputPolicy(opts *GlobalOptions, data map[string]any) error {
	stdout := getString(data, "stdout")
	stderr := getString(data, "stderr")
	serverFiltered := getBool(data, "filtered")
	serverTruncated := getBool(data, "truncated")
	combined := combineClientOutput(stdout, stderr)
	receivedChars := utf8.RuneCountInString(combined)

	data["filtered"] = serverFiltered
	data["server_filtered"] = serverFiltered
	data["server_truncated"] = serverTruncated
	data["received_chars"] = receivedChars
	data["raw_chars"] = receivedChars

	maxInline := clientInlineChars
	if opts != nil && opts.MaxChars > 0 {
		maxInline = opts.MaxChars
	}

	// Save the complete message locally whenever it exceeds the inline cap (even when a view or --full is requested),
	// so the Agent can still drill into the full output with local history commands if necessary.
	var historyHash string
	if receivedChars > maxInline {
		dir, err := resolveHistoryDir(opts)
		if err != nil {
			return err
		}
		historyHash, _, err = saveHistoryWithID(dir, combined, getString(data, "request_id"))
		if err != nil {
			return err
		}
		// Only the unique short history ID is exposed to the model; the local file path is never returned.
		data["history_id"] = historyHash
		commands := map[string]any{
			"cat":  fmt.Sprintf("lsh history cat --offset 0 --lines 200 %s", historyHash),
			"grep": fmt.Sprintf("lsh history grep -C 2 <pattern> %s", historyHash),
			"head": fmt.Sprintf("lsh history head -n 50 %s", historyHash),
			"tail": fmt.Sprintf("lsh history tail -n 80 %s", historyHash),
			"full": fmt.Sprintf("lsh history full %s", historyHash),
		}
		data["history_commands"] = commands
		data["history_command"] = commands["tail"]
		data["history_grep_command"] = commands["grep"]
	}

	// --full / --no-truncate: return complete raw output without client truncation or denoising.
	if opts != nil && opts.FullOutput && !opts.View.active() {
		data["client_filtered"] = false
		data["client_truncated"] = false
		data["truncated"] = serverTruncated
		if serverFiltered {
			data["output_state"] = "filtered"
		} else {
			data["output_state"] = "full"
		}
		data["inline_chars"] = receivedChars
		data["returned_chars"] = receivedChars
		data["returned_bytes"] = len(stdout) + len(stderr)
		return nil
	}

	if opts.View.active() {
		viewText, meta := buildClientView(combined, opts.View)
		if errMsg, ok := meta["error"].(string); ok && errMsg != "" {
			return &APIError{Code: "INVALID_REGEX", Message: errMsg}
		}
		viewChars := utf8.RuneCountInString(viewText)
		viewTruncated := viewChars > maxInline
		inline := viewText
		if viewTruncated {
			inline, _ = truncateHeadTail(viewText, maxInline)
		}
		returnedChars := utf8.RuneCountInString(inline)
		meta["view_chars"] = viewChars
		meta["returned_chars"] = returnedChars
		meta["view_truncated"] = viewTruncated
		if historyHash != "" {
			meta["history_id"] = historyHash
		}

		data["stdout"] = inline
		data["stderr"] = ""
		data["truncated"] = viewTruncated
		data["client_truncated"] = viewTruncated
		data["filtered"] = true // the requested view compressed/reduced the output
		data["client_filtered"] = true
		if viewTruncated {
			data["output_state"] = "filtered_truncated"
			data["truncation_hint"] = formatTruncationHint(historyHash)
		} else {
			data["output_state"] = "filtered"
		}
		data["inline_chars"] = maxInline
		data["returned_chars"] = returnedChars
		data["returned_bytes"] = len(inline)
		data["view"] = meta
		data["view_applied"] = true
		data["view_mode"] = opts.View.Mode
		data["view_truncated"] = viewTruncated
		if historyHash != "" {
			data["history_view_command"] = buildViewHistoryCommand(historyHash, opts.View)
		}
		return nil
	}

	// No first-call view: head + tail transparent truncation when output exceeds maxInline.
	clientTruncated := receivedChars > maxInline
	data["client_filtered"] = false
	data["client_truncated"] = clientTruncated
	if clientTruncated {
		truncatedText, truncInfo := truncateHeadTail(combined, maxInline)
		returnedChars := utf8.RuneCountInString(truncatedText)
		data["stdout"] = truncatedText
		data["stderr"] = ""
		data["truncated"] = true
		if serverFiltered {
			data["output_state"] = "filtered_truncated"
		} else {
			data["output_state"] = "truncated"
		}
		data["inline_chars"] = maxInline
		data["returned_chars"] = returnedChars
		data["returned_bytes"] = len(truncatedText)
		data["truncation"] = truncInfo
		data["truncation_hint"] = formatTruncationHint(historyHash)
	} else {
		data["truncated"] = serverTruncated
		if serverFiltered {
			data["output_state"] = "filtered"
		} else {
			data["output_state"] = "full"
		}
		data["inline_chars"] = receivedChars
		data["returned_chars"] = receivedChars
		data["returned_bytes"] = len(stdout) + len(stderr)
	}
	return nil
}

func formatTruncationHint(historyID string) string {
	var parts []string
	if historyID != "" {
		parts = append(parts, fmt.Sprintf("full: lsh history tail -n 80 %s | lsh history grep -C 2 <pat> %s | lsh history full %s", historyID, historyID, historyID))
	}
	parts = append(parts, "pass --full to return complete output without denoising/truncation (or --max-chars N)")
	parts = append(parts, "to narrow large output further, use --grep/--tail/--fuzzy or run a quick script to filter")
	return strings.Join(parts, "; ")
}

// truncateHeadTail keeps the head and tail lines within maxChars, inserting an explicit
// omission banner showing kept head/tail line counts and omitted line range.
func truncateHeadTail(text string, maxChars int) (string, map[string]any) {
	totalChars := utf8.RuneCountInString(text)
	if maxChars <= 0 || totalChars <= maxChars {
		return text, nil
	}
	norm := strings.ReplaceAll(strings.ReplaceAll(text, "\r\n", "\n"), "\r", "\n")
	lines := strings.Split(norm, "\n")
	if len(lines) > 0 && lines[len(lines)-1] == "" {
		lines = lines[:len(lines)-1]
	}
	totalLines := len(lines)

	// Reserve room for the omission banner.
	const bannerReserve = 160
	budget := maxChars - bannerReserve
	if budget < 200 {
		budget = maxChars / 2
	}
	headBudget := budget * 2 / 5
	tailBudget := budget - headBudget

	headEnd := 0
	headUsed := 0
	for headEnd < totalLines && headEnd < 40 {
		lineLen := utf8.RuneCountInString(lines[headEnd]) + 1
		if headUsed+lineLen > headBudget {
			break
		}
		headUsed += lineLen
		headEnd++
	}

	tailStart := totalLines
	tailUsed := 0
	tailCount := 0
	for tailStart > headEnd && tailCount < 60 {
		lineLen := utf8.RuneCountInString(lines[tailStart-1]) + 1
		if tailUsed+lineLen > tailBudget {
			break
		}
		tailUsed += lineLen
		tailStart--
		tailCount++
	}

	// Fallback for single/very-long lines where even 1 line exceeds the budget.
	if headEnd == 0 && tailCount == 0 {
		runes := []rune(text)
		hLen := budget * 2 / 5
		tLen := budget - hLen
		if hLen < 1 {
			hLen = 1
		}
		if tLen < 1 {
			tLen = 1
		}
		if hLen+tLen >= len(runes) {
			return text, nil
		}
		omittedChars := len(runes) - hLen - tLen
		banner := fmt.Sprintf("\n... [truncated: kept head %d + tail %d chars, omitted %d chars (total %d chars)] ...\n",
			hLen, tLen, omittedChars, totalChars)
		return string(runes[:hLen]) + banner + string(runes[len(runes)-tLen:]), map[string]any{
			"mode":          "chars_head_tail",
			"head_chars":    hLen,
			"tail_chars":    tLen,
			"omitted_chars": omittedChars,
			"total_chars":   totalChars,
		}
	}

	omitted := tailStart - headEnd
	if omitted <= 0 {
		return text, nil
	}

	var sb strings.Builder
	if headEnd > 0 {
		sb.WriteString(strings.Join(lines[:headEnd], "\n"))
		sb.WriteByte('\n')
	}
	sb.WriteString(fmt.Sprintf("... [truncated: kept head %d + tail %d lines, omitted %d lines (lines %d..%d of %d total, %d chars)] ...\n",
		headEnd, tailCount, omitted, headEnd+1, tailStart, totalLines, totalChars))
	if tailCount > 0 {
		sb.WriteString(strings.Join(lines[tailStart:], "\n"))
		sb.WriteByte('\n')
	}
	return sb.String(), map[string]any{
		"mode":          "head_tail",
		"head_lines":    headEnd,
		"tail_lines":    tailCount,
		"omitted_lines": omitted,
		"total_lines":   totalLines,
		"total_chars":   totalChars,
	}
}

func combineClientOutput(stdout, stderr string) string {
	if stderr == "" {
		return stdout
	}
	if stdout == "" {
		return stderr
	}
	sep := ""
	if !strings.HasSuffix(stdout, "\n") {
		sep = "\n"
	}
	return stdout + sep + stderr
}

func takeLastRunes(text string, max int) string {
	if max <= 0 {
		return ""
	}
	runes := []rune(text)
	if len(runes) <= max {
		return text
	}
	return string(runes[len(runes)-max:])
}
