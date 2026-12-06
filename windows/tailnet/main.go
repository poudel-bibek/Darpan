// darpan-net: pure-Go Tailscale (tsnet) sidecar for Darpan on Windows.
//
// Exposes an optional authenticated loopback SOCKS5 proxy, an authenticated loopback HTTP
// control/SSE API, and optional tsnet :443 HTTPS reverse-proxying for darpan-host.
// Emits a single startup JSON line on stdout and exits cleanly on POST /shutdown, OS signal,
// stdin EOF (non-shared mode), or after 3 s idle with no SSE subscribers and no active serve
// (--shared mode).
package main

import (
	"context"
	"crypto/rand"
	"encoding/hex"
	"encoding/json"
	"flag"
	"fmt"
	"io"
	"net"
	"net/url"
	"os"
	"os/signal"
	"path/filepath"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
	"unicode"

	"tailscale.com/client/local"
	"tailscale.com/ipn"
	"tailscale.com/ipn/ipnstate"
	"tailscale.com/tsnet"
	"tailscale.com/types/logger"
)

const defaultSharedIdleTimeout = 3 * time.Second

type startupInfo struct {
	Socks string `json:"socks"`
	User  string `json:"user"`
	Pass  string `json:"pass"`
	Ctl   string `json:"ctl"`
	Token string `json:"token"`
}

type runtimeInfo struct {
	PID   int    `json:"pid"`
	Socks string `json:"socks"`
	User  string `json:"user"`
	Pass  string `json:"pass"`
	Ctl   string `json:"ctl"`
	Token string `json:"token"`
}

type runOptions struct {
	NoSocks           bool
	ServeUpstream     string
	Shared            bool
	RuntimePath       string
	SharedIdleTimeout time.Duration
}

// tsnetBackend wraps an embedded tsnet.Server and its LocalClient.
type tsnetBackend struct {
	srv *tsnet.Server
	lc  *local.Client
}

func newTSNetBackend(stateDir, hostname string) (*tsnetBackend, error) {
	s := &tsnet.Server{
		Dir:      stateDir,
		Hostname: hostname,
		Logf:     logger.Discard,
		UserLogf: logger.Discard,
	}
	lc, err := s.LocalClient()
	if err != nil {
		_ = s.Close()
		return nil, fmt.Errorf("start tsnet: %w", err)
	}
	return &tsnetBackend{srv: s, lc: lc}, nil
}

func (b *tsnetBackend) Dial(ctx context.Context, network, addr string) (net.Conn, error) {
	return b.srv.Dial(ctx, network, addr)
}

func (b *tsnetBackend) Status(ctx context.Context) (StatusSnapshot, error) {
	st, err := b.lc.Status(ctx)
	if err != nil {
		return StatusSnapshot{}, err
	}
	return snapshotFromIPN(st, ""), nil
}

func (b *tsnetBackend) Logout(ctx context.Context) error {
	return b.lc.Logout(ctx)
}

func (b *tsnetBackend) StartLoginInteractive(ctx context.Context) error {
	return b.lc.StartLoginInteractive(ctx)
}

func (b *tsnetBackend) ListenTLS(network, addr string) (net.Listener, error) {
	return b.srv.ListenTLS(network, addr)
}

func (b *tsnetBackend) WarmCert(ctx context.Context, domain string) error {
	_, _, err := b.lc.CertPair(ctx, domain)
	return err
}

func (b *tsnetBackend) WhoIs(ctx context.Context, remoteAddr string) (whoIsUser, error) {
	resp, err := b.lc.WhoIs(ctx, remoteAddr)
	if err != nil {
		return whoIsUser{}, err
	}
	if resp == nil || resp.UserProfile == nil {
		return whoIsUser{}, nil
	}
	return whoIsUser{
		Login: resp.UserProfile.LoginName,
		Name:  resp.UserProfile.DisplayName,
	}, nil
}

