package main

import (
	"bytes"
	"context"
	"crypto/subtle"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"strings"
	"sync"
	"time"
)

// PeerInfo is a single peer entry returned by GET /peers and embedded in GET /status.
type PeerInfo struct {
	DNSName  string   `json:"dns_name"`
	HostName string   `json:"host_name"`
	OS       string   `json:"os"`
	Online   bool     `json:"online"`
	CurAddr  string   `json:"cur_addr"`
	Relay    string   `json:"relay"`
	IPs      []string `json:"ips,omitempty"`
}

// StatusSnapshot is the JSON payload returned by GET /status and streamed over GET /events.
type StatusSnapshot struct {
	BackendState  string     `json:"backend_state"`
	AuthURL       string     `json:"auth_url,omitempty"`
	Account       string     `json:"account,omitempty"`
	DNSName       string     `json:"dns_name,omitempty"`
	Tailnet       string     `json:"tailnet,omitempty"`
	SelfIPs       []string   `json:"self_ips,omitempty"`
	Peers         []PeerInfo `json:"peers"`
	Error         string     `json:"error,omitempty"`
	ServeState    string     `json:"serve_state"`
	ServeURL      string     `json:"serve_url"`
	ServeUpstream string     `json:"serve_upstream"`
	ServeError    string     `json:"serve_error"`
	ServeHelpURL  string     `json:"serve_help_url"`

	// Internal IPN metadata consumed by serveManager (excluded from JSON wire payloads).
	magicDNSEnabled bool
	certDomains     []string
}

// eventHub fans out deduplicated JSON status snapshots to SSE subscribers (0 Hz steady state).
type eventHub struct {
	mu           sync.Mutex
	latest       []byte
	subs         map[chan []byte]struct{}
	closed       bool
	onSubsChange func(added bool)
}

func newEventHub(initial StatusSnapshot, onSubsChange func(added bool)) *eventHub {
	if initial.Peers == nil {
		initial.Peers = []PeerInfo{}
	}
	if initial.ServeState == "" {
		initial.ServeState = serveStateOff
	}
	raw, _ := json.Marshal(initial)
	return &eventHub{
		latest:       raw,
		subs:         make(map[chan []byte]struct{}),
		onSubsChange: onSubsChange,
	}
}

func (h *eventHub) Publish(snap StatusSnapshot) bool {
	if snap.Peers == nil {
		snap.Peers = []PeerInfo{}
	}
	if snap.ServeState == "" {
		snap.ServeState = serveStateOff
	}
	raw, err := json.Marshal(snap)
	if err != nil {
		return false
	}
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.closed || bytes.Equal(h.latest, raw) {
		return false
	}
	h.latest = raw
	for ch := range h.subs {
		// Drop stale queued snapshot if subscriber is slow so we never block the IPN bus.
		select {
		case ch <- raw:
		default:
			select {
			case <-ch:
			default:
			}
			select {
			case ch <- raw:
			default:
			}
		}
	}
	return true
}

func (h *eventHub) Subscribe() (initial []byte, ch chan []byte, unsubscribe func()) {
	ch = make(chan []byte, 4)
	h.mu.Lock()
	initial = append([]byte(nil), h.latest...)
	added := false
	if !h.closed {
		h.subs[ch] = struct{}{}
		added = true
	} else {
		close(ch)
	}
	cb := h.onSubsChange
	h.mu.Unlock()
	if added && cb != nil {
		cb(true)
	}
	return initial, ch, func() {
		h.mu.Lock()
		removed := false
		if _, ok := h.subs[ch]; ok {
			delete(h.subs, ch)
			close(ch)
			removed = true
		}
		cb := h.onSubsChange
		h.mu.Unlock()
		if removed && cb != nil {
			cb(false)
		}
	}
}

func (h *eventHub) SubscriberCount() int {
	h.mu.Lock()
	defer h.mu.Unlock()
	return len(h.subs)
}

func (h *eventHub) Close() {
	h.mu.Lock()
	defer h.mu.Unlock()
	if h.closed {
		return
	}
	h.closed = true
	for ch := range h.subs {
		delete(h.subs, ch)
		close(ch)
	}
}

// statusCoordinator merges the latest IPN StatusSnapshot with serveManager's live serve_* fields
// before publishing deduplicated updates to eventHub.
type statusCoordinator struct {
	mu      sync.Mutex
	backend StatusSnapshot
	serve   *serveManager
	hub     *eventHub
}

