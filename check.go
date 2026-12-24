package main

import (
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"math"
	"net/http"
	"os"
	"strings"
)

type CheckSpec struct {
	Cmd        any               `json:"cmd,omitempty"`
	Exe        string            `json:"exe,omitempty"`
	Cwd        string            `json:"cwd,omitempty"`
	Env        map[string]string `json:"env,omitempty"`
	TimeoutSec int               `json:"timeout_sec,omitempty"`
	Cases      []CheckCase       `json:"cases"`
}

type CheckCase struct {
	Name           string            `json:"name,omitempty"`
	Args           []string          `json:"args,omitempty"`
	Env            map[string]string `json:"env,omitempty"`
	Exit           *int              `json:"exit,omitempty"`
	Stdout         *string           `json:"stdout,omitempty"`
	StdoutContains string            `json:"stdout_contains,omitempty"`
	StdoutEmpty    bool              `json:"stdout_empty,omitempty"`
	Stderr         *string           `json:"stderr,omitempty"`
	StderrContains string            `json:"stderr_contains,omitempty"`
	StderrEmpty    bool              `json:"stderr_empty,omitempty"`
	StderrNonEmpty bool              `json:"stderr_nonempty,omitempty"`
	JSON           map[string]any    `json:"json,omitempty"`
}

type checkRawOutcome struct {
	Index    int    `json:"i"`
	ExitCode int    `json:"exit"`
	Stdout   string `json:"out"`
	Stderr   string `json:"err"`
	TimedOut bool   `json:"timed_out,omitempty"`
	Error    string `json:"error,omitempty"`
}

type CheckFailure struct {
	Index  int      `json:"index"`
	Name   string   `json:"name,omitempty"`
	Args   []string `json:"args,omitempty"`
	Reason string   `json:"reason"`
}

type CheckReport struct {
	Passed   int            `json:"passed"`
	Total    int            `json:"total"`
	AllPass  bool           `json:"all_pass"`
	Failures []CheckFailure `json:"failures,omitempty"`
}

func cmdCheck(c *Client, opts *GlobalOptions, args []string) int {
	fs := newFlagSet("check")
	specFlag := fs.String("spec", "", "")
	fileFlag := fs.String("file", "", "")
	if err := parseFlags(fs, args); err != nil {
		return failError(c, usageErr("check: %v", err))
	}
	rawSpec, err := readJSONInput(*specFlag, *fileFlag, fs.Args(), "check")
	if err != nil {
		return failError(c, err)
	}
	var spec CheckSpec
	if err := unmarshalForgivingJSON([]byte(rawSpec), &spec); err != nil {
		return failError(c, usageErr("check: invalid JSON spec: %v", err))
	}
	if spec.Cwd == "" && opts.Cwd != "" {
		spec.Cwd = opts.Cwd
	}
	report, err := runCheck(c, opts, &spec)
	if err != nil {
		return failError(c, err)
	}
	if c.JSONMode {
		printJSON(report)
	} else {
		fmt.Fprint(os.Stdout, formatCheckReport(report))
	}
	if !report.AllPass {
		return 1
	}
	return 0
}

func readJSONInput(inline, file string, rest []string, cmdName string) (string, error) {
	if file != "" {
		return readFileArg(file)
	}
	if inline != "" {
		return inline, nil
	}
	if len(rest) == 1 {
		return rest[0], nil
	}
	if len(rest) == 0 && stdinIsPipe() {
		b, err := io.ReadAll(os.Stdin)
		if err != nil {
			return "", fmt.Errorf("%s: failed reading stdin: %w", cmdName, err)
		}
		return string(b), nil
	}
	return "", usageErr("usage: lsh %s '<json>' (or --file <path> or stdin)", cmdName)
}

func resolveCheckCommand(spec *CheckSpec) (string, []string, error) {
	if spec.Exe != "" {
		return spec.Exe, nil, nil
	}
	switch v := spec.Cmd.(type) {
	case string:
		fields := strings.Fields(v)
		if len(fields) == 0 {
			return "", nil, usageErr("check: cmd is empty")
		}
		return fields[0], fields[1:], nil
	case []any:
		if len(v) == 0 {
			return "", nil, usageErr("check: cmd array is empty")
		}
		parts := make([]string, 0, len(v))
		for _, it := range v {
			parts = append(parts, fmt.Sprint(it))
		}
		return parts[0], parts[1:], nil
	case []string:
		if len(v) == 0 {
			return "", nil, usageErr("check: cmd array is empty")
		}
		return v[0], v[1:], nil
	default:
		return "", nil, usageErr("check: 'cmd' (array or string) or 'exe' is required")
	}
}

