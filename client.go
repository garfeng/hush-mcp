package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"strconv"
	"strings"
)

const (
	cliName              = "lsh"
	cliVersion           = "2.0.0"
	handshakeProtocol    = 1
	outputFileModeMaxTry = 3

	localMethodGet                 = "GET"
	localMethodPost                = "POST"
	localStatusOK                  = 200
	localStatusAccepted            = 202
	localStatusBadRequest          = 400
	localStatusForbidden           = 403
	localStatusNotFound            = 404
	localStatusConflict            = 409
	localStatusInternalServerError = 500
)

type APIError struct {
	Code    string          `json:"code"`
	Message string          `json:"message"`
	Hint    string          `json:"hint,omitempty"`
	Details json.RawMessage `json:"details,omitempty"`
}

func (e *APIError) Error() string {
	if e == nil {
		return ""
	}
	if e.Hint != "" {
		return fmt.Sprintf("%s: %s (%s)", e.Code, e.Message, e.Hint)
	}
	return fmt.Sprintf("%s: %s", e.Code, e.Message)
}

type Envelope struct {
	Ok         bool            `json:"ok"`
	Data       json.RawMessage `json:"data"`
	Error      *APIError       `json:"error"`
	Status     string          `json:"status"`
	ApprovalID string          `json:"approval_id"`
	Message    string          `json:"message"`
	JobID      string          `json:"job_id"`
	State      string          `json:"state"`
	RequestID  string          `json:"request_id"`
}

type Client struct {
	Local         bool
	LocalCwd      string
	localJobs     *localJobStore
	TextMode      bool
	JSONMode      bool
	LastRequestID string
	HandshakeInfo map[string]any

	// Optional MCP execution controls (zero-value preserves CLI behavior).
	Ctx           context.Context
	SandboxRoot   string
	ExecPolicy    *MCPExecPolicy
	ExtraCleanEnv bool
}

func NewLocalClient(cwd string, textMode bool, jsonMode bool) *Client {
	return &Client{
		Local:     true,
		LocalCwd:  cwd,
		localJobs: newLocalJobStore(),
		TextMode:  textMode,
		JSONMode:  jsonMode,
		HandshakeInfo: map[string]any{
			"handshake_id":     "hs_local",
			"protocol_version": handshakeProtocol,
			"server":           map[string]any{"name": "lsh-local", "version": cliVersion},
			"capabilities":     []string{"fs", "tree", "find", "grep", "batch", "exec_check", "shell", "local"},
			"limits":           map[string]any{"default_shell": "pwsh", "max_inline_chars": 65536},
		},
	}
}

// do dispatches directly to the in-process local backend.
func (c *Client) do(method, path string, body any, out any) (int, *Envelope, []byte, error) {
	return c.doLocal(method, path, body, out)
}

func (c *Client) DefaultShell() string {
	return "pwsh"
}

func (c *Client) HandshakeInt(key string, fallback int) int {
	if c.HandshakeInfo == nil {
		return fallback
	}
	limits, _ := c.HandshakeInfo["limits"].(map[string]any)
	if limits == nil {
		return fallback
	}
	if v, ok := limits[key].(float64); ok {
		return int(v)
	}
	if v, ok := limits[key].(int); ok {
		return v
	}
	return fallback
}

// ---- small JSON helpers ----------------------------------------------------

func stringSlice(v any) []string {
	arr, ok := v.([]any)
	if !ok {
		return nil
	}
	out := make([]string, 0, len(arr))
	for _, item := range arr {
		if s, ok := item.(string); ok {
			out = append(out, s)
		}
	}
	return out
}

func contains(items []string, target string) bool {
	for _, s := range items {
		if s == target {
			return true
		}
	}
	return false
}

func getString(m map[string]any, key string) string {
	if m == nil {
		return ""
	}
	if s, ok := m[key].(string); ok {
		return s
	}
	return ""
}

func getBool(m map[string]any, key string) bool {
	if m == nil {
		return false
	}
	b, _ := m[key].(bool)
	return b
}

func getNumber(m map[string]any, key string) (float64, bool) {
	if m == nil {
		return 0, false
	}
	switch v := m[key].(type) {
	case float64:
		return v, true
	case int:
		return float64(v), true
	case int64:
		return float64(v), true
	}
	return 0, false
}

func getMap(m map[string]any, key string) map[string]any {
	if m == nil {
		return nil
	}
	v, _ := m[key].(map[string]any)
	return v
}

func truncate(s string, max int) string {
	if len(s) <= max {
		return s
	}
	return s[:max] + "..."
}

var errUsage = errors.New("usage error")

func errorFromEnvelope(status int, env *Envelope, raw []byte) error {
	if env != nil && env.Error != nil && env.Error.Code != "" {
		return env.Error
	}
	if env != nil && env.Message != "" {
		return &APIError{Code: "HTTP_" + strconv.Itoa(status), Message: env.Message}
	}
	return &APIError{Code: "HTTP_" + strconv.Itoa(status), Message: fmt.Sprintf("local backend returned HTTP %d: %s", status, truncate(strings.TrimSpace(string(raw)), 300))}
}
