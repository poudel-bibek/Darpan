package main

import (
	"context"
	"crypto/tls"
	"errors"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"net/http/httputil"
	"net/netip"
	"net/url"
	"strconv"
	"strings"
	"sync"
	"time"
)

const (
	serveStateOff          = "off"
	serveStateWaitingLogin = "waiting_login"
	serveStateStarting     = "starting"
	serveStateRunning      = "running"
	serveStateNeedsHTTPS   = "needs_https"
	serveStateError        = "error"

	defaultServeHelpURL = "https://login.tailscale.com/admin/dns"
	whoIsCacheTTL       = 60 * time.Second
	whoIsCacheMax       = 256
)

var (
	loopbackV4 = netip.MustParseAddr("127.0.0.1")
	loopbackV6 = netip.MustParseAddr("::1")
)

// whoIsUser holds the sanitized Tailscale identity injected into proxied upstream requests.
type whoIsUser struct {
	Login string
	Name  string
}

// serveSnapshot carries the serve fields embedded in StatusSnapshot and POST /serve/start replies.
type serveSnapshot struct {
	State    string
	URL      string
	Upstream string
	Error    string
	HelpURL  string
}

// serveEnv captures the IPN status fields needed to decide whether :443 serving can bind safely.
type serveEnv struct {
	BackendState    string
	DNSName         string
	MagicDNSEnabled bool
	CertDomains     []string
}

func envFromStatus(snap StatusSnapshot) serveEnv {
	var domains []string
	if len(snap.certDomains) > 0 {
		domains = append([]string(nil), snap.certDomains...)
	}
	return serveEnv{
		BackendState:    snap.BackendState,
		DNSName:         snap.DNSName,
		MagicDNSEnabled: snap.magicDNSEnabled,
		CertDomains:     domains,
	}
}

// serveBackend is the narrow subset of tailnetBackend used by serveManager.
type serveBackend interface {
	ListenTLS(network, addr string) (net.Listener, error)
	WarmCert(ctx context.Context, domain string) error
	WhoIs(ctx context.Context, remoteAddr string) (whoIsUser, error)
	QueryServeHelpURL(ctx context.Context) (string, error)
}

// validateServeUpstream strictly accepts only plain HTTP loopback origins
// (`http://127.0.0.1:<port>` or `http://[::1]:<port>`) to prevent SSRF via /serve/start.
func validateServeUpstream(raw string) (*url.URL, error) {
	if raw == "" || strings.TrimSpace(raw) != raw {
		return nil, errors.New("upstream must be http://127.0.0.1:<port> or http://[::1]:<port>")
	}
	u, err := url.Parse(raw)
	if err != nil {
		return nil, fmt.Errorf("invalid upstream URL: %w", err)
	}
	if u.Scheme != "http" {
		return nil, errors.New("upstream scheme must be http")
	}
	if u.User != nil {
		return nil, errors.New("upstream must not include userinfo")
	}
	if u.Opaque != "" || u.RawPath != "" || (u.Path != "" && u.Path != "/") {
		return nil, errors.New("upstream must not include a path")
	}
	if u.RawQuery != "" || u.ForceQuery || u.Fragment != "" {
		return nil, errors.New("upstream must not include query or fragment")
	}
	host := u.Hostname()
	portStr := u.Port()
	if host == "" || portStr == "" {
		return nil, errors.New("upstream must specify loopback host and explicit port")
	}
	if u.Host != net.JoinHostPort(host, portStr) {
		return nil, errors.New("upstream host must be canonical loopback host:port")
	}
	ip, err := netip.ParseAddr(host)
	if err != nil || ip.Zone() != "" || ip.Is4In6() || (ip != loopbackV4 && ip != loopbackV6) {
		return nil, errors.New("upstream host must be 127.0.0.1 or ::1")
	}
	for i := 0; i < len(portStr); i++ {
		if portStr[i] < '0' || portStr[i] > '9' {
			return nil, errors.New("upstream port must be numeric")
		}
	}
	port, err := strconv.Atoi(portStr)
	if err != nil || port < 1 || port > 65535 {
		return nil, errors.New("upstream port must be between 1 and 65535")
	}
	return &url.URL{
		Scheme: "http",
		Host:   net.JoinHostPort(ip.String(), strconv.Itoa(port)),
	}, nil
}

