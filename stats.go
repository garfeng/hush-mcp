package main

import (
	"bufio"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"time"
)

type StatsEvent struct {
	Timestamp    string `json:"ts"`
	Cmd          string `json:"cmd"`
	RawBytes     int    `json:"raw_bytes"`
	EmittedBytes int    `json:"emitted_bytes"`
	BatchSteps   int    `json:"batch_steps"`
	Filtered     bool   `json:"filtered,omitempty"`
}

type CommandStatSummary struct {
	Cmd          string  `json:"cmd"`
	Calls        int     `json:"calls"`
	RawBytes     int64   `json:"raw_bytes"`
	EmittedBytes int64   `json:"emitted_bytes"`
	SavedBytes   int64   `json:"saved_bytes"`
	SavedPct     float64 `json:"saved_pct"`
}

type StatsReport struct {
	Days               int                  `json:"days"`
	TotalCalls         int                  `json:"total_calls"`
	BatchCalls         int                  `json:"batch_calls"`
	TurnsSaved         int                  `json:"turns_saved"`
	RawBytes           int64                `json:"raw_bytes"`
	EmittedBytes       int64                `json:"emitted_bytes"`
	SavedBytes         int64                `json:"saved_bytes"`
	EstRawTokens       int64                `json:"est_raw_tokens"`
	EstEmittedTokens   int64                `json:"est_emitted_tokens"`
	EstSavedTokens     int64                `json:"est_saved_tokens"`
	CompressionPct     float64              `json:"compression_pct"`
	FilteredCalls      int                  `json:"filtered_calls"`
	FilteredRawBytes   int64                `json:"filtered_raw_bytes"`
	FilteredEmitted    int64                `json:"filtered_emitted_bytes"`
	FilteredSavedBytes int64                `json:"filtered_saved_bytes"`
	FilteredPct        float64              `json:"filtered_pct"`
	TopCommands        []CommandStatSummary `json:"top_commands"`
}

var multiSubcommandTools = map[string]bool{
	"go": true, "dotnet": true, "git": true, "cargo": true,
	"npm": true, "pnpm": true, "yarn": true, "pytest": true,
	"python": true, "python3": true, "docker": true, "kubectl": true,
	"mvn": true, "gradle": true, "pwsh": true,
}

func normalizeStatsCommandName(cmdLine string) string {
	trimmed := strings.TrimSpace(cmdLine)
	if trimmed == "" {
		return "shell"
	}
	words := splitShellWords(trimmed)
	if len(words) == 0 {
		return "shell"
	}
	exeIdx := 0
	// Handle unquoted Windows paths containing spaces like `C:\Program Files\dotnet\dotnet.exe build`.
	if !strings.HasPrefix(trimmed, `"`) && !strings.HasPrefix(trimmed, `'`) && len(words) > 1 {
		for idx, w := range words {
			lw := strings.ToLower(w)
			if strings.HasSuffix(lw, ".exe") || strings.HasSuffix(lw, ".cmd") || strings.HasSuffix(lw, ".bat") || strings.HasSuffix(lw, ".ps1") {
				exeIdx = idx
				break
			}
		}
	}
	exe := strings.ReplaceAll(words[exeIdx], "\\", "/")
	if slash := strings.LastIndexByte(exe, '/'); slash >= 0 {
		exe = exe[slash+1:]
	}
	base := strings.ToLower(exe)
	for _, ext := range []string{".exe", ".cmd", ".bat", ".ps1"} {
		if strings.HasSuffix(base, ext) {
			base = strings.TrimSuffix(base, ext)
			break
		}
	}
	if base == "" || base == "." || base == "/" {
		return "shell"
	}
	if multiSubcommandTools[base] && len(words) > exeIdx+1 {
		for _, tok := range words[exeIdx+1:] {
			if tok == "" || strings.HasPrefix(tok, "-") || strings.ContainsAny(tok, `/\:=`) {
				continue
			}
			return base + " " + strings.ToLower(tok)
		}
	}
	return base
}

func resolveStatsPath(opts *GlobalOptions) (string, error) {
	dir, err := resolveHistoryDir(opts)
	if err != nil {
		return "", err
	}
	return filepath.Join(dir, "stats.jsonl"), nil
}

func recordStatsEvent(opts *GlobalOptions, cmd string, rawBytes, emittedBytes, batchSteps int) {
	recordStatsEventWithMeta(opts, cmd, rawBytes, emittedBytes, batchSteps, rawBytes > emittedBytes)
}

