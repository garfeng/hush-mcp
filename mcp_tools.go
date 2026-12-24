//go:build !nomcp

package main

import (
	"context"
	"fmt"
	"strings"
	"time"

	"github.com/modelcontextprotocol/go-sdk/mcp"
)

func boolPtr(v bool) *bool { return &v }

// MCPToolRuntime holds shared server configuration and guardrails for MCP tool handlers.
type MCPToolRuntime struct {
	RootDir        string
	ReadOnly       bool
	HistoryDir     string
	MaxTimeoutSec  int
	ExecPolicy     *MCPExecPolicy
	Concurrency    *MCPConcurrencyGuard
	Audit          *MCPAuditLogger
}

type lshCtxInput struct {
	Dir      string `json:"dir,omitempty" jsonschema:"Workspace subdirectory (relative to root)"`
	Depth    int    `json:"depth,omitempty" jsonschema:"Max directory tree depth (default 4)"`
	MaxChars int    `json:"max_chars,omitempty" jsonschema:"Max output characters (default 16000)"`
	NoFiles  bool   `json:"no_files,omitempty" jsonschema:"Skip inline key file snippets"`
}

type lshHistoryInput struct {
	HistoryID  string `json:"history_id" jsonschema:"22-char base62 history_id returned by a previous call"`
	Mode       string `json:"mode,omitempty" jsonschema:"Slice mode: tail (default), head, grep, cat, or full"`
	Lines      int    `json:"lines,omitempty" jsonschema:"Line count for tail/head/cat (default 80, cat 200)"`
	Offset     int    `json:"offset,omitempty" jsonschema:"0-based start line offset for cat mode"`
	Pattern    string `json:"pattern,omitempty" jsonschema:"Search pattern for grep mode"`
	Regex      bool   `json:"regex,omitempty" jsonschema:"Treat pattern as regular expression in grep mode"`
	IgnoreCase bool   `json:"ignore_case,omitempty" jsonschema:"Case-insensitive grep"`
	Context    int    `json:"context,omitempty" jsonschema:"Context lines around grep matches (default 2)"`
}

type lshBatchInput struct {
	Steps    []string `json:"steps" jsonschema:"Ordered @directives, e.g. ['@tree src -d 2', '@grep foo src', '@cat a.go:1-80', '@test']"`
	Cwd      string   `json:"cwd,omitempty" jsonschema:"Working directory relative to workspace root"`
	Full     bool     `json:"full,omitempty" jsonschema:"Bypass denoising and truncation"`
	MaxChars int      `json:"max_chars,omitempty" jsonschema:"Per-step inline character cap (default 16384)"`
}

type lshRunInput struct {
	Cmd        string `json:"cmd" jsonschema:"Shell command to execute through the First-Match-Wins denoiser"`
	Cwd        string `json:"cwd,omitempty" jsonschema:"Working directory relative to workspace root"`
	View       string `json:"view,omitempty" jsonschema:"Optional output view: tail:N, head:N, grep:PAT, or fuzzy:Q"`
	Full       bool   `json:"full,omitempty" jsonschema:"Bypass denoising and truncation"`
	TimeoutSec int    `json:"timeout_sec,omitempty" jsonschema:"Command timeout in seconds"`
}

type lshPatchInput struct {
	Diff     string `json:"diff" jsonschema:"Unified diff text to apply atomically via git apply"`
	Cwd      string `json:"cwd,omitempty" jsonschema:"Working directory relative to workspace root"`
	DryRun   bool   `json:"dry_run,omitempty" jsonschema:"Check patch cleanly without modifying files"`
	Reverse  bool   `json:"reverse,omitempty" jsonschema:"Apply patch in reverse (-R)"`
	ThreeWay bool   `json:"three_way,omitempty" jsonschema:"Enable 3-way merge fallback (--3way)"`
	Strip    int    `json:"strip,omitempty" jsonschema:"Strip N leading path components (-pN); omit for default"`
}

