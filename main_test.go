package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
)

func TestBareInvocationShowsQuickHelp(t *testing.T) {
	// Run in a subprocess-free way: capture stdout while calling run([]).
	old := os.Stdout
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stdout = w
	code := run(nil)
	_ = w.Close()
	os.Stdout = old
	buf := make([]byte, 8192)
	n, _ := r.Read(buf)
	_ = r.Close()
	out := string(buf[:n])
	if code != 0 {
		t.Fatalf("bare invocation exit=%d", code)
	}
	for _, needle := range []string{"quick help", "Run:", "--tail 80", "--grep", "history tail", "agent-guide"} {
		if !strings.Contains(out, needle) {
			t.Errorf("bare lmcp help missing %q; output:\n%s", needle, out)
		}
	}
	if strings.Contains(out, "Every network invocation starts with a protocol handshake") {
		t.Errorf("bare invocation should show brief help, not the full reference")
	}
	if len(out) > 2500 {
		t.Errorf("quick help too long: %d chars", len(out))
	}
}

func TestAgentGuideEmbedded(t *testing.T) {
	guide := agentGuideText
	for _, needle := range []string{"lsh --cwd", "--grep", "--fuzzy", "--tail", "--head", "--view", "history grep", "BEFORE the wrapped command"} {
		if !strings.Contains(guide, needle) {
			t.Errorf("embedded agent guide missing %q", needle)
		}
	}
}

func TestParseFlags_InterspersedFlagsAfterPositionals(t *testing.T) {
	fs := newFlagSet("write")
	content := fs.String("content", "", "")
	backup := fs.Bool("backup", false, "")
	if err := parseFlags(fs, []string{"file.txt", "--content", "hello", "--backup"}); err != nil {
		t.Fatal(err)
	}
	if fs.NArg() != 1 || fs.Arg(0) != "file.txt" || *content != "hello" || !*backup {
		t.Fatalf("unexpected parse result: args=%v content=%q backup=%v", fs.Args(), *content, *backup)
	}
	fs2 := newFlagSet("cat")
	start := fs2.Int("start", 0, "")
	if err := parseFlags(fs2, []string{"README.md", "--start", "3"}); err != nil {
		t.Fatal(err)
	}
	if fs2.NArg() != 1 || fs2.Arg(0) != "README.md" || *start != 3 {
		t.Fatalf("cat interspersed flags failed: args=%v start=%d", fs2.Args(), *start)
	}
}

