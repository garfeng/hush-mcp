package main

import (
	"context"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"os"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"sync"
	"time"
)

// resolveRealPath resolves symlinks for existing paths, or for the deepest existing
// ancestor when the target does not yet exist (e.g. creating a new file or patching).
func resolveRealPath(p string) (string, error) {
	abs, err := filepath.Abs(p)
	if err != nil {
		return "", err
	}
	clean := filepath.Clean(abs)
	if realPath, err := filepath.EvalSymlinks(clean); err == nil {
		return filepath.Clean(realPath), nil
	}
	// Walk upward to find the deepest existing ancestor.
	var tail []string
	cur := clean
	for {
		parent := filepath.Dir(cur)
		if parent == cur {
			return clean, nil
		}
		tail = append([]string{filepath.Base(cur)}, tail...)
		cur = parent
		if realAnc, err := filepath.EvalSymlinks(cur); err == nil {
			parts := append([]string{realAnc}, tail...)
			return filepath.Clean(filepath.Join(parts...)), nil
		}
	}
}

// validateSandboxPath ensures target resolves strictly inside sandboxRoot after Clean + EvalSymlinks.
func validateSandboxPath(sandboxRoot, target string) (string, error) {
	if strings.TrimSpace(sandboxRoot) == "" {
		return filepath.Clean(target), nil
	}
	realRoot, err := resolveRealPath(sandboxRoot)
	if err != nil {
		return "", fmt.Errorf("invalid sandbox root: %w", err)
	}
	realTarget, err := resolveRealPath(target)
	if err != nil {
		return "", fmt.Errorf("invalid path %q: %w", target, err)
	}
	if !isPathWithinRoot(realRoot, realTarget) {
		return "", fmt.Errorf("path %q escapes workspace root", target)
	}
	return realTarget, nil
}

func isPathWithinRoot(realRoot, realTarget string) bool {
	r := filepath.Clean(realRoot)
	t := filepath.Clean(realTarget)
	if runtime.GOOS == "windows" {
		if strings.EqualFold(r, t) {
			return true
		}
		rel, err := filepath.Rel(strings.ToLower(r), strings.ToLower(t))
		if err != nil {
			return false
		}
		if rel == "." {
			return true
		}
		if rel == ".." || strings.HasPrefix(rel, ".."+string(filepath.Separator)) || filepath.IsAbs(rel) {
			return false
		}
		return true
	}
	if r == t {
		return true
	}
	rel, err := filepath.Rel(r, t)
	if err != nil {
		return false
	}
	if rel == "." {
		return true
	}
	return rel != ".." && !strings.HasPrefix(rel, ".."+string(filepath.Separator)) && !filepath.IsAbs(rel)
}

// validateUnifiedDiffPaths parses unified diff headers and ensures every referenced target path
// stays inside sandboxRoot (blocking ../ traversal, absolute paths, and symlink escapes).
func validateUnifiedDiffPaths(sandboxRoot, cwd, patchContent string, strip int) error {
	if strings.TrimSpace(sandboxRoot) == "" {
		return nil
	}
	norm := strings.ReplaceAll(strings.ReplaceAll(patchContent, "\r\n", "\n"), "\r", "\n")
	lines := strings.Split(norm, "\n")
	checked := 0
	checkPath := func(raw string) error {
		p := strings.TrimSpace(raw)
		if idx := strings.IndexByte(p, '\t'); idx >= 0 {
			p = strings.TrimSpace(p[:idx])
		}
		p = strings.Trim(p, `"`)
		if p == "" || p == "/dev/null" {
			return nil
		}
		// Apply -p strip (default git apply -p1 for a/ and b/ prefixes).
		effStrip := strip
		if effStrip < 0 {
			if strings.HasPrefix(p, "a/") || strings.HasPrefix(p, "b/") {
				effStrip = 1
			} else {
				effStrip = 0
			}
		}
		slashP := filepath.ToSlash(p)
		if strings.HasPrefix(slashP, "/") || filepath.IsAbs(p) {
			return fmt.Errorf("diff target %q must be a relative path within workspace root", p)
		}
		parts := strings.Split(slashP, "/")
		if effStrip > 0 && len(parts) > effStrip {
			parts = parts[effStrip:]
		}
		rel := strings.Join(parts, "/")
		for _, seg := range parts {
			if seg == ".." {
				return fmt.Errorf("diff target %q contains disallowed parent traversal", p)
			}
		}
		full := filepath.Join(cwd, filepath.FromSlash(rel))
		if _, err := validateSandboxPath(sandboxRoot, full); err != nil {
			return fmt.Errorf("diff target %q: %w", p, err)
		}
		checked++
		return nil
	}

	for _, line := range lines {
		switch {
		case strings.HasPrefix(line, "--- "):
			if err := checkPath(strings.TrimPrefix(line, "--- ")); err != nil {
				return err
			}
		case strings.HasPrefix(line, "+++ "):
			if err := checkPath(strings.TrimPrefix(line, "+++ ")); err != nil {
				return err
			}
		case strings.HasPrefix(line, "rename from "):
			if err := checkPath(strings.TrimPrefix(line, "rename from ")); err != nil {
				return err
			}
		case strings.HasPrefix(line, "rename to "):
			if err := checkPath(strings.TrimPrefix(line, "rename to ")); err != nil {
				return err
			}
		}
	}
	if checked == 0 {
		return fmt.Errorf("diff contains no valid file headers")
	}
	return nil
}

