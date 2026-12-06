package main

import (
	"bytes"
	"context"
	"crypto/subtle"
	"encoding/json"
	"errors"
	"fmt"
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
	BackendState string     `json:"backend_state"`
	AuthURL      string     `json:"auth_url,omitempty"`
	Account      string     `json:"account,omitempty"`
	DNSName      string     `json:"dns_name,omitempty"`
	Tailnet      string     `json:"tailnet,omitempty"`
	SelfIPs      []string   `json:"self_ips,omitempty"`
	Peers        []PeerInfo `json:"peers"`
	Error        string     `json:"error,omitempty"`
}

// eventHub fans out deduplicated JSON status snapshots to SSE subscribers (0 Hz steady state).
type eventHub struct {
	mu      sync.Mutex
	latest  []byte
	subs    map[chan []byte]struct{}
	closed  bool
}

func newEventHub(initial StatusSnapshot) *eventHub {
	raw, _ := json.Marshal(initial)
	return &eventHub{
		latest: raw,
		subs:   make(map[chan []byte]struct{}),
	}
}

func (h *eventHub) Publish(snap StatusSnapshot) bool {
	if snap.Peers == nil {
		snap.Peers = []PeerInfo{}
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
	if !h.closed {
		h.subs[ch] = struct{}{}
	} else {
		close(ch)
	}
	h.mu.Unlock()
	return initial, ch, func() {
		h.mu.Lock()
		if _, ok := h.subs[ch]; ok {
			delete(h.subs, ch)
			close(ch)
		}
		h.mu.Unlock()
	}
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

// tailnetBackend abstracts tsnet.Server + LocalClient so unit tests can exercise the entire
// control API, SSE stream, and lifecycle without touching external networks.
type tailnetBackend interface {
	Dial(ctx context.Context, network, addr string) (net.Conn, error)
	Status(ctx context.Context) (StatusSnapshot, error)
	Logout(ctx context.Context) error
	Watch(ctx context.Context, onChange func(StatusSnapshot))
	Close() error
}

type controlServer struct {
	ln       net.Listener
	srv      *http.Server
	token    []byte
	backend  tailnetBackend
	hub      *eventHub
	shutdown func()
}

func newControlServer(token string, backend tailnetBackend, hub *eventHub, shutdown func()) (*controlServer, error) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return nil, err
	}
	c := &controlServer{
		ln:       ln,
		token:    []byte(token),
		backend:  backend,
		hub:      hub,
		shutdown: shutdown,
	}
	mux := http.NewServeMux()
	mux.HandleFunc("/status", c.auth(c.handleStatus))
	mux.HandleFunc("/events", c.auth(c.handleEvents))
	mux.HandleFunc("/peers", c.auth(c.handlePeers))
	mux.HandleFunc("/logout", c.auth(c.handleLogout))
	mux.HandleFunc("/shutdown", c.auth(c.handleShutdown))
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
	if snap.Peers == nil {
		snap.Peers = []PeerInfo{}
	}
	c.hub.Publish(snap)
	writeJSON(w, http.StatusOK, snap)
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

func (c *controlServer) handleLogout(w http.ResponseWriter, r *http.Request) {
	if r.Method != http.MethodPost {
		http.Error(w, "method not allowed", http.StatusMethodNotAllowed)
		return
	}
	if err := c.backend.Logout(r.Context()); err != nil {
		writeJSON(w, http.StatusInternalServerError, map[string]string{"error": err.Error()})
		return
	}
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