// NewLshMCPServer builds an MCP Server scoped to the given principal's effective permissions.
// When principal is nil (local stdio mode), permissions are governed solely by rt.ReadOnly.
func NewLshMCPServer(rt *MCPToolRuntime, principal *MCPPrincipal) *mcp.Server {
	effectiveReadOnly := rt.ReadOnly
	canExec := !effectiveReadOnly
	canWrite := !effectiveReadOnly
	if principal != nil {
		if principal.ReadOnly {
			effectiveReadOnly = true
		}
		canExec = !effectiveReadOnly && principal.CanExec()
		canWrite = !effectiveReadOnly && principal.CanWrite()
	}

	srv := mcp.NewServer(&mcp.Implementation{
		Name:    "lsh",
		Version: cliVersion,
	}, nil)

	// 1. lsh_ctx (always read-only)
	mcp.AddTool(srv, &mcp.Tool{
		Name:        "lsh_ctx",
		Description: "Get workspace tree, project type, key files, and skeletal map in one call.",
		Annotations: &mcp.ToolAnnotations{
			Title:           "Workspace Context",
			ReadOnlyHint:    true,
			DestructiveHint: boolPtr(false),
			IdempotentHint:  true,
			OpenWorldHint:   boolPtr(false),
		},
	}, func(ctx context.Context, req *mcp.CallToolRequest, in lshCtxInput) (*mcp.CallToolResult, any, error) {
		start := time.Now()
		p := effectivePrincipal(ctx, principal)
		c, _, err := rt.newScopedClient(ctx, in.Dir, true)
		if err != nil {
			rt.auditTool(p, "lsh_ctx", "", nil, start, err.Error())
			return nil, nil, err
		}
		depth := in.Depth
		if depth <= 0 {
			depth = 4
		}
		maxChars := in.MaxChars
		if maxChars <= 0 {
			maxChars = 16000
		}
		text, _, err := runCtx(c, ".", depth, maxChars, 4000, in.NoFiles, false)
		if err != nil {
			rt.auditTool(p, "lsh_ctx", "", nil, start, err.Error())
			return nil, nil, err
		}
		rt.auditTool(p, "lsh_ctx", "", nil, start, "")
		return mcpTextResult(text), nil, nil
	})

	// 2. lsh_history (always read-only)
	mcp.AddTool(srv, &mcp.Tool{
		Name:        "lsh_history",
		Description: "Slice saved command output offline by history_id (tail, head, grep, cat, full).",
		Annotations: &mcp.ToolAnnotations{
			Title:           "Offline History Slice",
			ReadOnlyHint:    true,
			DestructiveHint: boolPtr(false),
			IdempotentHint:  true,
			OpenWorldHint:   boolPtr(false),
		},
	}, func(ctx context.Context, req *mcp.CallToolRequest, in lshHistoryInput) (*mcp.CallToolResult, any, error) {
		start := time.Now()
		p := effectivePrincipal(ctx, principal)
		opts := &GlobalOptions{Cwd: rt.RootDir, HistoryDir: rt.HistoryDir}
		ctxN := in.Context
		if ctxN == 0 && strings.EqualFold(in.Mode, "grep") {
			ctxN = 2
		}
		out, err := queryHistoryCapture(opts, in.Mode, in.HistoryID, in.Pattern, in.Lines, in.Offset, ctxN, 200, in.Regex, in.IgnoreCase)
		if err != nil {
			rt.auditTool(p, "lsh_history", "", nil, start, err.Error())
			return nil, nil, err
		}
		rt.auditTool(p, "lsh_history", "", nil, start, "")
		return mcpTextResult(out), nil, nil
	})

	// 3. lsh_batch (annotations reflect whether exec is permitted)
	batchAnn := &mcp.ToolAnnotations{
		Title:           "Batch Read/Exec",
		ReadOnlyHint:    true,
		DestructiveHint: boolPtr(false),
		IdempotentHint:  true,
		OpenWorldHint:   boolPtr(false),
	}
	if canExec {
		batchAnn = &mcp.ToolAnnotations{
			Title:           "Batch Read/Exec",
			ReadOnlyHint:    false,
			DestructiveHint: boolPtr(true),
			IdempotentHint:  false,
			OpenWorldHint:   boolPtr(true),
		}
	}
	mcp.AddTool(srv, &mcp.Tool{
		Name:        "lsh_batch",
		Description: "Run multiple @directives (@tree, @ls, @find, @grep, @cat, @stat, @run, @build, @test) in one call.",
		Annotations: batchAnn,
	}, func(ctx context.Context, req *mcp.CallToolRequest, in lshBatchInput) (*mcp.CallToolResult, any, error) {
		start := time.Now()
		p := effectivePrincipal(ctx, principal)
		if len(in.Steps) == 0 {
			return nil, nil, usageErr("steps must be a non-empty array of @directives")
		}
		steps, err := parseBatchInput(strings.Join(in.Steps, "\n"))
		if err != nil {
			rt.auditTool(p, "lsh_batch", "", nil, start, err.Error())
			return nil, nil, err
		}
		batchReadOnly := !canExec
		if batchReadOnly {
			for _, st := range steps {
				if !isReadOnlyBatchOp(st.Op) {
					msg := fmt.Sprintf("step %q requires lsh:exec scope (blocked in read-only mode)", st.Op)
					rt.auditTool(p, "lsh_batch", st.Op, nil, start, msg)
					return nil, nil, &APIError{Code: "INSUFFICIENT_SCOPE", Message: msg}
				}
			}
		}

		c, effOpts, err := rt.newScopedClient(ctx, in.Cwd, batchReadOnly)
		if err != nil {
			rt.auditTool(p, "lsh_batch", "", nil, start, err.Error())
			return nil, nil, err
		}
		effOpts.FullOutput = in.Full
		if in.MaxChars > 0 {
			effOpts.MaxChars = in.MaxChars
		}
		if rt.MaxTimeoutSec > 0 {
			effOpts.JobTimeout = rt.MaxTimeoutSec
		}

		hasExec := false
		for _, st := range steps {
			if !isReadOnlyBatchOp(st.Op) {
				hasExec = true
				break
			}
		}
		if hasExec {
			release, aerr := rt.Concurrency.Acquire(ctx)
			if aerr != nil {
				rt.auditTool(p, "lsh_batch", "", nil, start, aerr.Error())
				return nil, nil, aerr
			}
			defer release()
		}

		stopProg := startProgressHeartbeat(ctx, req, "lsh_batch")
		defer stopProg()

		results, allOK := executeBatch(c, effOpts, steps)
		rawBytes := 0
		anyFiltered := false
		for _, r := range results {
			if r.RawBytes > 0 {
				rawBytes += r.RawBytes
			} else {
				rawBytes += len(r.Output)
			}
			if r.Truncated || (r.RawBytes > len(r.Output)) {
				anyFiltered = true
			}
		}
		formatted := formatBatchResultsWithOptions(results, len(steps), effOpts)
		recordStatsEventWithMeta(effOpts, "batch", rawBytes, len(formatted), len(steps), anyFiltered)

		exitCode := 0
		if !allOK {
			exitCode = 1
		}
		rt.auditTool(p, "lsh_batch", fmt.Sprintf("%d step(s)", len(steps)), &exitCode, start, "")
		res := mcpTextResult(formatted)
		if !allOK {
			res.IsError = true
		}
		return res, nil, nil
	})

	// 4. lsh_run
	mcp.AddTool(srv, &mcp.Tool{
		Name:        "lsh_run",
		Description: "Run a shell command with First-Match-Wins denoising, optional view slicing, and history capture.",
		Annotations: &mcp.ToolAnnotations{
			Title:           "Run Shell Command",
			ReadOnlyHint:    false,
			DestructiveHint: boolPtr(true),
			IdempotentHint:  false,
			OpenWorldHint:   boolPtr(true),
		},
	}, func(ctx context.Context, req *mcp.CallToolRequest, in lshRunInput) (*mcp.CallToolResult, any, error) {
		start := time.Now()
		p := effectivePrincipal(ctx, principal)
		if !canExec {
			msg := "lsh_run is blocked (requires lsh:exec scope and non-readonly mode)"
			rt.auditTool(p, "lsh_run", in.Cmd, nil, start, msg)
			return nil, nil, &APIError{Code: "INSUFFICIENT_SCOPE", Message: msg}
		}
		c, effOpts, err := rt.newScopedClient(ctx, in.Cwd, false)
		if err != nil {
			rt.auditTool(p, "lsh_run", in.Cmd, nil, start, err.Error())
			return nil, nil, err
		}
		effOpts.FullOutput = in.Full
		if strings.TrimSpace(in.View) != "" {
			v, verr := parseViewSpec(in.View)
			if verr != nil {
				rt.auditTool(p, "lsh_run", in.Cmd, nil, start, verr.Error())
				return nil, nil, verr
			}
			effOpts.View = v
		}
		timeoutSec := in.TimeoutSec
		if timeoutSec <= 0 {
			timeoutSec = rt.MaxTimeoutSec
		}
		if rt.MaxTimeoutSec > 0 && timeoutSec > rt.MaxTimeoutSec {
			timeoutSec = rt.MaxTimeoutSec
		}
		if timeoutSec > 0 {
			effOpts.JobTimeout = timeoutSec
		}

		release, aerr := rt.Concurrency.Acquire(ctx)
		if aerr != nil {
			rt.auditTool(p, "lsh_run", in.Cmd, nil, start, aerr.Error())
			return nil, nil, aerr
		}
		defer release()

		stopProg := startProgressHeartbeat(ctx, req, "lsh_run")
		defer stopProg()

		rendered, exitCode, err := executeShellCapture(c, effOpts, in.Cmd)
		if err != nil {
			rt.auditTool(p, "lsh_run", in.Cmd, nil, start, err.Error())
			return nil, nil, err
		}
		rt.auditTool(p, "lsh_run", in.Cmd, &exitCode, start, "")
		res := mcpTextResult(rendered)
		if exitCode != 0 {
			res.IsError = true
		}
		return res, nil, nil
	})

	// 5. lsh_patch (HIDDEN from tools/list and rejected when --readonly or lacking lsh:write)
	if canWrite {
		mcp.AddTool(srv, &mcp.Tool{
			Name:        "lsh_patch",
			Description: "Atomically validate and apply a unified diff (supports dry_run).",
			Annotations: &mcp.ToolAnnotations{
				Title:           "Apply Unified Diff",
				ReadOnlyHint:    false,
				DestructiveHint: boolPtr(true),
				IdempotentHint:  false,
				OpenWorldHint:   boolPtr(false),
			},
		}, func(ctx context.Context, req *mcp.CallToolRequest, in lshPatchInput) (*mcp.CallToolResult, any, error) {
			start := time.Now()
			p := effectivePrincipal(ctx, principal)
			if !canWrite {
				msg := "lsh_patch requires lsh:write scope"
				rt.auditTool(p, "lsh_patch", "", nil, start, msg)
				return nil, nil, &APIError{Code: "INSUFFICIENT_SCOPE", Message: msg}
			}
			c, _, err := rt.newScopedClient(ctx, in.Cwd, false)
			if err != nil {
				rt.auditTool(p, "lsh_patch", "", nil, start, err.Error())
				return nil, nil, err
			}
			strip := -1
			if in.Strip > 0 {
				strip = in.Strip
			}
			out, err := executePatchCapture(ctx, c.localBaseCwd(), rt.RootDir, in.Diff, in.DryRun, in.Reverse, in.ThreeWay, strip)
			if err != nil {
				rt.auditTool(p, "lsh_patch", "", nil, start, err.Error())
				return nil, nil, err
			}
			zero := 0
			rt.auditTool(p, "lsh_patch", "", &zero, start, "")
			return mcpTextResult(out), nil, nil
		})
	}

	return srv
}