// sanitizeSubprocessEnv removes sensitive OAuth/MCP environment variables before launching child processes.
func sanitizeSubprocessEnv(env []string) []string {
	out := make([]string, 0, len(env))
	for _, entry := range env {
		eq := strings.IndexByte(entry, '=')
		if eq <= 0 {
			continue
		}
		k := strings.ToUpper(entry[:eq])
		if strings.HasPrefix(k, "LSH_OAUTH_") ||
			strings.HasPrefix(k, "LSH_MCP_") ||
			strings.HasPrefix(k, "LSH_SIGNING_") ||
			strings.HasPrefix(k, "LSH_HANDSHAKE_") ||
			k == "LSH_SECRET" ||
			k == "LSH_TOKEN" {
			continue
		}
		out = append(out, entry)
	}
	return out
}

// MCPExecPolicy enforces optional regex allow/deny lists on executed shell commands.
type MCPExecPolicy struct {
	Allow []*regexp.Regexp
	Deny  []*regexp.Regexp
}

func NewMCPExecPolicy(allowPatterns, denyPatterns []string) (*MCPExecPolicy, error) {
	if len(allowPatterns) == 0 && len(denyPatterns) == 0 {
		return nil, nil
	}
	pol := &MCPExecPolicy{}
	for _, p := range allowPatterns {
		p = strings.TrimSpace(p)
		if p == "" {
			continue
		}
		re, err := regexp.Compile(p)
		if err != nil {
			return nil, fmt.Errorf("invalid exec_allow regex %q: %w", p, err)
		}
		pol.Allow = append(pol.Allow, re)
	}
	for _, p := range denyPatterns {
		p = strings.TrimSpace(p)
		if p == "" {
			continue
		}
		re, err := regexp.Compile(p)
		if err != nil {
			return nil, fmt.Errorf("invalid exec_deny regex %q: %w", p, err)
		}
		pol.Deny = append(pol.Deny, re)
	}
	if len(pol.Allow) == 0 && len(pol.Deny) == 0 {
		return nil, nil
	}
	return pol, nil
}

func (p *MCPExecPolicy) Check(cmd string) error {
	if p == nil {
		return nil
	}
	for _, re := range p.Deny {
		if re.MatchString(cmd) {
			return fmt.Errorf("command denied by exec_deny policy (%s)", re.String())
		}
	}
	if len(p.Allow) > 0 {
		for _, re := range p.Allow {
			if re.MatchString(cmd) {
				return nil
			}
		}
		return fmt.Errorf("command not permitted by exec_allow policy")
	}
	return nil
}

// loadMCPPolicyFromTOML reads optional [mcp] exec_allow and exec_deny arrays from .lsh.toml.
func loadMCPPolicyFromTOML(cwd string) (allow, deny []string) {
	projFile := findProjectLshToml(cwd)
	if projFile == "" {
		return nil, nil
	}
	b, err := os.ReadFile(projFile)
	if err != nil {
		return nil, nil
	}
	norm := strings.ReplaceAll(strings.ReplaceAll(string(b), "\r\n", "\n"), "\r", "\n")
	lines := strings.Split(norm, "\n")
	inMCP := false
	for i := 0; i < len(lines); i++ {
		trimmed := strings.TrimSpace(stripTOMLComment(lines[i]))
		if trimmed == "" {
			continue
		}
		if strings.HasPrefix(trimmed, "[") {
			inMCP = (trimmed == "[mcp]")
			continue
		}
		if !inMCP {
			continue
		}
		eq := strings.IndexByte(trimmed, '=')
		if eq <= 0 {
			continue
		}
		key := strings.TrimSpace(trimmed[:eq])
		val := strings.TrimSpace(trimmed[eq+1:])
		if strings.HasPrefix(val, "[") && !hasClosingBracket(val) {
			var sb strings.Builder
			sb.WriteString(val)
			for i+1 < len(lines) {
				i++
				sb.WriteByte(' ')
				sb.WriteString(strings.TrimSpace(stripTOMLComment(lines[i])))
				if hasClosingBracket(sb.String()) {
					break
				}
			}
			val = sb.String()
		}
		switch key {
		case "exec_allow":
			allow = append(allow, parseTOMLStringArray(val)...)
		case "exec_deny":
			deny = append(deny, parseTOMLStringArray(val)...)
		}
	}
	return allow, deny
}

