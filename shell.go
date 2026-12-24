package main

import (
	"fmt"
	"net/http"
	"net/url"
	"os"
	"regexp"
	"strings"
	"time"
)

var (
	safeArgRe = regexp.MustCompile(`^[A-Za-z0-9_@%+=:,./\\~^-]+$`)
	shellOps  = map[string]bool{
		"|": true, "||": true, "&&": true, ";": true, ">": true, ">>": true, "<": true, "&": true,
		"2>&1": true, "1>&2": true, "2>": true, "1>": true, "2>>": true, "1>>": true,
	}
)

func effectiveShell(c *Client, opts *GlobalOptions) string {
	if opts.Shell != "" {
		switch strings.ToLower(opts.Shell) {
		case "cmd", "powershell", "pwsh":
			return strings.ToLower(opts.Shell)
		}
		return strings.ToLower(opts.Shell)
	}
	if s := strings.ToLower(c.DefaultShell()); s != "" {
		return s
	}
	return "pwsh"
}

// buildCommandString joins appended command arguments into one shell command line.
// A single argument is passed through verbatim (so complex scripts/quoted strings keep working).
func buildCommandString(args []string, shell string) string {
	if len(args) == 1 {
		return args[0]
	}
	parts := make([]string, 0, len(args))
	for _, arg := range args {
		if shellOps[arg] {
			parts = append(parts, arg)
			continue
		}
		if safeArgRe.MatchString(arg) {
			parts = append(parts, arg)
			continue
		}
		if shell == "cmd" {
			parts = append(parts, `"`+strings.ReplaceAll(arg, `"`, `\"`)+`"`)
		} else {
			parts = append(parts, "'"+strings.ReplaceAll(arg, "'", "''")+"'")
		}
	}
	return strings.Join(parts, " ")
}

func buildEnvMap(envArgs []string) map[string]any {
	if len(envArgs) == 0 {
		return nil
	}
	m := make(map[string]any, len(envArgs))
	for _, item := range envArgs {
		eq := strings.IndexByte(item, '=')
		if eq < 0 {
			m[item] = nil // null value removes the inherited variable
			continue
		}
		m[item[:eq]] = item[eq+1:]
	}
	return m
}

func runWrappedShell(c *Client, opts *GlobalOptions, args []string) int {
	if len(args) == 0 {
		return failError(c, usageErr("no command given after options"))
	}
	shell := effectiveShell(c, opts)
	commandText := buildCommandString(args, shell)

	body := map[string]any{"command": commandText}
	if opts.Shell != "" {
		body["shell"] = strings.ToLower(opts.Shell)
	}
	if opts.Cwd != "" {
		body["cwd"] = opts.Cwd
	}
	if env := buildEnvMap(opts.Env); env != nil {
		body["env"] = env
	}
	body["filter_mode"] = effectiveFilter(opts)
	if opts.JobTimeout >= 0 {
		body["timeout_sec"] = opts.JobTimeout
	}

	if opts.Sync {
		return runSyncShell(c, opts, body)
	}
	return runAsyncShell(c, opts, body)
}

func finalizeWrappedShell(c *Client, opts *GlobalOptions, commandText string, data map[string]any, start time.Time) int {
	durationMs := time.Since(start).Milliseconds()
	data["duration_ms"] = durationMs
	if c.LastRequestID != "" {
		data["request_id"] = c.LastRequestID
	}
	combined := combineShellOutput(data)
	rawBytes := len(combined)
	exitCode := shellExitCode(data)

	// Bypass denoising when --full, --text, explicit view, or custom server filter is active.
	if !opts.FullOutput && !c.TextMode && !opts.View.active() && opts.Filter == "" {
		maxInline := clientInlineChars
		if opts.MaxChars > 0 {
			maxInline = opts.MaxChars
		}
		var historyID string
		if len([]rune(combined)) > maxInline {
			if dir, err := resolveHistoryDir(opts); err == nil {
				if id, _, herr := saveHistoryWithID(dir, combined, getString(data, "request_id")); herr == nil {
					historyID = id
				}
			}
		}
		rawStdout := getString(data, "stdout")
		rawStderr := getString(data, "stderr")
		den := denoiseCommandOutputWithStreams(commandText, rawStdout, rawStderr, opts.Cwd, exitCode, durationMs, historyID, maxInline)
		if hint := detectMisplacedViewFlagHint(commandText, exitCode); hint != "" {
			if den.Text != "" {
				den.Text += "\n" + hint
			} else {
				den.Text = hint
			}
		}
		if den.Truncated {
			data["output_state"] = "filtered_truncated"
		} else {
			data["output_state"] = "filtered"
		}
		var outBuf strings.Builder
		fmt.Fprintf(&outBuf, "exit_code: %d\noutput: %s\n%s\n", exitCode, getString(data, "output_state"), den.Summary)
		if den.Text != "" {
			outBuf.WriteString(den.Text)
			outBuf.WriteByte('\n')
		}
		rendered := outBuf.String()
		emittedBytes := len(rendered)
		if c.JSONMode {
			emittedBytes = len(den.Text)
		}
		data["exit_code"] = exitCode
		data["raw_bytes"] = rawBytes
		data["emitted_bytes"] = emittedBytes
		data["truncated"] = den.Truncated
		if historyID != "" {
			data["history_id"] = historyID
		}
		if den.RuleName != "" {
			data["rule"] = den.RuleName
		}
		data["stdout"] = den.Text
		data["stderr"] = ""
		recordStatsEventWithMeta(opts, commandText, rawBytes, emittedBytes, 1, den.Truncated || den.RawLines > den.EmittedLines || rawBytes > emittedBytes)
		if c.JSONMode {
			printJSON(data)
			return exitCode
		}
		fmt.Fprint(os.Stdout, rendered)
		return exitCode
	}

	if err := applyClientOutputPolicy(opts, data); err != nil {
		return failError(c, err)
	}
	data["exit_code"] = exitCode
	data["raw_bytes"] = rawBytes
	emitted := combineShellOutput(data)
	data["emitted_bytes"] = len(emitted)
	recordStatsEventWithMeta(opts, commandText, rawBytes, len(emitted), 1, getBool(data, "truncated") || getBool(data, "client_truncated"))
	return finishShell(c, data)
}