func (b *tsnetBackend) QueryServeHelpURL(ctx context.Context) (string, error) {
	resp, err := b.lc.QueryFeature(ctx, "serve")
	if err != nil || resp == nil {
		return "", err
	}
	return resp.URL, nil
}

// Watch subscribes to WatchIPNBus so state/authURL/peer/capability changes stream immediately
// with zero steady-state polling. When the backend settles in NeedsLogin without an AuthURL
// (e.g. tsnet.Start raced with initial startup, or after Logout), it triggers StartLoginInteractive
// so a fresh BrowseToURL notification is guaranteed to arrive.
func (b *tsnetBackend) Watch(ctx context.Context, onChange func(StatusSnapshot)) {
	mask := ipn.NotifyInitialState | ipn.NotifyInitialStatus | ipn.NotifyPeerChanges
	var lastLoginKick time.Time
	maybeKickLogin := func(snap StatusSnapshot) {
		if snap.BackendState == "NeedsLogin" && snap.AuthURL == "" {
			if time.Since(lastLoginKick) >= 15*time.Second {
				lastLoginKick = time.Now()
				go func() {
					lctx, cancel := context.WithTimeout(ctx, 10*time.Second)
					defer cancel()
					_ = b.lc.StartLoginInteractive(lctx)
				}()
			}
		} else if snap.BackendState == "Running" || snap.AuthURL != "" {
			lastLoginKick = time.Time{}
		}
	}
	for ctx.Err() == nil {
		watcher, err := b.lc.WatchIPNBus(ctx, mask)
		if err != nil {
			select {
			case <-ctx.Done():
				return
			case <-time.After(500 * time.Millisecond):
				continue
			}
		}
		var lastBrowseURL string
		for {
			n, err := watcher.Next()
			if err != nil {
				_ = watcher.Close()
				break
			}
			if n.BrowseToURL != nil {
				lastBrowseURL = *n.BrowseToURL
			}
			if n.InitialStatus != nil {
				snap := snapshotFromIPN(n.InitialStatus, lastBrowseURL)
				if snap.BackendState == "Running" {
					lastBrowseURL = ""
					snap.AuthURL = ""
				}
				maybeKickLogin(snap)
				onChange(snap)
				continue
			}
			changed := n.State != nil ||
				n.BrowseToURL != nil ||
				n.LoginFinished != nil ||
				n.SelfChange != nil ||
				(n.Prefs != nil && n.Prefs.Valid()) ||
				len(n.PeersChanged) > 0 ||
				len(n.PeersRemoved) > 0 ||
				n.ErrMessage != nil
			if !changed {
				continue
			}
			stCtx, cancel := context.WithTimeout(ctx, 5*time.Second)
			st, stErr := b.lc.Status(stCtx)
			cancel()
			if stErr != nil {
				if n.ErrMessage != nil && *n.ErrMessage != "" {
					onChange(StatusSnapshot{
						BackendState: "Error",
						Error:        *n.ErrMessage,
						Peers:        []PeerInfo{},
					})
				}
				continue
			}
			snap := snapshotFromIPN(st, lastBrowseURL)
			if n.ErrMessage != nil && *n.ErrMessage != "" {
				snap.Error = *n.ErrMessage
			}
			if snap.BackendState == "Running" {
				lastBrowseURL = ""
				snap.AuthURL = ""
			}
			maybeKickLogin(snap)
			onChange(snap)
		}
	}
}

func (b *tsnetBackend) Close() error {
	return b.srv.Close()
}

