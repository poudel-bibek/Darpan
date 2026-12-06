package main

import (
	"bufio"
	"bytes"
	"compress/gzip"
	"context"
	"crypto/ecdsa"
	"crypto/elliptic"
	"crypto/rand"
	"crypto/sha1"
	"crypto/tls"
	"crypto/x509"
	"crypto/x509/pkix"
	"encoding/base64"
	"encoding/binary"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"log"
	"math/big"
	"net"
	"net/http"
	"net/http/httptest"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"
)

type fakeBackend struct {
	mu             sync.Mutex
	status         StatusSnapshot
	loggedOut      bool
	loginCalls     atomic.Int32
	loginAuthURL   string
	closed         bool
	updates        chan StatusSnapshot
	listenCalls    int
	listenAddr     string
	listenTLS      bool
	warmedDomains  []string
	warmCh         chan string
	whoIsUser      whoIsUser
	whoIsErr       error
	whoIsCalls     atomic.Int32
	serveHelpURL   string
	serveHelpErr   error
	activeListener net.Listener
}

func newFakeBackend(initial StatusSnapshot) *fakeBackend {
	return &fakeBackend{
		status:  initial,
		updates: make(chan StatusSnapshot, 16),
		warmCh:  make(chan string, 8),
	}
}

func (f *fakeBackend) Dial(ctx context.Context, network, addr string) (net.Conn, error) {
	var d net.Dialer
	return d.DialContext(ctx, network, addr)
}

func (f *fakeBackend) Status(ctx context.Context) (StatusSnapshot, error) {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.status, nil
}

func (f *fakeBackend) Logout(ctx context.Context) error {
	f.mu.Lock()
	f.loggedOut = true
	f.status.BackendState = "NeedsLogin"
	f.status.AuthURL = ""
	f.status.certDomains = nil
	snap := f.status
	f.mu.Unlock()
	select {
	case f.updates <- snap:
	default:
	}
	return nil
}

func (f *fakeBackend) StartLoginInteractive(ctx context.Context) error {
	f.loginCalls.Add(1)
	f.mu.Lock()
	if f.loginAuthURL != "" {
		f.status.AuthURL = f.loginAuthURL
	}
	snap := f.status
	f.mu.Unlock()
	if snap.AuthURL != "" {
		select {
		case f.updates <- snap:
		default:
		}
	}
	return nil
}

func (f *fakeBackend) Watch(ctx context.Context, onChange func(StatusSnapshot)) {
	for {
		select {
		case <-ctx.Done():
			return
		case snap := <-f.updates:
			onChange(snap)
		}
	}
}

func (f *fakeBackend) ListenTLS(network, addr string) (net.Listener, error) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return nil, err
	}
	f.mu.Lock()
	useTLS := f.listenTLS
	f.mu.Unlock()

	if useTLS {
		cert, err := selfSignedCert("darpan-pc.example.ts.net")
		if err != nil {
			_ = ln.Close()
			return nil, err
		}
		ln = tls.NewListener(ln, &tls.Config{
			Certificates: []tls.Certificate{cert},
			MinVersion:   tls.VersionTLS13,
		})
	}

	f.mu.Lock()
	f.listenCalls++
	f.listenAddr = ln.Addr().String()
	f.activeListener = ln
	f.mu.Unlock()
	return ln, nil
}

func (f *fakeBackend) WarmCert(ctx context.Context, domain string) error {
	f.mu.Lock()
	f.warmedDomains = append(f.warmedDomains, domain)
	f.mu.Unlock()
	select {
	case f.warmCh <- domain:
	default:
	}
	return nil
}

func (f *fakeBackend) WhoIs(ctx context.Context, remoteAddr string) (whoIsUser, error) {
	f.whoIsCalls.Add(1)
	f.mu.Lock()
	u, err := f.whoIsUser, f.whoIsErr
	f.mu.Unlock()
	return u, err
}

func (f *fakeBackend) QueryServeHelpURL(ctx context.Context) (string, error) {
	f.mu.Lock()
	u, err := f.serveHelpURL, f.serveHelpErr
	f.mu.Unlock()
	return u, err
}

func (f *fakeBackend) ListenCalls() int {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.listenCalls
}

func (f *fakeBackend) ListenAddr() string {
	f.mu.Lock()
	defer f.mu.Unlock()
	return f.listenAddr
}

func (f *fakeBackend) Push(snap StatusSnapshot) {
	f.mu.Lock()
	f.status = snap
	f.mu.Unlock()
	f.updates <- snap
}

func (f *fakeBackend) Close() error {
	f.mu.Lock()
	f.closed = true
	f.mu.Unlock()
	return nil
}

func selfSignedCert(dnsName string) (tls.Certificate, error) {
	priv, err := ecdsa.GenerateKey(elliptic.P256(), rand.Reader)
	if err != nil {
		return tls.Certificate{}, err
	}
	tmpl := &x509.Certificate{
		SerialNumber: big.NewInt(1),
		Subject:      pkix.Name{CommonName: dnsName},
		NotBefore:    time.Now().Add(-time.Hour),
		NotAfter:     time.Now().Add(time.Hour),
		KeyUsage:     x509.KeyUsageDigitalSignature,
		ExtKeyUsage:  []x509.ExtKeyUsage{x509.ExtKeyUsageServerAuth},
		DNSNames:     []string{dnsName},
		IPAddresses:  []net.IP{net.ParseIP("127.0.0.1")},
	}
	der, err := x509.CreateCertificate(rand.Reader, tmpl, tmpl, &priv.PublicKey, priv)
	if err != nil {
		return tls.Certificate{}, err
	}
	return tls.Certificate{
		Certificate: [][]byte{der},
		PrivateKey:  priv,
	}, nil
}

func TestSingleInstanceLockContention(t *testing.T) {
	dir := t.TempDir()
	f1, err := acquireLock(dir)
	if err != nil {
		t.Fatalf("first acquireLock failed: %v", err)
	}
	defer f1.Close()

	if f2, err := acquireLock(dir); err == nil {
		_ = f2.Close()
		t.Fatalf("expected second acquireLock to fail with lock contention")
	} else if !errors.Is(err, errAlreadyRunning) {
		t.Fatalf("expected errAlreadyRunning, got: %v", err)
	}

	if err := f1.Close(); err != nil {
		t.Fatalf("close first lock: %v", err)
	}
	f3, err := acquireLock(dir)
	if err != nil {
		t.Fatalf("acquireLock after release failed: %v", err)
	}
	_ = f3.Close()
}