// executeShellCapture runs a single shell command through the standard First-Match-Wins denoiser,
// view/truncation policy, history saver, and stats recorder, returning the rendered text without
// writing to os.Stdout (used by MCP tools).
func executeShellCapture(c *Client, opts *GlobalOptions, commandText string) (string, int, error) {
	if strings.TrimSpace(commandText) == "" {
		return "", 2, usageErr("command is required")
	}
	body := map[string]any{"command": commandText}
	if opts.Shell != "" {
		body["shell"] = strings.ToLower(opts.Shell)
	}
	if opts.Cwd != "" {
		body["cwd"] = opts.Cwd
	}
	if env := buildEnvMap(opts.Env); env != nil {
		body["env"] = env
	}
	body["filter_mode"] = effectiveFilter(opts)
	if opts.JobTimeout > 0 {
		body["timeout_sec"] = opts.JobTimeout
	}

	start := time.Now()
	data, err := callData(c, http.MethodPost, "/api/v1/shell/exec", body)
	if err != nil {
		return "", 1, err
	}
	durationMs := time.Since(start).Milliseconds()
	data["duration_ms"] = durationMs
	if c.LastRequestID != "" {
		data["request_id"] = c.LastRequestID
	}
	combined := combineShellOutput(data)
	rawBytes := len(combined)
	exitCode := shellExitCode(data)

	if !opts.FullOutput && !c.TextMode && !opts.View.active() && opts.Filter == "" {
		maxInline := clientInlineChars
		if opts.MaxChars > 0 {
			maxInline = opts.MaxChars
		}
		var historyID string
		if len([]rune(combined)) > maxInline {
			if dir, derr := resolveHistoryDir(opts); derr == nil {
				if id, _, herr := saveHistoryWithID(dir, combined, getString(data, "request_id")); herr == nil {
					historyID = id
				}
			}
		}
		rawStdout := getString(data, "stdout")
		rawStderr := getString(data, "stderr")
		den := denoiseCommandOutputWithStreams(commandText, rawStdout, rawStderr, opts.Cwd, exitCode, durationMs, historyID, maxInline)
		outputState := "filtered"
		if den.Truncated {
			outputState = "filtered_truncated"
		}
		var outBuf strings.Builder
		fmt.Fprintf(&outBuf, "exit_code: %d\noutput: %s\n%s\n", exitCode, outputState, den.Summary)
		if den.Text != "" {
			outBuf.WriteString(den.Text)
			outBuf.WriteByte('\n')
		}
		rendered := outBuf.String()
		recordStatsEventWithMeta(opts, commandText, rawBytes, len(rendered), 1, den.Truncated || den.RawLines > den.EmittedLines || rawBytes > len(rendered))
		return rendered, exitCode, nil
	}

	if err := applyClientOutputPolicy(opts, data); err != nil {
		return "", 1, err
	}
	data["exit_code"] = exitCode
	data["raw_bytes"] = rawBytes
	emitted := combineShellOutput(data)
	recordStatsEventWithMeta(opts, commandText, rawBytes, len(emitted), 1, getBool(data, "truncated") || getBool(data, "client_truncated"))

	var outBuf strings.Builder
	fmt.Fprintf(&outBuf, "exit_code: %d\n", exitCode)
	if hid := getString(data, "history_id"); hid != "" {
		fmt.Fprintf(&outBuf, "history_id: %s\n", hid)
	}
	if emitted != "" {
		outBuf.WriteString(emitted)
		if !strings.HasSuffix(emitted, "\n") {
			outBuf.WriteByte('\n')
		}
	}
	return outBuf.String(), exitCode, nil
}