func snapshotFromIPN(st *ipnstate.Status, fallbackAuthURL string) StatusSnapshot {
	snap := StatusSnapshot{
		BackendState: st.BackendState,
		AuthURL:      st.AuthURL,
		Peers:        make([]PeerInfo, 0, len(st.Peer)),
	}
	if snap.AuthURL == "" {
		snap.AuthURL = fallbackAuthURL
	}
	if st.CurrentTailnet != nil {
		snap.Tailnet = st.CurrentTailnet.Name
		snap.magicDNSEnabled = st.CurrentTailnet.MagicDNSEnabled
	}
	if len(st.CertDomains) > 0 {
		snap.certDomains = append([]string(nil), st.CertDomains...)
	}
	for _, ip := range st.TailscaleIPs {
		snap.SelfIPs = append(snap.SelfIPs, ip.String())
	}
	if st.Self != nil {
		snap.DNSName = strings.TrimSuffix(st.Self.DNSName, ".")
		if u, ok := st.User[st.Self.UserID]; ok {
			snap.Account = u.LoginName
		}
	}
	for _, p := range st.Peer {
		if p == nil {
			continue
		}
		ips := make([]string, 0, len(p.TailscaleIPs))
		for _, ip := range p.TailscaleIPs {
			ips = append(ips, ip.String())
		}
		snap.Peers = append(snap.Peers, PeerInfo{
			DNSName:  strings.TrimSuffix(p.DNSName, "."),
			HostName: p.HostName,
			OS:       p.OS,
			Online:   p.Online,
			CurAddr:  p.CurAddr,
			Relay:    p.Relay,
			IPs:      ips,
		})
	}
	sort.Slice(snap.Peers, func(i, j int) bool {
		return snap.Peers[i].DNSName < snap.Peers[j].DNSName
	})
	return snap
}

func randomHex(nBytes int) (string, error) {
	b := make([]byte, nBytes)
	if _, err := rand.Read(b); err != nil {
		return "", err
	}
	return hex.EncodeToString(b), nil
}

// sanitizeHostname derives a DNS-safe `darpan-<slug>` hostname (max 50-char slug), matching
// `mac/Sources/Darpan/Tailnet.swift` so Darpan never clashes with official Tailscale Desktop.
func sanitizeHostname(raw string) string {
	cleaned := strings.ToLower(raw)
	cleaned = strings.ReplaceAll(cleaned, "\u2019", "")
	cleaned = strings.ReplaceAll(cleaned, "'", "")

	var b strings.Builder
	prevDash := true
	for _, r := range cleaned {
		if (r >= 'a' && r <= 'z') || (r >= '0' && r <= '9') {
			b.WriteRune(r)
			prevDash = false
		} else if unicode.IsLetter(r) || unicode.IsDigit(r) {
			// Skip non-ASCII letters/digits by separating with '-' for RFC 1123 hostname safety.
			if !prevDash {
				b.WriteByte('-')
				prevDash = true
			}
		} else if !prevDash {
			b.WriteByte('-')
			prevDash = true
		}
	}
	slug := strings.Trim(b.String(), "-")
	if slug == "" {
		slug = "windows"
	}
	if len(slug) > 50 {
		slug = strings.TrimRight(slug[:50], "-")
		if slug == "" {
			slug = "windows"
		}
	}
	return "darpan-" + slug
}

func defaultHostname() string {
	host, err := os.Hostname()
	if err != nil {
		return "darpan-windows"
	}
	return sanitizeHostname(host)
}

func watchSharedIdle(
	ctx context.Context,
	idleTimeout time.Duration,
	isBusy func() bool,
	busyEpoch *atomic.Uint64,
	notifyCh <-chan struct{},
	cancel func(),
) {
	if idleTimeout <= 0 {
		idleTimeout = defaultSharedIdleTimeout
	}
	var (
		timer      *time.Timer
		timerC     <-chan time.Time
		armedEpoch uint64
	)
	stopTimer := func() {
		if timer != nil {
			if !timer.Stop() {
				select {
				case <-timer.C:
				default:
				}
			}
			timer = nil
			timerC = nil
		}
	}
	check := func() {
		if isBusy() {
			stopTimer()
			return
		}
		curEpoch := busyEpoch.Load()
		if timer == nil || armedEpoch != curEpoch {
			stopTimer()
			armedEpoch = curEpoch
			timer = time.NewTimer(idleTimeout)
			timerC = timer.C
		}
	}
	defer stopTimer()
	check()
	for {
		select {
		case <-ctx.Done():
			return
		case <-notifyCh:
			check()
		case <-timerC:
			timer = nil
			timerC = nil
			if !isBusy() && busyEpoch.Load() == armedEpoch {
				cancel()
				return
			}
			check()
		}
	}
}