func (rt *MCPToolRuntime) newScopedClient(ctx context.Context, relCwd string, readOnly bool) (*Client, *GlobalOptions, error) {
	base := rt.RootDir
	target := base
	if strings.TrimSpace(relCwd) != "" && strings.TrimSpace(relCwd) != "." {
		tmp := NewLocalClient(base, false, false)
		target = tmp.resolveLocalPath(relCwd)
	}
	checked, err := validateSandboxPath(rt.RootDir, target)
	if err != nil {
		return nil, nil, &APIError{Code: "SANDBOX_VIOLATION", Message: err.Error()}
	}
	c := NewLocalClient(checked, false, false)
	c.Ctx = ctx
	c.SandboxRoot = rt.RootDir
	c.ExecPolicy = rt.ExecPolicy
	c.ExtraCleanEnv = true
	opts := &GlobalOptions{
		Cwd:        checked,
		ReadOnly:   readOnly,
		HistoryDir: rt.HistoryDir,
	}
	return c, opts, nil
}

func effectivePrincipal(ctx context.Context, fallback *MCPPrincipal) *MCPPrincipal {
	if p := mcpPrincipalFromContext(ctx); p != nil {
		return p
	}
	return fallback
}

func (rt *MCPToolRuntime) auditTool(p *MCPPrincipal, tool, cmd string, exitCode *int, start time.Time, denied string) {
	if rt.Audit == nil {
		return
	}
	ev := MCPAuditEvent{
		Event:        "mcp_tool_call",
		Tool:         tool,
		Cmd:          cmd,
		ExitCode:     exitCode,
		DurationMs:   time.Since(start).Milliseconds(),
		DeniedReason: denied,
	}
	if p != nil {
		ev.ClientID = p.ClientID
		ev.ClientIP = p.ClientIP
	}
	rt.Audit.Log(ev)
}

func mcpTextResult(text string) *mcp.CallToolResult {
	return &mcp.CallToolResult{
		Content: []mcp.Content{
			&mcp.TextContent{Text: text},
		},
	}
}

// startProgressHeartbeat periodically sends MCP notifications/progress while a long-running tool executes.
func startProgressHeartbeat(ctx context.Context, req *mcp.CallToolRequest, label string) func() {
	if req == nil || req.Session == nil || req.Params == nil {
		return func() {}
	}
	tok := req.Params.GetProgressToken()
	if tok == nil {
		return func() {}
	}
	done := make(chan struct{})
	go func() {
		ticker := time.NewTicker(3 * time.Second)
		defer ticker.Stop()
		var tick float64
		for {
			select {
			case <-done:
				return
			case <-ctx.Done():
				return
			case <-ticker.C:
				tick++
				_ = req.Session.NotifyProgress(ctx, &mcp.ProgressNotificationParams{
					ProgressToken: tok,
					Progress:      tick,
					Message:       fmt.Sprintf("%s running (%.0fs)...", label, tick*3),
				})
			}
		}
	}()
	return func() { close(done) }
}
