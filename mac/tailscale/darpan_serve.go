// Darpan Tailscale Serve overlay compiled into libtailscale (package main).
//
// Exposes tailscale_serve_start, tailscale_serve_stop, and tailscale_serve_status_json on top of
// libtailscale's existing *tsnet.Server registry (getServer(sd)), so one tsnet handle can serve
// HTTPS :443 for the local macOS host while simultaneously carrying outgoing SOCKS5 viewer traffic.
package main

/*
#include <errno.h>
*/
import "C"

import (
	"context"
	"crypto/tls"
	"encoding/json"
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

	"tailscale.com/client/local"
	"tailscale.com/ipn"
	"tailscale.com/ipn/ipnstate"
	"tailscale.com/tsnet"
)

const (
	darpanServeOff          = "off"
	darpanServeWaitingLogin = "waiting_login"
	darpanServeStarting     = "starting"
	darpanServeRunning      = "running"
	darpanServeNeedsHTTPS   = "needs_https"
	darpanServeError        = "error"

	darpanDefaultHelpURL = "https://login.tailscale.com/admin/dns"
	darpanWhoIsCacheTTL  = 60 * time.Second
	darpanWhoIsCacheMax  = 256
)

var (
	darpanLoopbackV4 = netip.MustParseAddr("127.0.0.1")
	darpanLoopbackV6 = netip.MustParseAddr("::1")
)

type darpanWhoIsUser struct {
	Login string
	Name  string
}

type darpanServeSnapshot struct {
	State    string `json:"state"`
	URL      string `json:"url,omitempty"`
	Upstream string `json:"upstream,omitempty"`
	Error    string `json:"error,omitempty"`
	HelpURL  string `json:"help_url,omitempty"`
}

type darpanServeEnv struct {
	BackendState    string
	DNSName         string
	MagicDNSEnabled bool
	CertDomains     []string
}

func darpanEnvFromIPN(st *ipnstate.Status) darpanServeEnv {
	if st == nil {
		return darpanServeEnv{}
	}
	env := darpanServeEnv{
		BackendState: st.BackendState,
	}
	if st.CurrentTailnet != nil {
		env.MagicDNSEnabled = st.CurrentTailnet.MagicDNSEnabled
	}
	if len(st.CertDomains) > 0 {
		env.CertDomains = append([]string(nil), st.CertDomains...)
	}
	if st.Self != nil {
		env.DNSName = strings.TrimSuffix(st.Self.DNSName, ".")
	}
	return env
}