func newStatusCoordinator(initial StatusSnapshot, hub *eventHub) *statusCoordinator {
	if initial.Peers == nil {
		initial.Peers = []PeerInfo{}
	}
	return &statusCoordinator{
		backend: initial,
		hub:     hub,
	}
}

func (sc *statusCoordinator) SetServe(sm *serveManager) {
	sc.mu.Lock()
	sc.serve = sm
	sc.mu.Unlock()
}

func (sc *statusCoordinator) SetBackend(snap StatusSnapshot) {
	if snap.Peers == nil {
		snap.Peers = []PeerInfo{}
	}
	sc.mu.Lock()
	sc.backend = snap
	sc.mu.Unlock()
}

func (sc *statusCoordinator) UpdateBackend(snap StatusSnapshot) StatusSnapshot {
	if snap.Peers == nil {
		snap.Peers = []PeerInfo{}
	}
	sc.mu.Lock()
	sc.backend = snap
	sm := sc.serve
	sc.mu.Unlock()

	if sm != nil {
		sm.UpdateEnv(snap)
		sm.ApplyTo(&snap)
	} else if snap.ServeState == "" {
		snap.ServeState = serveStateOff
	}
	sc.hub.Publish(snap)
	return snap
}

func (sc *statusCoordinator) PublishServe() {
	sc.mu.Lock()
	merged := sc.backend
	sm := sc.serve
	sc.mu.Unlock()

	if sm != nil {
		sm.ApplyTo(&merged)
	} else if merged.ServeState == "" {
		merged.ServeState = serveStateOff
	}
	sc.hub.Publish(merged)
}

// tailnetBackend abstracts tsnet.Server + LocalClient so unit tests can exercise the entire
// control API, SSE stream, reverse proxy serving, and lifecycle without external networks.
type tailnetBackend interface {
	Dial(ctx context.Context, network, addr string) (net.Conn, error)
	Status(ctx context.Context) (StatusSnapshot, error)
	Logout(ctx context.Context) error
	StartLoginInteractive(ctx context.Context) error
	Watch(ctx context.Context, onChange func(StatusSnapshot))
	ListenTLS(network, addr string) (net.Listener, error)
	WarmCert(ctx context.Context, domain string) error
	WhoIs(ctx context.Context, remoteAddr string) (whoIsUser, error)
	QueryServeHelpURL(ctx context.Context) (string, error)
	Close() error
}

type serveStartRequest struct {
	Upstream string `json:"upstream"`
}

type serveStartResponse struct {
	OK            bool   `json:"ok"`
	ServeState    string `json:"serve_state"`
	ServeURL      string `json:"serve_url"`
	ServeUpstream string `json:"serve_upstream"`
	ServeError    string `json:"serve_error"`
	ServeHelpURL  string `json:"serve_help_url"`
}

type controlServer struct {
	ln       net.Listener
	srv      *http.Server
	token    []byte
	backend  tailnetBackend
	coord    *statusCoordinator
	serve    *serveManager
	hub      *eventHub
	shutdown func()
}

func newControlServer(
	token string,
	backend tailnetBackend,
	coord *statusCoordinator,
	serve *serveManager,
	hub *eventHub,
	shutdown func(),
) (*controlServer, error) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return nil, err
	}
	c := &controlServer{
		ln:       ln,
		token:    []byte(token),
		backend:  backend,
		coord:    coord,
		serve:    serve,
		hub:      hub,
		shutdown: shutdown,
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/status", c.auth(c.handleStatus))
	mux.HandleFunc("/events", c.auth(c.handleEvents))
	mux.HandleFunc("/peers", c.auth(c.handlePeers))
	mux.HandleFunc("/login", c.auth(c.handleLogin))
	mux.HandleFunc("/logout", c.auth(c.handleLogout))
	mux.HandleFunc("/shutdown", c.auth(c.handleShutdown))
	mux.HandleFunc("/serve/start", c.auth(c.handleServeStart))
	mux.HandleFunc("/serve/stop", c.auth(c.handleServeStop))
	c.srv = &http.Server{
		Handler:           mux,
		ReadHeaderTimeout: 10 * time.Second,
	}
	return c, nil
}

func (c *controlServer) URL() string {
	return "http://" + c.ln.Addr().String()
}

func (c *controlServer) Serve() error {
	err := c.srv.Serve(c.ln)
	if errors.Is(err, http.ErrServerClosed) {
		return nil
	}
	return err
}

