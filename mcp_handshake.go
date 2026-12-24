//go:build !nomcp

package main

import (
	"bufio"
	"crypto/rand"
	"crypto/subtle"
	"fmt"
	"io"
	"math/big"
	"strings"
	"sync"
	"time"
)

const (
	defaultHandshakeTTL         = 120 * time.Second
	defaultHandshakeMaxFailures = 3
	handshakeKeyAlphabet        = "ABCDEFGHJKLMNPQRSTUVWXYZ23456789"
)

// MCPHandshakeManager controls the 2-minute one-time pairing window for OAuth 2.1 onboarding.
type MCPHandshakeManager struct {
	mu             sync.Mutex
	ttl            time.Duration
	maxFailures    int
	nowFn          func() time.Time
	audit          *MCPAuditLogger
	open           bool
	key            string
	openedAt       time.Time
	expiresAt      time.Time
	failedAttempts int
	windowSeq      uint64
	timer          *time.Timer
	onAutoClose    func()
}

func NewMCPHandshakeManager(ttl time.Duration, audit *MCPAuditLogger) *MCPHandshakeManager {
	if ttl <= 0 {
		ttl = defaultHandshakeTTL
	}
	return &MCPHandshakeManager{
		ttl:         ttl,
		maxFailures: defaultHandshakeMaxFailures,
		nowFn:       time.Now,
		audit:       audit,
	}
}

func generateHandshakeKey() (string, error) {
	const totalChars = 12
	alphabetLen := big.NewInt(int64(len(handshakeKeyAlphabet)))
	raw := make([]byte, totalChars)
	for i := 0; i < totalChars; i++ {
		n, err := rand.Int(rand.Reader, alphabetLen)
		if err != nil {
			return "", err
		}
		raw[i] = handshakeKeyAlphabet[n.Int64()]
	}
	return fmt.Sprintf("%s-%s-%s", string(raw[0:4]), string(raw[4:8]), string(raw[8:12])), nil
}

func normalizeHandshakeKey(s string) string {
	s = strings.ToUpper(strings.TrimSpace(s))
	s = strings.ReplaceAll(s, "-", "")
	s = strings.ReplaceAll(s, " ", "")
	return s
}

// OpenWindow opens a fresh one-time pairing window (default 120s) and returns the new key and expiry.
func (m *MCPHandshakeManager) OpenWindow() (string, time.Time, error) {
	key, err := generateHandshakeKey()
	if err != nil {
		return "", time.Time{}, err
	}
	m.mu.Lock()
	defer m.mu.Unlock()

	if m.timer != nil {
		m.timer.Stop()
		m.timer = nil
	}
	now := m.nowFn()
	m.windowSeq++
	seq := m.windowSeq
	m.open = true
	m.key = key
	m.openedAt = now
	m.expiresAt = now.Add(m.ttl)
	m.failedAttempts = 0

	if m.audit != nil {
		m.audit.RegisterSecret(key)
		m.audit.RegisterSecret(normalizeHandshakeKey(key))
		m.audit.Log(MCPAuditEvent{
			Event:  "handshake_window_opened",
			Detail: fmt.Sprintf("ttl_sec=%d", int(m.ttl.Seconds())),
		})
	}

	m.timer = time.AfterFunc(m.ttl, func() {
		m.mu.Lock()
		if m.open && m.windowSeq == seq {
			m.closeLocked("expired")
			cb := m.onAutoClose
			m.mu.Unlock()
			if cb != nil {
				cb()
			}
			return
		}
		m.mu.Unlock()
	})

	return key, m.expiresAt, nil
}

func (m *MCPHandshakeManager) closeLocked(reason string) {
	wasOpen := m.open
	m.open = false
	m.key = ""
	m.failedAttempts = 0
	if m.timer != nil {
		m.timer.Stop()
		m.timer = nil
	}
	if wasOpen && m.audit != nil {
		m.audit.Log(MCPAuditEvent{
			Event:  "handshake_window_closed",
			Detail: reason,
		})
	}
}