func runCheck(c *Client, opts *GlobalOptions, spec *CheckSpec) (*CheckReport, error) {
	if len(spec.Cases) == 0 {
		return nil, usageErr("check: 'cases' must contain at least one test case")
	}
	fileName, prefixArgs, err := resolveCheckCommand(spec)
	if err != nil {
		return nil, err
	}
	timeoutMs := spec.TimeoutSec * 1000
	if timeoutMs <= 0 {
		timeoutMs = 15000
	}

	// Fast path: native parallel server endpoint POST /api/v1/exec/check (zero PowerShell startup).
	if outcomes, ok, err := tryNativeExecCheck(c, opts, spec, fileName, prefixArgs, timeoutMs); err != nil {
		return nil, err
	} else if ok {
		return evaluateCheckOutcomes(spec.Cases, outcomes), nil
	}

	type runnerCase struct {
		Args []string          `json:"args"`
		Env  map[string]string `json:"env,omitempty"`
	}
	type runnerPayload struct {
		File       string            `json:"file"`
		PrefixArgs []string          `json:"prefix_args"`
		Env        map[string]string `json:"env,omitempty"`
		TimeoutMs  int               `json:"timeout_ms"`
		Cases      []runnerCase      `json:"cases"`
	}
	rp := runnerPayload{
		File:       fileName,
		PrefixArgs: prefixArgs,
		Env:        spec.Env,
		TimeoutMs:  timeoutMs,
		Cases:      make([]runnerCase, 0, len(spec.Cases)),
	}
	for _, tc := range spec.Cases {
		a := tc.Args
		if a == nil {
			a = []string{}
		}
		rp.Cases = append(rp.Cases, runnerCase{Args: a, Env: tc.Env})
	}
	payloadBytes, err := json.Marshal(rp)
	if err != nil {
		return nil, err
	}
	b64 := base64.StdEncoding.EncodeToString(payloadBytes)

	// Single in-memory PowerShell runner: zero temp files, exact ArgumentList, async stdout/stderr read.
	const marker = "__LMCP_CHECK_JSON__"
	script := fmt.Sprintf(`$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[System.Text.UTF8Encoding]::new($false);
$cfg = [System.Text.Encoding]::UTF8.GetString([Convert]::FromBase64String('%s')) | ConvertFrom-Json -Depth 20;
$res = [System.Collections.Generic.List[object]]::new();
$idx = 0;
foreach ($tc in $cfg.cases) {
  $psi = [System.Diagnostics.ProcessStartInfo]::new();
  $psi.FileName = [string]$cfg.file;
  $psi.WorkingDirectory = (Get-Location).Path;
  $psi.UseShellExecute = $false;
  $psi.RedirectStandardOutput = $true;
  $psi.RedirectStandardError = $true;
  $psi.StandardOutputEncoding = [System.Text.UTF8Encoding]::new($false);
  $psi.StandardErrorEncoding = [System.Text.UTF8Encoding]::new($false);
  foreach ($a in @($cfg.prefix_args)) { if ($null -ne $a) { [void]$psi.ArgumentList.Add([string]$a) } }
  foreach ($a in @($tc.args)) { if ($null -ne $a) { [void]$psi.ArgumentList.Add([string]$a) } }
  if ($null -ne $cfg.env) { foreach ($p in $cfg.env.PSObject.Properties) { $psi.Environment[$p.Name] = [string]$p.Value } }
  if ($null -ne $tc.env) { foreach ($p in $tc.env.PSObject.Properties) { $psi.Environment[$p.Name] = [string]$p.Value } }
  try {
    $proc = [System.Diagnostics.Process]::Start($psi);
    $outTask = $proc.StandardOutput.ReadToEndAsync();
    $errTask = $proc.StandardError.ReadToEndAsync();
    $done = $proc.WaitForExit([int]$cfg.timeout_ms);
    if (-not $done) {
      try { $proc.Kill($true) } catch { try { $proc.Kill() } catch {} }
      $res.Add(@{i=$idx; exit=124; out=''; err=''; timed_out=$true});
    } else {
      $o = $outTask.GetAwaiter().GetResult();
      $e = $errTask.GetAwaiter().GetResult();
      $res.Add(@{i=$idx; exit=$proc.ExitCode; out=$o; err=$e});
    }
    $proc.Dispose();
  } catch {
    $res.Add(@{i=$idx; exit=127; out=''; err=''; error=$_.Exception.Message});
  }
  $idx++;
}
Write-Output ('%s' + (ConvertTo-Json -InputObject @($res) -Compress -Depth 10))`, b64, marker)

	body := map[string]any{
		"command":     script,
		"shell":       "pwsh",
		"filter_mode": "raw",
	}
	if spec.Cwd != "" {
		body["cwd"] = spec.Cwd
	} else if opts.Cwd != "" {
		body["cwd"] = opts.Cwd
	}
	if opts.JobTimeout >= 0 {
		body["timeout_sec"] = opts.JobTimeout
	}

	data, err := execShellRaw(c, opts, body)
	if err != nil {
		return nil, err
	}
	stdout := getString(data, "stdout")
	pos := strings.LastIndex(stdout, marker)
	if pos < 0 {
		stderr := strings.TrimSpace(getString(data, "stderr"))
		return nil, fmt.Errorf("check runner failed (exit %d): %s %s", shellExitCode(data), strings.TrimSpace(stdout), stderr)
	}
	jsonText := strings.TrimSpace(stdout[pos+len(marker):])
	var outcomes []checkRawOutcome
	if err := json.Unmarshal([]byte(jsonText), &outcomes); err != nil {
		return nil, fmt.Errorf("check runner returned invalid JSON: %v", err)
	}
	return evaluateCheckOutcomes(spec.Cases, outcomes), nil
}