func TestHistoryRefDetection(t *testing.T) {
	id := "3k9fP2mQx7Lr8nVb4wYc1A"
	cases := []struct {
		in   string
		want string
		ok   bool
	}{
		{id, id, true},
		{"history:" + id, id, true},
		{"HISTORY:" + id, id, true},
		{"h:" + id, id, true},
		{`C:\work\Project\` + id, "", false}, // paths are not history references
		{`C:\work\Project\Program.cs`, "", false},
		{"history:notahash", "", false},
		{"aB3xZ", "", false}, // too short
		{"aB3xZ9!", "", false},
		{"", "", false},
	}
	for _, tc := range cases {
		got, ok := historyRef(tc.in)
		if ok != tc.ok || got != tc.want {
			t.Errorf("historyRef(%q) = (%q,%v), want (%q,%v)", tc.in, got, ok, tc.want, tc.ok)
		}
	}
}

func TestHistoryIDUsesServerRequestIDAndFallsBackToRandom(t *testing.T) {
	dir := t.TempDir()
	const sampleID = "3k9fP2mQx7Lr8nVb4wYc1A"
	// Server-issued request_id becomes the local history ID (no client-side counter file).
	raw := strings.Repeat("x", clientInlineChars+256)
	data := map[string]any{"stdout": raw, "request_id": sampleID}
	opts := &GlobalOptions{HistoryDir: dir}
	if err := applyClientOutputPolicy(opts, data); err != nil {
		t.Fatal(err)
	}
	if getString(data, "history_id") != sampleID {
		t.Fatalf("history_id = %q, want server request_id %s", getString(data, "history_id"), sampleID)
	}
	if b, err := os.ReadFile(filepath.Join(dir, sampleID)); err != nil || string(b) != raw {
		t.Fatalf("saved history under server request_id failed: %v", err)
	}
	entries, _ := os.ReadDir(dir)
	for _, e := range entries {
		if e.Name() == ".counter" {
			t.Fatalf("client must not keep a shared .counter state file")
		}
	}

	// Existing file with the same ID must not be overwritten: fall back to another valid random ID.
	conflict := map[string]any{"stdout": "different output that is long enough..." + strings.Repeat("y", clientInlineChars+256), "request_id": sampleID}
	if err := applyClientOutputPolicy(opts, conflict); err != nil {
		t.Fatal(err)
	}
	if got := getString(conflict, "history_id"); got == sampleID || !isHistoryID(got) {
		t.Fatalf("conflicting request_id should fall back to a fresh 22-char base62 ID, got %q", got)
	}
	if b, _ := os.ReadFile(filepath.Join(dir, sampleID)); string(b) != raw {
		t.Fatalf("existing history file must not be overwritten on ID conflict")
	}

	// Without a server request_id (older server): random 6-char base62 fallback, distinct across saves.
	other := t.TempDir()
	id1, _, err := saveHistoryWithID(other, "first", "")
	if err != nil {
		t.Fatal(err)
	}
	id2, _, err := saveHistoryWithID(other, "second", "")
	if err != nil {
		t.Fatal(err)
	}
	if !isHistoryID(id1) || !isHistoryID(id2) || id1 == id2 {
		t.Fatalf("fallback IDs should be distinct 6-char base62: %q %q", id1, id2)
	}
}

func TestBuildCommandString(t *testing.T) {
	if got := buildCommandString([]string{"dotnet build -c Release"}, "pwsh"); got != "dotnet build -c Release" {
		t.Fatalf("single arg should pass through, got %q", got)
	}
	if got := buildCommandString([]string{"dotnet", "build", "-c", "Release"}, "pwsh"); got != "dotnet build -c Release" {
		t.Fatalf("unexpected join: %q", got)
	}
	if got := buildCommandString([]string{"Write-Output", "hello world"}, "pwsh"); got != "Write-Output 'hello world'" {
		t.Fatalf("expected pwsh single quoting, got %q", got)
	}
	if got := buildCommandString([]string{"echo", "it's", "ok"}, "pwsh"); got != "echo 'it''s' ok" {
		t.Fatalf("expected escaped single quote, got %q", got)
	}
	if got := buildCommandString([]string{"echo", "a", "|", "findstr", "b"}, "pwsh"); got != "echo a | findstr b" {
		t.Fatalf("operators should stay unquoted, got %q", got)
	}
	if got := buildCommandString([]string{"echo", "hello world"}, "cmd"); got != `echo "hello world"` {
		t.Fatalf("expected cmd double quoting, got %q", got)
	}
}

func TestParseGlobal(t *testing.T) {
	opts, rest, err := parseGlobal([]string{"--cwd", `D:\Proj`, "--sync", "--job-timeout", "30", "--env", "A=1", "--history-dir", "/tmp/h", "dotnet", "build", "-c", "Release"})
	if err != nil {
		t.Fatal(err)
	}
	if opts.Cwd != `D:\Proj` || !opts.Sync || opts.JobTimeout != 30 || len(opts.Env) != 1 || opts.HistoryDir != "/tmp/h" {
		t.Fatalf("unexpected options: %+v", opts)
	}
	if strings.Join(rest, " ") != "dotnet build -c Release" {
		t.Fatalf("unexpected rest: %v", rest)
	}
	if _, _, err := parseGlobal([]string{"--bogus", "x"}); err == nil {
		t.Fatal("expected unknown option error")
	}
}

func TestApplyClientOutputPolicy_HeadTailTruncatesAndSavesHistoryLocally(t *testing.T) {
	dir := t.TempDir()
	opts := &GlobalOptions{HistoryDir: dir, MaxChars: 1024}
	// 120 lines of Chinese text, > 1024 Unicode characters.
	var sb strings.Builder
	for i := 1; i <= 120; i++ {
		sb.WriteString("输出行-")
		sb.WriteString(strings.Repeat("中", 12))
		sb.WriteByte('\n')
	}
	raw := sb.String() // 120 * 17 runes = 2040 runes
	data := map[string]any{
		"state": "exited", "exit_code": float64(0),
		"stdout": raw, "stderr": "", "filtered": false, "truncated": false,
	}
	if err := applyClientOutputPolicy(opts, data); err != nil {
		t.Fatal(err)
	}
	if !getBool(data, "truncated") || !getBool(data, "client_truncated") {
		t.Fatalf("expected client truncation, got %+v", data)
	}
	if getBool(data, "server_truncated") {
		t.Fatalf("server did not truncate")
	}
	if data["output_state"] != "truncated" {
		t.Fatalf("unexpected output_state: %v", data["output_state"])
	}
	if getNumberInt(data, "raw_chars") != 2040 {
		t.Fatalf("unexpected raw_chars: %v", data["raw_chars"])
	}
	stdout := getString(data, "stdout")
	if !strings.Contains(stdout, "[truncated: kept head ") || !strings.Contains(stdout, "omitted ") {
		t.Fatalf("expected transparent head+tail omission banner, got: %q", stdout)
	}
	hint := getString(data, "truncation_hint")
	if !strings.Contains(hint, "--full") || !strings.Contains(hint, "lsh history") || !strings.Contains(hint, "script") {
		t.Fatalf("truncation_hint missing expected guidance: %q", hint)
	}
	hash := getString(data, "history_id")
	if !isHistoryID(hash) || len(hash) != historyIDLength {
		t.Fatalf("bad history ID %q (want 22 base62 chars)", hash)
	}
	if _, ok := data["history_file"]; ok {
		t.Fatalf("full history file path must not be exposed to the model")
	}
	historyFile := filepath.Join(dir, hash)
	saved, err := os.ReadFile(historyFile)
	if err != nil {
		t.Fatal(err)
	}
	if string(saved) != raw {
		t.Fatalf("history file must contain the complete raw output (%d bytes saved, want %d)", len(saved), len(raw))
	}
	cmd := getString(data, "history_command")
	if !strings.Contains(cmd, "lsh history tail") || !strings.Contains(cmd, hash) {
		t.Fatalf("unexpected history_command: %q", cmd)
	}
	cmds, _ := data["history_commands"].(map[string]any)
	for _, mode := range []string{"cat", "grep", "head", "tail", "full"} {
		if s, _ := cmds[mode].(string); !strings.Contains(s, "lsh history "+mode) || !strings.Contains(s, hash) {
			t.Fatalf("history_commands[%s] missing or malformed: %q", mode, s)
		}
	}

	// --full disables client truncation completely.
	fullOpts := &GlobalOptions{HistoryDir: dir, MaxChars: 1024, FullOutput: true}
	fullData := map[string]any{
		"state": "exited", "exit_code": float64(0),
		"stdout": raw, "stderr": "", "filtered": false, "truncated": false,
	}
	if err := applyClientOutputPolicy(fullOpts, fullData); err != nil {
		t.Fatal(err)
	}
	if getBool(fullData, "truncated") || getBool(fullData, "client_truncated") || fullData["output_state"] != "full" || getString(fullData, "stdout") != raw {
		t.Fatalf("--full should return complete raw output without truncation: %+v", fullData)
	}
}

func TestApplyClientOutputPolicy_SmallOutputHasNoHistory_AndFilteredState(t *testing.T) {
	dir := t.TempDir()
	opts := &GlobalOptions{HistoryDir: dir, MaxChars: 1024}
	data := map[string]any{"stdout": "small output\n", "stderr": "", "filtered": false, "truncated": false}
	if err := applyClientOutputPolicy(opts, data); err != nil {
		t.Fatal(err)
	}
	if getBool(data, "truncated") || data["output_state"] != "full" {
		t.Fatalf("unexpected small output policy: %+v", data)
	}
	if _, ok := data["history_id"]; ok {
		t.Fatalf("small output should not create history")
	}
	if entries, _ := os.ReadDir(dir); len(entries) != 0 {
		t.Fatalf("history dir should stay empty for small output")
	}

	// Server already filtered the output, and the filtered result still exceeds cap -> filtered_truncated.
	bigFiltered := strings.Repeat("警告 x\n", 400) // 2000 runes
	data2 := map[string]any{"stdout": bigFiltered, "stderr": "", "filtered": true, "truncated": false}
	if err := applyClientOutputPolicy(opts, data2); err != nil {
		t.Fatal(err)
	}
	if data2["output_state"] != "filtered_truncated" || !getBool(data2, "filtered") {
		t.Fatalf("expected filtered_truncated, got %+v", data2)
	}
}

func TestParseGlobal_FirstCallViewOptions(t *testing.T) {
	opts, rest, err := parseGlobal([]string{"--tail", "80", "dotnet", "build"})
	if err != nil || opts.View.Mode != "tail" || opts.View.Lines != 80 || strings.Join(rest, " ") != "dotnet build" {
		t.Fatalf("tail view parse failed: %+v rest=%v err=%v", opts, rest, err)
	}
	opts, rest, err = parseGlobal([]string{"-E", "-i", "-C", "3", "--grep", "error CS\\d+", "dotnet", "build"})
	if err != nil || opts.View.Mode != "grep" || opts.View.Pattern != "error CS\\d+" || !opts.View.Regex || !opts.View.IgnoreCase || opts.View.Context != 3 || strings.Join(rest, " ") != "dotnet build" {
		t.Fatalf("grep view parse failed: %+v rest=%v err=%v", opts, rest, err)
	}
	opts, rest, err = parseGlobal([]string{"--view", "fuzzy:failed tests and errors", "dotnet", "test"})
	if err != nil || opts.View.Mode != "fuzzy" || opts.View.Fuzzy != "failed tests and errors" || strings.Join(rest, " ") != "dotnet test" {
		t.Fatalf("fuzzy view parse failed: %+v rest=%v err=%v", opts, rest, err)
	}
	opts, _, err = parseGlobal([]string{"--view", "tail:25", "echo", "hi"})
	if err != nil || opts.View.Mode != "tail" || opts.View.Lines != 25 {
		t.Fatalf("--view tail:25 parse failed: %+v err=%v", opts, err)
	}
	if _, _, err := parseGlobal([]string{"--tail", "5", "--head", "5", "echo", "hi"}); err == nil {
		t.Fatal("expected error when multiple view options are given")
	}
	if _, _, err := parseGlobal([]string{"--view", "bogus:x", "echo", "hi"}); err == nil {
		t.Fatal("expected error for unknown view mode")
	}
	if _, _, err := parseGlobal([]string{"-E", "echo", "hi"}); err == nil {
		t.Fatal("expected error when -E is used without a view")
	}
}

func TestFirstCallView_TailHeadGrepFuzzy_NoSecondCall(t *testing.T) {
	var lines []string
	for i := 1; i <= 120; i++ {
		switch {
		case i == 42:
			lines = append(lines, "line-042 ERROR failed test_alpha: expected 42 actual 41")
		case i == 77:
			lines = append(lines, "WARNING CS8618 non-nullable field _name is uninitialized")
		default:
			lines = append(lines, "noise line "+strings.Repeat("x", 20))
		}
	}
	raw := strings.Join(lines, "\r\n") + "\r\n"
	baseData := func() map[string]any {
		return map[string]any{"stdout": raw, "stderr": "", "filtered": false, "truncated": false, "exit_code": float64(1), "state": "exited"}
	}

	// --tail 3: one invocation returns last 3 lines, full output saved locally for optional drill-down.
	dir := t.TempDir()
	opts := &GlobalOptions{HistoryDir: dir, MaxChars: 1024, View: ViewOptions{Mode: "tail", Lines: 3, Context: -1}}
	data := baseData()
	if err := applyClientOutputPolicy(opts, data); err != nil {
		t.Fatal(err)
	}
	if !getBool(data, "view_applied") || data["view_mode"] != "tail" || data["output_state"] != "filtered" || getBool(data, "truncated") {
		t.Fatalf("unexpected tail view fields: %+v", data)
	}
	stdout := getString(data, "stdout")
	if !strings.Contains(stdout, "noise line") || strings.Count(strings.TrimRight(stdout, "\n"), "\n") != 2 {
		t.Fatalf("tail view should contain exactly 3 lines, got %q", stdout)
	}
	if getString(data, "history_id") == "" || !strings.Contains(getString(data, "history_view_command"), "history tail -n 3") {
		t.Fatalf("tail view should still save history and pre-fill history_view_command: %+v", data)
	}

	// --head 2
	opts = &GlobalOptions{HistoryDir: dir, View: ViewOptions{Mode: "head", Lines: 2, Context: -1}}
	data = baseData()
	if err := applyClientOutputPolicy(opts, data); err != nil {
		t.Fatal(err)
	}
	if got := strings.Count(strings.TrimRight(getString(data, "stdout"), "\n"), "\n"); got != 1 {
		t.Fatalf("head view should return 2 lines, got %q", getString(data, "stdout"))
	}

	// --grep "CS8618" -C 1: one invocation returns the matching warning + context lines with line numbers.
	opts = &GlobalOptions{HistoryDir: dir, MaxChars: 1024, View: ViewOptions{Mode: "grep", Pattern: "CS8618", Context: 1}}
	data = baseData()
	if err := applyClientOutputPolicy(opts, data); err != nil {
		t.Fatal(err)
	}
	stdout = getString(data, "stdout")
	if !strings.Contains(stdout, "77: WARNING CS8618") || !strings.Contains(stdout, "76- noise line") || !strings.Contains(stdout, "78- noise line") || strings.Contains(stdout, "line-042") {
		t.Fatalf("grep view output unexpected: %q", stdout)
	}
	view := getMap(data, "view")
	if getNumberInt(view, "matched_lines") != 1 || getBool(data, "truncated") {
		t.Fatalf("grep view meta unexpected: %+v / %+v", view, data)
	}
	if !strings.Contains(getString(data, "history_view_command"), "history grep -C 1 'CS8618'") {
		t.Fatalf("history_view_command missing grep prefill: %q", getString(data, "history_view_command"))
	}
	if strings.Contains(getString(data, "history_view_command"), dir) || strings.Contains(getString(data, "history_view_command"), string(filepath.Separator)) {
		t.Fatalf("history commands must reference only the history ID, not a filesystem path: %q", getString(data, "history_view_command"))
	}

	// --fuzzy "failed test errors": deterministic fuzzy search ranks the ERROR line and returns it in the first call.
	opts = &GlobalOptions{HistoryDir: dir, MaxChars: 1024, View: ViewOptions{Mode: "fuzzy", Fuzzy: "failed test errors", Context: 1}}
	data = baseData()
	if err := applyClientOutputPolicy(opts, data); err != nil {
		t.Fatal(err)
	}
	stdout = getString(data, "stdout")
	if !strings.Contains(stdout, "42: line-042 ERROR failed test_alpha") || !strings.Contains(stdout, "41- noise line") || !strings.Contains(stdout, "43- noise line") {
		t.Fatalf("fuzzy view should surface the failure line with context, got %q", stdout)
	}
	view = getMap(data, "view")
	if view["mode"] != "fuzzy" || getNumberInt(view, "returned_matches") != 1 {
		t.Fatalf("fuzzy view meta unexpected: %+v", view)
	}
	if !strings.Contains(getString(data, "history_view_command"), "history grep") {
		t.Fatalf("fuzzy view should prefill history_view_command: %q", getString(data, "history_view_command"))
	}

	// --grep regex with ignore-case
	opts = &GlobalOptions{HistoryDir: dir, View: ViewOptions{Mode: "grep", Pattern: `warning cs\d+`, Regex: true, IgnoreCase: true, Context: 0}}
	data = baseData()
	if err := applyClientOutputPolicy(opts, data); err != nil {
		t.Fatal(err)
	}
	if !strings.Contains(getString(data, "stdout"), "77: WARNING CS8618") {
		t.Fatalf("regex ignore-case grep view failed: %q", getString(data, "stdout"))
	}
}

func getNumberInt(m map[string]any, key string) int {
	if f, ok := getNumber(m, key); ok {
		return int(f)
	}
	return 0
}

func TestLocalHistoryCommands_ReadHeadTailGrepCatFullWithoutNetwork(t *testing.T) {
	dir := t.TempDir()
	opts := &GlobalOptions{HistoryDir: dir, TextMode: false}
	text := "line-001 alpha\nline-002 beta\nline-003 ERROR gamma\nline-004 delta\nline-005 epsilon\n"
	hash, path, err := saveHistory(dir, text)
	if err != nil {
		t.Fatal(err)
	}

	if code := localHistoryQuery(opts, "tail", []string{"-n", "2", hash}); code != 0 {
		t.Fatalf("tail exit=%d", code)
	}
	if code := localHistoryQuery(opts, "head", []string{"-n", "1", hash}); code != 0 {
		t.Fatalf("head exit=%d", code)
	}
	if code := localHistoryQuery(opts, "grep", []string{"-C", "1", "ERROR", hash}); code != 0 {
		t.Fatalf("grep exit=%d", code)
	}
	if code := localHistoryQuery(opts, "cat", []string{"--offset", "1", "--lines", "2", hash}); code != 0 {
		t.Fatalf("cat exit=%d", code)
	}
	if code := localHistoryQuery(opts, "full", []string{hash}); code != 0 {
		t.Fatalf("full exit=%d", code)
	}
	if code := localHistoryList(opts, nil); code != 0 {
		t.Fatalf("list exit=%d", code)
	}

	// Missing file returns an APIError-coded failure without network access.
	if code := localHistoryQuery(opts, "full", []string{strings.Repeat("0", 22)}); code == 0 {
		t.Fatalf("expected non-zero exit for missing history file")
	}

	// Direct command detection: hash in args maps to local history.
	if ref, ok := scanHistoryRef([]string{"-C", "1", "ERROR", hash}); !ok || ref != hash {
		t.Fatalf("scanHistoryRef failed: %q %v", ref, ok)
	}
	if _, ok := scanHistoryRef([]string{"-C", "1", "ERROR", `C:\work\a.txt`}); ok {
		t.Fatalf("normal path must not be treated as history")
	}
	// A 6-character file name matches the base62 shape but must not resolve unless it exists in history.
	if _, ok := scanExistingHistoryRef(dir, []string{"README"}); ok {
		t.Fatalf("non-history 6-char arg must not be treated as history")
	}
	if ref, ok := scanExistingHistoryRef(dir, []string{"-C", "1", "ERROR", hash}); !ok || ref != hash {
		t.Fatalf("scanExistingHistoryRef should find saved history ID %q: got %q %v", hash, ref, ok)
	}
	if _, err := os.Stat(path); err != nil {
		t.Fatalf("history file missing: %v", err)
	}
}

func TestCheckEvaluation_AllPassAndFailures(t *testing.T) {
	exit2 := 2
	wantOut := "Subtotal: 300.00\nTotal: 291.60"
	cases := []CheckCase{
		{Name: "text", Args: []string{"100", "3"}, Stdout: &wantOut, StderrEmpty: true},
		{Name: "json", Args: []string{"--json", "100"}, JSON: map[string]any{"total": float64(291.6)}},
		{Name: "invalid", Args: []string{"bad"}, Exit: &exit2, StdoutEmpty: true, StderrNonEmpty: true},
	}
	outcomes := []checkRawOutcome{
		{Index: 0, ExitCode: 0, Stdout: "Subtotal: 300.00\r\nTotal: 291.60\r\n", Stderr: ""},
		{Index: 1, ExitCode: 0, Stdout: `{"total": 291.60}` + "\n", Stderr: ""},
		{Index: 2, ExitCode: 2, Stdout: "", Stderr: "invalid input\n"},
	}
	rep := evaluateCheckOutcomes(cases, outcomes)
	if !rep.AllPass || rep.Passed != 3 || rep.Total != 3 {
		t.Fatalf("expected PASS 3/3, got %+v", rep)
	}
	if got := formatCheckReport(rep); got != "PASS 3/3\n" {
		t.Fatalf("unexpected pass report: %q", got)
	}

	// Failure case: string instead of JSON number + wrong exit code
	outcomes[1].Stdout = `{"total": "291.60"}`
	outcomes[2].ExitCode = 1
	outcomes[2].Stderr = ""
	rep2 := evaluateCheckOutcomes(cases, outcomes)
	if rep2.AllPass || rep2.Passed != 1 || len(rep2.Failures) != 2 {
		t.Fatalf("expected 2 failures, got %+v", rep2)
	}
	txt := formatCheckReport(rep2)
	if !strings.Contains(txt, "FAIL 2/3") || !strings.Contains(txt, "json.total") || !strings.Contains(txt, "exit=1 want=2") {
		t.Fatalf("unexpected failure report:\n%s", txt)
	}
}

func TestBatchParsingAndSmartBuildSummary(t *testing.T) {
	steps, err := parseBatchSteps(`[{"op":"ctx"},{"op":"write","path":"a.cs","content":"x"}]`)
	if err != nil || len(steps) != 2 || steps[0].Op != "ctx" || steps[1].Path != "a.cs" {
		t.Fatalf("array batch parse failed: %+v err=%v", steps, err)
	}
	steps2, err := parseBatchSteps(`{"steps":[{"op":"run","cmd":["dotnet","build"]}]}`)
	if err != nil || len(steps2) != 1 || steps2[0].Op != "run" {
		t.Fatalf("object wrapper batch parse failed: %+v err=%v", steps2, err)
	}
}

func TestCtxPriorityAndRmFlags(t *testing.T) {
	if ctxFilePriority("README.md") >= ctxFilePriority("src/App.csproj") || ctxFilePriority("src/App.csproj") >= ctxFilePriority("src/Program.cs") {
		t.Fatalf("unexpected ctx priority order")
	}
	if isCtxTextCandidate("bin/app.dll") || isCtxTextCandidate(".env") || !isCtxTextCandidate("src/Program.cs") {
		t.Fatalf("unexpected ctx text candidate detection")
	}
	if got := addLineNumbers("a\nb\n", 10); got != "10|a\n11|b\n" {
		t.Fatalf("unexpected addLineNumbers: %q", got)
	}
	// Verify rm flag parser accepts -r / -rf / --recursive / --force
	fs := newFlagSet("rm")
	_ = fs.Bool("permanent", false, "")
	_ = fs.Bool("r", false, "")
	_ = fs.Bool("R", false, "")
	_ = fs.Bool("recursive", false, "")
	_ = fs.Bool("f", false, "")
	_ = fs.Bool("force", false, "")
	_ = fs.Bool("rf", false, "")
	_ = fs.Bool("fr", false, "")
	if err := parseFlags(fs, []string{"tmpcheck", "--recursive", "-f"}); err != nil {
		t.Fatalf("rm should accept --recursive -f: %v", err)
	}
	if fs.NArg() != 1 || fs.Arg(0) != "tmpcheck" {
		t.Fatalf("unexpected rm args: %v", fs.Args())
	}
}

func TestBatchDSL_RejectsWriteEditCheckAndInlineSemicolon(t *testing.T) {
	// Standalone @write block must produce a SINGLE preflight error (no cascading body/@end errors).
	_, err := parseBatchInput("@write a.txt\nhello\nworld\n@end\n")
	if err == nil || !strings.Contains(err.Error(), "1 error(s)") || !strings.Contains(err.Error(), "@write is not supported") || strings.Contains(err.Error(), "expected @directive") {
		t.Fatalf("expected single consolidated error for @write block, got: %v", err)
	}

	// Batch is single-line read/exec only: @write/@edit/@end/@check/@rm/@mkdir must fail preflight cleanly.
	_, err = parseBatchInput("@write a.txt\nhi\n@end\n@edit b.txt\n@check\n@rm c.txt\n@mkdir d\n")
	if err == nil || !strings.Contains(err.Error(), "@write is not supported") || !strings.Contains(err.Error(), "@edit is not supported") || !strings.Contains(err.Error(), "@check is not supported") {
		t.Fatalf("expected batch preflight to reject mutation/block directives, got: %v", err)
	}

	// Inline `; @directive` chaining must be rejected with clear guidance.
	_, err = parseBatchInput("@which python; @stat foo.txt; @ls .\n")
	if err == nil || !strings.Contains(err.Error(), "multiple @directives on one line") || !strings.Contains(err.Error(), "@stat") {
		t.Fatalf("expected inline semicolon directive error, got: %v", err)
	}

	// UTF-8 BOM at start of piped PowerShell batch input should be stripped transparently.
	steps, err := parseBatchInput("\uFEFF@ls .\n@stat README.md\n")
	if err != nil || len(steps) != 2 || steps[0].Op != "ls" || steps[1].Op != "stat" {
		t.Fatalf("expected BOM-prefixed batch script to parse cleanly, got steps=%+v err=%v", steps, err)
	}
}

func TestMapSymbolsAndErrorLocations(t *testing.T) {
	cs := []string{
		"namespace Demo;",
		"public sealed class Calc",
		"{",
		"    public static decimal Compute(decimal a, int b)",
		"    {",
		"        if (b < 0) return 0;",
		"        return a * b;",
		"    }",
		"}",
	}
	syms := extractFileSymbols("Calc.cs", cs)
	if len(syms) != 3 || syms[0].Line != 1 || syms[1].Line != 2 || syms[2].Line != 4 {
		t.Fatalf("unexpected C# symbols: %+v", syms)
	}
	errOut := "src/DevTask/Program.cs(42,5): error CS1002: ; expected\nclient/lmcp/batch.go:120:14: undefined: foo\nFile \"app.py\", line 18, in <module>\n"
	locs := extractErrorLocations(errOut, 5)
	if len(locs) != 3 || locs[0].File != "src/DevTask/Program.cs" || locs[0].Line != 42 || locs[1].Line != 120 || locs[2].Line != 18 {
		t.Fatalf("unexpected error locations: %+v", locs)
	}
}

func TestBatchSliceAndGrepParity(t *testing.T) {
	target := extractBuiltTargetFromOutput("  DevTask -> C:\\work\\src\\DevTask\\bin\\Release\\net8.0\\DevTask.dll\r\n")
	if len(target) != 2 || target[0] != "dotnet" || !strings.HasSuffix(target[1], "DevTask.dll") {
		t.Fatalf("unexpected built target: %+v", target)
	}

	fp, st, en, ok := parsePathLineSlice(`C:\work\App.cs:10-80`)
	if !ok || fp != `C:\work\App.cs` || st != 10 || en != 80 {
		t.Fatalf("unexpected slice parse: %q %d %d %v", fp, st, en, ok)
	}
	fp2, st2, en2, ok2 := parsePathLineSlice(`src/A.cs:25-`)
	if !ok2 || fp2 != "src/A.cs" || st2 != 25 || en2 != 0 {
		t.Fatalf("unexpected open-end slice parse: %q %d %d %v", fp2, st2, en2, ok2)
	}

	steps2, err := parseBatchInput("@cat src/A.cs:1-20\n@grep -C 2 PublishVmat src/Vizra.Runtime\n")
	if err != nil {
		t.Fatalf("expected @cat and @grep -C to parse, got %v", err)
	}
	if len(steps2) != 2 || steps2[1].Op != "grep" || steps2[1].Context != 2 || steps2[1].Pattern != "PublishVmat" || steps2[1].Root != "src/Vizra.Runtime" {
		t.Fatalf("unexpected parsed steps2: %+v", steps2)
	}

	// Parity checks: -- terminator, @find, @grep -i -F -e, -n without swallowing regex pattern, split :slice merge
	fs := newFlagSet("grep")
	_ = fs.Bool("E", false, "")
	if err := parseFlags(fs, []string{"-E", "--", "-foo", "dir"}); err != nil {
		t.Fatalf("parseFlags with -- -foo failed: %v", err)
	}
	if fs.NArg() != 2 || fs.Arg(0) != "-foo" || fs.Arg(1) != "dir" {
		t.Fatalf("unexpected args after --: %v", fs.Args())
	}
	merged := mergeSplitPathSlices([]string{"src/App.cs", ":10-20"})
	if len(merged) != 1 || merged[0] != "src/App.cs:10-20" {
		t.Fatalf("mergeSplitPathSlices failed: %v", merged)
	}
	steps3, err := parseBatchInput("@find *.cs src\n@grep -i -F -e -foo src\n@grep -n \"^#\" src\n")
	if err != nil {
		t.Fatalf("parseBatchInput @find/@grep parity failed: %v", err)
	}
	if len(steps3) != 3 || steps3[0].Op != "find" || steps3[0].Pattern != "*.cs" || steps3[1].Pattern != "-foo" || !steps3[1].IgnoreCase || steps3[1].Regex {
		t.Fatalf("unexpected parity steps3: %+v", steps3)
	}
	if steps3[2].Pattern != "^#" || steps3[2].Root != "src" || !steps3[2].Regex {
		t.Fatalf("@grep -n should not swallow regex pattern: %+v", steps3[2])
	}
}

func TestLocalBackendFsGrepEditAndExitCode(t *testing.T) {
	dir := t.TempDir()
	c := NewLocalClient(dir, false, false)

	// Write LF file
	wRes, err := callData(c, "POST", "/api/v1/fs/write", map[string]any{
		"path":    "sample.txt",
		"content": "line1\n  --flag-target\nline3\nalpha beta\n",
	})
	if err != nil || getString(wRes, "path") == "" {
		t.Fatalf("local write failed: %v", err)
	}
	raw, err := os.ReadFile(filepath.Join(dir, "sample.txt"))
	if err != nil || strings.Contains(string(raw), "\r\n") {
		t.Fatalf("expected LF preserved on new file, got %q err=%v", string(raw), err)
	}

	// Grep with context_lines=1 and leading-dash pattern
	gRes, err := callData(c, "POST", "/api/v1/fs/grep", map[string]any{
		"root":          ".",
		"pattern":       "--flag-target",
		"is_regex":      false,
		"context_lines": 1,
	})
	if err != nil {
		t.Fatalf("local grep failed: %v", err)
	}
	matches, _ := gRes["matches"].([]any)
	if len(matches) != 1 {
		t.Fatalf("expected 1 grep match, got %d (%v)", len(matches), gRes)
	}
	m0, _ := matches[0].(map[string]any)
	if before, _ := m0["context_before"].([]any); len(before) != 1 {
		t.Fatalf("expected context_before=1, got %v", m0["context_before"])
	}

	// Edit fuzzy indentation match
	_, err = callData(c, "POST", "/api/v1/fs/edit", map[string]any{
		"path":       "sample.txt",
		"mode":       "replace",
		"old_string": "--flag-target",
		"new_string": "--flag-updated",
	})
	if err != nil {
		t.Fatalf("local fuzzy edit failed: %v", err)
	}

	// Edit miss returns nearby_context
	_, err = callData(c, "POST", "/api/v1/fs/edit", map[string]any{
		"path":       "sample.txt",
		"mode":       "replace",
		"old_string": "alpha betaX",
		"new_string": "ALPHA",
	})
	if err == nil {
		t.Fatalf("expected edit miss error")
	}
	if apiErr, ok := err.(*APIError); !ok || !strings.Contains(string(apiErr.Details), "nearby_context") {
		t.Fatalf("expected nearby_context on edit miss, got %v", err)
	}

	// Shell exit code propagation
	exitCmd := "cmd /c exit 7"
	if runtime.GOOS != "windows" {
		exitCmd = "exit 7"
	}
	sRes, err := callData(c, "POST", "/api/v1/shell/exec", map[string]any{
		"command": exitCmd,
		"cwd":     dir,
	})
	if err != nil {
		t.Fatalf("local shell exec failed: %v", err)
	}
	if code, ok := getNumber(sRes, "exit_code"); !ok || int(code) != 7 {
		t.Fatalf("expected exit_code 7, got %v (%v)", code, sRes)
	}
}

func TestBatchCwdPropagationAndGrepLimit(t *testing.T) {
	// Verify @grep -n 40 -g "*.cs" -E parses limit/glob and preserves regex escapes like Flush\( inside double quotes.
	steps, err := parseBatchDSL(`@grep -n 40 -g "*.cs" -E "PublishVmat|Flush\(" src`)
	if err != nil {
		t.Fatalf("parseBatchDSL failed: %v", err)
	}
	if len(steps) != 1 || steps[0].Op != "grep" || steps[0].Limit != 40 || steps[0].Glob != "*.cs" || steps[0].Pattern != `PublishVmat|Flush\(` || steps[0].Root != "src" {
		t.Fatalf("unexpected parsed @grep step: %+v", steps)
	}

	// Verify batch steps resolve relative paths against opts.Cwd even when process cwd is elsewhere.
	dir := t.TempDir()
	sub := filepath.Join(dir, "sub")
	if err := os.MkdirAll(sub, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(sub, "hello.txt"), []byte("line1\nPublishVmat here\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	c := &Client{Local: true, TextMode: true}
	opts := &GlobalOptions{Cwd: dir}
	script := "@ls sub\n@cat sub/hello.txt:1-2\n@grep -n 5 -E \"PublishVmat\" sub\n"
	parsed, err := parseBatchInput(script)
	if err != nil {
		t.Fatalf("parseBatchInput: %v", err)
	}
	results, allOK := executeBatch(c, opts, parsed)
	if !allOK {
		t.Fatalf("expected batch with opts.Cwd to succeed, got: %+v", results)
	}
	if len(results) != 3 || !strings.Contains(results[0].Output, "hello.txt") || !strings.Contains(results[1].Output, "PublishVmat here") || !strings.Contains(results[2].Output, "PublishVmat here") {
		t.Fatalf("unexpected batch outputs: %+v", results)
	}
}

func TestBuiltinStatWhichSysinfoAndLsDepth(t *testing.T) {
	dir := t.TempDir()
	nested := filepath.Join(dir, "sub", "nested")
	if err := os.MkdirAll(nested, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "sub", "a.txt"), []byte("hello\nworld\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(nested, "c.txt"), []byte("hello\nworld\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	c := &Client{Local: true, TextMode: true}
	opts := &GlobalOptions{Cwd: dir}

	script := strings.Join([]string{
		"@stat sub/a.txt sub/nested/c.txt",
		"@ls sub --depth 1",
		"@which cmd",
		"@sysinfo",
	}, "\n")

	steps, err := parseBatchInput(script)
	if err != nil {
		t.Fatalf("parseBatchInput failed: %v", err)
	}
	results, allOK := executeBatch(c, opts, steps)
	if !allOK {
		t.Fatalf("expected all builtin batch steps to succeed, got: %+v", results)
	}
	if len(results) != 4 {
		t.Fatalf("expected 4 results, got %d", len(results))
	}
	if !strings.Contains(results[0].Output, "2L") {
		t.Fatalf("expected stat to report 2L, got %q", results[0].Output)
	}
	if !strings.Contains(results[1].Output, "a.txt") || strings.Contains(results[1].Output, "c.txt") {
		t.Fatalf("expected @ls sub --depth 1 to show depth-1 only, got %q", results[1].Output)
	}
	if !strings.Contains(strings.ToLower(results[2].Output), "cmd") {
		t.Fatalf("expected @which cmd to resolve, got %q", results[2].Output)
	}
	if !strings.Contains(results[3].Output, "cores=") {
		t.Fatalf("expected @sysinfo to report cores, got %q", results[3].Output)
	}
}

func TestLocalTreeFindAndBatchPreflight(t *testing.T) {
	dir := t.TempDir()
	sub := filepath.Join(dir, "src", "web")
	if err := os.MkdirAll(sub, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "README.md"), []byte("hi"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(sub, "BridgeWebApp.cs"), []byte("class BridgeWebApp {}"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(sub, "BridgeWebApp.Designer.cs"), []byte("class D {}"), 0o644); err != nil {
		t.Fatal(err)
	}

	c := NewLocalClient(dir, false, false)

	// 1. tree
	treeData, err := callData(c, "POST", "/api/v1/fs/tree", map[string]any{"path": "."})
	if err != nil {
		t.Fatalf("tree failed: %v", err)
	}
	treeStr := getString(treeData, "tree")
	if !strings.Contains(treeStr, "src/") || !strings.Contains(treeStr, "BridgeWebApp.cs") || !strings.Contains(treeStr, "README.md") {
		t.Fatalf("unexpected tree output: %q", treeStr)
	}

	dirsOnly, err := callData(c, "POST", "/api/v1/fs/tree", map[string]any{"path": ".", "dirs_only": true})
	if err != nil {
		t.Fatalf("tree dirs_only failed: %v", err)
	}
	if strings.Contains(getString(dirsOnly, "tree"), "README.md") {
		t.Fatalf("dirs_only should omit files: %q", getString(dirsOnly, "tree"))
	}

	// 2. find fuzzy + exclude_globs
	findData, err := callData(c, "POST", "/api/v1/fs/find", map[string]any{
		"path":          ".",
		"fuzzy":         "bridgeweb",
		"exclude_globs": []any{"*.Designer.cs"},
	})
	if err != nil {
		t.Fatalf("find fuzzy failed: %v", err)
	}
	matches, _ := findData["matches"].([]any)
	if len(matches) != 1 {
		t.Fatalf("expected 1 match, got %d (%v)", len(matches), findData)
	}
	m0, _ := matches[0].(map[string]any)
	if getString(m0, "relative_path") != "src/web/BridgeWebApp.cs" {
		t.Fatalf("unexpected match: %v", m0)
	}

	// 3. find type=dir max_depth=1
	dirFind, err := callData(c, "POST", "/api/v1/fs/find", map[string]any{
		"path":      ".",
		"type":      "dir",
		"max_depth": 1,
	})
	if err != nil {
		t.Fatalf("find dir failed: %v", err)
	}
	dirMatches, _ := dirFind["matches"].([]any)
	if len(dirMatches) != 1 {
		t.Fatalf("expected 1 dir match, got %d (%v)", len(dirMatches), dirFind)
	}

	// 4. batch DSL @tree
	steps, err := parseBatchInput("@tree . --depth 2\n@find *.md\n")
	if err != nil {
		t.Fatalf("parseBatchInput failed: %v", err)
	}
	results, allOK := executeBatch(c, &GlobalOptions{Cwd: dir}, steps)
	if !allOK || len(results) != 2 || !strings.Contains(results[0].Output, "src/") || !strings.Contains(results[1].Output, "README.md") {
		t.Fatalf("unexpected batch results: ok=%v res=%+v", allOK, results)
	}

	// 5. batch DSL full preflight reports multiple unknown directives with suggestions
	_, err = parseBatchInput("@fnd *.cs\n@tre .\n")
	if err == nil || !strings.Contains(err.Error(), "2 error(s)") || !strings.Contains(err.Error(), "@find") || !strings.Contains(err.Error(), "@tree") {
		t.Fatalf("expected preflight to report both unknown directives with suggestions, got: %v", err)
	}
}

func TestBatchFindFlagsAndGrepFilesOnly(t *testing.T) {
	dir := t.TempDir()
	sub := filepath.Join(dir, "src", "web")
	if err := os.MkdirAll(sub, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "AGENT_USAGE.md"), []byte("hello AGENT_USAGE\nsecond AGENT_USAGE\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(sub, "BridgeWebApp.cs"), []byte("class BridgeWebApp {}\n// AGENT_USAGE\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(sub, "BridgeWebApp.Designer.cs"), []byte("class D {}\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	c := NewLocalClient(dir, false, false)

	script := strings.Join([]string{
		"@find --fuzzy AGENT -t file -d 2 .",
		"@find --fuzzy bridgeweb -t file -d 3 --exclude *.Designer.cs .",
		"@grep -l -F AGENT_USAGE .",
		"@grep --files-with-matches -i bridgewebapp .",
	}, "\n")
	steps, err := parseBatchInput(script)
	if err != nil {
		t.Fatalf("parseBatchInput failed: %v", err)
	}
	if len(steps) != 4 {
		t.Fatalf("expected 4 steps, got %d", len(steps))
	}
	if steps[0].Fuzzy != "AGENT" || steps[0].Type != "file" || steps[0].Depth != 2 || steps[0].Root != "." {
		t.Fatalf("unexpected @find step[0]: %+v", steps[0])
	}
	if !steps[2].FilesOnly || steps[2].Regex || steps[2].Pattern != "AGENT_USAGE" || steps[2].Root != "." {
		t.Fatalf("unexpected @grep step[2]: %+v", steps[2])
	}

	results, allOK := executeBatch(c, &GlobalOptions{Cwd: dir}, steps)
	if !allOK {
		t.Fatalf("batch failed: %+v", results)
	}
	if strings.TrimSpace(results[0].Output) != "AGENT_USAGE.md" {
		t.Fatalf("step[0] @find fuzzy unexpected output: %q", results[0].Output)
	}
	if strings.TrimSpace(results[1].Output) != "src/web/BridgeWebApp.cs" {
		t.Fatalf("step[1] @find exclude unexpected output: %q", results[1].Output)
	}
	out2 := strings.TrimSpace(results[2].Output)
	if !strings.Contains(out2, "AGENT_USAGE.md") || !strings.Contains(out2, "src/web/BridgeWebApp.cs") || strings.Contains(out2, ":") {
		t.Fatalf("step[2] @grep -l should output unique file paths only, got: %q", out2)
	}
	if strings.Count(out2, "AGENT_USAGE.md") != 1 {
		t.Fatalf("step[2] @grep -l should deduplicate files, got: %q", out2)
	}
	if strings.TrimSpace(results[3].Output) != "src/web/BridgeWebApp.cs" {
		t.Fatalf("step[3] @grep --files-with-matches unexpected output: %q", results[3].Output)
	}
}

func TestPatchCommandCheckApplyReverseAndAtomicReject(t *testing.T) {
	dir := t.TempDir()
	aPath := filepath.Join(dir, "hello.txt")
	bPath := filepath.Join(dir, "second.txt")
	origA := "line1\nline2\nline3\n"
	origB := "alpha\nbeta\n"
	if err := os.WriteFile(aPath, []byte(origA), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(bPath, []byte(origB), 0o644); err != nil {
		t.Fatal(err)
	}

	goodPatch := filepath.Join(dir, "good.diff")
	diffText := strings.Join([]string{
		"--- a/hello.txt",
		"+++ b/hello.txt",
		"@@ -1,3 +1,3 @@",
		" line1",
		"-line2",
		"+line2-updated",
		" line3",
		"",
	}, "\n")
	if err := os.WriteFile(goodPatch, []byte(diffText), 0o644); err != nil {
		t.Fatal(err)
	}

	c := NewLocalClient(dir, false, true)
	opts := &GlobalOptions{Cwd: dir, TextMode: true}

	// 1. Dry-run succeeds without modifying disk.
	if code := cmdPatch(c, opts, []string{"--dry-run", "-f", goodPatch}); code != 0 {
		t.Fatalf("patch --dry-run failed: exit=%d", code)
	}
	got, _ := os.ReadFile(aPath)
	if string(got) != origA {
		t.Fatalf("dry-run modified file: %q", string(got))
	}

	// 2. Apply succeeds and updates hello.txt.
	if code := cmdPatch(c, opts, []string{"-f", goodPatch}); code != 0 {
		t.Fatalf("patch apply failed: exit=%d", code)
	}
	got, _ = os.ReadFile(aPath)
	if strings.ReplaceAll(string(got), "\r\n", "\n") != "line1\nline2-updated\nline3\n" {
		t.Fatalf("unexpected patched content: %q", string(got))
	}

	// 3. Reverse (-R) restores original content.
	if code := cmdPatch(c, opts, []string{"-R", "-f", goodPatch}); code != 0 {
		t.Fatalf("patch -R failed: exit=%d", code)
	}
	got, _ = os.ReadFile(aPath)
	if strings.ReplaceAll(string(got), "\r\n", "\n") != origA {
		t.Fatalf("reverse patch did not restore original: %q", string(got))
	}

	// 4. Atomic rejection: hunk 1 valid on hello.txt, hunk 2 invalid on second.txt -> neither file modified.
	badPatch := filepath.Join(dir, "bad.diff")
	badDiff := strings.Join([]string{
		"--- a/hello.txt",
		"+++ b/hello.txt",
		"@@ -1,3 +1,3 @@",
		" line1",
		"-line2",
		"+line2-should-not-apply",
		" line3",
		"--- a/second.txt",
		"+++ b/second.txt",
		"@@ -1,2 +1,2 @@",
		" alpha",
		"-NO_SUCH_LINE",
		"+gamma",
		"",
	}, "\n")
	if err := os.WriteFile(badPatch, []byte(badDiff), 0o644); err != nil {
		t.Fatal(err)
	}
	if code := cmdPatch(c, opts, []string{"-f", badPatch}); code == 0 {
		t.Fatalf("expected bad multi-file patch to fail")
	}
	got, _ = os.ReadFile(aPath)
	if strings.ReplaceAll(string(got), "\r\n", "\n") != origA {
		t.Fatalf("atomic rejection failed: hello.txt was partially modified: %q", string(got))
	}
}

func TestBatchRunViewAndFullFlags(t *testing.T) {
	dir := t.TempDir()
	histDir := filepath.Join(dir, "hist")
	c := NewLocalClient(dir, false, true)
	opts := &GlobalOptions{Cwd: dir, TextMode: true, HistoryDir: histDir}

	rowGen := `1..12 | ForEach-Object { "row-$_" }`
	longGen := `1..12 | ForEach-Object { "long-output-line-number-$_-padding-text" }`
	if runtime.GOOS != "windows" {
		rowGen = `for i in $(seq 1 12); do echo "row-$i"; done`
		longGen = `for i in $(seq 1 12); do echo "long-output-line-number-$i-padding-text"; done`
	}
	script := strings.Join([]string{
		`@run --tail 3 ` + rowGen,
		`@run --grep "row-1[0-2]" ` + rowGen,
		`@run --max-chars 60 ` + longGen,
		`@run --full --max-chars 60 ` + longGen,
		`@run -F --grep "row-1[0-2]" ` + rowGen,
	}, "\n")

	steps, err := parseBatchInput(script)
	if err != nil {
		t.Fatalf("parseBatchInput failed: %v", err)
	}
	if len(steps) != 5 {
		t.Fatalf("expected 5 steps, got %d", len(steps))
	}
	if steps[0].ViewOpts == nil || steps[0].ViewOpts.Mode != "tail" || steps[0].ViewOpts.Lines != 3 {
		t.Fatalf("expected step[0] tail=3, got %+v", steps[0].ViewOpts)
	}
	if steps[1].ViewOpts == nil || steps[1].ViewOpts.Mode != "grep" || steps[1].ViewOpts.Pattern != "row-1[0-2]" || steps[1].ViewOpts.Fixed {
		t.Fatalf("expected step[1] default-regex grep=row-1[0-2], got %+v", steps[1].ViewOpts)
	}
	if steps[2].MaxChars != 60 || steps[2].Full {
		t.Fatalf("unexpected step[2]: %+v", steps[2])
	}
	if !steps[3].Full {
		t.Fatalf("expected step[3].Full=true, got %+v", steps[3])
	}
	if steps[4].ViewOpts == nil || !steps[4].ViewOpts.Fixed {
		t.Fatalf("expected step[4] Fixed=true, got %+v", steps[4].ViewOpts)
	}

	results, allOK := executeBatch(c, opts, steps)
	if !allOK {
		t.Fatalf("expected all @run steps to succeed, got: %+v", results)
	}

	// Step 0: --tail 3
	if !strings.Contains(results[0].Output, "row-12") || strings.Contains(results[0].Output, "row-1\n") {
		t.Fatalf("unexpected --tail 3 output: %q", results[0].Output)
	}
	if !strings.Contains(results[0].Summary, "stdout:12L, stderr:0L") || !strings.Contains(results[0].Summary, "view:tail") {
		t.Fatalf("unexpected --tail 3 summary: %q", results[0].Summary)
	}

	// Step 1: --grep defaults to regex without -E
	if !strings.Contains(results[1].Output, "row-10") || !strings.Contains(results[1].Output, "row-12") || strings.Contains(results[1].Output, "row-1\n") {
		t.Fatalf("unexpected default-regex --grep output: %q", results[1].Output)
	}

	// Step 2: --max-chars 60 triggers transparent head+tail truncation & hint
	if !strings.Contains(results[2].Output, "[truncated:") || !strings.Contains(results[2].Output, "lsh history") || !strings.Contains(results[2].Output, "--full") {
		t.Fatalf("expected transparent truncation banner & hint, got: %q", results[2].Output)
	}
	if !strings.Contains(results[2].Summary, "truncated") {
		t.Fatalf("expected truncated marker in summary, got: %q", results[2].Summary)
	}

	// Step 3: --full overrides --max-chars and returns full output without truncation
	if strings.Contains(results[3].Output, "[truncated:") || !strings.Contains(results[3].Output, "long-output-line-number-1-padding-text") || !strings.Contains(results[3].Output, "long-output-line-number-12-padding-text") {
		t.Fatalf("expected --full to return complete untruncated output, got: %q", results[3].Output)
	}

	// Step 4: -F literal 0-match emits explicit message & summary tag (never silent empty)
	if !strings.Contains(results[4].Output, "0 literal matches") || !strings.Contains(results[4].Output, "drop -F") || !strings.Contains(results[4].Summary, "0 matches") {
		t.Fatalf("expected explicit 0-match hint for literal grep view, got summary=%q out=%q", results[4].Summary, results[4].Output)
	}
}

func TestTopLevelGrepDefaultRegexAndFixedFlag(t *testing.T) {
	dir := t.TempDir()
	if err := os.WriteFile(filepath.Join(dir, "doc.md"), []byte("# Heading\n^# literal caret\nnormal line\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	c := NewLocalClient(dir, false, true)
	opts := &GlobalOptions{Cwd: dir, TextMode: true}

	captureGrep := func(args []string) (int, string) {
		old := os.Stdout
		r, w, err := os.Pipe()
		if err != nil {
			t.Fatal(err)
		}
		os.Stdout = w
		code := cmdGrep(c, opts, args)
		_ = w.Close()
		os.Stdout = old
		var buf bytes.Buffer
		_, _ = buf.ReadFrom(r)
		_ = r.Close()
		return code, buf.String()
	}

	// Default mode is regex: ^# matches "# Heading" only.
	code, out := captureGrep([]string{"^#", "."})
	if code != 0 || !strings.Contains(out, "# Heading") || strings.Contains(out, "literal caret") {
		t.Fatalf("default regex grep failed: code=%d out=%q", code, out)
	}

	// -F switches to literal: ^# matches "^# literal caret" only.
	code2, out2 := captureGrep([]string{"-F", "^#", "."})
	if code2 != 0 || !strings.Contains(out2, "literal caret") || strings.Contains(out2, "# Heading") {
		t.Fatalf("-F literal grep failed: code=%d out=%q", code2, out2)
	}
}

func TestBatchUXImprovements(t *testing.T) {
	dir := t.TempDir()
	sub := filepath.Join(dir, "src", "nested")
	if err := os.MkdirAll(sub, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "src", "MainWindow.cs"), []byte("void Save() {}\nLeftSidebarTabs();\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "src", "Other.cs"), []byte("void Save() {}\nLeftSidebarTabs();\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(sub, "ScriptConfigLoader.cs"), []byte("class ScriptConfigLoader {}\n"), 0o644); err != nil {
		t.Fatal(err)
	}

	c := NewLocalClient(dir, false, false)
	opts := &GlobalOptions{Cwd: dir, TextMode: true, HistoryDir: filepath.Join(dir, "hist")}

	// 1. Read-only steps continue on error; @ls defaults to depth 1; @find bare word matches substring;
	// @grep supports path glob and invalid-regex literal fallback.
	script := strings.Join([]string{
		"@cat does_not_exist.cs",
		"@ls src",
		"@find ScriptConfig -t file src",
		`@grep "Save(" src/MainWindow*.cs`,
		`@grep -i "save(" src/MainWindow*.cs`,
	}, "\n")
	steps, err := parseBatchInput(script)
	if err != nil {
		t.Fatalf("parseBatchInput failed: %v", err)
	}
	results, allOK := executeBatch(c, opts, steps)
	if allOK {
		t.Fatalf("expected allOK=false due to missing file in step 1")
	}
	if len(results) != 5 {
		t.Fatalf("expected all 5 steps to execute without short-circuiting, got %d", len(results))
	}
	if results[0].OK {
		t.Fatalf("expected step 1 to fail")
	}
	if !results[1].OK || !strings.Contains(results[1].Output, "MainWindow.cs") || strings.Contains(results[1].Output, "ScriptConfigLoader.cs") {
		t.Fatalf("expected @ls default depth 1 to list MainWindow.cs but not nested ScriptConfigLoader.cs, got: %q", results[1].Output)
	}
	if !results[2].OK || !strings.Contains(results[2].Output, "ScriptConfigLoader.cs") {
		t.Fatalf("expected @find bare-word substring to match ScriptConfigLoader.cs, got: %q", results[2].Output)
	}
	if !results[3].OK || !strings.Contains(results[3].Output, "MainWindow.cs") || strings.Contains(results[3].Output, "Other.cs") {
		t.Fatalf("expected @grep path glob + literal fallback to match MainWindow.cs only, got: %q", results[3].Output)
	}
	if !results[4].OK || !strings.Contains(results[4].Output, "MainWindow.cs") {
		t.Fatalf("expected @grep -i literal fallback to match MainWindow.cs, got: %q", results[4].Output)
	}

	// 2. Per-step budget truncation preserves all steps instead of swallowing middle steps.
	var bigSteps []BatchStepResult
	for i := 1; i <= 6; i++ {
		bigSteps = append(bigSteps, BatchStepResult{
			Index:   i,
			Op:      "cat",
			OK:      true,
			Summary: fmt.Sprintf("cat file%d.txt", i),
			Output:  fmt.Sprintf("HEADER_%d\n", i) + strings.Repeat(fmt.Sprintf("line_from_file_%d_padding_content\n", i), 40) + fmt.Sprintf("FOOTER_%d\n", i),
		})
	}
	formatted := formatBatchResultsWithOptions(bigSteps, 6, &GlobalOptions{MaxChars: 2000, HistoryDir: filepath.Join(dir, "hist")})
	for i := 1; i <= 6; i++ {
		if !strings.Contains(formatted, fmt.Sprintf("[%[1]d] cat file%[1]d.txt", i)) {
			t.Fatalf("expected step %d header to be preserved, got:\n%s", i, formatted)
		}
		if !strings.Contains(formatted, fmt.Sprintf("HEADER_%d", i)) {
			t.Fatalf("expected step %d head to be preserved, got:\n%s", i, formatted)
		}
	}

	// 3. Multi-line quoted @run in batch DSL.
	multilineScript := "@run echo \"hello\nworld\""
	mlSteps, err := parseBatchInput(multilineScript)
	if err != nil {
		t.Fatalf("expected multi-line quoted @run to parse, got: %v", err)
	}
	if len(mlSteps) != 1 || mlSteps[0].Op != "run" {
		t.Fatalf("unexpected multiline parsed steps: %+v", mlSteps)
	}

	// 4. cmdBatch accepts --full after `batch` and multiple positional args.
	if code := cmdBatch(c, opts, []string{"--full", "@ls src", "@find ScriptConfig -t file src"}); code != 0 {
		t.Fatalf("expected cmdBatch with --full and multiple positional args to succeed, got exit=%d", code)
	}
}

func TestDenoiseEngineLayersAndTomlOverride(t *testing.T) {
	dir := t.TempDir()
	_ = os.Mkdir(filepath.Join(dir, ".git"), 0o755)
	fakeHome := t.TempDir()
	t.Setenv("USERPROFILE", fakeHome)
	t.Setenv("HOME", fakeHome)
	absFoo := filepath.Join(dir, "src", "Foo.cs")
	absBar := filepath.Join(dir, "src", "Bar.cs")

	// 1. Layer 1: ANSI + \r progress bar + workspace path relativization + warning aggregation
	rawOK := strings.Join([]string{
		"\x1b[32mRestoring...\x1b[0m\rDownloading 10%\rDownloading 100%\rDone",
		"Determining projects to restore...",
		absFoo + "(10,5): warning CS8602: Dereference of a possibly null reference.",
		absBar + "(22,9): warning CS8602: Dereference of a possibly null reference.",
		absFoo + "(30,5): warning CS8602: Dereference of a possibly null reference.",
		"Build succeeded.",
		"    3 Warning(s)",
		"    0 Error(s)",
	}, "\n")

	resOK := denoiseCommandOutput("dotnet build", rawOK, dir, 0, 140, "hist123")
	if strings.Contains(resOK.Text, "\x1b[") {
		t.Fatalf("expected ANSI codes to be stripped, got: %q", resOK.Text)
	}
	if strings.Contains(resOK.Text, "Downloading 10%") {
		t.Fatalf("expected \\r progress to be cleaned, got: %q", resOK.Text)
	}
	if strings.Contains(resOK.Text, dir) {
		t.Fatalf("expected workspace absolute path to be relativized, got: %q", resOK.Text)
	}
	if !strings.Contains(resOK.Text, "warning CS8602 × 3 (first:") {
		t.Fatalf("expected repeated warning CS8602 to be aggregated, got: %q", resOK.Text)
	}
	if !strings.Contains(resOK.Text, "Build succeeded.") {
		t.Fatalf("expected summary line on exit=0, got: %q", resOK.Text)
	}
	if !strings.Contains(resOK.Text, "[truncated ") || !strings.Contains(resOK.Text, "hist123") {
		t.Fatalf("expected copyable truncation hint with history_id, got: %q", resOK.Text)
	}
	if !strings.Contains(resOK.Text, "[generic filter: no custom rule matched") || !strings.Contains(resOK.Text, "dotnet-build.js") {
		t.Fatalf("expected self-evolving generic filter hint, got: %q", resOK.Text)
	}

	// 2. Exit != 0 error-focus mode + Layer 3 compiler diagnostic extraction
	rawFail := strings.Join([]string{
		"noise line 1",
		"noise line 2",
		"noise line 3",
		"noise line 4",
		"noise line 5",
		absFoo + ":42:13: error: cannot convert 'int' to 'string'",
		"  return x;",
		"noise middle 1",
		"noise middle 2",
		"noise middle 3",
		"noise middle 4",
		"noise middle 5",
		"noise middle 6",
		"noise middle 7",
		"noise middle 8",
		absBar + ":90:1: error: missing semicolon",
	}, "\n")
	resFail := denoiseCommandOutput("custom-compiler build", rawFail, dir, 1, 250, "histErr")
	if !strings.Contains(resFail.Text, "src/Foo.cs:42:13: error:") && !strings.Contains(resFail.Text, `src\Foo.cs:42:13: error:`) {
		t.Fatalf("expected relativized Layer-3 diagnostic in error-focus mode, got: %q", resFail.Text)
	}
	if !strings.Contains(resFail.Text, "lines omitted") {
		t.Fatalf("expected non-diagnostic noise to be folded in error-focus mode, got: %q", resFail.Text)
	}

	// 3. Project-level .lsh.toml overrides built-in dotnet rule
	tomlCfg := `
[[filter]]
name = "dotnet"
match = '^dotnet\s+build'
drop = ['CUSTOM_DROP_MARKER']
summary = ['CUSTOM_SUMMARY_MARKER']
max_lines = 10
`
	if err := os.WriteFile(filepath.Join(dir, ".lsh.toml"), []byte(tomlCfg), 0o644); err != nil {
		t.Fatal(err)
	}
	customOut := "CUSTOM_DROP_MARKER\nrandom line\nCUSTOM_SUMMARY_MARKER\n"
	resCustom := denoiseCommandOutput("dotnet build", customOut, dir, 0, 50, "")
	if strings.Contains(resCustom.Text, "CUSTOM_DROP_MARKER") || !strings.Contains(resCustom.Text, "CUSTOM_SUMMARY_MARKER") {
		t.Fatalf("expected .lsh.toml to override generic denoiser, got: %q", resCustom.Text)
	}
	if strings.Contains(resCustom.Text, "[generic filter:") {
		t.Fatalf("did not expect generic filter hint when custom .lsh.toml rule matched, got: %q", resCustom.Text)
	}
}

func TestInitReadOnlyStatsAndBatchJSON(t *testing.T) {
	dir := t.TempDir()
	histDir := filepath.Join(dir, "hist")

	// 1. lsh init --dry-run checks line count <= 25 and antigravity frontmatter
	for _, target := range []string{"antigravity", "claude", "cursor", "codex", "gemini", "print"} {
		content, _ := buildInitRuleContent(target)
		if content == "" {
			t.Fatalf("empty init content for %s", target)
		}
		lines := countNonEmptyLines(content)
		if lines > 25 {
			t.Fatalf("init rule for %s exceeds 25 lines (%d lines)", target, lines)
		}
		if target == "antigravity" && !strings.Contains(content, "trigger: always_on") {
			t.Fatalf("antigravity rule must include trigger: always_on")
		}
	}

	// Dry-run CLI execution should not write files
	if code := cmdInit(&GlobalOptions{Cwd: dir}, []string{"--target", "cursor", "--dry-run"}); code != 0 {
		t.Fatalf("cmdInit --dry-run failed: %d", code)
	}
	if _, err := os.Stat(filepath.Join(dir, ".cursor", "rules", "lsh.mdc")); !os.IsNotExist(err) {
		t.Fatalf("dry-run should not write .cursor/rules/lsh.mdc")
	}

	// 2. --readonly blocks @run / @build / patch / wrapped shell, allows read-only batch
	if err := os.WriteFile(filepath.Join(dir, "a.txt"), []byte("hello\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	roOpts := &GlobalOptions{Cwd: dir, ReadOnly: true, HistoryDir: histDir}
	c := NewLocalClient(dir, false, false)

	roSteps, err := parseBatchInput("@ls .\n@run echo hi\n@build\n")
	if err != nil {
		t.Fatalf("parseBatchInput failed: %v", err)
	}
	roRes, roOK := executeBatch(c, roOpts, roSteps)
	if roOK || len(roRes) != 2 || !roRes[0].OK || roRes[1].OK || !strings.Contains(roRes[1].Error, "READONLY_MODE") {
		t.Fatalf("expected --readonly to allow @ls and block @run with READONLY_MODE, got ok=%v res=%+v", roOK, roRes)
	}
	if code, handled := func() (int, bool) {
		h, cd := runBuiltin(c, roOpts, "patch", []string{"--file", "x.diff"})
		return cd, h
	}(); !handled || code == 0 {
		t.Fatalf("expected --readonly to block patch, got handled=%v code=%d", handled, code)
	}

	// 3. lsh stats records & aggregates batch + shell savings (and omits saved_bytes == 0 from top_denoised)
	recordStatsEvent(roOpts, "batch", 10000, 1000, 5)
	recordStatsEvent(roOpts, "dotnet", 20000, 1200, 1)
	recordStatsEvent(roOpts, "tiny_ls", 50, 80, 1)
	rep, err := computeStatsReport(roOpts, 30)
	if err != nil {
		t.Fatalf("computeStatsReport failed: %v", err)
	}
	if rep.TotalCalls != 3 || rep.BatchCalls != 1 || rep.TurnsSaved != 4 || rep.SavedBytes != 27770 {
		t.Fatalf("unexpected stats report: %+v", rep)
	}
	if len(rep.TopCommands) != 2 || rep.TopCommands[0].Cmd != "dotnet" {
		t.Fatalf("expected top_denoised to omit saved_bytes==0 and rank dotnet first, got: %+v", rep.TopCommands)
	}

	// 4b. lsh --help includes init, stats, --readonly and uses pure local wording
	oldH := os.Stdout
	rh, wh, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stdout = wh
	var helpBuf bytes.Buffer
	readDone := make(chan struct{})
	go func() {
		_, _ = helpBuf.ReadFrom(rh)
		close(readDone)
	}()
	printUsage()
	_ = wh.Close()
	os.Stdout = oldH
	<-readDone
	_ = rh.Close()
	helpText := helpBuf.String()
	for _, want := range []string{"Pure Local Agent Shell", "init --target", "stats [--days N]", "--readonly", "wrapped command's exit code"} {
		if !strings.Contains(helpText, want) {
			t.Fatalf("expected --help to contain %q", want)
		}
	}
	for _, unwanted := range []string{"Remote Bridge", "remote command's exit code"} {
		if strings.Contains(helpText, unwanted) {
			t.Fatalf("expected --help not to contain %q", unwanted)
		}
	}

	// 4. batch --json emits structured JSON with duration_ms, raw_bytes, emitted_bytes, steps[]
	oldStdout := os.Stdout
	rPipe, wPipe, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stdout = wPipe
	code := cmdBatch(c, &GlobalOptions{Cwd: dir, HistoryDir: histDir}, []string{"--json", "@ls .", "@cat a.txt"})
	_ = wPipe.Close()
	os.Stdout = oldStdout
	var outBuf bytes.Buffer
	_, _ = outBuf.ReadFrom(rPipe)
	_ = rPipe.Close()
	if code != 0 {
		t.Fatalf("batch --json failed: exit=%d out=%s", code, outBuf.String())
	}
	var parsedJSON map[string]any
	if jerr := json.Unmarshal(outBuf.Bytes(), &parsedJSON); jerr != nil {
		t.Fatalf("invalid batch --json output: %v\nraw=%s", jerr, outBuf.String())
	}
	if !getBool(parsedJSON, "ok") || parsedJSON["duration_ms"] == nil || parsedJSON["steps"] == nil {
		t.Fatalf("missing expected fields in batch --json: %+v", parsedJSON)
	}
}

func TestJSFilterEngineSandboxTimeoutAndFirstMatchWins(t *testing.T) {
	dir := t.TempDir()
	filtersDir := filepath.Join(dir, ".lsh", "filters")
	if err := os.MkdirAll(filtersDir, 0o755); err != nil {
		t.Fatal(err)
	}

	// 1. ES6+ stateful aggregation + JSON parsing + lsh.relpath / lsh.stripAnsi + sandbox check
	es6Script := `
function match(ctx) {
  return /^mytest\b/.test(ctx.cmd);
}
function filter(ctx) {
  if (typeof require !== "undefined" || typeof fs !== "undefined" || typeof process !== "undefined") {
    return "SANDBOX_LEAK";
  }
  const byFile = new Map();
  const seen = new Set();
  for (const rawLine of ctx.lines) {
    const line = lsh.stripAnsi(rawLine);
    const m = line.match(/^(.+?):(\d+): error: (.+)$/);
    if (m) {
      const f = lsh.relpath(m[1]);
      seen.add(f);
      byFile.set(f, (byFile.get(f) || 0) + 1);
    }
  }
  const reportLine = ctx.lines.find(l => l.startsWith("{"));
  const parsed = reportLine ? JSON.parse(reportLine) : { total: 0 };
  const rows = Array.from(byFile.entries()).map(([k, v]) => ` + "`${k} => ${v}`" + `);
  return {
    text: rows.join("\n") + ` + "`\ntotal=${parsed.total}, files=${seen.size}`" + `,
    summary: ` + "`${seen.size} files`" + `
  };
}
`
	scriptPath := filepath.Join(filtersDir, "mytest.js")
	if err := os.WriteFile(scriptPath, []byte(es6Script), 0o644); err != nil {
		t.Fatal(err)
	}
	absA := filepath.Join(dir, "src", "A.cs")
	absB := filepath.Join(dir, "src", "B.cs")
	rawOut := strings.Join([]string{
		absA + ":10: error: bad",
		absA + ":20: error: worse",
		absB + ":5: error: oops",
		`{"total":3}`,
	}, "\n")
	res := denoiseCommandOutputWithStreams("mytest --all", rawOut, "", dir, 1, 80, "", 16384)
	if !strings.Contains(res.Text, "A.cs => 2") || !strings.Contains(res.Text, "B.cs => 1") || !strings.Contains(res.Text, "total=3, files=2") {
		t.Fatalf("expected ES6+ stateful JS filter output, got: %q", res.Text)
	}
	if strings.Contains(res.Text, "SANDBOX_LEAK") {
		t.Fatalf("sandbox leaked host globals")
	}

	// 2. First-Match-Wins: JS receives uncropped input (e.g. repeated warnings NOT pre-aggregated by built-in)
	// and its custom output is NOT rewritten by built-in denoiser.
	fmwScript := `
function match(ctx) { return /^fmw\b/.test(ctx.cmd); }
function filter(ctx) {
  // Verify built-in did not drop "Determining projects to restore" or aggregate CS8602
  const hasRestore = ctx.lines.some(l => l.includes("Determining projects to restore"));
  const csCount = ctx.lines.filter(l => l.includes("CS8602")).length;
  return "CUSTOM_RAW_VERBATIM:" + hasRestore + ":" + csCount;
}
`
	if err := os.WriteFile(filepath.Join(filtersDir, "fmw.js"), []byte(fmwScript), 0o644); err != nil {
		t.Fatal(err)
	}
	fmwInput := "Determining projects to restore\nfoo(1,1): warning CS8602: a\nfoo(2,1): warning CS8602: b\n"
	resFMW := denoiseCommandOutputWithStreams("fmw run", fmwInput, "", dir, 0, 10, "", 16384)
	if resFMW.Text != "CUSTOM_RAW_VERBATIM:true:2" {
		t.Fatalf("expected First-Match-Wins uncropped input & verbatim output, got: %q", resFMW.Text)
	}

	// 3. Returning null falls back to built-in denoiser
	nullScript := `
function match(ctx) { return /^nulltest\b/.test(ctx.cmd); }
function filter(ctx) { return null; }
`
	if err := os.WriteFile(filepath.Join(filtersDir, "nulltest.js"), []byte(nullScript), 0o644); err != nil {
		t.Fatal(err)
	}
	resNull := denoiseCommandOutputWithStreams("nulltest", "Build succeeded.\n    0 Error(s)\n", "", dir, 0, 10, "", 16384)
	if !strings.Contains(resNull.Text, "Build succeeded.") {
		t.Fatalf("expected null return to fall back to built-in denoiser, got: %q", resNull.Text)
	}

	// 4. Infinite loop is interrupted in ~50ms and falls back to built-in denoiser
	loopScript := `
function match(ctx) { return /^looptest\b/.test(ctx.cmd); }
function filter(ctx) { while (true) {} }
`
	if err := os.WriteFile(filepath.Join(filtersDir, "looptest.js"), []byte(loopScript), 0o644); err != nil {
		t.Fatal(err)
	}
	resLoop := denoiseCommandOutputWithStreams("looptest", "Build succeeded.\n", "", dir, 0, 10, "", 16384)
	if !strings.Contains(resLoop.Text, "Build succeeded.") || !strings.Contains(resLoop.FilterWarning, "timeout") {
		t.Fatalf("expected infinite loop to timeout and fall back, got text=%q warn=%q", resLoop.Text, resLoop.FilterWarning)
	}

	// 5. JS syntax/runtime error falls back cleanly without losing output
	badScript := `
function match(ctx) { return /^badjs\b/.test(ctx.cmd); }
function filter(ctx) { throw new Error("boom"); }
`
	if err := os.WriteFile(filepath.Join(filtersDir, "badjs.js"), []byte(badScript), 0o644); err != nil {
		t.Fatal(err)
	}
	resBad := denoiseCommandOutputWithStreams("badjs", "Build succeeded.\n", "", dir, 0, 10, "", 16384)
	if !strings.Contains(resBad.Text, "Build succeeded.") || resBad.FilterWarning == "" {
		t.Fatalf("expected JS exception to fall back cleanly, got text=%q warn=%q", resBad.Text, resBad.FilterWarning)
	}

	// 6. .lsh.toml script binding + --full bypass in batch
	tomlPath := filepath.Join(dir, ".lsh.toml")
	if err := os.WriteFile(tomlPath, []byte("[[filter]]\nname = \"toml_js\"\nmatch = '^echo '\nscript = \".lsh/filters/fmw.js\"\ntimeout_ms = 50\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	c := NewLocalClient(dir, false, true)
	fullSteps, err := parseBatchInput(`@run --full echo "Determining projects to restore"`)
	if err != nil {
		t.Fatal(err)
	}
	fullRes, fullOK := executeBatch(c, &GlobalOptions{Cwd: dir, HistoryDir: filepath.Join(dir, "hist")}, fullSteps)
	if !fullOK || strings.Contains(fullRes[0].Output, "CUSTOM_RAW_VERBATIM") {
		t.Fatalf("expected --full to bypass JS filter, got: %+v", fullRes)
	}

	// 7. lsh filter test CLI subcommand
	sampleLog := filepath.Join(dir, "sample.log")
	if err := os.WriteFile(sampleLog, []byte(rawOut), 0o644); err != nil {
		t.Fatal(err)
	}
	if code := cmdFilter(&GlobalOptions{Cwd: dir}, []string{"test", scriptPath, "--cmd", "mytest", "--exit-code", "1", "--file", sampleLog}); code != 0 {
		t.Fatalf("expected lsh filter test to succeed, got exit=%d", code)
	}

	// 8. Misplaced view-flag hint
	if h := detectMisplacedViewFlagHint("dotnet build --tail 20", 1); !strings.Contains(h, "before the wrapped command") {
		t.Fatalf("expected misplaced view flag hint, got: %q", h)
	}
	if h := detectMisplacedViewFlagHint("dotnet build --tail 20", 0); h != "" {
		t.Fatalf("expected no hint on exit=0, got: %q", h)
	}
}

func TestStatsHonestAccountingAndCommandNormalization(t *testing.T) {
	dir := t.TempDir()
	histDir := filepath.Join(dir, "hist")
	opts := &GlobalOptions{Cwd: dir, HistoryDir: histDir}

	// 1. Command name normalization
	cases := map[string]string{
		`c:\work\GeminiLocalMCP\.tools\go\bin\go.exe test -v ./...`: "go test",
		`C:\Program Files\dotnet\dotnet.EXE build -c Release`:      "dotnet build",
		`/usr/bin/git -C /repo diff --stat`:                        "git diff",
		`python3.exe -m pytest`:                                    "python3 pytest",
		`batch`:                                                    "batch",
	}
	for in, want := range cases {
		if got := normalizeStatsCommandName(in); got != want {
			t.Fatalf("normalizeStatsCommandName(%q) = %q, want %q", in, got, want)
		}
	}

	// 2. Negative net compression is reported honestly (not clamped to 0)
	recordStatsEventWithMeta(opts, `c:\tools\go.exe test -v ./...`, 100, 150, 1, false)
	repNeg, err := computeStatsReport(opts, 30)
	if err != nil {
		t.Fatalf("computeStatsReport failed: %v", err)
	}
	if repNeg.SavedBytes != -50 || repNeg.CompressionPct >= 0 || repNeg.FilteredCalls != 0 {
		t.Fatalf("expected negative SavedBytes=-50 and FilteredCalls=0, got: %+v", repNeg)
	}
	if got := formatDeltaBytes(repNeg.SavedBytes, repNeg.CompressionPct); !strings.Contains(got, "net +50B") {
		t.Fatalf("expected net +50B delta label, got: %q", got)
	}

	// 3. Filtered/denoised call adds to filtered sub-stats and top_denoised
	recordStatsEventWithMeta(opts, `c:\tools\go.exe test -v ./...`, 2000, 200, 1, true)
	repMix, err := computeStatsReport(opts, 30)
	if err != nil {
		t.Fatalf("computeStatsReport failed: %v", err)
	}
	if repMix.SavedBytes != 1750 || repMix.FilteredCalls != 1 || repMix.FilteredSavedBytes != 1800 {
		t.Fatalf("unexpected mixed stats report: %+v", repMix)
	}
	if len(repMix.TopCommands) != 1 || repMix.TopCommands[0].Cmd != "go test" {
		t.Fatalf("expected normalized 'go test' in top_denoised, got: %+v", repMix.TopCommands)
	}

	// 4. Multi-file @cat truncation preserves pre-truncation RawBytes
	if err := os.WriteFile(filepath.Join(dir, "big1.txt"), []byte(strings.Repeat("a", 500)+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "big2.txt"), []byte(strings.Repeat("b", 500)+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	c := NewLocalClient(dir, false, false)
	catSteps, err := parseBatchInput("@cat big1.txt big2.txt")
	if err != nil {
		t.Fatal(err)
	}
	catRes, ok := executeBatch(c, &GlobalOptions{Cwd: dir, MaxChars: 700, HistoryDir: histDir}, catSteps)
	if !ok || len(catRes) != 1 {
		t.Fatalf("expected @cat batch to succeed, got: %+v", catRes)
	}
	if catRes[0].RawBytes <= len(catRes[0].Output) {
		t.Fatalf("expected pre-truncation RawBytes (%d) > truncated Output (%d)", catRes[0].RawBytes, len(catRes[0].Output))
	}

	// 5. Human-readable byte and token unit scaling (B -> KB -> MB -> GB)
	if got := formatHumanBytes(512); got != "512B" {
		t.Fatalf("formatHumanBytes(512) = %q", got)
	}
	if got := formatHumanBytes(65107); got != "63.6KB" {
		t.Fatalf("formatHumanBytes(65107) = %q", got)
	}
	if got := formatHumanBytes(5 * 1024 * 1024); got != "5.00MB" {
		t.Fatalf("formatHumanBytes(5MB) = %q", got)
	}
	if got := formatHumanBytes(2 * 1024 * 1024 * 1024); got != "2.00GB" {
		t.Fatalf("formatHumanBytes(2GB) = %q", got)
	}
	if got := formatHumanTokens(16276); got != "16.3K" {
		t.Fatalf("formatHumanTokens(16276) = %q", got)
	}
	if got := formatHumanTokens(1_500_000); got != "1.50M" {
		t.Fatalf("formatHumanTokens(1.5M) = %q", got)
	}
}

func TestDefaultBundledJSFiltersAndInstall(t *testing.T) {
	filtersDir := filepath.Join(".", "filters")
	cases := []struct {
		file     string
		cmd      string
		okLog    string
		failLog  string
		wantOK   string
		wantFail string
	}{
		{
			file:     "dotnet.js",
			cmd:      "dotnet build LocalMcpBridge.sln",
			okLog:    "Determining projects to restore...\nfoo.cs(10,5): warning CS8602: null\nfoo.cs(20,5): warning CS8602: null\nBuild succeeded.\n",
			failLog:  "Determining projects to restore...\nfoo.cs(10,5): error CS1002: ; expected\nBuild FAILED.\n",
			wantOK:   "warning CS8602 x 2",
			wantFail: "error CS1002",
		},
		{
			file:     "go.js",
			cmd:      `c:\tools\go.exe test -v ./...`,
			okLog:    "=== RUN TestA\n--- PASS: TestA (0.00s)\nok  \tlocalmcp/lsh\t2.100s\n",
			failLog:  "=== RUN TestA\n--- FAIL: TestA (0.01s)\n    a_test.go:10: boom\nFAIL\tlocalmcp/lsh\t0.02s\n",
			wantOK:   "ok  \tlocalmcp/lsh",
			wantFail: "--- FAIL: TestA",
		},
		{
			file:     "python.js",
			cmd:      "python -m pytest -q",
			okLog:    "platform win32 -- Python 3.12\n=== 12 passed in 0.45s ===\n",
			failLog:  "=== FAILURES ===\n___ test_add ___\nE   assert 1 == 2\nFAILED tests/test_math.py::test_add\n",
			wantOK:   "12 passed",
			wantFail: "E   assert 1 == 2",
		},
		{
			file:     "node.js",
			cmd:      "npx vitest run",
			okLog:    "RUNS src/a.test.ts\n✓ a > works\nTests: 5 passed (5)\n",
			failLog:  "FAIL src/a.test.ts\nAssertionError: expected 1 to equal 2\n",
			wantOK:   "Tests: 5 passed",
			wantFail: "AssertionError:",
		},
		{
			file:     "powershell.js",
			cmd:      "pwsh ./scripts/build_client.ps1",
			okLog:    "Starting...\nTests completed in 1.2s\nPassed: 8 Failed: 0\n",
			failLog:  "Line |\n  12 | throw 'boom'\nException: boom\n",
			wantOK:   "Passed: 8 Failed: 0",
			wantFail: "Exception: boom",
		},
		{
			file:     "cargo.js",
			cmd:      "cargo test",
			okLog:    "   Compiling serde v1.0\n    Finished `test` profile\ntest result: ok. 4 passed; 0 failed\n",
			failLog:  "error[E0425]: cannot find value `x`\n --> src/main.rs:3:5\n",
			wantOK:   "test result: ok.",
			wantFail: "error[E0425]",
		},
		{
			file:     "cpp.js",
			cmd:      "cmake --build build",
			okLog:    "[1/4] Building CXX object a.o\n[4/4] Built target app\n",
			failLog:  "[1/4] Building CXX object a.o\nsrc/main.cpp:12:5: error: 'x' was not declared\n",
			wantOK:   "Built target app",
			wantFail: "error: 'x' was not declared",
		},
		{
			file:     "jvm.js",
			cmd:      "mvn test",
			okLog:    "[INFO] Downloading https://...\nTests run: 3, Failures: 0\n[INFO] BUILD SUCCESS\n",
			failLog:  "[ERROR] Failed to execute goal\n[ERROR] BUILD FAILURE\n",
			wantOK:   "BUILD SUCCESS",
			wantFail: "[ERROR] Failed to execute goal",
		},
	}

	for _, tc := range cases {
		p := filepath.Join(filtersDir, tc.file)
		okCtx := buildJSFilterContext(tc.cmd, tc.okLog, "", ".", 0)
		okRes := runJSFilterFile(p, okCtx, 50, true)
		if okRes.Err != nil || !okRes.Matched || !strings.Contains(okRes.Text, tc.wantOK) {
			t.Fatalf("%s exit=0 failed: err=%v matched=%v text=%q", tc.file, okRes.Err, okRes.Matched, okRes.Text)
		}

		failCtx := buildJSFilterContext(tc.cmd, tc.failLog, "", ".", 1)
		failRes := runJSFilterFile(p, failCtx, 50, true)
		if failRes.Err != nil || !failRes.Matched || !strings.Contains(failRes.Text, tc.wantFail) {
			t.Fatalf("%s exit=1 failed: err=%v matched=%v text=%q", tc.file, failRes.Err, failRes.Matched, failRes.Text)
		}
	}

	// Verify resolveFilterInstallSource finds ./filters
	srcDir, err := resolveFilterInstallSource("", ".")
	if err != nil || !strings.HasSuffix(filepath.ToSlash(srcDir), "filters") {
		t.Fatalf("expected resolveFilterInstallSource to find filters dir, got %q err=%v", srcDir, err)
	}

	// Verify single-file install (.js and .toml) into isolated HOME
	fakeHome := t.TempDir()
	t.Setenv("USERPROFILE", fakeHome)
	t.Setenv("HOME", fakeHome)
	tmpSrc := t.TempDir()
	singleJS := filepath.Join(tmpSrc, "custom_one.js")
	singleToml := filepath.Join(tmpSrc, "custom_one.toml")
	if err := os.WriteFile(singleJS, []byte("function match(){return false;} function filter(){return null;}"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(singleToml, []byte("[[filter]]\nname=\"c1\"\nmatch='^c1'\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if code := cmdFilter(&GlobalOptions{Cwd: tmpSrc}, []string{"install", "custom_one.js", "custom_one.toml"}); code != 0 {
		t.Fatalf("expected single-file filter install to succeed, got exit=%d", code)
	}
	if _, err := os.Stat(filepath.Join(fakeHome, ".lsh", "filters", "custom_one.js")); err != nil {
		t.Fatalf("expected custom_one.js installed: %v", err)
	}
	if _, err := os.Stat(filepath.Join(fakeHome, ".lsh", "filters", "custom_one.toml")); err != nil {
		t.Fatalf("expected custom_one.toml installed: %v", err)
	}
}
