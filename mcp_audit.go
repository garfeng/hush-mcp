//go:build !nomcp

package main

import (
	"encoding/json"
	"io"
	"os"
	"regexp"
	"strings"
	"sync"
	"time"
)

var (
	reAuditBearer     = regexp.MustCompile(`(?i)(bearer\s+)[A-Za-z0-9._\-~+/]+=*`)
	reAuditKVSecret   = regexp.MustCompile(`(?i)\b(access_token|refresh_token|handshake_key|client_secret|code_verifier|authorization|csrf_token)\s*[:=]\s*[^\s&,"']+`)
	reAuditHandshake  = regexp.MustCompile(`\b[A-Z0-9]{4}-[A-Z0-9]{4}-[A-Z0-9]{4}\b`)
)

type MCPAuditEvent struct {
	Timestamp    string `json:"timestamp"`
	Event        string `json:"event"`
	ClientID     string `json:"client_id,omitempty"`
	ClientIP     string `json:"client_ip,omitempty"`
	Tool         string `json:"tool,omitempty"`
	Cmd          string `json:"cmd,omitempty"`
	ExitCode     *int   `json:"exit_code,omitempty"`
	DurationMs   int64  `json:"duration_ms,omitempty"`
	DeniedReason string `json:"denied_reason,omitempty"`
	Detail       string `json:"detail,omitempty"`
}

// MCPAuditLogger writes structured, secret-redacted JSON audit events.
// It never writes to os.Stdout (defaults to os.Stderr).
type MCPAuditLogger struct {
	mu      sync.Mutex
	w       io.Writer
	secrets map[string]struct{}
}

func NewMCPAuditLogger(w io.Writer) *MCPAuditLogger {
	if w == nil {
		w = os.Stderr
	}
	return &MCPAuditLogger{
		w:       w,
		secrets: make(map[string]struct{}),
	}
}

// RegisterSecret registers a sensitive value (e.g. active handshake key, signing secret, token)
// so it is unconditionally scrubbed if it ever appears in any audit field.
func (l *MCPAuditLogger) RegisterSecret(s string) {
	if l == nil {
		return
	}
	s = strings.TrimSpace(s)
	if len(s) < 6 {
		return
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	if len(l.secrets) > 512 {
		l.secrets = make(map[string]struct{})
	}
	l.secrets[s] = struct{}{}
}

func (l *MCPAuditLogger) sanitize(s string) string {
	if s == "" {
		return ""
	}
	out := reAuditBearer.ReplaceAllString(s, "${1}[REDACTED]")
	out = reAuditKVSecret.ReplaceAllString(out, "${1}=[REDACTED]")
	out = reAuditHandshake.ReplaceAllString(out, "[REDACTED_KEY]")
	for sec := range l.secrets {
		if strings.Contains(out, sec) {
			out = strings.ReplaceAll(out, sec, "[REDACTED]")
		}
	}
	if len(out) > 2048 {
		out = out[:2048] + "...[truncated]"
	}
	return out
}

func (l *MCPAuditLogger) Log(ev MCPAuditEvent) {
	if l == nil {
		return
	}
	l.mu.Lock()
	defer l.mu.Unlock()
	if ev.Timestamp == "" {
		ev.Timestamp = time.Now().UTC().Format(time.RFC3339Nano)
	}
	ev.Event = l.sanitize(ev.Event)
	ev.ClientID = l.sanitize(ev.ClientID)
	ev.ClientIP = l.sanitize(ev.ClientIP)
	ev.Tool = l.sanitize(ev.Tool)
	ev.Cmd = l.sanitize(ev.Cmd)
	ev.DeniedReason = l.sanitize(ev.DeniedReason)
	ev.Detail = l.sanitize(ev.Detail)

	b, err := json.Marshal(ev)
	if err != nil {
		return
	}
	_, _ = l.w.Write(append(b, '\n'))
}