func firstCommandWord(cmd string) string {
	fields := strings.Fields(strings.TrimSpace(cmd))
	if len(fields) == 0 {
		return "shell"
	}
	return fields[0]
}

// effectiveFilter defaults to "raw" so the server sends the command output as-is; the CLI
// keeps the original locally and performs 1K truncation/history on the client side.
func effectiveFilter(opts *GlobalOptions) string {
	if opts.Filter != "" {
		return opts.Filter
	}
	return "raw"
}

func runSyncShell(c *Client, opts *GlobalOptions, body map[string]any) int {
	start := time.Now()
	var data map[string]any
	status, env, raw, err := c.do(http.MethodPost, "/api/v1/shell/exec", body, &data)
	if err != nil {
		return failError(c, err)
	}
	if status == http.StatusAccepted && env != nil && env.ApprovalID != "" {
		result, err := waitApprovalExec(c, env.ApprovalID)
		if err != nil {
			return failError(c, err)
		}
		data = result
	} else {
		if status != http.StatusOK || env == nil || !env.Ok {
			return failError(c, errorFromEnvelope(status, env, raw))
		}
		if data == nil {
			data = map[string]any{}
		}
	}
	return finalizeWrappedShell(c, opts, getString(body, "command"), data, start)
}

func runAsyncShell(c *Client, opts *GlobalOptions, body map[string]any) int {
	start := time.Now()
	var data map[string]any
	status, env, raw, err := c.do(http.MethodPost, "/api/v1/shell/start", body, &data)
	if err != nil {
		return failError(c, err)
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
			return failError(c, err)
		}
	default:
		return failError(c, errorFromEnvelope(status, env, raw))
	}
	if jobID == "" {
		return failError(c, &APIError{Code: "NO_JOB_ID", Message: "bridge response did not include job_id"})
	}

	final, err := pollJob(c, jobID, effectiveFilter(opts))
	if err != nil {
		return failError(c, err)
	}
	return finalizeWrappedShell(c, opts, getString(body, "command"), final, start)
}

func getApproval(c *Client, approvalID string) (map[string]any, error) {
	var data map[string]any
	status, env, raw, err := c.do(http.MethodGet, "/api/v1/approval/"+url.PathEscape(approvalID), nil, &data)
	if err != nil {
		return nil, err
	}
	if status != http.StatusOK || env == nil || !env.Ok {
		return nil, errorFromEnvelope(status, env, raw)
	}
	if data == nil {
		data = map[string]any{}
	}
	return data, nil
}

func approvalFailure(ap map[string]any) error {
	msg := getString(ap, "message")
	if getString(ap, "status") == "timeout" {
		code := "APPROVAL_TIMEOUT"
		return &APIError{Code: code, Message: firstNonEmpty(msg, "Approval timed out and the operation was denied"), Hint: "Retry when the local user is available to approve the popup."}
	}
	return &APIError{Code: "APPROVAL_DENIED", Message: firstNonEmpty(msg, "Operation denied by local user")}
}

func executionFailure(ap map[string]any) error {
	ee := getMap(ap, "execution_error")
	if ee == nil {
		return &APIError{Code: "EXECUTION_FAILED", Message: "approved operation failed without error details"}
	}
	return &APIError{Code: getString(ee, "code"), Message: getString(ee, "message"), Hint: getString(ee, "hint")}
}

// waitApprovalForJob waits until a pending shell/start approval is approved (the job starts automatically)
// or denied/timed out.
func waitApprovalForJob(c *Client, approvalID string) error {
	for i := 0; i < 12000; i++ { // up to ~1h at 300ms
		ap, err := getApproval(c, approvalID)
		if err != nil {
			return err
		}
		switch getString(ap, "status") {
		case "denied", "timeout":
			return approvalFailure(ap)
		case "approved":
			if getString(ap, "execution_state") == "failed" {
				return executionFailure(ap)
			}
			return nil
		}
		time.Sleep(300 * time.Millisecond)
	}
	return &APIError{Code: "APPROVAL_WAIT_TIMEOUT", Message: "timed out waiting for approval " + approvalID}
}