func recordStatsEventWithMeta(opts *GlobalOptions, cmd string, rawBytes, emittedBytes, batchSteps int, filtered bool) {
	if rawBytes <= 0 && emittedBytes <= 0 {
		return
	}
	path, err := resolveStatsPath(opts)
	if err != nil {
		return
	}
	_ = os.MkdirAll(filepath.Dir(path), 0o755)
	ev := StatsEvent{
		Timestamp:    time.Now().UTC().Format(time.RFC3339),
		Cmd:          normalizeStatsCommandName(cmd),
		RawBytes:     rawBytes,
		EmittedBytes: emittedBytes,
		BatchSteps:   batchSteps,
		Filtered:     filtered,
	}
	b, err := json.Marshal(ev)
	if err != nil {
		return
	}
	f, err := os.OpenFile(path, os.O_CREATE|os.O_WRONLY|os.O_APPEND, 0o644)
	if err != nil {
		return
	}
	defer f.Close()
	_, _ = f.Write(append(b, '\n'))
}

func computeStatsReport(opts *GlobalOptions, days int) (StatsReport, error) {
	report := StatsReport{Days: days}
	path, err := resolveStatsPath(opts)
	if err != nil {
		return report, err
	}
	f, err := os.Open(path)
	if err != nil {
		if os.IsNotExist(err) {
			return report, nil
		}
		return report, err
	}
	defer f.Close()

	var cutoff time.Time
	if days > 0 {
		cutoff = time.Now().UTC().Add(-time.Duration(days) * 24 * time.Hour)
	}

	byCmd := map[string]*CommandStatSummary{}
	scanner := bufio.NewScanner(f)
	scanner.Buffer(make([]byte, 0, 64*1024), 1024*1024)
	for scanner.Scan() {
		line := strings.TrimSpace(scanner.Text())
		if line == "" {
			continue
		}
		var ev StatsEvent
		if json.Unmarshal([]byte(line), &ev) != nil {
			continue
		}
		if !cutoff.IsZero() {
			if ts, terr := time.Parse(time.RFC3339, ev.Timestamp); terr == nil && ts.Before(cutoff) {
				continue
			}
		}
		report.TotalCalls++
		if ev.BatchSteps > 1 {
			report.BatchCalls++
			report.TurnsSaved += ev.BatchSteps - 1
		}
		report.RawBytes += int64(ev.RawBytes)
		report.EmittedBytes += int64(ev.EmittedBytes)

		if ev.Filtered || ev.RawBytes > ev.EmittedBytes {
			report.FilteredCalls++
			report.FilteredRawBytes += int64(ev.RawBytes)
			report.FilteredEmitted += int64(ev.EmittedBytes)
		}

		cmdKey := normalizeStatsCommandName(ev.Cmd)
		cs, ok := byCmd[cmdKey]
		if !ok {
			cs = &CommandStatSummary{Cmd: cmdKey}
			byCmd[cmdKey] = cs
		}
		cs.Calls++
		cs.RawBytes += int64(ev.RawBytes)
		cs.EmittedBytes += int64(ev.EmittedBytes)
		cs.SavedBytes += int64(ev.RawBytes - ev.EmittedBytes)
	}
	report.SavedBytes = report.RawBytes - report.EmittedBytes
	report.EstRawTokens = report.RawBytes / 4
	report.EstEmittedTokens = report.EmittedBytes / 4
	report.EstSavedTokens = report.SavedBytes / 4
	if report.RawBytes > 0 {
		report.CompressionPct = float64(report.SavedBytes) * 100.0 / float64(report.RawBytes)
	}
	report.FilteredSavedBytes = report.FilteredRawBytes - report.FilteredEmitted
	if report.FilteredRawBytes > 0 {
		report.FilteredPct = float64(report.FilteredSavedBytes) * 100.0 / float64(report.FilteredRawBytes)
	}

	top := make([]CommandStatSummary, 0, len(byCmd))
	for _, cs := range byCmd {
		if cs.SavedBytes <= 0 {
			continue
		}
		if cs.RawBytes > 0 {
			cs.SavedPct = float64(cs.SavedBytes) * 100.0 / float64(cs.RawBytes)
		}
		top = append(top, *cs)
	}
	sort.Slice(top, func(i, j int) bool {
		if top[i].SavedBytes != top[j].SavedBytes {
			return top[i].SavedBytes > top[j].SavedBytes
		}
		return top[i].Calls > top[j].Calls
	})
	if len(top) > 5 {
		top = top[:5]
	}
	report.TopCommands = top
	return report, nil
}