func tryNativeExecCheck(c *Client, opts *GlobalOptions, spec *CheckSpec, fileName string, prefixArgs []string, timeoutMs int) ([]checkRawOutcome, bool, error) {
	type nativeCase struct {
		Args []string          `json:"args"`
		Env  map[string]string `json:"env,omitempty"`
	}
	cases := make([]nativeCase, 0, len(spec.Cases))
	for _, tc := range spec.Cases {
		a := tc.Args
		if a == nil {
			a = []string{}
		}
		cases = append(cases, nativeCase{Args: a, Env: tc.Env})
	}
	body := map[string]any{
		"file":        fileName,
		"prefix_args": prefixArgs,
		"timeout_ms":  timeoutMs,
		"cases":       cases,
	}
	if len(spec.Env) > 0 {
		body["env"] = spec.Env
	}
	if spec.Cwd != "" {
		body["cwd"] = spec.Cwd
	} else if opts.Cwd != "" {
		body["cwd"] = opts.Cwd
	}
	var resp struct {
		Outcomes []checkRawOutcome `json:"outcomes"`
	}
	status, env, raw, err := c.do(http.MethodPost, "/api/v1/exec/check", body, &resp)
	if err != nil {
		return nil, false, err
	}
	if status == http.StatusNotFound {
		// Older bridge without /api/v1/exec/check: fall back to PowerShell runner.
		return nil, false, nil
	}
	if status != http.StatusOK || env == nil || !env.Ok {
		return nil, false, errorFromEnvelope(status, env, raw)
	}
	return resp.Outcomes, true, nil
}