func TestSocks5AuthAndRelay(t *testing.T) {
	// Echo TCP target on loopback.
	echoLn, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer echoLn.Close()
	go func() {
		for {
			c, err := echoLn.Accept()
			if err != nil {
				return
			}
			go func(conn net.Conn) {
				defer conn.Close()
				_, _ = io.Copy(conn, conn)
			}(c)
		}
	}()

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	var dialer net.Dialer
	srv, err := newSocksServer("u-darpan", "p-secret", dialer.DialContext)
	if err != nil {
		t.Fatal(err)
	}
	done := make(chan error, 1)
	go func() { done <- srv.Serve(ctx) }()

	// 1. No-Auth (0x00) must be rejected with 0xFF.
	c, err := net.DialTimeout("tcp", srv.Addr(), 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = c.Write([]byte{0x05, 0x01, 0x00})
	var resp [2]byte
	if _, err := io.ReadFull(c, resp[:]); err != nil {
		t.Fatal(err)
	}
	_ = c.Close()
	if resp != [2]byte{0x05, 0xFF} {
		t.Fatalf("expected [5, 255] for no-auth, got %v", resp)
	}

	// 2. Wrong password must be rejected with status 0x01.
	c, err = net.DialTimeout("tcp", srv.Addr(), 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	_, _ = c.Write([]byte{0x05, 0x01, 0x02})
	if _, err := io.ReadFull(c, resp[:]); err != nil || resp != [2]byte{0x05, 0x02} {
		t.Fatalf("method select failed: %v %v", resp, err)
	}
	authReq := append([]byte{0x01, byte(len("u-darpan"))}, []byte("u-darpan")...)
	authReq = append(authReq, byte(len("wrong")))
	authReq = append(authReq, []byte("wrong")...)
	_, _ = c.Write(authReq)
	if _, err := io.ReadFull(c, resp[:]); err != nil {
		t.Fatal(err)
	}
	_ = c.Close()
	if resp != [2]byte{0x01, 0x01} {
		t.Fatalf("expected auth failure [1, 1], got %v", resp)
	}

	// 3. Valid auth + CONNECT + bidirectional echo relay.
	c, err = net.DialTimeout("tcp", srv.Addr(), 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	_, _ = c.Write([]byte{0x05, 0x01, 0x02})
	if _, err := io.ReadFull(c, resp[:]); err != nil || resp != [2]byte{0x05, 0x02} {
		t.Fatalf("method select failed: %v %v", resp, err)
	}
	authReq = append([]byte{0x01, byte(len("u-darpan"))}, []byte("u-darpan")...)
	authReq = append(authReq, byte(len("p-secret")))
	authReq = append(authReq, []byte("p-secret")...)
	_, _ = c.Write(authReq)
	if _, err := io.ReadFull(c, resp[:]); err != nil || resp != [2]byte{0x01, 0x00} {
		t.Fatalf("expected auth success [1, 0], got %v %v", resp, err)
	}

	tcpAddr := echoLn.Addr().(*net.TCPAddr)
	connectReq := []byte{0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, 0, 0}
	binary.BigEndian.PutUint16(connectReq[8:10], uint16(tcpAddr.Port))
	_, _ = c.Write(connectReq)
	var reply [10]byte
	if _, err := io.ReadFull(c, reply[:]); err != nil {
		t.Fatal(err)
	}
	if reply[0] != 0x05 || reply[1] != 0x00 {
		t.Fatalf("CONNECT failed: %v", reply)
	}

	msg := "darpan-socks5-relay-payload"
	if _, err := c.Write([]byte(msg)); err != nil {
		t.Fatal(err)
	}
	buf := make([]byte, len(msg))
	if _, err := io.ReadFull(c, buf); err != nil {
		t.Fatal(err)
	}
	if string(buf) != msg {
		t.Fatalf("echo mismatch: got %q want %q", string(buf), msg)
	}
	_ = c.Close()
	cancel()
	<-done
}

// nonTCPConn mimics gVisor gonet.TCPConn (not *net.TCPConn) to verify interface{ CloseWrite() error }
// and half-close drain timeout prevent goroutine/connection leaks when the peer stays quiet.
type nonTCPConn struct {
	net.Conn
	closeWriteCalled chan struct{}
}

func (n *nonTCPConn) CloseWrite() error {
	select {
	case n.closeWriteCalled <- struct{}{}:
	default:
	}
	if cw, ok := n.Conn.(closeWriter); ok {
		return cw.CloseWrite()
	}
	return nil
}

type plainConn struct {
	net.Conn
}

func TestSocks5HalfCloseNoLeak(t *testing.T) {
	for _, tc := range []struct {
		name   string
		withCW bool
	}{
		{"custom_closewriter_quiet_peer", true},
		{"no_closewriter_quiet_peer", false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			peerHold := make(chan struct{})
			defer close(peerHold)
			peerLn, err := net.Listen("tcp", "127.0.0.1:0")
			if err != nil {
				t.Fatal(err)
			}
			defer peerLn.Close()
			go func() {
				c, err := peerLn.Accept()
				if err != nil {
					return
				}
				defer c.Close()
				_, _ = io.Copy(io.Discard, c)
				<-peerHold
			}()

			cwCalled := make(chan struct{}, 1)
			var d net.Dialer
			dial := func(ctx context.Context, network, addr string) (net.Conn, error) {
				raw, err := d.DialContext(ctx, network, addr)
				if err != nil {
					return nil, err
				}
				if tc.withCW {
					return &nonTCPConn{Conn: raw, closeWriteCalled: cwCalled}, nil
				}
				return &plainConn{Conn: raw}, nil
			}

			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()
			srv, err := newSocksServer("u", "p", dial)
			if err != nil {
				t.Fatal(err)
			}
			srv.halfCloseTimeout = 150 * time.Millisecond
			serveDone := make(chan error, 1)
			go func() { serveDone <- srv.Serve(ctx) }()

			c, err := net.DialTimeout("tcp", srv.Addr(), 2*time.Second)
			if err != nil {
				t.Fatal(err)
			}
			_, _ = c.Write([]byte{0x05, 0x01, 0x02})
			var resp [2]byte
			if _, err := io.ReadFull(c, resp[:]); err != nil || resp != [2]byte{0x05, 0x02} {
				t.Fatalf("method select: %v %v", resp, err)
			}
			_, _ = c.Write([]byte{0x01, 1, 'u', 1, 'p'})
			if _, err := io.ReadFull(c, resp[:]); err != nil || resp != [2]byte{0x01, 0x00} {
				t.Fatalf("auth: %v %v", resp, err)
			}
			tcpAddr := peerLn.Addr().(*net.TCPAddr)
			connectReq := []byte{0x05, 0x01, 0x00, 0x01, 127, 0, 0, 1, 0, 0}
			binary.BigEndian.PutUint16(connectReq[8:10], uint16(tcpAddr.Port))
			_, _ = c.Write(connectReq)
			var reply [10]byte
			if _, err := io.ReadFull(c, reply[:]); err != nil || reply[1] != 0x00 {
				t.Fatalf("connect: %v %v", reply, err)
			}

			_, _ = c.Write([]byte("bye"))
			_ = c.Close()

			if tc.withCW {
				select {
				case <-cwCalled:
				case <-time.After(2 * time.Second):
					t.Fatal("expected CloseWrite() on non-*net.TCPConn remote")
				}
			}

			wgDone := make(chan struct{})
			go func() {
				srv.wg.Wait()
				close(wgDone)
			}()
			select {
			case <-wgDone:
			case <-time.After(2 * time.Second):
				t.Fatal("handleConn leaked goroutine on quiet peer after client close")
			}

			cancel()
			<-serveDone
		})
	}
}

func TestControlAPIAuthEventsAndShutdown(t *testing.T) {
	initial := StatusSnapshot{
		BackendState: "NeedsLogin",
		AuthURL:      "https://login.example.com/a/1",
		Account:      "user@example.com",
		DNSName:      "laptop.example.ts.net",
		Peers: []PeerInfo{
			{
				DNSName:  "workstation.example.ts.net",
				HostName: "workstation",
				OS:       "linux",
				Online:   true,
				CurAddr:  "198.51.100.10:41641",
				Relay:    "ord",
			},
		},
	}
	backend := newFakeBackend(initial)

	stdoutR, stdoutW := io.Pipe()
	stdinR, stdinW := io.Pipe()
	defer stdinW.Close()

	runDone := make(chan error, 1)
	go func() {
		runDone <- run(context.Background(), backend, stdoutW, stdinR)
		_ = stdoutW.Close()
	}()

	scanner := bufio.NewScanner(stdoutR)
	if !scanner.Scan() {
		t.Fatalf("failed to read startup line: %v", scanner.Err())
	}
	var info startupInfo
	if err := json.Unmarshal(scanner.Bytes(), &info); err != nil {
		t.Fatalf("invalid startup JSON %q: %v", scanner.Text(), err)
	}
	if info.Socks == "" || info.User == "" || info.Pass == "" || info.Ctl == "" || info.Token == "" {
		t.Fatalf("incomplete startup info: %+v", info)
	}

	client := &http.Client{Timeout: 5 * time.Second}

	// Missing / wrong token must return 401 on every control endpoint.
	for _, ep := range []struct{ method, path string }{
		{"GET", "/status"},
		{"GET", "/peers"},
		{"GET", "/events"},
		{"POST", "/logout"},
		{"POST", "/shutdown"},
		{"POST", "/serve/start"},
		{"POST", "/serve/stop"},
	} {
		req, _ := http.NewRequest(ep.method, info.Ctl+ep.path, nil)
		resp, err := client.Do(req)
		if err != nil {
			t.Fatalf("%s %s without auth: %v", ep.method, ep.path, err)
		}
		_ = resp.Body.Close()
		if resp.StatusCode != http.StatusUnauthorized {
			t.Fatalf("%s %s without auth: got %d want 401", ep.method, ep.path, resp.StatusCode)
		}
	}

	doAuth := func(method, path string) *http.Response {
		req, _ := http.NewRequest(method, info.Ctl+path, nil)
		req.Header.Set("Authorization", "Bearer "+info.Token)
		resp, err := client.Do(req)
		if err != nil {
			t.Fatalf("%s %s: %v", method, path, err)
		}
		return resp
	}

	// GET /status
	resp := doAuth("GET", "/status")
	var st StatusSnapshot
	if err := json.NewDecoder(resp.Body).Decode(&st); err != nil {
		t.Fatal(err)
	}
	_ = resp.Body.Close()
	if st.BackendState != "NeedsLogin" || st.DNSName != "laptop.example.ts.net" || st.ServeState != serveStateOff {
		t.Fatalf("unexpected /status: %+v", st)
	}

	// GET /peers
	resp = doAuth("GET", "/peers")
	var peers []PeerInfo
	if err := json.NewDecoder(resp.Body).Decode(&peers); err != nil {
		t.Fatal(err)
	}
	_ = resp.Body.Close()
	if len(peers) != 1 || peers[0].HostName != "workstation" {
		t.Fatalf("unexpected /peers: %+v", peers)
	}

	// GET /events SSE stream: initial snapshot + live push + dedup.
	evCtx, evCancel := context.WithCancel(context.Background())
	defer evCancel()
	evReq, _ := http.NewRequestWithContext(evCtx, "GET", info.Ctl+"/events", nil)
	evReq.Header.Set("Authorization", "Bearer "+info.Token)
	evResp, err := http.DefaultClient.Do(evReq)
	if err != nil {
		t.Fatal(err)
	}
	defer evResp.Body.Close()
	if !strings.HasPrefix(evResp.Header.Get("Content-Type"), "text/event-stream") {
		t.Fatalf("expected text/event-stream, got %q", evResp.Header.Get("Content-Type"))
	}

	evCh := make(chan StatusSnapshot, 8)
	go func() {
		sc := bufio.NewScanner(evResp.Body)
		for sc.Scan() {
			line := sc.Text()
			if strings.HasPrefix(line, "data: ") {
				var s StatusSnapshot
				if json.Unmarshal([]byte(strings.TrimPrefix(line, "data: ")), &s) == nil {
					evCh <- s
				}
			}
		}
	}()

	select {
	case first := <-evCh:
		if first.BackendState != "NeedsLogin" || first.ServeState != serveStateOff {
			t.Fatalf("expected initial NeedsLogin/off, got %+v", first)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for initial SSE event")
	}

	// Duplicate snapshot should NOT trigger an event; distinct transition MUST.
	backend.Push(initial)
	running := initial
	running.BackendState = "Running"
	running.AuthURL = ""
	backend.Push(running)

	select {
	case next := <-evCh:
		if next.BackendState != "Running" {
			t.Fatalf("expected Running SSE push, got %+v", next)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for Running SSE event")
	}

	// POST /logout pushes NeedsLogin event.
	resp = doAuth("POST", "/logout")
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("logout status %d", resp.StatusCode)
	}
	select {
	case afterLogout := <-evCh:
		if afterLogout.BackendState != "NeedsLogin" {
			t.Fatalf("expected NeedsLogin after logout, got %+v", afterLogout)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for NeedsLogin SSE event")
	}
	evCancel()

	// POST /shutdown exits run() cleanly.
	resp = doAuth("POST", "/shutdown")
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("shutdown status %d", resp.StatusCode)
	}

	select {
	case err := <-runDone:
		if err != nil {
			t.Fatalf("run returned error on shutdown: %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for /shutdown exit")
	}
	if !backend.closed {
		t.Fatal("expected backend.Close() to be called")
	}
}

func TestStdinEOFCleanExit(t *testing.T) {
	if os.Getenv("DARPAN_NET_HELPER_EOF") == "1" {
		b := newFakeBackend(StatusSnapshot{BackendState: "Running", Peers: []PeerInfo{}})
		if err := run(context.Background(), b, os.Stdout, os.Stdin); err != nil {
			os.Exit(1)
		}
		os.Exit(0)
	}

	cmd := exec.Command(os.Args[0], "-test.run=^TestStdinEOFCleanExit$")
	cmd.Env = append(os.Environ(), "DARPAN_NET_HELPER_EOF=1")
	stdin, err := cmd.StdinPipe()
	if err != nil {
		t.Fatal(err)
	}
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		t.Fatal(err)
	}
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}

	sc := bufio.NewScanner(stdout)
	if !sc.Scan() {
		t.Fatalf("helper failed to emit startup JSON: %v", sc.Err())
	}
	var info startupInfo
	if err := json.Unmarshal(sc.Bytes(), &info); err != nil {
		t.Fatalf("helper startup JSON invalid: %q: %v", sc.Text(), err)
	}

	if err := stdin.Close(); err != nil {
		t.Fatal(err)
	}

	waitDone := make(chan error, 1)
	go func() { waitDone <- cmd.Wait() }()
	select {
	case err := <-waitDone:
		if err != nil {
			t.Fatalf("helper did not exit cleanly on stdin EOF: %v", err)
		}
	case <-time.After(5 * time.Second):
		_ = cmd.Process.Kill()
		t.Fatal("helper hung after stdin EOF")
	}
}

func TestValidateServeUpstream(t *testing.T) {
	valid := []struct {
		in   string
		want string
	}{
		{"http://127.0.0.1:47471", "http://127.0.0.1:47471"},
		{"http://127.0.0.1:1/", "http://127.0.0.1:1"},
		{"http://[::1]:47471", "http://[::1]:47471"},
		{"http://[::1]:65535/", "http://[::1]:65535"},
	}
	for _, tc := range valid {
		u, err := validateServeUpstream(tc.in)
		if err != nil {
			t.Fatalf("validateServeUpstream(%q) unexpected error: %v", tc.in, err)
		}
		if u.String() != tc.want {
			t.Fatalf("validateServeUpstream(%q) = %q, want %q", tc.in, u.String(), tc.want)
		}
	}

	otherLoopback := fmt.Sprintf("http://127.0.0.%d:8080", 2)
	invalid := []string{
		"",
		" http://127.0.0.1:8080",
		"http://127.0.0.1:8080 ",
		"https://127.0.0.1:443",
		"ws://127.0.0.1:8080",
		"http://localhost:8080",
		otherLoopback,
		"http://0.0.0.0:8080",
		"http://100.64.0.0:8080",
		"http://192.0.2.10:8080",
		"http://example.com:80",
		"http://[::ffff:127.0.0.1]:8080",
		"http://[::1%25lo]:8080",
		"http://user:pass@127.0.0.1:8080",
		"http://127.0.0.1:8080/api",
		"http://127.0.0.1:8080?x=1",
		"http://127.0.0.1:8080?",
		"http://127.0.0.1:8080#frag",
		"http://127.0.0.1",
		"http://[::1]",
		"http://127.0.0.1:0",
		"http://127.0.0.1:65536",
		"http://127.0.0.1:+80",
	}
	for _, raw := range invalid {
		if u, err := validateServeUpstream(raw); err == nil {
			t.Fatalf("validateServeUpstream(%q) unexpectedly succeeded: %v", raw, u)
		}
	}
}

func TestSanitizeHostname(t *testing.T) {
	cases := []struct {
		in, want string
	}{
		{"Studio PC", "darpan-studio-pc"},
		{"Alice's Desktop", "darpan-alices-desktop"},
		{"Alice\u2019s Laptop!!", "darpan-alices-laptop"},
		{"---", "darpan-windows"},
		{"", "darpan-windows"},
		{strings.Repeat("a", 65), "darpan-" + strings.Repeat("a", 50)},
	}
	for _, tc := range cases {
		if got := sanitizeHostname(tc.in); got != tc.want {
			t.Fatalf("sanitizeHostname(%q) = %q, want %q", tc.in, got, tc.want)
		}
	}
}

func TestServeProxyHeadersCompressionAndWebSocket(t *testing.T) {
	// Pre-gzipped body to assert DisableCompression: true preserves raw gzip + Content-Length.
	var gzBuf bytes.Buffer
	gzw := gzip.NewWriter(&gzBuf)
	_, _ = gzw.Write([]byte("precompressed-darpan-asset-payload"))
	_ = gzw.Close()
	gzBytes := gzBuf.Bytes()

	type capturedReq struct {
		Host             string
		TSLogin          string
		TSName           string
		TSSpoof          string
		XFF              string
		XFHost           string
		XFProto          string
		XFUser           string
		Forwarded        string
		AcceptEncoding   string
		UpgradeHeader    string
		ConnectionHeader string
	}
	var lastReq atomic.Value

	// Local upstream speaking plain HTTP + RFC 6455 WebSocket upgrade on 127.0.0.1:0.
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		lastReq.Store(capturedReq{
			Host:             r.Host,
			TSLogin:          r.Header.Get("Tailscale-User-Login"),
			TSName:           r.Header.Get("Tailscale-User-Name"),
			TSSpoof:          r.Header.Get("Tailscale-User-Profile-Pic"),
			XFF:              r.Header.Get("X-Forwarded-For"),
			XFHost:           r.Header.Get("X-Forwarded-Host"),
			XFProto:          r.Header.Get("X-Forwarded-Proto"),
			XFUser:           r.Header.Get("X-Forwarded-User"),
			Forwarded:        r.Header.Get("Forwarded"),
			AcceptEncoding:   r.Header.Get("Accept-Encoding"),
			UpgradeHeader:    r.Header.Get("Upgrade"),
			ConnectionHeader: r.Header.Get("Connection"),
		})

		if strings.EqualFold(r.Header.Get("Upgrade"), "websocket") {
			hj, ok := w.(http.Hijacker)
			if !ok {
				http.Error(w, "no hijack", http.StatusInternalServerError)
				return
			}
			conn, rw, err := hj.Hijack()
			if err != nil {
				return
			}
			defer conn.Close()
			key := r.Header.Get("Sec-WebSocket-Key")
			h := sha1.Sum([]byte(key + "258EAFA5-E914-47DA-95CA-C5AB0DC85B11"))
			accept := base64.StdEncoding.EncodeToString(h[:])
			_, _ = fmt.Fprintf(rw, "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: %s\r\n\r\n", accept)
			_ = rw.Flush()
			// Echo raw upgraded bytes back to client.
			buf := make([]byte, 128)
			n, err := rw.Read(buf)
			if err == nil && n > 0 {
				_, _ = rw.Write(buf[:n])
				_ = rw.Flush()
			}
			return
		}

		if r.URL.Path == "/gz" {
			w.Header().Set("Content-Encoding", "gzip")
			w.Header().Set("Content-Length", fmt.Sprintf("%d", len(gzBytes)))
			w.Header().Set("ETag", `"v1"`)
			w.WriteHeader(http.StatusOK)
			_, _ = w.Write(gzBytes)
			return
		}
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("ok"))
	}))
	defer upstream.Close()

	targetURL, err := url.Parse(upstream.URL)
	if err != nil {
		t.Fatal(err)
	}

	var whoIsCalls atomic.Int32
	cache := newWhoIsCache(func(ctx context.Context, remoteAddr string) (whoIsUser, error) {
		whoIsCalls.Add(1)
		return whoIsUser{Login: "alice@example.com", Name: "Alice Example"}, nil
	})
	tracker := newConnTracker()
	proxy, transport, err := newServeProxy(targetURL, cache, tracker)
	if err != nil {
		t.Fatal(err)
	}
	defer func() {
		tracker.CloseAll()
		transport.CloseIdleConnections()
	}()

	cert, err := selfSignedCert("host-pc.example.ts.net")
	if err != nil {
		t.Fatal(err)
	}
	rawLn, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	tlsLn := tls.NewListener(rawLn, &tls.Config{
		Certificates: []tls.Certificate{cert},
		MinVersion:   tls.VersionTLS13,
	})
	srv := &http.Server{
		Handler:           proxy,
		ReadHeaderTimeout: 30 * time.Second,
		ReadTimeout:       0,
		WriteTimeout:      0,
		IdleTimeout:       120 * time.Second,
		ErrorLog:          log.New(io.Discard, "", 0),
		TLSNextProto:      make(map[string]func(*http.Server, *tls.Conn, http.Handler)),
	}
	serveDone := make(chan struct{})
	go func() {
		defer close(serveDone)
		_ = srv.Serve(tlsLn)
	}()
	defer func() {
		_ = srv.Close()
		<-serveDone
	}()

	client := &http.Client{
		Transport: &http.Transport{
			TLSClientConfig:    &tls.Config{InsecureSkipVerify: true},
			DisableCompression: true,
		},
		Timeout: 5 * time.Second,
	}

	// 1. Spoofed Tailscale-User-* & X-Forwarded-* headers must be stripped & replaced; Host & gzip preserved.
	req, err := http.NewRequest("GET", "https://"+tlsLn.Addr().String()+"/gz", nil)
	if err != nil {
		t.Fatal(err)
	}
	req.Host = "host-pc.example.ts.net"
	req.Header.Set("Tailscale-User-Login", "spoofed@example.com")
	req.Header.Set("Tailscale-User-Name", "Spoofed User")
	req.Header.Set("Tailscale-User-Profile-Pic", "https://example.com/spoof.png")
	req.Header.Set("X-Forwarded-For", "198.51.100.99")
	req.Header.Set("X-Forwarded-Host", "evil.example.com")
	req.Header.Set("X-Forwarded-Proto", "http")
	req.Header.Set("X-Forwarded-User", "root")
	req.Header.Set("Forwarded", "for=198.51.100.99")
	req.Header.Set("Accept-Encoding", "gzip")

	resp, err := client.Do(req)
	if err != nil {
		t.Fatal(err)
	}
	body, err := io.ReadAll(resp.Body)
	_ = resp.Body.Close()
	if err != nil {
		t.Fatal(err)
	}
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("status=%d want 200", resp.StatusCode)
	}
	if resp.Header.Get("Content-Encoding") != "gzip" || !bytes.Equal(body, gzBytes) {
		t.Fatalf("expected raw pre-gzipped body passthrough, encoding=%q len=%d want %d", resp.Header.Get("Content-Encoding"), len(body), len(gzBytes))
	}

	got := lastReq.Load().(capturedReq)
	if got.Host != "host-pc.example.ts.net" {
		t.Fatalf("Host not preserved: got %q", got.Host)
	}
	if got.TSLogin != "alice@example.com" || got.TSName != "Alice Example" {
		t.Fatalf("WhoIs headers mismatch: login=%q name=%q", got.TSLogin, got.TSName)
	}
	if got.TSSpoof != "" || got.XFUser != "" || got.Forwarded != "" {
		t.Fatalf("spoofed headers leaked: tsSpoof=%q xfUser=%q fwd=%q", got.TSSpoof, got.XFUser, got.Forwarded)
	}
	if got.XFF != "127.0.0.1" || got.XFHost != "host-pc.example.ts.net" || got.XFProto != "https" {
		t.Fatalf("X-Forwarded headers wrong: xff=%q host=%q proto=%q", got.XFF, got.XFHost, got.XFProto)
	}

	// 2. Second request from same peer IP must hit WhoIs cache (calls still == 1).
	req2, _ := http.NewRequest("GET", "https://"+tlsLn.Addr().String()+"/ok", nil)
	req2.Host = "host-pc.example.ts.net"
	resp2, err := client.Do(req2)
	if err != nil {
		t.Fatal(err)
	}
	_ = resp2.Body.Close()
	if whoIsCalls.Load() != 1 {
		t.Fatalf("expected WhoIs cache hit (1 call), got %d", whoIsCalls.Load())
	}

	// 3. RFC 6455 WebSocket upgrade over TLS 1.3 HTTP/1.1 through ReverseProxy.
	tlsConn, err := tls.Dial("tcp", tlsLn.Addr().String(), &tls.Config{
		InsecureSkipVerify: true,
		NextProtos:         []string{"http/1.1"},
	})
	if err != nil {
		t.Fatalf("tls dial for WS: %v", err)
	}
	defer tlsConn.Close()
	if tlsConn.ConnectionState().Version != tls.VersionTLS13 {
		t.Fatalf("expected TLS 1.3, got %#x", tlsConn.ConnectionState().Version)
	}

	wsReq := "GET /ws HTTP/1.1\r\n" +
		"Host: host-pc.example.ts.net\r\n" +
		"Connection: Upgrade\r\n" +
		"Upgrade: websocket\r\n" +
		"Sec-WebSocket-Version: 13\r\n" +
		"Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n" +
		"Tailscale-User-Login: attacker@example.com\r\n" +
		"\r\n"
	if _, err := tlsConn.Write([]byte(wsReq)); err != nil {
		t.Fatal(err)
	}
	br := bufio.NewReader(tlsConn)
	statusLine, err := br.ReadString('\n')
	if err != nil {
		t.Fatalf("read WS status: %v", err)
	}
	if !strings.Contains(statusLine, "101 Switching Protocols") {
		t.Fatalf("expected 101 Switching Protocols, got %q", statusLine)
	}
	for {
		line, err := br.ReadString('\n')
		if err != nil {
			t.Fatal(err)
		}
		if line == "\r\n" {
			break
		}
	}
	wsGot := lastReq.Load().(capturedReq)
	if wsGot.TSLogin != "alice@example.com" || wsGot.Host != "host-pc.example.ts.net" {
		t.Fatalf("WS upgrade headers wrong: %+v", wsGot)
	}

	// Verify bidirectional traffic on upgraded connection.
	payload := "ws-frame-hello-darpan"
	if _, err := tlsConn.Write([]byte(payload)); err != nil {
		t.Fatal(err)
	}
	echoBuf := make([]byte, len(payload))
	if _, err := io.ReadFull(br, echoBuf); err != nil {
		t.Fatalf("read WS echo: %v", err)
	}
	if string(echoBuf) != payload {
		t.Fatalf("WS echo mismatch: got %q want %q", string(echoBuf), payload)
	}
}