func formatHumanBytes(b int64) string {
	neg := b < 0
	v := b
	if neg {
		v = -v
	}
	const (
		kb = 1024
		mb = 1024 * kb
		gb = 1024 * mb
		tb = 1024 * gb
	)
	var out string
	switch {
	case v >= tb:
		out = fmt.Sprintf("%.2fTB", float64(v)/float64(tb))
	case v >= gb:
		out = fmt.Sprintf("%.2fGB", float64(v)/float64(gb))
	case v >= mb:
		out = fmt.Sprintf("%.2fMB", float64(v)/float64(mb))
	case v >= kb:
		out = fmt.Sprintf("%.1fKB", float64(v)/float64(kb))
	default:
		out = fmt.Sprintf("%dB", v)
	}
	if neg {
		return "-" + out
	}
	return out
}

func formatHumanTokens(t int64) string {
	neg := t < 0
	v := t
	if neg {
		v = -v
	}
	var out string
	switch {
	case v >= 1_000_000:
		out = fmt.Sprintf("%.2fM", float64(v)/1_000_000.0)
	case v >= 10_000:
		out = fmt.Sprintf("%.1fK", float64(v)/1_000.0)
	default:
		out = fmt.Sprintf("%d", v)
	}
	if neg {
		return "-" + out
	}
	return out
}

func formatDeltaBytes(saved int64, pct float64) string {
	if saved >= 0 {
		return fmt.Sprintf("saved %s, %.1f%%", formatHumanBytes(saved), pct)
	}
	return fmt.Sprintf("net +%s, %.1f%%", formatHumanBytes(-saved), pct)
}

func cmdStats(opts *GlobalOptions, args []string) int {
	fs := newFlagSet("stats")
	daysFlag := fs.Int("days", 30, "")
	jsonFlag := fs.Bool("json", false, "")
	if err := parseFlags(fs, args); err != nil {
		if isHelpErr(err) {
			fmt.Println("usage: lsh stats [--days N] [--json]")
			return 0
		}
		printError(nil, usageErr("stats: %v", err))
		return 2
	}
	report, err := computeStatsReport(opts, *daysFlag)
	if err != nil {
		printError(nil, err)
		return 1
	}
	if (opts != nil && opts.JSONMode) || *jsonFlag {
		printJSON(report)
		return 0
	}
	window := "all time"
	if report.Days > 0 {
		window = fmt.Sprintf("last %d days", report.Days)
	}
	fmt.Fprintf(os.Stdout, "lsh stats (%s)\n", window)
	fmt.Fprintf(os.Stdout, "calls: %d (batch: %d, turns_saved: %d)\n", report.TotalCalls, report.BatchCalls, report.TurnsSaved)
	fmt.Fprintf(os.Stdout, "bytes: %s raw -> %s emitted (%s)\n", formatHumanBytes(report.RawBytes), formatHumanBytes(report.EmittedBytes), formatDeltaBytes(report.SavedBytes, report.CompressionPct))
	if report.EstSavedTokens >= 0 {
		fmt.Fprintf(os.Stdout, "est_tokens: ~%s raw -> ~%s emitted (saved ~%s)\n", formatHumanTokens(report.EstRawTokens), formatHumanTokens(report.EstEmittedTokens), formatHumanTokens(report.EstSavedTokens))
	} else {
		fmt.Fprintf(os.Stdout, "est_tokens: ~%s raw -> ~%s emitted (net +~%s)\n", formatHumanTokens(report.EstRawTokens), formatHumanTokens(report.EstEmittedTokens), formatHumanTokens(-report.EstSavedTokens))
	}
	if report.FilteredCalls > 0 {
		fmt.Fprintf(os.Stdout, "filtered_calls: %d (%s raw -> %s emitted, %s)\n",
			report.FilteredCalls, formatHumanBytes(report.FilteredRawBytes), formatHumanBytes(report.FilteredEmitted), formatDeltaBytes(report.FilteredSavedBytes, report.FilteredPct))
	}
	if len(report.TopCommands) > 0 {
		fmt.Fprintln(os.Stdout, "top_denoised:")
		for _, tc := range report.TopCommands {
			fmt.Fprintf(os.Stdout, "  %-14s calls=%-4d saved=%s (%.1f%%)\n", tc.Cmd, tc.Calls, formatHumanBytes(tc.SavedBytes), tc.SavedPct)
		}
	}
	return 0
}