// whoIsCache caches Tailscale WhoIs lookups keyed by peer IP so repeated HTTP/WS requests
// from the same tailnet peer avoid per-request LocalAPI round-trips.
type whoIsCache struct {
	mu      sync.Mutex
	entries map[string]whoIsCacheEntry
	lookup  func(ctx context.Context, remoteAddr string) (whoIsUser, error)
}

type whoIsCacheEntry struct {
	user    whoIsUser
	expires time.Time
}

func newWhoIsCache(lookup func(ctx context.Context, remoteAddr string) (whoIsUser, error)) *whoIsCache {
	return &whoIsCache{
		entries: make(map[string]whoIsCacheEntry),
		lookup:  lookup,
	}
}

func (c *whoIsCache) Lookup(ctx context.Context, remoteAddr string) (whoIsUser, bool) {
	if c == nil || c.lookup == nil || remoteAddr == "" {
		return whoIsUser{}, false
	}
	key := remoteAddr
	if host, _, err := net.SplitHostPort(remoteAddr); err == nil && host != "" {
		key = host
	}
	now := time.Now()
	c.mu.Lock()
	if ent, ok := c.entries[key]; ok && now.Before(ent.expires) {
		c.mu.Unlock()
		return ent.user, true
	}
	c.mu.Unlock()

	lookupCtx, cancel := context.WithTimeout(ctx, 2*time.Second)
	defer cancel()
	user, err := c.lookup(lookupCtx, remoteAddr)
	if err != nil {
		return whoIsUser{}, false
	}
	user.Login = sanitizeHeaderVal(user.Login)
	user.Name = sanitizeHeaderVal(user.Name)

	c.mu.Lock()
	if len(c.entries) >= whoIsCacheMax {
		for k, v := range c.entries {
			if !now.Before(v.expires) {
				delete(c.entries, k)
			}
		}
		if len(c.entries) >= whoIsCacheMax {
			clear(c.entries)
		}
	}
	c.entries[key] = whoIsCacheEntry{user: user, expires: now.Add(whoIsCacheTTL)}
	c.mu.Unlock()
	return user, true
}

func (c *whoIsCache) Clear() {
	if c == nil {
		return
	}
	c.mu.Lock()
	clear(c.entries)
	c.mu.Unlock()
}

func sanitizeHeaderVal(s string) string {
	return strings.Map(func(r rune) rune {
		if r == '\r' || r == '\n' || r == 0 {
			return -1
		}
		return r
	}, strings.TrimSpace(s))
}

// connTracker tracks active loopback upstream connections so POST /serve/stop can also
// terminate active hijacked WebSocket streams without wrapping inbound *tls.Conn.
type connTracker struct {
	mu     sync.Mutex
	conns  map[*trackedConn]struct{}
	closed bool
}

func newConnTracker() *connTracker {
	return &connTracker{conns: make(map[*trackedConn]struct{})}
}

func (t *connTracker) Wrap(c net.Conn) (net.Conn, error) {
	tc := &trackedConn{Conn: c, tracker: t}
	t.mu.Lock()
	if t.closed {
		t.mu.Unlock()
		_ = c.Close()
		return nil, net.ErrClosed
	}
	t.conns[tc] = struct{}{}
	t.mu.Unlock()
	return tc, nil
}

func (t *connTracker) CloseAll() {
	t.mu.Lock()
	t.closed = true
	list := make([]*trackedConn, 0, len(t.conns))
	for tc := range t.conns {
		list = append(list, tc)
	}
	clear(t.conns)
	t.mu.Unlock()
	for _, tc := range list {
		_ = tc.Conn.Close()
	}
}

type trackedConn struct {
	net.Conn
	tracker *connTracker
}

func (tc *trackedConn) Close() error {
	tc.tracker.mu.Lock()
	delete(tc.tracker.conns, tc)
	tc.tracker.mu.Unlock()
	return tc.Conn.Close()
}

func (tc *trackedConn) CloseWrite() error {
	if cw, ok := tc.Conn.(closeWriter); ok {
		return cw.CloseWrite()
	}
	return nil
}

