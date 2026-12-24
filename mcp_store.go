//go:build !nomcp

package main

import (
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"time"
)

type MCPAuthorizedClient struct {
	ClientID           string    `json:"client_id"`
	ClientName         string    `json:"client_name"`
	RedirectURIs       []string  `json:"redirect_uris,omitempty"`
	Scopes             []string  `json:"scopes,omitempty"`
	CreatedAt          time.Time `json:"created_at"`
	LastUsedAt         time.Time `json:"last_used_at,omitempty"`
	RefreshTokenHashes []string  `json:"refresh_token_hashes,omitempty"`
	Authorized         bool      `json:"authorized"`
}

type mcpPersistedState struct {
	Version          int                             `json:"version"`
	SigningSecretB64 string                          `json:"signing_secret_b64"`
	Clients          map[string]*MCPAuthorizedClient `json:"clients"`
	RevokedClients   map[string]time.Time            `json:"revoked_clients,omitempty"`
}

// MCPClientStore persists authorized OAuth clients, hashed refresh tokens, and the revocation list.
type MCPClientStore struct {
	mu            sync.RWMutex
	path          string
	signingSecret []byte
	clients       map[string]*MCPAuthorizedClient
	revoked       map[string]time.Time
}

func defaultMCPStatePath() (string, error) {
	home, err := os.UserHomeDir()
	if err != nil || strings.TrimSpace(home) == "" {
		return "", fmt.Errorf("cannot determine home directory for MCP state file")
	}
	return filepath.Join(home, ".lsh", "mcp_authorized_clients.json"), nil
}

func LoadOrCreateMCPClientStore(path string) (*MCPClientStore, error) {
	if strings.TrimSpace(path) == "" {
		var err error
		path, err = defaultMCPStatePath()
		if err != nil {
			return nil, err
		}
	}
	s := &MCPClientStore{
		path:    path,
		clients: make(map[string]*MCPAuthorizedClient),
		revoked: make(map[string]time.Time),
	}
	data, err := os.ReadFile(path)
	if err != nil {
		if !os.IsNotExist(err) {
			return nil, fmt.Errorf("read MCP state %s: %w", path, err)
		}
		sec := make([]byte, 32)
		if _, rerr := rand.Read(sec); rerr != nil {
			return nil, fmt.Errorf("generate signing secret: %w", rerr)
		}
		s.signingSecret = sec
		if serr := s.saveLocked(); serr != nil {
			return nil, serr
		}
		return s, nil
	}
	var st mcpPersistedState
	if err := json.Unmarshal(data, &st); err != nil {
		return nil, fmt.Errorf("parse MCP state %s: %w", path, err)
	}
	if st.SigningSecretB64 != "" {
		sec, decErr := base64.StdEncoding.DecodeString(st.SigningSecretB64)
		if decErr == nil && len(sec) >= 32 {
			s.signingSecret = sec
		}
	}
	if len(s.signingSecret) < 32 {
		sec := make([]byte, 32)
		if _, rerr := rand.Read(sec); rerr != nil {
			return nil, rerr
		}
		s.signingSecret = sec
	}
	if st.Clients != nil {
		s.clients = st.Clients
	}
	if st.RevokedClients != nil {
		s.revoked = st.RevokedClients
	}
	return s, nil
}

func (s *MCPClientStore) SigningSecret() []byte {
	s.mu.RLock()
	defer s.mu.RUnlock()
	out := make([]byte, len(s.signingSecret))
	copy(out, s.signingSecret)
	return out
}

func (s *MCPClientStore) Path() string {
	return s.path
}

func (s *MCPClientStore) saveLocked() error {
	dir := filepath.Dir(s.path)
	if err := os.MkdirAll(dir, 0o700); err != nil {
		return fmt.Errorf("create MCP state dir: %w", err)
	}
	st := mcpPersistedState{
		Version:          1,
		SigningSecretB64: base64.StdEncoding.EncodeToString(s.signingSecret),
		Clients:          s.clients,
		RevokedClients:   s.revoked,
	}
	b, err := json.MarshalIndent(st, "", "  ")
	if err != nil {
		return err
	}
	tmp := fmt.Sprintf("%s.tmp.%d", s.path, time.Now().UnixNano())
	if err := os.WriteFile(tmp, b, 0o600); err != nil {
		return fmt.Errorf("write MCP state temp: %w", err)
	}
	_ = os.Chmod(tmp, 0o600)
	if err := os.Rename(tmp, s.path); err != nil {
		_ = os.Remove(tmp)
		return fmt.Errorf("commit MCP state: %w", err)
	}
	_ = os.Chmod(s.path, 0o600)
	return nil
}

func hashTokenSHA256(raw string) string {
	sum := sha256.Sum256([]byte(raw))
	return hex.EncodeToString(sum[:])
}