func TestServeLifecycleAndControlAPI(t *testing.T) {
	// Local upstream Darpan host stub.
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.Header().Set("X-Got-User", r.Header.Get("Tailscale-User-Login"))
		w.WriteHeader(http.StatusOK)
		_, _ = w.Write([]byte("darpan-host-ok"))
	}))
	defer upstream.Close()

	initial := StatusSnapshot{
		BackendState: "NeedsLogin",
		AuthURL:      "https://login.example.com/a/serve",
		DNSName:      "darpan-pc.example.ts.net",
		Peers:        []PeerInfo{},
	}
	backend := newFakeBackend(initial)
	backend.whoIsUser = whoIsUser{Login: "bob@example.com", Name: "Bob Example"}
	backend.serveHelpURL = "https://login.tailscale.com/f/serve?node=test"

	stdoutR, stdoutW := io.Pipe()
	stdinR, stdinW := io.Pipe()
	defer stdinW.Close()

	runDone := make(chan error, 1)
	go func() {
		runDone <- run(context.Background(), backend, stdoutW, stdinR)
		_ = stdoutW.Close()
	}()

	sc := bufio.NewScanner(stdoutR)
	if !sc.Scan() {
		t.Fatalf("failed to read startup JSON: %v", sc.Err())
	}
	var info startupInfo
	if err := json.Unmarshal(sc.Bytes(), &info); err != nil {
		t.Fatal(err)
	}

	client := &http.Client{Timeout: 5 * time.Second}
	postJSON := func(path string, body string) *http.Response {
		req, _ := http.NewRequest("POST", info.Ctl+path, strings.NewReader(body))
		req.Header.Set("Authorization", "Bearer "+info.Token)
		req.Header.Set("Content-Type", "application/json")
		resp, err := client.Do(req)
		if err != nil {
			t.Fatalf("POST %s: %v", path, err)
		}
		return resp
	}

	// Subscribe to SSE /events to observe live serve_state transitions.
	evCtx, evCancel := context.WithCancel(context.Background())
	defer evCancel()
	evReq, _ := http.NewRequestWithContext(evCtx, "GET", info.Ctl+"/events", nil)
	evReq.Header.Set("Authorization", "Bearer "+info.Token)
	evResp, err := http.DefaultClient.Do(evReq)
	if err != nil {
		t.Fatal(err)
	}
	defer evResp.Body.Close()

	evCh := make(chan StatusSnapshot, 32)
	go func() {
		s := bufio.NewScanner(evResp.Body)
		for s.Scan() {
			line := s.Text()
			if strings.HasPrefix(line, "data: ") {
				var snap StatusSnapshot
				if json.Unmarshal([]byte(strings.TrimPrefix(line, "data: ")), &snap) == nil {
					evCh <- snap
				}
			}
		}
	}()

	waitEvent := func(desc string, pred func(StatusSnapshot) bool) StatusSnapshot {
		t.Helper()
		deadline := time.After(3 * time.Second)
		for {
			select {
			case snap := <-evCh:
				if pred(snap) {
					return snap
				}
			case <-deadline:
				t.Fatalf("timed out waiting for SSE event: %s", desc)
			}
		}
	}

	// Drain initial off state.
	waitEvent("initial off", func(s StatusSnapshot) bool { return s.ServeState == serveStateOff })

	// 1. Non-loopback /serve/start must return 400.
	resp := postJSON("/serve/start", `{"upstream":"http://192.0.2.5:8080"}`)
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusBadRequest {
		t.Fatalf("non-loopback /serve/start: got %d want 400", resp.StatusCode)
	}

	// 2. Valid /serve/start while NeedsLogin -> waiting_login, MUST NOT call ListenTLS!
	resp = postJSON("/serve/start", fmt.Sprintf(`{"upstream":%q}`, upstream.URL))
	var startResp serveStartResponse
	if err := json.NewDecoder(resp.Body).Decode(&startResp); err != nil {
		t.Fatal(err)
	}
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusOK || !startResp.OK || startResp.ServeState != serveStateWaitingLogin {
		t.Fatalf("unexpected /serve/start while NeedsLogin: status=%d body=%+v", resp.StatusCode, startResp)
	}
	if backend.ListenCalls() != 0 {
		t.Fatalf("ListenTLS must not be called before Running, got %d", backend.ListenCalls())
	}
	waitEvent("waiting_login", func(s StatusSnapshot) bool { return s.ServeState == serveStateWaitingLogin })

	// 3. Running with MagicDNS off -> needs_https + default admin DNS help URL.
	backend.Push(StatusSnapshot{
		BackendState:    "Running",
		DNSName:         "darpan-pc.example.ts.net",
		magicDNSEnabled: false,
		Peers:           []PeerInfo{},
	})
	ev := waitEvent("needs_https magicdns off", func(s StatusSnapshot) bool {
		return s.ServeState == serveStateNeedsHTTPS && strings.Contains(s.ServeError, "MagicDNS")
	})
	if ev.ServeHelpURL != defaultServeHelpURL {
		t.Fatalf("expected default help URL %q, got %q", defaultServeHelpURL, ev.ServeHelpURL)
	}
	if backend.ListenCalls() != 0 {
		t.Fatalf("ListenTLS must not be called without MagicDNS, got %d", backend.ListenCalls())
	}

	// 4. Running with MagicDNS on but empty CertDomains -> needs_https + QueryFeature help URL.
	backend.Push(StatusSnapshot{
		BackendState:    "Running",
		DNSName:         "darpan-pc.example.ts.net",
		magicDNSEnabled: true,
		certDomains:     nil,
		Peers:           []PeerInfo{},
	})
	ev = waitEvent("needs_https cert domains empty", func(s StatusSnapshot) bool {
		return s.ServeState == serveStateNeedsHTTPS && s.ServeHelpURL == "https://login.tailscale.com/f/serve?node=test"
	})
	if backend.ListenCalls() != 0 {
		t.Fatalf("ListenTLS must not be called without CertDomains, got %d", backend.ListenCalls())
	}

	// 5. Running with CertDomains -> ListenTLS(":443"), async WarmCert, serve_state == "running".
	backend.Push(StatusSnapshot{
		BackendState:    "Running",
		DNSName:         "darpan-pc.example.ts.net",
		magicDNSEnabled: true,
		certDomains:     []string{"darpan-pc.example.ts.net"},
		Peers:           []PeerInfo{},
	})
	ev = waitEvent("running", func(s StatusSnapshot) bool { return s.ServeState == serveStateRunning })
	if ev.ServeURL != "https://darpan-pc.example.ts.net" || ev.ServeUpstream != upstream.URL {
		t.Fatalf("unexpected running serve snapshot: %+v", ev)
	}
	if backend.ListenCalls() != 1 {
		t.Fatalf("expected 1 ListenTLS call, got %d", backend.ListenCalls())
	}
	select {
	case warmed := <-backend.warmCh:
		if warmed != "darpan-pc.example.ts.net" {
			t.Fatalf("unexpected warmed domain: %q", warmed)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("timed out waiting for async WarmCert")
	}

	// Verify proxied request hits upstream through served listener with WhoIs header injected.
	proxyResp, err := client.Get("http://" + backend.ListenAddr() + "/api/info")
	if err != nil {
		t.Fatalf("proxied GET failed: %v", err)
	}
	proxyBody, _ := io.ReadAll(proxyResp.Body)
	_ = proxyResp.Body.Close()
	if string(proxyBody) != "darpan-host-ok" || proxyResp.Header.Get("X-Got-User") != "bob@example.com" {
		t.Fatalf("proxied response mismatch: body=%q user=%q", string(proxyBody), proxyResp.Header.Get("X-Got-User"))
	}

	// 6. POST /serve/stop closes listener cleanly and is idempotent.
	resp = postJSON("/serve/stop", `{}`)
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("/serve/stop status=%d", resp.StatusCode)
	}
	waitEvent("off after stop", func(s StatusSnapshot) bool { return s.ServeState == serveStateOff })

	// Second /serve/stop is idempotent.
	resp = postJSON("/serve/stop", `{}`)
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("second /serve/stop status=%d", resp.StatusCode)
	}

	// 7. POST /serve/start while Running rebinds cleanly.
	resp = postJSON("/serve/start", fmt.Sprintf(`{"upstream":%q}`, upstream.URL))
	if err := json.NewDecoder(resp.Body).Decode(&startResp); err != nil {
		t.Fatal(err)
	}
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusOK || startResp.ServeState != serveStateRunning {
		t.Fatalf("re-start while Running failed: status=%d body=%+v", resp.StatusCode, startResp)
	}
	if backend.ListenCalls() != 2 {
		t.Fatalf("expected 2 ListenTLS calls after restart, got %d", backend.ListenCalls())
	}

	// 8. POST /logout tears down :443 and returns serve_state to waiting_login.
	resp = postJSON("/logout", `{}`)
	_ = resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("/logout status=%d", resp.StatusCode)
	}
	waitEvent("waiting_login after logout", func(s StatusSnapshot) bool { return s.ServeState == serveStateWaitingLogin })

	evCancel()
	resp = postJSON("/shutdown", `{}`)
	_ = resp.Body.Close()
	select {
	case err := <-runDone:
		if err != nil {
			t.Fatalf("run error: %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for shutdown")
	}
}