// newServeProxy builds a Go 1.27 ReverseProxy targeting a validated loopback HTTP upstream.
// It strips spoofed Tailscale-User-* / X-Forwarded-* headers, preserves Host for origin checks,
// injects cached WhoIs identity, disables auto-compression, and supports RFC 6455 WS upgrades.
func newServeProxy(target *url.URL, whoIs *whoIsCache, tracker *connTracker) (*httputil.ReverseProxy, *http.Transport, error) {
	if target == nil {
		return nil, nil, errors.New("nil upstream target")
	}
	canon, err := validateServeUpstream(target.String())
	if err != nil {
		return nil, nil, err
	}

	dialer := &net.Dialer{
		Timeout:   10 * time.Second,
		KeepAlive: 30 * time.Second,
	}
	transport := &http.Transport{
		DialContext: func(ctx context.Context, network, addr string) (net.Conn, error) {
			conn, err := dialer.DialContext(ctx, network, addr)
			if err != nil {
				return nil, err
			}
			tuneTCP(conn)
			if tracker != nil {
				return tracker.Wrap(conn)
			}
			return conn, nil
		},
		DisableCompression:  true,
		ForceAttemptHTTP2:   false,
		MaxIdleConns:        64,
		MaxIdleConnsPerHost: 64,
		IdleConnTimeout:     90 * time.Second,
	}

	proxy := &httputil.ReverseProxy{
		Transport:     transport,
		FlushInterval: -1,
		ErrorLog:      log.New(io.Discard, "", 0),
		Rewrite: func(pr *httputil.ProxyRequest) {
			for k := range pr.Out.Header {
				lk := strings.ToLower(k)
				if strings.HasPrefix(lk, "tailscale-user-") ||
					strings.HasPrefix(lk, "x-forwarded-") ||
					lk == "forwarded" {
					delete(pr.Out.Header, k)
				}
			}
			pr.SetURL(canon)
			pr.SetXForwarded()
			pr.Out.Host = pr.In.Host
			if u, ok := whoIs.Lookup(pr.In.Context(), pr.In.RemoteAddr); ok {
				if u.Login != "" {
					pr.Out.Header.Set("Tailscale-User-Login", u.Login)
				}
				if u.Name != "" {
					pr.Out.Header.Set("Tailscale-User-Name", u.Name)
				}
			}
		},
	}
	return proxy, transport, nil
}

type activeServe struct {
	upstream  string
	dnsName   string
	srv       *http.Server
	transport *http.Transport
	conns     *connTracker
	done      chan struct{}
	stopping  bool
}

// serveManager manages tsnet :443 HTTPS reverse-proxying reactively against WatchIPNBus updates.
// It never calls ListenTLS while the Tailscale node is not Running (avoiding tsnet.Up blocking).
type serveManager struct {
	ctx    context.Context
	cancel context.CancelFunc

	backend    serveBackend
	whoIs      *whoIsCache
	onPublish  func()
	onActivity func()

	opMu sync.Mutex // serializes ListenTLS / Close / QueryFeature operations

	stateMu        sync.Mutex
	desired        *url.URL
	env            serveEnv
	snap           serveSnapshot
	active         *activeServe
	queriedHelpURL bool
	cachedHelpURL  string
	warmedDomain   string

	reconcileCh chan struct{}
	loopDone    chan struct{}
	warmWg      sync.WaitGroup
}

func newServeManager(
	parentCtx context.Context,
	backend serveBackend,
	initial StatusSnapshot,
	onPublish func(),
	onActivity func(),
) *serveManager {
	ctx, cancel := context.WithCancel(parentCtx)
	return &serveManager{
		ctx:         ctx,
		cancel:      cancel,
		backend:     backend,
		whoIs:       newWhoIsCache(backend.WhoIs),
		onPublish:   onPublish,
		onActivity:  onActivity,
		env:         envFromStatus(initial),
		snap:        serveSnapshot{State: serveStateOff},
		reconcileCh: make(chan struct{}, 1),
		loopDone:    make(chan struct{}),
	}
}

// Arm configures an initial desired upstream (e.g. from --serve-upstream) without blocking
// startup JSON emission. Run() performs the actual ListenTLS asynchronously once Running.
func (m *serveManager) Arm(upstream *url.URL) {
	m.stateMu.Lock()
	m.desired = upstream
	if upstream == nil {
		m.snap = serveSnapshot{State: serveStateOff}
	} else {
		m.snap = m.initialArmedSnapshotLocked(upstream, m.env)
	}
	m.stateMu.Unlock()
	m.triggerReconcile()
	if m.onActivity != nil {
		m.onActivity()
	}
}