// darpanValidateServeUpstream strictly accepts only plain HTTP loopback origins
// (`http://127.0.0.1:<port>` or `http://[::1]:<port>`).
func darpanValidateServeUpstream(raw string) (*url.URL, error) {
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
	if err != nil || ip.Zone() != "" || ip.Is4In6() || (ip != darpanLoopbackV4 && ip != darpanLoopbackV6) {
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

func darpanSanitizeHeader(s string) string {
	return strings.Map(func(r rune) rune {
		if r == '\r' || r == '\n' || r == 0 {
			return -1
		}
		return r
	}, strings.TrimSpace(s))
}

func darpanSelectCertDomain(dnsName string, certDomains []string) string {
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

type darpanWhoIsCache struct {
	mu      sync.Mutex
	entries map[string]darpanWhoIsEntry
	lookup  func(ctx context.Context, remoteAddr string) (darpanWhoIsUser, error)
}

type darpanWhoIsEntry struct {
	user    darpanWhoIsUser
	expires time.Time
}

func newDarpanWhoIsCache(lookup func(ctx context.Context, remoteAddr string) (darpanWhoIsUser, error)) *darpanWhoIsCache {
	return &darpanWhoIsCache{
		entries: make(map[string]darpanWhoIsEntry),
		lookup:  lookup,
	}
}

func (c *darpanWhoIsCache) Lookup(ctx context.Context, remoteAddr string) (darpanWhoIsUser, bool) {
	if c == nil || c.lookup == nil || remoteAddr == "" {
		return darpanWhoIsUser{}, false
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
		return darpanWhoIsUser{}, false
	}
	user.Login = darpanSanitizeHeader(user.Login)
	user.Name = darpanSanitizeHeader(user.Name)

	c.mu.Lock()
	if len(c.entries) >= darpanWhoIsCacheMax {
		for k, v := range c.entries {
			if !now.Before(v.expires) {
				delete(c.entries, k)
			}
		}
		if len(c.entries) >= darpanWhoIsCacheMax {
			clear(c.entries)
		}
	}
	c.entries[key] = darpanWhoIsEntry{user: user, expires: now.Add(darpanWhoIsCacheTTL)}
	c.mu.Unlock()
	return user, true
}

func (c *darpanWhoIsCache) Clear() {
	if c == nil {
		return
	}
	c.mu.Lock()
	clear(c.entries)
	c.mu.Unlock()
}

type darpanCloseWriter interface {
	CloseWrite() error
}

type darpanConnTracker struct {
	mu     sync.Mutex
	conns  map[*darpanTrackedConn]struct{}
	closed bool
}

func newDarpanConnTracker() *darpanConnTracker {
	return &darpanConnTracker{conns: make(map[*darpanTrackedConn]struct{})}
}

func (t *darpanConnTracker) Wrap(c net.Conn) (net.Conn, error) {
	tc := &darpanTrackedConn{Conn: c, tracker: t}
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

func (t *darpanConnTracker) CloseAll() {
	t.mu.Lock()
	t.closed = true
	list := make([]*darpanTrackedConn, 0, len(t.conns))
	for tc := range t.conns {
		list = append(list, tc)
	}
	clear(t.conns)
	t.mu.Unlock()
	for _, tc := range list {
		_ = tc.Conn.Close()
	}
}

type darpanTrackedConn struct {
	net.Conn
	tracker *darpanConnTracker
}

func (tc *darpanTrackedConn) Close() error {
	tc.tracker.mu.Lock()
	delete(tc.tracker.conns, tc)
	tc.tracker.mu.Unlock()
	return tc.Conn.Close()
}

func (tc *darpanTrackedConn) CloseWrite() error {
	if cw, ok := tc.Conn.(darpanCloseWriter); ok {
		return cw.CloseWrite()
	}
	return nil
}

func darpanNewServeProxy(
	target *url.URL,
	proxySecret string,
	whoIs *darpanWhoIsCache,
	tracker *darpanConnTracker,
) (*httputil.ReverseProxy, *http.Transport, error) {
	if target == nil {
		return nil, nil, errors.New("nil upstream target")
	}
	canon, err := darpanValidateServeUpstream(target.String())
	if err != nil {
		return nil, nil, err
	}
	cleanSecret := darpanSanitizeHeader(proxySecret)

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
			if tc, ok := conn.(*net.TCPConn); ok {
				_ = tc.SetNoDelay(true)
			}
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
					lk == "forwarded" ||
					lk == "x-darpan-proxy-secret" {
					delete(pr.Out.Header, k)
				}
			}
			pr.SetURL(canon)
			pr.SetXForwarded()
			pr.Out.Host = pr.In.Host
			if cleanSecret != "" {
				pr.Out.Header.Set("X-Darpan-Proxy-Secret", cleanSecret)
			}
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

type darpanActiveServe struct {
	upstream    string
	proxySecret string
	dnsName     string
	srv         *http.Server
	transport   *http.Transport
	conns       *darpanConnTracker
	done        chan struct{}
	stopping    bool
}

type darpanServeManager struct {
	owner *server
	ts    *tsnet.Server
	lc    *local.Client

	ctx    context.Context
	cancel context.CancelFunc
	whoIs  *darpanWhoIsCache

	opMu sync.Mutex

	stateMu        sync.Mutex
	desired        *url.URL
	proxySecret    string
	env            darpanServeEnv
	snap           darpanServeSnapshot
	active         *darpanActiveServe
	queriedHelpURL bool
	cachedHelpURL  string
	warmedDomain   string

	reconcileCh chan struct{}
	loopDone    chan struct{}
	watchDone   chan struct{}
	warmWg      sync.WaitGroup
}

func newDarpanServeManager(owner *server, lc *local.Client) *darpanServeManager {
	ctx, cancel := context.WithCancel(context.Background())
	m := &darpanServeManager{
		owner:       owner,
		ts:          owner.s,
		lc:          lc,
		ctx:         ctx,
		cancel:      cancel,
		snap:        darpanServeSnapshot{State: darpanServeOff},
		reconcileCh: make(chan struct{}, 1),
		loopDone:    make(chan struct{}),
		watchDone:   make(chan struct{}),
	}
	m.whoIs = newDarpanWhoIsCache(func(ctx context.Context, remoteAddr string) (darpanWhoIsUser, error) {
		resp, err := lc.WhoIs(ctx, remoteAddr)
		if err != nil || resp == nil || resp.UserProfile == nil {
			return darpanWhoIsUser{}, err
		}
		return darpanWhoIsUser{
			Login: resp.UserProfile.LoginName,
			Name:  resp.UserProfile.DisplayName,
		}, nil
	})
	go m.runReconciler()
	go m.runWatcher()
	return m
}

func (m *darpanServeManager) runReconciler() {
	defer close(m.loopDone)
	for {
		select {
		case <-m.ctx.Done():
			return
		case <-m.reconcileCh:
			m.opMu.Lock()
			m.reconcileLocked(m.ctx)
			m.opMu.Unlock()
		}
	}
}

func (m *darpanServeManager) runWatcher() {
	defer close(m.watchDone)
	// tailscale.com v1.94.1 supports NotifyInitialState | NotifyInitialNetMap.
	mask := ipn.NotifyInitialState | ipn.NotifyInitialNetMap
	for m.ctx.Err() == nil {
		watcher, err := m.lc.WatchIPNBus(m.ctx, mask)
		if err != nil {
			select {
			case <-m.ctx.Done():
				return
			case <-time.After(500 * time.Millisecond):
				continue
			}
		}
		for {
			n, err := watcher.Next()
			if err != nil {
				_ = watcher.Close()
				break
			}
			changed := n.State != nil ||
				n.NetMap != nil ||
				n.BrowseToURL != nil ||
				n.LoginFinished != nil ||
				n.ErrMessage != nil
			if !changed {
				continue
			}
			stCtx, cancel := context.WithTimeout(m.ctx, 5*time.Second)
			st, stErr := m.lc.StatusWithoutPeers(stCtx)
			cancel()
			if stErr != nil {
				continue
			}
			m.updateEnv(darpanEnvFromIPN(st))
		}
	}
}

func (m *darpanServeManager) updateEnv(env darpanServeEnv) {
	m.stateMu.Lock()
	m.env = env
	armed := m.desired != nil
	m.stateMu.Unlock()
	if armed {
		select {
		case m.reconcileCh <- struct{}{}:
		default:
		}
	}
}

func (m *darpanServeManager) Start(target *url.URL, proxySecret string) {
	stCtx, cancel := context.WithTimeout(m.ctx, 5*time.Second)
	st, stErr := m.lc.StatusWithoutPeers(stCtx)
	cancel()

	m.opMu.Lock()
	defer m.opMu.Unlock()

	m.stateMu.Lock()
	m.desired = target
	m.proxySecret = darpanSanitizeHeader(proxySecret)
	if stErr == nil && st != nil {
		m.env = darpanEnvFromIPN(st)
	}
	m.stateMu.Unlock()

	m.reconcileLocked(m.ctx)
}

func (m *darpanServeManager) Snapshot() darpanServeSnapshot {
	m.stateMu.Lock()
	defer m.stateMu.Unlock()
	return m.snap
}

func (m *darpanServeManager) Close() {
	m.cancel()
	<-m.loopDone
	<-m.watchDone
	m.opMu.Lock()
	m.stateMu.Lock()
	m.desired = nil
	m.proxySecret = ""
	m.snap = darpanServeSnapshot{State: darpanServeOff}
	m.stateMu.Unlock()
	m.stopActiveLocked()
	m.opMu.Unlock()
	m.warmWg.Wait()
}

func (m *darpanServeManager) setSnap(next darpanServeSnapshot) {
	m.stateMu.Lock()
	m.snap = next
	m.stateMu.Unlock()
}

func (m *darpanServeManager) resetHelpCache() {
	m.stateMu.Lock()
	m.queriedHelpURL = false
	m.cachedHelpURL = ""
	m.stateMu.Unlock()
}

func (m *darpanServeManager) reconcileLocked(ctx context.Context) {
	if m.ctx.Err() != nil {
		m.stopActiveLocked()
		return
	}

	m.stateMu.Lock()
	desired := m.desired
	secret := m.proxySecret
	env := m.env
	active := m.active
	queriedHelp := m.queriedHelpURL
	cachedHelp := m.cachedHelpURL
	m.stateMu.Unlock()

	if desired == nil {
		m.stopActiveLocked()
		m.setSnap(darpanServeSnapshot{State: darpanServeOff})
		return
	}

	upStr := desired.String()

	// Never call tsnet.ListenTLS unless BackendState == "Running" (avoids tsnet.Up blocking).
	if env.BackendState != "Running" {
		m.stopActiveLocked()
		m.resetHelpCache()
		m.setSnap(darpanServeSnapshot{
			State:    darpanServeWaitingLogin,
			Upstream: upStr,
		})
		return
	}

	if !env.MagicDNSEnabled {
		m.stopActiveLocked()
		m.resetHelpCache()
		m.setSnap(darpanServeSnapshot{
			State:    darpanServeNeedsHTTPS,
			Upstream: upStr,
			Error:    "MagicDNS is off for this tailnet",
			HelpURL:  darpanDefaultHelpURL,
		})
		return
	}

	if len(env.CertDomains) == 0 {
		m.stopActiveLocked()
		helpURL := cachedHelp
		if !queriedHelp {
			helpURL = darpanDefaultHelpURL
			qCtx, qCancel := context.WithTimeout(ctx, 3*time.Second)
			resp, err := m.lc.QueryFeature(qCtx, "serve")
			qCancel()
			if err == nil && resp != nil {
				u := strings.TrimSpace(resp.URL)
				if strings.HasPrefix(u, "https://") {
					helpURL = u
				}
			}
			m.stateMu.Lock()
			m.queriedHelpURL = true
			m.cachedHelpURL = helpURL
			m.stateMu.Unlock()
		}
		m.setSnap(darpanServeSnapshot{
			State:    darpanServeNeedsHTTPS,
			Upstream: upStr,
			Error:    "HTTPS certificates are not enabled for this tailnet",
			HelpURL:  helpURL,
		})
		return
	}

	m.resetHelpCache()
	dnsName := darpanSelectCertDomain(env.DNSName, env.CertDomains)
	serveURL := "https://" + dnsName

	if active != nil && active.upstream == upStr && active.proxySecret == secret && active.dnsName == dnsName {
		m.setSnap(darpanServeSnapshot{
			State:    darpanServeRunning,
			URL:      serveURL,
			Upstream: upStr,
		})
		return
	}

	if active != nil {
		m.stopActiveLocked()
	}

	m.setSnap(darpanServeSnapshot{
		State:    darpanServeStarting,
		URL:      serveURL,
		Upstream: upStr,
	})

	tracker := newDarpanConnTracker()
	proxy, transport, err := darpanNewServeProxy(desired, secret, m.whoIs, tracker)
	if err != nil {
		m.setSnap(darpanServeSnapshot{
			State:    darpanServeError,
			URL:      serveURL,
			Upstream: upStr,
			Error:    err.Error(),
		})
		return
	}

	ln, err := m.ts.ListenTLS("tcp", ":443")
	if err != nil {
		transport.CloseIdleConnections()
		m.setSnap(darpanServeSnapshot{
			State:    darpanServeError,
			URL:      serveURL,
			Upstream: upStr,
			Error:    err.Error(),
		})
		return
	}
	if m.ctx.Err() != nil {
		_ = ln.Close()
		transport.CloseIdleConnections()
		return
	}

	// HTTP/1.1 over TLS 1.3 (non-nil empty TLSNextProto disables h2 ALPN) guarantees
	// RFC 6455 WebSocket upgrades across every browser and native client.
	srv := &http.Server{
		Handler:           proxy,
		ReadHeaderTimeout: 30 * time.Second,
		ReadTimeout:       0,
		WriteTimeout:      0,
		IdleTimeout:       120 * time.Second,
		ErrorLog:          log.New(io.Discard, "", 0),
		TLSNextProto:      make(map[string]func(*http.Server, *tls.Conn, http.Handler)),
	}

	act := &darpanActiveServe{
		upstream:    upStr,
		proxySecret: secret,
		dnsName:     dnsName,
		srv:         srv,
		transport:   transport,
		conns:       tracker,
		done:        make(chan struct{}),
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
		if m.active == act && !act.stopping {
			m.active = nil
			m.snap = darpanServeSnapshot{
				State:    darpanServeError,
				URL:      serveURL,
				Upstream: upStr,
				Error:    serveErr.Error(),
			}
		}
		m.stateMu.Unlock()
	}()

	m.startCertWarmup(dnsName)

	m.setSnap(darpanServeSnapshot{
		State:    darpanServeRunning,
		URL:      serveURL,
		Upstream: upStr,
	})
}

func (m *darpanServeManager) stopActiveLocked() {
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

func (m *darpanServeManager) startCertWarmup(dnsName string) {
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
		if _, _, err := m.lc.CertPair(warmCtx, dnsName); err != nil {
			m.stateMu.Lock()
			if m.warmedDomain == dnsName {
				m.warmedDomain = ""
			}
			m.stateMu.Unlock()
		}
	}()
}

var darpanServes struct {
	mu sync.Mutex
	m  map[C.int]*darpanServeManager
}

func darpanDetachServe(sd C.int) *darpanServeManager {
	darpanServes.mu.Lock()
	defer darpanServes.mu.Unlock()
	if darpanServes.m == nil {
		return nil
	}
	mgr := darpanServes.m[sd]
	if mgr != nil {
		delete(darpanServes.m, sd)
	}
	return mgr
}

//export tailscale_serve_start
func tailscale_serve_start(sd C.int, upstream *C.char, proxySecret *C.char) C.int {
	s := getServer(sd)
	if s == nil {
		if old := darpanDetachServe(sd); old != nil {
			old.Close()
		}
		return C.EBADF
	}
	if upstream == nil {
		return s.recErr(errors.New("upstream is required"))
	}
	target, err := darpanValidateServeUpstream(C.GoString(upstream))
	if err != nil {
		return s.recErr(err)
	}
	secret := ""
	if proxySecret != nil {
		secret = C.GoString(proxySecret)
	}

	var stale *darpanServeManager
	darpanServes.mu.Lock()
	if darpanServes.m == nil {
		darpanServes.m = make(map[C.int]*darpanServeManager)
	}
	mgr := darpanServes.m[sd]
	if mgr != nil && mgr.owner != s {
		stale = mgr
		mgr = nil
		delete(darpanServes.m, sd)
	}
	darpanServes.mu.Unlock()
	if stale != nil {
		stale.Close()
	}

	if mgr == nil {
		lc, err := s.s.LocalClient()
		if err != nil {
			return s.recErr(err)
		}
		candidate := newDarpanServeManager(s, lc)
		darpanServes.mu.Lock()
		if existing := darpanServes.m[sd]; existing != nil && existing.owner == s {
			mgr = existing
			darpanServes.mu.Unlock()
			candidate.Close()
		} else {
			darpanServes.m[sd] = candidate
			mgr = candidate
			darpanServes.mu.Unlock()
		}
	}

	mgr.Start(target, secret)
	return s.recErr(nil)
}

//export tailscale_serve_stop
func tailscale_serve_stop(sd C.int) C.int {
	if mgr := darpanDetachServe(sd); mgr != nil {
		mgr.Close()
	}
	if s := getServer(sd); s != nil {
		return s.recErr(nil)
	}
	return 0
}

//export tailscale_serve_status_json
func tailscale_serve_status_json(sd C.int, jsonOut **C.char) C.int {
	if jsonOut == nil {
		return -1
	}
	*jsonOut = nil
	s := getServer(sd)
	if s == nil {
		if old := darpanDetachServe(sd); old != nil {
			old.Close()
		}
		return C.EBADF
	}

	darpanServes.mu.Lock()
	mgr := darpanServes.m[sd]
	if mgr != nil && mgr.owner != s {
		delete(darpanServes.m, sd)
		darpanServes.mu.Unlock()
		mgr.Close()
		mgr = nil
	} else {
		darpanServes.mu.Unlock()
	}

	snap := darpanServeSnapshot{State: darpanServeOff}
	if mgr != nil {
		snap = mgr.Snapshot()
	}
	b, err := json.Marshal(snap)
	if err != nil {
		return s.recErr(err)
	}
	*jsonOut = C.CString(string(b))
	return 0
}