func run(ctx context.Context, backend tailnetBackend, stdout io.Writer, stdin io.Reader) error {
	return runWithOptions(ctx, backend, stdout, stdin, runOptions{})
}

// runWithOptions orchestrates the sidecar lifecycle: credentials, optional SOCKS5, HTTP control
// API, tsnet :443 serveManager, WatchIPNBus, optional --shared runtime.json + idle auto-exit,
// single-line JSON announcement on stdout, and clean teardown.
func runWithOptions(ctx context.Context, backend tailnetBackend, stdout io.Writer, stdin io.Reader, opts runOptions) error {
	var initialUpstream *url.URL
	if opts.ServeUpstream != "" {
		parsed, err := validateServeUpstream(opts.ServeUpstream)
		if err != nil {
			return fmt.Errorf("invalid --serve-upstream: %w", err)
		}
		initialUpstream = parsed
	}

	ctx, cancel := context.WithCancel(ctx)
	defer cancel()

	var user, pass string
	if !opts.NoSocks {
		var err error
		user, err = randomHex(12)
		if err != nil {
			return err
		}
		pass, err = randomHex(24)
		if err != nil {
			return err
		}
	}
	token, err := randomHex(24)
	if err != nil {
		return err
	}

	initialSnap, err := backend.Status(ctx)
	if err != nil {
		initialSnap = StatusSnapshot{BackendState: "Starting", Peers: []PeerInfo{}}
	}
	if initialSnap.Peers == nil {
		initialSnap.Peers = []PeerInfo{}
	}

	idleNotify := make(chan struct{}, 1)
	var busyEpoch atomic.Uint64
	notifyIdle := func(becameBusy bool) {
		if becameBusy {
			busyEpoch.Add(1)
		}
		select {
		case idleNotify <- struct{}{}:
		default:
		}
	}

	hub := newEventHub(initialSnap, func(added bool) {
		notifyIdle(added)
	})
	coord := newStatusCoordinator(initialSnap, hub)
	serveMgr := newServeManager(ctx, backend, initialSnap, coord.PublishServe, func() {
		notifyIdle(true)
	})
	coord.SetServe(serveMgr)
	if initialUpstream != nil {
		serveMgr.Arm(initialUpstream)
	}
	// Seed hub with initial serve_* fields without blocking on ListenTLS.
	coord.PublishServe()

	var socks *socksServer
	var socksAddr string
	if !opts.NoSocks {
		socks, err = newSocksServer(user, pass, backend.Dial)
		if err != nil {
			return fmt.Errorf("listen socks5: %w", err)
		}
		socksAddr = socks.Addr()
	}

	ctl, err := newControlServer(token, backend, coord, serveMgr, hub, cancel)
	if err != nil {
		if socks != nil {
			_ = socks.Close()
		}
		return fmt.Errorf("listen control: %w", err)
	}

	var wg sync.WaitGroup
	wg.Add(3)
	go func() {
		defer wg.Done()
		backend.Watch(ctx, func(snap StatusSnapshot) {
			coord.UpdateBackend(snap)
		})
	}()
	go func() {
		defer wg.Done()
		serveMgr.Run()
	}()
	go func() {
		defer wg.Done()
		_ = ctl.Serve()
	}()
	if socks != nil {
		wg.Add(1)
		go func() {
			defer wg.Done()
			_ = socks.Serve(ctx)
		}()
	}

	wroteRuntime := false
	cleanupAll := func() {
		cancel()
		if wroteRuntime && opts.RuntimePath != "" {
			_ = os.Remove(opts.RuntimePath)
			wroteRuntime = false
		}
		serveMgr.Close()
		hub.Close()
		_ = ctl.Close()
		if socks != nil {
			_ = socks.Close()
		}
		_ = backend.Close()
		wg.Wait()
	}

	if opts.Shared && opts.RuntimePath != "" {
		rt := runtimeInfo{
			PID:   os.Getpid(),
			Socks: socksAddr,
			User:  user,
			Pass:  pass,
			Ctl:   ctl.URL(),
			Token: token,
		}
		rtBytes, err := json.Marshal(rt)
		if err != nil {
			cleanupAll()
			return err
		}
		if err := writePrivateFile(opts.RuntimePath, rtBytes); err != nil {
			cleanupAll()
			return fmt.Errorf("write runtime.json: %w", err)
		}
		wroteRuntime = true
	}

	// Emit the single startup JSON line on stdout before starting idle auto-exit timer.
	info := startupInfo{
		Socks: socksAddr,
		User:  user,
		Pass:  pass,
		Ctl:   ctl.URL(),
		Token: token,
	}
	line, err := json.Marshal(info)
	if err != nil {
		cleanupAll()
		return err
	}
	if _, err := fmt.Fprintf(stdout, "%s\n", line); err != nil {
		cleanupAll()
		return err
	}

	if opts.Shared {
		// In --shared mode, ignore stdin EOF and auto-exit after idleTimeout with no SSE
		// subscribers and no active serve.
		wg.Add(1)
		go func() {
			defer wg.Done()
			watchSharedIdle(
				ctx,
				opts.SharedIdleTimeout,
				func() bool { return hub.SubscriberCount() > 0 || serveMgr.IsServing() },
				&busyEpoch,
				idleNotify,
				cancel,
			)
		}()
	} else if stdin != nil {
		// Non-shared mode: exit cleanly when parent closes stdin (or crashes). Guard against
		// invalid stdin handles when a -H=windowsgui binary is launched standalone.
		watchStdin := true
		if f, ok := stdin.(*os.File); ok {
			if _, statErr := f.Stat(); statErr != nil {
				watchStdin = false
			}
		}
		if watchStdin {
			go func() {
				_, _ = io.Copy(io.Discard, stdin)
				cancel()
			}()
		}
	}

	<-ctx.Done()
	cleanupAll()
	return nil
}

