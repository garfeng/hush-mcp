//go:build !nomcp

package main

import (
	"context"
	"fmt"
	"net"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"time"
)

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