func (m *MCPHandshakeManager) IsOpen() bool {
	m.mu.Lock()
	defer m.mu.Unlock()
	if !m.open {
		return false
	}
	if !m.nowFn().Before(m.expiresAt) {
		m.closeLocked("expired")
		return false
	}
	return true
}

func (m *MCPHandshakeManager) Status() (open bool, remaining time.Duration, failed int) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if !m.open {
		return false, 0, 0
	}
	rem := m.expiresAt.Sub(m.nowFn())
	if rem <= 0 {
		m.closeLocked("expired")
		return false, 0, 0
	}
	return true, rem, m.failedAttempts
}

func (m *MCPHandshakeManager) Cancel() bool {
	m.mu.Lock()
	defer m.mu.Unlock()
	if !m.open {
		return false
	}
	m.closeLocked("cancelled")
	return true
}

// VerifyAndConsume checks the supplied handshake key in constant time.
// On success: immediately invalidates the key and closes the window (strictly single-use).
// On 3 failures: immediately invalidates the key and locks/closes the window.
func (m *MCPHandshakeManager) VerifyAndConsume(input string) (bool, string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	if !m.open {
		return false, "pairing window is closed"
	}
	if !m.nowFn().Before(m.expiresAt) {
		m.closeLocked("expired")
		return false, "pairing window has expired"
	}
	want := []byte(normalizeHandshakeKey(m.key))
	got := []byte(normalizeHandshakeKey(input))
	if len(want) == 0 || len(got) != len(want) || subtle.ConstantTimeCompare(got, want) != 1 {
		m.failedAttempts++
		remaining := m.maxFailures - m.failedAttempts
		if m.failedAttempts >= m.maxFailures {
			m.closeLocked("max_failures_exceeded")
			return false, "invalid handshake key (3 failed attempts; pairing window closed)"
		}
		return false, fmt.Sprintf("invalid handshake key (%d attempt(s) remaining)", remaining)
	}
	m.closeLocked("consumed")
	return true, ""
}

// formatHandshakeBanner formats the terminal announcement when a pairing window opens.
func formatHandshakeBanner(key string, expiresAt time.Time, initial bool) string {
	label := "Pairing window OPEN"
	if initial {
		label = "Initial pairing window OPEN"
	}
	ttlSec := int(time.Until(expiresAt).Round(time.Second).Seconds())
	if ttlSec < 1 {
		ttlSec = 1
	}
	return fmt.Sprintf(
		"\n[lsh mcp] %s (%ds, expires at %s)\n"+
			"  One-time Handshake Key:  %s\n"+
			"  (Single-use; closes automatically after 1 authorization, 3 wrong attempts, or timeout)\n\n",
		label, ttlSec, expiresAt.Format("15:04:05"), key,
	)
}