func (m *serveManager) initialArmedSnapshotLocked(upstream *url.URL, env serveEnv) serveSnapshot {
	upStr := upstream.String()
	if env.BackendState != "Running" {
		return serveSnapshot{
			State:    serveStateWaitingLogin,
			Upstream: upStr,
		}
	}
	if !env.MagicDNSEnabled {
		return serveSnapshot{
			State:    serveStateNeedsHTTPS,
			Upstream: upStr,
			Error:    "MagicDNS is off for this tailnet",
			HelpURL:  defaultServeHelpURL,
		}
	}
	if len(env.CertDomains) == 0 {
		return serveSnapshot{
			State:    serveStateNeedsHTTPS,
			Upstream: upStr,
			Error:    "HTTPS certificates are not enabled for this tailnet",
			HelpURL:  defaultServeHelpURL,
		}
	}
	dnsName := selectCertDomain(env.DNSName, env.CertDomains)
	return serveSnapshot{
		State:    serveStateStarting,
		URL:      "https://" + dnsName,
		Upstream: upStr,
	}
}

// Run processes asynchronous WatchIPNBus environment updates until Close() / parent ctx cancel.
func (m *serveManager) Run() {
	defer close(m.loopDone)
	// Perform an initial reconcile if Arm() was called before Run().
	if m.IsServing() {
		m.reconcile(m.ctx)
	}
	for {
		select {
		case <-m.ctx.Done():
			return
		case <-m.reconcileCh:
			m.reconcile(m.ctx)
		}
	}
}

func (m *serveManager) triggerReconcile() {
	select {
	case m.reconcileCh <- struct{}{}:
	default:
	}
}

// UpdateEnv records the latest IPN status snapshot from WatchIPNBus or GET /status and
// wakes the background reconciler without ever blocking the caller.
func (m *serveManager) UpdateEnv(snap StatusSnapshot) {
	env := envFromStatus(snap)
	m.stateMu.Lock()
	m.env = env
	armed := m.desired != nil
	m.stateMu.Unlock()
	if armed {
		m.triggerReconcile()
	}
}

// Start validates and arms serving for rawUpstream, reconciles immediately against latestEnv
// (calling ListenTLS ONLY when Running with CertDomains), and returns the resulting snapshot.
func (m *serveManager) Start(ctx context.Context, rawUpstream string, latestEnv *StatusSnapshot) (serveSnapshot, error) {
	target, err := validateServeUpstream(rawUpstream)
	if err != nil {
		return serveSnapshot{}, err
	}

	m.opMu.Lock()
	defer m.opMu.Unlock()

	m.stateMu.Lock()
	m.desired = target
	if latestEnv != nil {
		m.env = envFromStatus(*latestEnv)
	}
	m.stateMu.Unlock()

	if m.onActivity != nil {
		m.onActivity()
	}
	m.reconcileLocked(ctx)
	return m.Snapshot(), nil
}

// Stop disarms serving, closes any active :443 listener/HTTP server, and resets state to "off".
// Safe to call repeatedly (idempotent).
func (m *serveManager) Stop() serveSnapshot {
	m.opMu.Lock()
	defer m.opMu.Unlock()

	m.stateMu.Lock()
	m.desired = nil
	m.queriedHelpURL = false
	m.cachedHelpURL = ""
	m.stateMu.Unlock()

	m.stopActiveLocked()
	changed := m.setSnap(serveSnapshot{State: serveStateOff})
	if m.onActivity != nil {
		m.onActivity()
	}
	if changed && m.onPublish != nil {
		m.onPublish()
	}
	return m.Snapshot()
}

// SuspendListener tears down any active :443 listener (e.g. on POST /logout) while keeping
// desired upstream armed so re-login automatically resumes serving.
func (m *serveManager) SuspendListener() {
	m.opMu.Lock()
	defer m.opMu.Unlock()

	m.stopActiveLocked()

	m.stateMu.Lock()
	m.queriedHelpURL = false
	m.cachedHelpURL = ""
	desired := m.desired
	m.env.BackendState = "NeedsLogin"
	m.env.CertDomains = nil
	m.stateMu.Unlock()

	var next serveSnapshot
	if desired != nil {
		next = serveSnapshot{
			State:    serveStateWaitingLogin,
			Upstream: desired.String(),
		}
	} else {
		next = serveSnapshot{State: serveStateOff}
	}
	if m.setSnap(next) && m.onPublish != nil {
		m.onPublish()
	}
}

// Close stops the reconciler, tears down any active :443 listener, and waits for cert warmup.
func (m *serveManager) Close() {
	m.cancel()
	<-m.loopDone
	m.opMu.Lock()
	m.stopActiveLocked()
	m.opMu.Unlock()
	m.warmWg.Wait()
}