func main() {
	stateDir := flag.String("state-dir", "", "directory for Tailscale node state and lockfile")
	hostname := flag.String("hostname", defaultHostname(), "Tailscale machine hostname")
	noSocks := flag.Bool("no-socks", false, "skip starting the local SOCKS5 proxy listener")
	serveUpstream := flag.String("serve-upstream", "", "loopback HTTP upstream to serve on tailnet :443 (e.g. http://127.0.0.1:47471)")
	shared := flag.Bool("shared", false, "shared node mode: write runtime.json, ignore stdin EOF, exit after 3s idle")
	flag.Parse()

	if *stateDir == "" {
		fmt.Fprintln(os.Stderr, "darpan-net: --state-dir is required")
		os.Exit(2)
	}
	if *serveUpstream != "" {
		if _, err := validateServeUpstream(*serveUpstream); err != nil {
			fmt.Fprintf(os.Stderr, "darpan-net: invalid --serve-upstream: %v\n", err)
			os.Exit(2)
		}
	}

	lockFile, err := acquireLock(*stateDir)
	if err != nil {
		fmt.Fprintf(os.Stderr, "darpan-net: %v\n", err)
		os.Exit(1)
	}
	defer lockFile.Close()

	backend, err := newTSNetBackend(*stateDir, *hostname)
	if err != nil {
		fmt.Fprintf(os.Stderr, "darpan-net: %v\n", err)
		os.Exit(1)
	}

	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()

	opts := runOptions{
		NoSocks:           *noSocks,
		ServeUpstream:     *serveUpstream,
		Shared:            *shared,
		SharedIdleTimeout: defaultSharedIdleTimeout,
	}
	if *shared {
		opts.RuntimePath = filepath.Join(*stateDir, "runtime.json")
	}

	if err := runWithOptions(ctx, backend, os.Stdout, os.Stdin, opts); err != nil {
		fmt.Fprintf(os.Stderr, "darpan-net: %v\n", err)
		os.Exit(1)
	}
}