// handleMCPAdminCommand executes one interactive REPL command and writes output to w.
func handleMCPAdminCommand(line string, hm *MCPHandshakeManager, store *MCPClientStore, w io.Writer) {
	trimmed := strings.TrimSpace(line)
	if trimmed == "" {
		return
	}
	lower := strings.ToLower(trimmed)
	// Normalize multi-word handshake aliases.
	switch lower {
	case "wait_handshake", "wait handshake", "wait hand shape", "handshake":
		if hm == nil {
			fmt.Fprintln(w, "[lsh mcp] handshake pairing is not enabled (external OIDC mode)")
			return
		}
		key, exp, err := hm.OpenWindow()
		if err != nil {
			fmt.Fprintf(w, "[lsh mcp] failed to open pairing window: %v\n", err)
			return
		}
		fmt.Fprint(w, formatHandshakeBanner(key, exp, false))
		return
	case "cancel":
		if hm != nil && hm.Cancel() {
			fmt.Fprintln(w, "[lsh mcp] pairing window closed and key invalidated.")
		} else {
			fmt.Fprintln(w, "[lsh mcp] pairing window is already closed.")
		}
		return
	case "status":
		authCount := 0
		if store != nil {
			authCount = store.AuthorizedCount()
		}
		if hm == nil {
			fmt.Fprintf(w, "[lsh mcp] mode=external-oidc, authorized_clients=%d\n", authCount)
			return
		}
		open, rem, failed := hm.Status()
		if open {
			fmt.Fprintf(w, "[lsh mcp] pairing_window=OPEN (remaining=%ds, failed_attempts=%d/3), authorized_clients=%d\n",
				int(rem.Round(time.Second).Seconds()), failed, authCount)
		} else {
			fmt.Fprintf(w, "[lsh mcp] pairing_window=CLOSED, authorized_clients=%d\n", authCount)
		}
		return
	case "clients", "list":
		printAuthorizedClientsTable(store, w)
		return
	case "help", "?":
		fmt.Fprintln(w, "[lsh mcp] interactive commands:")
		fmt.Fprintln(w, "  wait_handshake (or: wait handshake | wait hand shape | handshake)  Open 2-min one-time pairing window")
		fmt.Fprintln(w, "  cancel                                                             Close active pairing window")
		fmt.Fprintln(w, "  status                                                             Show window status & client count")
		fmt.Fprintln(w, "  clients (or: list)                                                 List authorized clients")
		fmt.Fprintln(w, "  revoke <client_id|all> (or: delete <client_id>)                    Immediately revoke client access")
		return
	}

	fields := strings.Fields(trimmed)
	if len(fields) >= 2 && (strings.EqualFold(fields[0], "revoke") || strings.EqualFold(fields[0], "delete")) {
		target := strings.TrimSpace(fields[1])
		if store == nil {
			fmt.Fprintln(w, "[lsh mcp] client store unavailable")
			return
		}
		if strings.EqualFold(target, "all") {
			n, err := store.RevokeAll()
			if err != nil {
				fmt.Fprintf(w, "[lsh mcp] revoke all failed: %v\n", err)
				return
			}
			fmt.Fprintf(w, "[lsh mcp] revoked all %d client(s); existing tokens immediately invalidated.\n", n)
			return
		}
		existed, err := store.RevokeClient(target)
		if err != nil {
			fmt.Fprintf(w, "[lsh mcp] revoke failed: %v\n", err)
			return
		}
		if existed {
			fmt.Fprintf(w, "[lsh mcp] revoked client %s; existing access & refresh tokens immediately invalidated.\n", target)
		} else {
			fmt.Fprintf(w, "[lsh mcp] client %s added to revocation list (was not in active cache).\n", target)
		}
		return
	}

	fmt.Fprintf(w, "[lsh mcp] unknown command %q (type 'help' for commands)\n", trimmed)
}

func printAuthorizedClientsTable(store *MCPClientStore, w io.Writer) {
	if store == nil {
		fmt.Fprintln(w, "[lsh mcp] no client store configured")
		return
	}
	clients := store.ListAuthorizedClients()
	if len(clients) == 0 {
		fmt.Fprintln(w, "[lsh mcp] no authorized clients.")
		return
	}
	fmt.Fprintf(w, "[lsh mcp] authorized clients (%d):\n", len(clients))
	for i, c := range clients {
		lastUsed := "never"
		if !c.LastUsedAt.IsZero() {
			lastUsed = c.LastUsedAt.Local().Format("2006-01-02 15:04:05")
		}
		fmt.Fprintf(w, "  %d. %s  name=%q  scopes=[%s]  created=%s  last_used=%s\n",
			i+1, c.ClientID, c.ClientName, strings.Join(c.Scopes, ","),
			c.CreatedAt.Local().Format("2006-01-02 15:04:05"), lastUsed)
	}
}

func runMCPAdminREPL(r io.Reader, w io.Writer, hm *MCPHandshakeManager, store *MCPClientStore, stopCh <-chan struct{}) {
	scanner := bufio.NewScanner(r)
	lineCh := make(chan string)
	go func() {
		for scanner.Scan() {
			lineCh <- scanner.Text()
		}
		close(lineCh)
	}()
	for {
		select {
		case <-stopCh:
			return
		case line, ok := <-lineCh:
			if !ok {
				return
			}
			handleMCPAdminCommand(line, hm, store, w)
		}
	}
}