// IsServing reports whether serving is currently armed (desired upstream configured).
func (m *serveManager) IsServing() bool {
	m.stateMu.Lock()
	defer m.stateMu.Unlock()
	return m.desired != nil
}

// Snapshot returns a copy of the current serve status fields.
func (m *serveManager) Snapshot() serveSnapshot {
	m.stateMu.Lock()
	defer m.stateMu.Unlock()
	return m.snap
}

// ApplyTo stamps the current serve status fields onto a StatusSnapshot.
func (m *serveManager) ApplyTo(dst *StatusSnapshot) {
	s := m.Snapshot()
	dst.ServeState = s.State
	dst.ServeURL = s.URL
	dst.ServeUpstream = s.Upstream
	dst.ServeError = s.Error
	dst.ServeHelpURL = s.HelpURL
}

func (m *serveManager) setSnap(next serveSnapshot) bool {
	m.stateMu.Lock()
	changed := m.snap != next
	m.snap = next
	m.stateMu.Unlock()
	return changed
}

func (m *serveManager) reconcile(ctx context.Context) {
	m.opMu.Lock()
	defer m.opMu.Unlock()
	m.reconcileLocked(ctx)
}

func (m *serveManager) reconcileLocked(ctx context.Context) {
	if m.ctx.Err() != nil {
		m.stopActiveLocked()
		return
	}

	m.stateMu.Lock()
	desired := m.desired
	env := m.env
	active := m.active
	queriedHelp := m.queriedHelpURL
	cachedHelp := m.cachedHelpURL
	m.stateMu.Unlock()

	if desired == nil {
		m.stopActiveLocked()
		if m.setSnap(serveSnapshot{State: serveStateOff}) && m.onPublish != nil {
			m.onPublish()
		}
		return
	}

	upStr := desired.String()

	// Never call tsnet.ListenTLS unless BackendState == "Running".
	if env.BackendState != "Running" {
		m.stopActiveLocked()
		m.resetHelpCache()
		if m.setSnap(serveSnapshot{
			State:    serveStateWaitingLogin,
			Upstream: upStr,
		}) && m.onPublish != nil {
			m.onPublish()
		}
		return
	}

	if !env.MagicDNSEnabled {
		m.stopActiveLocked()
		m.resetHelpCache()
		if m.setSnap(serveSnapshot{
			State:    serveStateNeedsHTTPS,
			Upstream: upStr,
			Error:    "MagicDNS is off for this tailnet",
			HelpURL:  defaultServeHelpURL,
		}) && m.onPublish != nil {
			m.onPublish()
		}
		return
	}

	if len(env.CertDomains) == 0 {
		m.stopActiveLocked()
		helpURL := cachedHelp
		if !queriedHelp {
			helpURL = defaultServeHelpURL
			qCtx, qCancel := context.WithTimeout(ctx, 3*time.Second)
			u, err := m.backend.QueryServeHelpURL(qCtx)
			qCancel()
			if err == nil {
				u = strings.TrimSpace(u)
				if strings.HasPrefix(u, "https://") {
					helpURL = u
				}
			}
			m.stateMu.Lock()
			m.queriedHelpURL = true
			m.cachedHelpURL = helpURL
			m.stateMu.Unlock()
		}
		if m.setSnap(serveSnapshot{
			State:    serveStateNeedsHTTPS,
			Upstream: upStr,
			Error:    "HTTPS certificates are not enabled for this tailnet",
			HelpURL:  helpURL,
		}) && m.onPublish != nil {
			m.onPublish()
		}
		return
	}

	m.resetHelpCache()
	dnsName := selectCertDomain(env.DNSName, env.CertDomains)
	serveURL := "https://" + dnsName

	// Already serving this exact upstream and domain.
	if active != nil && active.upstream == upStr && active.dnsName == dnsName {
		if m.setSnap(serveSnapshot{
			State:    serveStateRunning,
			URL:      serveURL,
			Upstream: upStr,
		}) && m.onPublish != nil {
			m.onPublish()
		}
		return
	}

	// Switching upstream or domain: tear down the previous listener first.
	if active != nil {
		m.stopActiveLocked()
	}

	if m.setSnap(serveSnapshot{
		State:    serveStateStarting,
		URL:      serveURL,
		Upstream: upStr,
	}) && m.onPublish != nil {
		m.onPublish()
	}

	tracker := newConnTracker()
	proxy, transport, err := newServeProxy(desired, m.whoIs, tracker)
	if err != nil {
		if m.setSnap(serveSnapshot{
			State:    serveStateError,
			URL:      serveURL,
			Upstream: upStr,
			Error:    err.Error(),
		}) && m.onPublish != nil {
			m.onPublish()
		}
		return
	}

	ln, err := m.backend.ListenTLS("tcp", ":443")
	if err != nil {
		transport.CloseIdleConnections()
		if m.setSnap(serveSnapshot{
			State:    serveStateError,
			URL:      serveURL,
			Upstream: upStr,
			Error:    err.Error(),
		}) && m.onPublish != nil {
			m.onPublish()
		}
		return
	}
	if m.ctx.Err() != nil {
		_ = ln.Close()
		transport.CloseIdleConnections()
		return
	}

	// HTTP/1.1 over TLS 1.3 (TLSNextProto non-nil empty map disables h2 ALPN) guarantees
	// universal RFC 6455 WebSocket upgrades without RFC 8441 mismatches.
	srv := &http.Server{
		Handler:           proxy,
		ReadHeaderTimeout: 30 * time.Second,
		ReadTimeout:       0,
		WriteTimeout:      0,
		IdleTimeout:       120 * time.Second,
		ErrorLog:          log.New(io.Discard, "", 0),
		TLSNextProto:      make(map[string]func(*http.Server, *tls.Conn, http.Handler)),
	}

	act := &activeServe{
		upstream:  upStr,
		dnsName:   dnsName,
		srv:       srv,
		transport: transport,
		conns:     tracker,
		done:      make(chan struct{}),
	}

	m.stateMu.Lock()
	m.active = act
	m.stateMu.Unlock()

	go func() {
		defer close(act.done)
		serveErr := srv.Serve(ln)
		if serveErr == nil || errors.Is(serveErr, http.ErrServerClosed) || errors.Is(serveErr, net.ErrClosed) {
			return
		}
		m.stateMu.Lock()
		stillCurrent := m.active == act && !act.stopping
		if stillCurrent {
			m.active = nil
			m.snap = serveSnapshot{
				State:    serveStateError,
				URL:      serveURL,
				Upstream: upStr,
				Error:    serveErr.Error(),
			}
		}
		m.stateMu.Unlock()
		if stillCurrent && m.onPublish != nil {
			m.onPublish()
		}
	}()

	m.startCertWarmup(dnsName)

	if m.setSnap(serveSnapshot{
		State:    serveStateRunning,
		URL:      serveURL,
		Upstream: upStr,
	}) && m.onPublish != nil {
		m.onPublish()
	}
}