func execShellRaw(c *Client, opts *GlobalOptions, body map[string]any) (map[string]any, error) {
	if opts.Sync {
		var data map[string]any
		status, env, raw, err := c.do(http.MethodPost, "/api/v1/shell/exec", body, &data)
		if err != nil {
			return nil, err
		}
		if status == http.StatusAccepted && env != nil && env.ApprovalID != "" {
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
	var data map[string]any
	status, env, raw, err := c.do(http.MethodPost, "/api/v1/shell/start", body, &data)
	if err != nil {
		return nil, err
	}
	jobID := ""
	switch {
	case status == http.StatusOK && env != nil && env.Ok:
		jobID = getString(data, "job_id")
	case status == http.StatusAccepted && env != nil && env.ApprovalID != "":
		jobID = env.JobID
		if jobID == "" {
			jobID = getString(data, "job_id")
		}
		if err := waitApprovalForJob(c, env.ApprovalID); err != nil {
			return nil, err
		}
	default:
		return nil, errorFromEnvelope(status, env, raw)
	}
	if jobID == "" {
		return nil, &APIError{Code: "NO_JOB_ID", Message: "bridge response did not include job_id"}
	}
	return pollJob(c, jobID, "raw")
}

func normalizeCheckText(s string) string {
	s = strings.ReplaceAll(s, "\r\n", "\n")
	s = strings.ReplaceAll(s, "\r", "\n")
	return strings.TrimRight(s, "\n")
}

func evaluateCheckOutcomes(cases []CheckCase, outcomes []checkRawOutcome) *CheckReport {
	byIdx := make(map[int]checkRawOutcome, len(outcomes))
	for _, o := range outcomes {
		byIdx[o.Index] = o
	}
	report := &CheckReport{Total: len(cases)}
	for i, tc := range cases {
		o, ok := byIdx[i]
		if !ok {
			report.Failures = append(report.Failures, CheckFailure{
				Index: i + 1, Name: tc.Name, Args: tc.Args, Reason: "no outcome returned",
			})
			continue
		}
		if reasons := checkSingleCase(tc, o); len(reasons) > 0 {
			report.Failures = append(report.Failures, CheckFailure{
				Index:  i + 1,
				Name:   tc.Name,
				Args:   tc.Args,
				Reason: strings.Join(reasons, "; "),
			})
		} else {
			report.Passed++
		}
	}
	report.AllPass = len(report.Failures) == 0
	return report
}

func checkSingleCase(tc CheckCase, o checkRawOutcome) []string {
	var reasons []string
	if o.Error != "" {
		return []string{"process start error: " + o.Error}
	}
	if o.TimedOut {
		return []string{"timed out"}
	}
	wantExit := 0
	if tc.Exit != nil {
		wantExit = *tc.Exit
	}
	if o.ExitCode != wantExit {
		reasons = append(reasons, fmt.Sprintf("exit=%d want=%d", o.ExitCode, wantExit))
	}
	normOut := normalizeCheckText(o.Stdout)
	normErr := normalizeCheckText(o.Stderr)

	if tc.Stdout != nil {
		want := normalizeCheckText(*tc.Stdout)
		if normOut != want {
			reasons = append(reasons, fmt.Sprintf("stdout=%q want=%q", truncateShort(normOut, 160), truncateShort(want, 160)))
		}
	}
	if tc.StdoutContains != "" && !strings.Contains(normOut, tc.StdoutContains) {
		reasons = append(reasons, fmt.Sprintf("stdout missing %q (got %q)", tc.StdoutContains, truncateShort(normOut, 140)))
	}
	if tc.StdoutEmpty && strings.TrimSpace(normOut) != "" {
		reasons = append(reasons, fmt.Sprintf("stdout not empty: %q", truncateShort(normOut, 120)))
	}
	if tc.Stderr != nil {
		want := normalizeCheckText(*tc.Stderr)
		if normErr != want {
			reasons = append(reasons, fmt.Sprintf("stderr=%q want=%q", truncateShort(normErr, 160), truncateShort(want, 160)))
		}
	}
	if tc.StderrContains != "" && !strings.Contains(normErr, tc.StderrContains) {
		reasons = append(reasons, fmt.Sprintf("stderr missing %q (got %q)", tc.StderrContains, truncateShort(normErr, 140)))
	}
	if tc.StderrEmpty && strings.TrimSpace(normErr) != "" {
		reasons = append(reasons, fmt.Sprintf("stderr not empty: %q", truncateShort(normErr, 120)))
	}
	if tc.StderrNonEmpty && strings.TrimSpace(normErr) == "" {
		reasons = append(reasons, "stderr empty (expected non-empty)")
	}
	if len(tc.JSON) > 0 {
		var parsed map[string]any
		if err := json.Unmarshal([]byte(strings.TrimSpace(normOut)), &parsed); err != nil {
			reasons = append(reasons, fmt.Sprintf("invalid JSON stdout %q: %v", truncateShort(normOut, 120), err))
		} else {
			for k, wantVal := range tc.JSON {
				gotVal, exists := parsed[k]
				if !exists {
					reasons = append(reasons, fmt.Sprintf("json missing key %q", k))
					continue
				}
				if !jsonValuesEqual(gotVal, wantVal) {
					reasons = append(reasons, fmt.Sprintf("json.%s=%v(%T) want=%v", k, gotVal, gotVal, wantVal))
				}
			}
		}
	}
	if len(reasons) > 0 && tc.Stderr == nil && !tc.StderrNonEmpty && strings.TrimSpace(normErr) != "" && !strings.Contains(strings.Join(reasons, " "), "stderr") {
		reasons = append(reasons, fmt.Sprintf("stderr=%q", truncateShort(normErr, 140)))
	}
	return reasons
}

func jsonValuesEqual(got, want any) bool {
	if wf, wok := want.(float64); wok {
		gf, gok := got.(float64)
		if !gok {
			return false
		}
		return math.Abs(gf-wf) <= 1e-9
	}
	return fmt.Sprintf("%v", got) == fmt.Sprintf("%v", want)
}

func truncateShort(s string, max int) string {
	r := []rune(s)
	if len(r) <= max {
		return s
	}
	return string(r[:max]) + "..."
}

func formatCheckReport(r *CheckReport) string {
	if r.AllPass {
		return fmt.Sprintf("PASS %d/%d\n", r.Passed, r.Total)
	}
	var sb strings.Builder
	sb.WriteString(fmt.Sprintf("FAIL %d/%d (%d passed)\n", len(r.Failures), r.Total, r.Passed))
	for _, f := range r.Failures {
		label := fmt.Sprintf("#%d", f.Index)
		if f.Name != "" {
			label += " " + f.Name
		}
		sb.WriteString(fmt.Sprintf("- %s [%s]: %s\n", label, strings.Join(f.Args, " "), f.Reason))
	}
	return sb.String()
}