func (s *MCPClientStore) RegisterClient(clientName string, redirectURIs []string) (*MCPAuthorizedClient, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	var buf [12]byte
	if _, err := rand.Read(buf[:]); err != nil {
		return nil, err
	}
	cid := "lsh_cli_" + hex.EncodeToString(buf[:])
	if strings.TrimSpace(clientName) == "" {
		clientName = cid
	}
	c := &MCPAuthorizedClient{
		ClientID:     cid,
		ClientName:   strings.TrimSpace(clientName),
		RedirectURIs: append([]string(nil), redirectURIs...),
		CreatedAt:    time.Now().UTC(),
		Authorized:   false,
	}
	s.clients[cid] = c
	if err := s.saveLocked(); err != nil {
		return nil, err
	}
	return cloneClient(c), nil
}

func (s *MCPClientStore) AuthorizeClient(clientID string, scopes []string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	c, ok := s.clients[clientID]
	if !ok {
		return fmt.Errorf("unknown client_id %q", clientID)
	}
	c.Authorized = true
	c.Scopes = append([]string(nil), scopes...)
	c.LastUsedAt = time.Now().UTC()
	delete(s.revoked, clientID)
	return s.saveLocked()
}

func (s *MCPClientStore) GetClient(clientID string) (*MCPAuthorizedClient, bool) {
	s.mu.RLock()
	defer s.mu.RUnlock()
	c, ok := s.clients[clientID]
	if !ok {
		return nil, false
	}
	return cloneClient(c), true
}

func (s *MCPClientStore) ListAuthorizedClients() []*MCPAuthorizedClient {
	s.mu.RLock()
	defer s.mu.RUnlock()
	out := make([]*MCPAuthorizedClient, 0, len(s.clients))
	for _, c := range s.clients {
		if c.Authorized {
			out = append(out, cloneClient(c))
		}
	}
	sort.Slice(out, func(i, j int) bool {
		return out[i].CreatedAt.Before(out[j].CreatedAt)
	})
	return out
}

func (s *MCPClientStore) AuthorizedCount() int {
	s.mu.RLock()
	defer s.mu.RUnlock()
	n := 0
	for _, c := range s.clients {
		if c.Authorized {
			n++
		}
	}
	return n
}

func (s *MCPClientStore) TouchClient(clientID string) {
	s.mu.Lock()
	defer s.mu.Unlock()
	c, ok := s.clients[clientID]
	if !ok {
		return
	}
	now := time.Now().UTC()
	if now.Sub(c.LastUsedAt) < 15*time.Second {
		return
	}
	c.LastUsedAt = now
	_ = s.saveLocked()
}

func (s *MCPClientStore) AddRefreshToken(clientID, rawRefreshToken string) error {
	s.mu.Lock()
	defer s.mu.Unlock()
	c, ok := s.clients[clientID]
	if !ok {
		return fmt.Errorf("unknown client_id %q", clientID)
	}
	h := hashTokenSHA256(rawRefreshToken)
	c.RefreshTokenHashes = append(c.RefreshTokenHashes, h)
	if len(c.RefreshTokenHashes) > 10 {
		c.RefreshTokenHashes = c.RefreshTokenHashes[len(c.RefreshTokenHashes)-10:]
	}
	c.LastUsedAt = time.Now().UTC()
	return s.saveLocked()
}

func (s *MCPClientStore) RotateRefreshToken(clientID, oldRaw, newRaw string) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if _, rev := s.revoked[clientID]; rev {
		return false, nil
	}
	c, ok := s.clients[clientID]
	if !ok || !c.Authorized {
		return false, nil
	}
	oldHash := hashTokenSHA256(oldRaw)
	idx := -1
	for i, h := range c.RefreshTokenHashes {
		if h == oldHash {
			idx = i
			break
		}
	}
	if idx < 0 {
		return false, nil
	}
	newHash := hashTokenSHA256(newRaw)
	c.RefreshTokenHashes[idx] = newHash
	c.LastUsedAt = time.Now().UTC()
	if err := s.saveLocked(); err != nil {
		return false, err
	}
	return true, nil
}

func (s *MCPClientStore) RevokeClient(clientID string) (bool, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	_, existed := s.clients[clientID]
	delete(s.clients, clientID)
	s.revoked[clientID] = time.Now().UTC()
	if err := s.saveLocked(); err != nil {
		return existed, err
	}
	return existed, nil
}

func (s *MCPClientStore) RevokeAll() (int, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	now := time.Now().UTC()
	count := 0
	for cid := range s.clients {
		s.revoked[cid] = now
		delete(s.clients, cid)
		count++
	}
	if err := s.saveLocked(); err != nil {
		return count, err
	}
	return count, nil
}

func (s *MCPClientStore) IsRevoked(clientID string) bool {
	s.mu.RLock()
	defer s.mu.RUnlock()
	if _, rev := s.revoked[clientID]; rev {
		return true
	}
	c, ok := s.clients[clientID]
	if !ok || !c.Authorized {
		return true
	}
	return false
}

func cloneClient(c *MCPAuthorizedClient) *MCPAuthorizedClient {
	if c == nil {
		return nil
	}
	cp := *c
	cp.RedirectURIs = append([]string(nil), c.RedirectURIs...)
	cp.Scopes = append([]string(nil), c.Scopes...)
	cp.RefreshTokenHashes = append([]string(nil), c.RefreshTokenHashes...)
	return &cp
}