func (m *serveManager) stopActiveLocked() {
	m.stateMu.Lock()
	act := m.active
	m.active = nil
	if act != nil {
		act.stopping = true
	}
	m.stateMu.Unlock()
	if act == nil {
		return
	}
	_ = act.srv.Close()
	act.conns.CloseAll()
	act.transport.CloseIdleConnections()
	<-act.done
	m.whoIs.Clear()
}

func (m *serveManager) resetHelpCache() {
	m.stateMu.Lock()
	m.queriedHelpURL = false
	m.cachedHelpURL = ""
	m.stateMu.Unlock()
}

func (m *serveManager) startCertWarmup(dnsName string) {
	if dnsName == "" {
		return
	}
	m.stateMu.Lock()
	if m.warmedDomain == dnsName {
		m.stateMu.Unlock()
		return
	}
	m.warmedDomain = dnsName
	m.stateMu.Unlock()

	m.warmWg.Add(1)
	go func() {
		defer m.warmWg.Done()
		warmCtx, cancel := context.WithTimeout(m.ctx, 90*time.Second)
		defer cancel()
		if err := m.backend.WarmCert(warmCtx, dnsName); err != nil {
			// Allow a future start/reconcile to retry cert warmup if transient failure occurred.
			m.stateMu.Lock()
			if m.warmedDomain == dnsName {
				m.warmedDomain = ""
			}
			m.stateMu.Unlock()
		}
	}()
}

func selectCertDomain(dnsName string, certDomains []string) string {
	trimmed := strings.TrimSuffix(strings.TrimSpace(dnsName), ".")
	if trimmed != "" {
		for _, d := range certDomains {
			cd := strings.TrimSuffix(strings.TrimSpace(d), ".")
			if strings.EqualFold(cd, trimmed) {
				return cd
			}
		}
	}
	return strings.TrimSuffix(strings.TrimSpace(certDomains[0]), ".")
}
