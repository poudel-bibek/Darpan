package main

import (
	"bufio"
	"context"
	"encoding/binary"
	"encoding/json"
	"errors"
	"io"
	"net"
	"net/http"
	"os"
	"os/exec"
	"strings"
	"sync"
	"testing"
	"time"
)

type fakeBackend struct {
	mu       sync.Mutex
	status   StatusSnapshot
	loggedOut bool
	closed   bool
	updates  chan StatusSnapshot
}

func newFakeBackend(initial StatusSnapshot) *fakeBackend {
	return &fakeBackend{
		status:  initial,
		updates: make(chan StatusSnapshot, 8),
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
	snap := f.status
	f.mu.Unlock()
	select {
	case f.updates <- snap:
	default:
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
		name      string
		withCW    bool
	}{
		{"custom_closewriter_quiet_peer", true},
		{"no_closewriter_quiet_peer", false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			// Peer accepts connection, reads until EOF, then deliberately stays open & silent.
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

			// Client closes while peer stays open/quiet; handleConn MUST exit without waiting on ctx.
			_, _ = c.Write([]byte("bye"))
			_ = c.Close()

			if tc.withCW {
				select {
				case <-cwCalled:
				case <-time.After(2 * time.Second):
					t.Fatal("expected CloseWrite() on non-*net.TCPConn remote")
				}
			}

			// Verify handleConn finishes promptly while srv is still running (before cancel()).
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

	// Read single startup JSON line.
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

	// Missing / wrong token must return 401.
	for _, ep := range []struct{ method, path string }{
		{"GET", "/status"},
		{"GET", "/peers"},
		{"GET", "/events"},
		{"POST", "/logout"},
		{"POST", "/shutdown"},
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
	if st.BackendState != "NeedsLogin" || st.DNSName != "laptop.example.ts.net" {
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

	evCh := make(chan StatusSnapshot, 4)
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
		if first.BackendState != "NeedsLogin" {
			t.Fatalf("expected initial NeedsLogin, got %+v", first)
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

	// Closing stdin simulates parent Darpan.exe exit/crash -> sidecar must exit 0 promptly.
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