// MCPRateLimiter implements a simple per-key token bucket rate limiter.
type MCPRateLimiter struct {
	mu      sync.Mutex
	rate    float64 // tokens per second
	burst   float64
	buckets map[string]*tokenBucket
}

type tokenBucket struct {
	tokens float64
	last   time.Time
}

func NewMCPRateLimiter(reqPerMin int, burst int) *MCPRateLimiter {
	if reqPerMin <= 0 {
		reqPerMin = 120
	}
	if burst <= 0 {
		burst = 30
	}
	return &MCPRateLimiter{
		rate:    float64(reqPerMin) / 60.0,
		burst:   float64(burst),
		buckets: make(map[string]*tokenBucket),
	}
}

func (rl *MCPRateLimiter) Allow(key string) bool {
	if rl == nil {
		return true
	}
	now := time.Now()
	rl.mu.Lock()
	defer rl.mu.Unlock()
	b, ok := rl.buckets[key]
	if !ok {
		if len(rl.buckets) > 4096 {
			for k, v := range rl.buckets {
				if now.Sub(v.last) > 10*time.Minute {
					delete(rl.buckets, k)
				}
			}
		}
		rl.buckets[key] = &tokenBucket{tokens: rl.burst - 1, last: now}
		return true
	}
	elapsed := now.Sub(b.last).Seconds()
	b.last = now
	b.tokens += elapsed * rl.rate
	if b.tokens > rl.burst {
		b.tokens = rl.burst
	}
	if b.tokens < 1.0 {
		return false
	}
	b.tokens -= 1.0
	return true
}

// MCPConcurrencyGuard limits concurrent subprocess executions.
type MCPConcurrencyGuard struct {
	sem chan struct{}
}

func NewMCPConcurrencyGuard(maxConcurrent int) *MCPConcurrencyGuard {
	if maxConcurrent <= 0 {
		maxConcurrent = 4
	}
	return &MCPConcurrencyGuard{sem: make(chan struct{}, maxConcurrent)}
}

func (g *MCPConcurrencyGuard) Acquire(ctx context.Context) (func(), error) {
	if g == nil {
		return func() {}, nil
	}
	select {
	case g.sem <- struct{}{}:
		return func() { <-g.sem }, nil
	case <-ctx.Done():
		return nil, ctx.Err()
	}
}

// isLoopbackListenAddr returns true when addr binds strictly to a loopback host.
func isLoopbackListenAddr(addr string) bool {
	host, _, err := net.SplitHostPort(strings.TrimSpace(addr))
	if err != nil {
		host = strings.TrimSpace(addr)
	}
	host = strings.Trim(host, "[]")
	if strings.EqualFold(host, "localhost") {
		return true
	}
	if host == "" {
		return false
	}
	ip := net.ParseIP(host)
	return ip != nil && ip.IsLoopback()
}

// validateOriginHeader protects HTTP endpoints against DNS rebinding and cross-site requests.
func validateOriginHeader(r *http.Request, publicURL string, allowedOrigins []string) error {
	origin := strings.TrimSpace(r.Header.Get("Origin"))
	if origin == "" {
		return nil
	}
	u, err := url.Parse(origin)
	if err != nil || u.Scheme == "" || u.Host == "" {
		return fmt.Errorf("invalid Origin header")
	}
	normOrigin := strings.ToLower(u.Scheme + "://" + u.Host)
	if publicURL != "" {
		if pu, perr := url.Parse(publicURL); perr == nil && pu.Scheme != "" && pu.Host != "" {
			if strings.EqualFold(normOrigin, pu.Scheme+"://"+pu.Host) {
				return nil
			}
		}
	}
	// Allow same-host loopback origins when serving locally.
	if isLoopbackListenAddr(u.Host) && isLoopbackListenAddr(r.Host) {
		return nil
	}
	if r.Host != "" && strings.EqualFold(u.Host, r.Host) {
		return nil
	}
	for _, allowed := range allowedOrigins {
		if strings.EqualFold(strings.TrimRight(strings.TrimSpace(allowed), "/"), normOrigin) {
			return nil
		}
	}
	return fmt.Errorf("origin %q not allowed", origin)
}

func extractClientIP(r *http.Request, trustProxy bool) string {
	if trustProxy {
		if xff := strings.TrimSpace(r.Header.Get("X-Forwarded-For")); xff != "" {
			parts := strings.Split(xff, ",")
			if len(parts) > 0 && strings.TrimSpace(parts[0]) != "" {
				return strings.TrimSpace(parts[0])
			}
		}
		if xri := strings.TrimSpace(r.Header.Get("X-Real-IP")); xri != "" {
			return xri
		}
	}
	host, _, err := net.SplitHostPort(r.RemoteAddr)
	if err != nil {
		return r.RemoteAddr
	}
	return host
}