func (c *controlServer) Close() error {
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	return c.srv.Shutdown(ctx)
}

func (c *controlServer) auth(next http.HandlerFunc) http.HandlerFunc {
	return func(w http.ResponseWriter, r *http.Request) {
		const prefix = "Bearer "
		got := r.Header.Get("Authorization")
		if !strings.HasPrefix(got, prefix) || subtle.ConstantTimeCompare([]byte(got[len(prefix):]), c.token) != 1 {
			w.Header().Set("Content-Type", "application/json")
			w.WriteHeader(http.StatusUnauthorized)
			_, _ = w.Write([]byte(`{"error":"unauthorized"}`))
			return
		}
		next(w, r)
	}
}

func (c *controlServer) handleStatus(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	snap, err := c.backend.Status(r.Context())
	if err != nil {
		writeJSON(w, http.StatusInternalServerError, map[string]string{"error": err.Error()})
		return
	}
	merged := c.coord.UpdateBackend(snap)
	writeJSON(w, http.StatusOK, merged)
}

func (c *controlServer) handlePeers(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	snap, err := c.backend.Status(r.Context())
	if err != nil {
		writeJSON(w, http.StatusInternalServerError, map[string]string{"error": err.Error()})
		return
	}
	peers := snap.Peers
	if peers == nil {
		peers = []PeerInfo{}
	}
	writeJSON(w, http.StatusOK, peers)
}

func (c *controlServer) handleEvents(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodGet {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	flusher, ok := w.(http.Flusher)
	if !ok {
		http.Error(w, "streaming unsupported", http.StatusInternalServerError)
		return
	}
	w.Header().Set("Content-Type", "text/event-stream")
	w.Header().Set("Cache-Control", "no-cache")
	w.Header().Set("Connection", "keep-alive")
	w.Header().Set("X-Accel-Buffering", "no")

	initial, ch, unsub := c.hub.Subscribe()
	defer unsub()

	if _, err := fmt.Fprintf(w, "data: %s\n\n", initial); err != nil {
		return
	}
	flusher.Flush()

	ctx := r.Context()
	for {
		select {
		case <-ctx.Done():
			return
		case payload, open := <-ch:
			if !open {
				return
			}
			if _, err := fmt.Fprintf(w, "data: %s\n\n", payload); err != nil {
				return
			}
			flusher.Flush()
		}
	}
}

func (c *controlServer) handleServeStart(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	var req serveStartRequest
	if err := json.NewDecoder(io.LimitReader(r.Body, 4096)).Decode(&req); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": "invalid JSON body"})
		return
	}
	if _, err := validateServeUpstream(req.Upstream); err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": err.Error()})
		return
	}

	var latestPtr *StatusSnapshot
	if st, err := c.backend.Status(r.Context()); err == nil {
		c.coord.SetBackend(st)
		latestPtr = &st
	}
	snap, err := c.serve.Start(r.Context(), req.Upstream, latestPtr)
	if err != nil {
		writeJSON(w, http.StatusBadRequest, map[string]string{"error": err.Error()})
		return
	}
	c.coord.PublishServe()
	writeJSON(w, http.StatusOK, serveStartResponse{
		OK:            true,
		ServeState:    snap.State,
		ServeURL:      snap.URL,
		ServeUpstream: snap.Upstream,
		ServeError:    snap.Error,
		ServeHelpURL:  snap.HelpURL,
	})
}

func (c *controlServer) handleServeStop(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	c.serve.Stop()
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (c *controlServer) handleLogin(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	if err := c.backend.StartLoginInteractive(r.Context()); err != nil {
		writeJSON(w, http.StatusInternalServerError, map[string]string{"error": err.Error()})
		return
	}
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (c *controlServer) handleLogout(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	if err := c.backend.Logout(r.Context()); err != nil {
		writeJSON(w, http.StatusInternalServerError, map[string]string{"error": err.Error()})
		return
	}
	c.serve.SuspendListener()
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
}

func (c *controlServer) handleShutdown(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	writeJSON(w, http.StatusOK, map[string]bool{"ok": true})
	if f, ok := w.(http.Flusher); ok {
		f.Flush()
	}
	go c.shutdown()
}

func writeJSON(w http.ResponseWriter, status int, v any) {
	w.Header().Set("Content-Type", "application/json")
	w.Header().Set("Cache-Control", "no-store")
	w.WriteHeader(status)
	_ = json.NewEncoder(w).Encode(v)
}