// waitApprovalExec waits until a pending shell/exec approval completes in the background and returns
// the stored shell snapshot (approval.result).
func waitApprovalExec(c *Client, approvalID string) (map[string]any, error) {
	for i := 0; i < 12000; i++ {
		ap, err := getApproval(c, approvalID)
		if err != nil {
			return nil, err
		}
		switch getString(ap, "status") {
		case "denied", "timeout":
			return nil, approvalFailure(ap)
		case "approved":
			switch getString(ap, "execution_state") {
			case "failed":
				return nil, executionFailure(ap)
			case "completed":
				result := getMap(ap, "result")
				if result == nil {
					result = map[string]any{}
				}
				return result, nil
			}
		}
		time.Sleep(250 * time.Millisecond)
	}
	return nil, &APIError{Code: "APPROVAL_WAIT_TIMEOUT", Message: "timed out waiting for approved operation " + approvalID}
}

func pollJob(c *Client, jobID, filterMode string) (map[string]any, error) {
	body := map[string]any{"job_id": jobID}
	if filterMode != "" {
		body["filter_mode"] = filterMode
	}
	delay := 150 * time.Millisecond
	for {
		data, err := callData(c, http.MethodPost, "/api/v1/shell/status", body)
		if err != nil {
			return nil, err
		}
		state := getString(data, "state")
		if state == "exited" || state == "killed" {
			return data, nil
		}
		time.Sleep(delay)
		if delay < 500*time.Millisecond {
			delay += 100 * time.Millisecond
		}
	}
}

func finishShell(c *Client, data map[string]any) int {
	if c.TextMode {
		fmt.Fprint(os.Stdout, getString(data, "stdout"))
		if stderr := getString(data, "stderr"); stderr != "" {
			fmt.Fprint(os.Stderr, stderr)
		}
	} else if c.JSONMode {
		printJSON(data)
	} else {
		printShellMarkdown(data)
	}
	return shellExitCode(data)
}

func markdownFence(content string) string {
	maxRun, run := 0, 0
	for _, r := range content {
		if r == '`' {
			run++
			if run > maxRun {
				maxRun = run
			}
		} else {
			run = 0
		}
	}
	n := 3
	if maxRun >= 3 {
		n = maxRun + 1
	}
	return strings.Repeat("`", n)
}

// printShellMarkdown returns the compact default response for wrapped commands:
// only exit_code, one output state, optional truncation/history pointers, and the output itself.
// No JSON braces/escapes and none of the verbose job/offset/approval/null fields.
func printShellMarkdown(data map[string]any) {
	fmt.Fprintf(os.Stdout, "exit_code: %d\n", shellExitCode(data))
	state := getString(data, "output_state")
	if state == "" {
		state = "full"
	}
	fmt.Fprintf(os.Stdout, "output: %s\n", state)
	if errMsg := getString(data, "error"); errMsg != "" {
		fmt.Fprintf(os.Stdout, "error: %s\n", strings.ReplaceAll(strings.ReplaceAll(errMsg, "\r", " "), "\n", " "))
	}
	truncated := getBool(data, "truncated") || getBool(data, "client_truncated") || getBool(data, "view_truncated")
	if truncated {
		if historyID := getString(data, "history_id"); historyID != "" {
			fmt.Fprintf(os.Stdout, "history_id: %s\n", historyID)
		}
		nextCmd := firstNonEmpty(getString(data, "history_view_command"), getString(data, "history_command"))
		if nextCmd != "" {
			fmt.Fprintf(os.Stdout, "next: %s\n", nextCmd)
		}
		grepCmd := getString(data, "history_grep_command")
		if grepCmd != "" && grepCmd != nextCmd {
			fmt.Fprintf(os.Stdout, "grep: %s\n", grepCmd)
		}
		if hint := getString(data, "truncation_hint"); hint != "" {
			fmt.Fprintf(os.Stdout, "hint: %s\n", hint)
		}
	}
	stdout := getString(data, "stdout")
	stderr := getString(data, "stderr")
	if stdout != "" {
		fence := markdownFence(stdout)
		fmt.Fprintf(os.Stdout, "\n%s%s\n", fence, "text")
		fmt.Fprint(os.Stdout, stdout)
		if !strings.HasSuffix(stdout, "\n") {
			fmt.Fprintln(os.Stdout)
		}
		fmt.Fprintln(os.Stdout, fence)
	}
	if stderr != "" {
		fence := markdownFence(stderr)
		fmt.Fprintf(os.Stdout, "\n%s%s\n", fence, "text")
		fmt.Fprint(os.Stdout, stderr)
		if !strings.HasSuffix(stderr, "\n") {
			fmt.Fprintln(os.Stdout)
		}
		fmt.Fprintln(os.Stdout, fence)
	}
}

func shellExitCode(data map[string]any) int {
	state := getString(data, "state")
	if state == "exited" {
		if ec, ok := getNumber(data, "exit_code"); ok {
			return int(ec)
		}
		return 0
	}
	if getBool(data, "timed_out") {
		return 124
	}
	if state == "killed" {
		return 137
	}
	return 1
}



func firstNonEmpty(values ...string) string {
	for _, v := range values {
		if v != "" {
			return v
		}
	}
	return ""
}