func TestNoSocksAndServeUpstreamStartup(t *testing.T) {
	// Invalid --serve-upstream must fail fast before emitting startup JSON.
	err := runWithOptions(context.Background(), newFakeBackend(StatusSnapshot{}), io.Discard, nil, runOptions{
		NoSocks:       true,
		ServeUpstream: "http://example.com:80",
	})
	if err == nil {
		t.Fatal("expected error for non-loopback --serve-upstream")
	}

	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	defer upstream.Close()

	backend := newFakeBackend(StatusSnapshot{
		BackendState: "NeedsLogin",
		DNSName:      "host-only.example.ts.net",
		Peers:        []PeerInfo{},
	})

	stdoutR, stdoutW := io.Pipe()
	stdinR, stdinW := io.Pipe()
	defer stdinW.Close()

	runDone := make(chan error, 1)
	go func() {
		runDone <- runWithOptions(context.Background(), backend, stdoutW, stdinR, runOptions{
			NoSocks:       true,
			ServeUpstream: upstream.URL,
		})
		_ = stdoutW.Close()
	}()

	// Startup JSON must arrive immediately even though BackendState is NeedsLogin (non-blocking!).
	lineCh := make(chan startupInfo, 1)
	go func() {
		sc := bufio.NewScanner(stdoutR)
		if sc.Scan() {
			var info startupInfo
			if json.Unmarshal(sc.Bytes(), &info) == nil {
				lineCh <- info
			}
		}
	}()

	var info startupInfo
	select {
	case info = <-lineCh:
	case <-time.After(2 * time.Second):
		t.Fatal("startup JSON blocked while NeedsLogin with --serve-upstream")
	}
	if info.Socks != "" || info.User != "" || info.Pass != "" {
		t.Fatalf("--no-socks must emit empty socks/user/pass, got %+v", info)
	}
	if info.Ctl == "" || info.Token == "" {
		t.Fatalf("missing ctl/token: %+v", info)
	}
	if backend.ListenCalls() != 0 {
		t.Fatalf("ListenTLS called while NeedsLogin: %d", backend.ListenCalls())
	}

	client := &http.Client{Timeout: 5 * time.Second}
	getStatus := func() StatusSnapshot {
		req, _ := http.NewRequest("GET", info.Ctl+"/status", nil)
		req.Header.Set("Authorization", "Bearer "+info.Token)
		resp, err := client.Do(req)
		if err != nil {
			t.Fatal(err)
		}
		defer resp.Body.Close()
		var st StatusSnapshot
		if err := json.NewDecoder(resp.Body).Decode(&st); err != nil {
			t.Fatal(err)
		}
		return st
	}

	st := getStatus()
	if st.ServeState != serveStateWaitingLogin || st.ServeUpstream != upstream.URL {
		t.Fatalf("unexpected initial status: %+v", st)
	}

	// Push Running + CertDomains -> auto-serves without needing an HTTP call.
	backend.Push(StatusSnapshot{
		BackendState:    "Running",
		DNSName:         "host-only.example.ts.net",
		magicDNSEnabled: true,
		certDomains:     []string{"host-only.example.ts.net"},
		Peers:           []PeerInfo{},
	})

	deadline := time.Now().Add(3 * time.Second)
	for time.Now().Before(deadline) {
		st = getStatus()
		if st.ServeState == serveStateRunning {
			break
		}
		time.Sleep(25 * time.Millisecond)
	}
	if st.ServeState != serveStateRunning || st.ServeURL != "https://host-only.example.ts.net" {
		t.Fatalf("expected auto-armed serve to reach running, got %+v", st)
	}

	_ = stdinW.Close()
	select {
	case err := <-runDone:
		if err != nil {
			t.Fatalf("run error: %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for clean exit")
	}
}

func TestSharedModeRuntimeFileAndIdleExit(t *testing.T) {
	upstream := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		w.WriteHeader(http.StatusOK)
	}))
	defer upstream.Close()

	rtPath := filepath.Join(t.TempDir(), "runtime.json")
	backend := newFakeBackend(StatusSnapshot{
		BackendState:    "Running",
		DNSName:         "shared.example.ts.net",
		magicDNSEnabled: true,
		certDomains:     []string{"shared.example.ts.net"},
		Peers:           []PeerInfo{},
	})

	stdoutR, stdoutW := io.Pipe()
	// Already-at-EOF stdin proves --shared ignores stdin EOF.
	closedStdin := bytes.NewReader(nil)

	runDone := make(chan error, 1)
	go func() {
		runDone <- runWithOptions(context.Background(), backend, stdoutW, closedStdin, runOptions{
			Shared:            true,
			RuntimePath:       rtPath,
			SharedIdleTimeout: 180 * time.Millisecond,
		})
		_ = stdoutW.Close()
	}()

	sc := bufio.NewScanner(stdoutR)
	if !sc.Scan() {
		t.Fatalf("failed to read startup JSON: %v", sc.Err())
	}
	var info startupInfo
	if err := json.Unmarshal(sc.Bytes(), &info); err != nil {
		t.Fatal(err)
	}

	// Verify runtime.json exists with exact fields and 0600 permissions on Unix.
	fi, err := os.Stat(rtPath)
	if err != nil {
		t.Fatalf("stat runtime.json: %v", err)
	}
	if runtime.GOOS != "windows" && fi.Mode().Perm() != 0o600 {
		t.Fatalf("runtime.json permissions = %#o, want 0600", fi.Mode().Perm())
	}
	rtRaw, err := os.ReadFile(rtPath)
	if err != nil {
		t.Fatalf("read runtime.json: %v", err)
	}
	var rt runtimeInfo
	if err := json.Unmarshal(rtRaw, &rt); err != nil {
		t.Fatalf("unmarshal runtime.json: %v", err)
	}
	if rt.PID != os.Getpid() || rt.Socks != info.Socks || rt.User != info.User ||
		rt.Pass != info.Pass || rt.Ctl != info.Ctl || rt.Token != info.Token {
		t.Fatalf("runtime.json mismatch: got %+v want startup=%+v pid=%d", rt, info, os.Getpid())
	}

	// 1. Connect SSE immediately; process MUST stay alive well past idle timeout despite stdin EOF.
	evCtx, evCancel := context.WithCancel(context.Background())
	evReq, _ := http.NewRequestWithContext(evCtx, "GET", rt.Ctl+"/events", nil)
	evReq.Header.Set("Authorization", "Bearer "+rt.Token)
	evResp, err := http.DefaultClient.Do(evReq)
	if err != nil {
		t.Fatalf("connect /events: %v", err)
	}
	// Read initial SSE frame to ensure Subscribe() has registered.
	evSc := bufio.NewScanner(evResp.Body)
	if !evSc.Scan() {
		t.Fatalf("failed reading initial SSE frame: %v", evSc.Err())
	}

	select {
	case err := <-runDone:
		t.Fatalf("--shared exited prematurely while SSE subscriber active: %v", err)
	case <-time.After(320 * time.Millisecond):
	}

	// 2. Arm serving, then disconnect SSE; process MUST stay alive while serving.
	client := &http.Client{Timeout: 5 * time.Second}
	post := func(path, body string) {
		t.Helper()
		req, _ := http.NewRequest("POST", rt.Ctl+path, strings.NewReader(body))
		req.Header.Set("Authorization", "Bearer "+rt.Token)
		resp, err := client.Do(req)
		if err != nil {
			t.Fatalf("POST %s: %v", path, err)
		}
		_ = resp.Body.Close()
		if resp.StatusCode != http.StatusOK {
			t.Fatalf("POST %s status=%d", path, resp.StatusCode)
		}
	}
	post("/serve/start", fmt.Sprintf(`{"upstream":%q}`, upstream.URL))
	evCancel()
	_ = evResp.Body.Close()

	select {
	case err := <-runDone:
		t.Fatalf("--shared exited prematurely while serving: %v", err)
	case <-time.After(320 * time.Millisecond):
	}

	// 3. Stop serving (now sse_subscribers == 0 && !serving) -> must exit cleanly after idle timeout
	//    and remove runtime.json on exit.
	post("/serve/stop", `{}`)
	select {
	case err := <-runDone:
		if err != nil {
			t.Fatalf("--shared returned error on idle exit: %v", err)
		}
	case <-time.After(2 * time.Second):
		t.Fatal("--shared did not auto-exit after sse_subscribers == 0 && !serving")
	}

	if _, err := os.Stat(rtPath); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("expected runtime.json to be removed on clean exit, stat err=%v", err)
	}
}

func TestControlLoginInteractiveEndpoint(t *testing.T) {
	backend := newFakeBackend(StatusSnapshot{
		BackendState: "NeedsLogin",
		Peers:        []PeerInfo{},
	})
	backend.loginAuthURL = "https://login.tailscale.com/a/test1234"

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	pr, pw := io.Pipe()
	runDone := make(chan error, 1)
	go func() {
		runDone <- runWithOptions(ctx, backend, pw, nil, runOptions{NoSocks: true})
	}()

	var info startupInfo
	line, err := bufio.NewReader(pr).ReadString('\n')
	if err != nil {
		t.Fatalf("read startup info: %v", err)
	}
	if err := json.Unmarshal([]byte(strings.TrimSpace(line)), &info); err != nil {
		t.Fatalf("parse startup info: %v", err)
	}

	client := &http.Client{Timeout: 5 * time.Second}
	// GET /login must fail with 405
	reqGet, _ := http.NewRequest("GET", info.Ctl+"/login", nil)
	reqGet.Header.Set("Authorization", "Bearer "+info.Token)
	respGet, err := client.Do(reqGet)
	if err != nil {
		t.Fatalf("GET /login: %v", err)
	}
	_ = respGet.Body.Close()
	if respGet.StatusCode != http.StatusMethodNotAllowed {
		t.Fatalf("expected 405 for GET /login, got %d", respGet.StatusCode)
	}

	// POST /login triggers StartLoginInteractive and updates status auth_url
	reqPost, _ := http.NewRequest("POST", info.Ctl+"/login", strings.NewReader("{}"))
	reqPost.Header.Set("Authorization", "Bearer "+info.Token)
	respPost, err := client.Do(reqPost)
	if err != nil {
		t.Fatalf("POST /login: %v", err)
	}
	_ = respPost.Body.Close()
	if respPost.StatusCode != http.StatusOK {
		t.Fatalf("expected 200 for POST /login, got %d", respPost.StatusCode)
	}
	if backend.loginCalls.Load() != 1 {
		t.Fatalf("expected 1 StartLoginInteractive call, got %d", backend.loginCalls.Load())
	}

	reqSt, _ := http.NewRequest("GET", info.Ctl+"/status", nil)
	reqSt.Header.Set("Authorization", "Bearer "+info.Token)
	respSt, err := client.Do(reqSt)
	if err != nil {
		t.Fatalf("GET /status: %v", err)
	}
	var st StatusSnapshot
	_ = json.NewDecoder(respSt.Body).Decode(&st)
	_ = respSt.Body.Close()
	if st.AuthURL != "https://login.tailscale.com/a/test1234" {
		t.Fatalf("expected auth_url after POST /login, got %+v", st)
	}

	cancel()
	select {
	case err := <-runDone:
		if err != nil {
			t.Fatalf("runWithOptions exit: %v", err)
		}
	case <-time.After(3 * time.Second):
		t.Fatal("timed out waiting for shutdown")
	}
}
