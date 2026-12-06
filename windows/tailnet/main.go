// darpan-net: pure-Go Tailscale (tsnet) sidecar for Darpan on Windows.
//
// Exposes an ephemeral authenticated loopback SOCKS5 proxy and authenticated loopback HTTP
// control/SSE API, emits a single startup JSON line on stdout, and exits cleanly on
// POST /shutdown, OS signal, or stdin EOF (parent process exit).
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
	"os"
	"os/signal"
	"sort"
	"strings"
	"sync"
	"syscall"
	"time"

	"tailscale.com/client/local"
	"tailscale.com/ipn"
	"tailscale.com/ipn/ipnstate"
	"tailscale.com/tsnet"
	"tailscale.com/types/logger"
)

type startupInfo struct {
	Socks string `json:"socks"`
	User  string `json:"user"`
	Pass  string `json:"pass"`
	Ctl   string `json:"ctl"`
	Token string `json:"token"`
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

// Watch subscribes to WatchIPNBus so state/authURL/peer changes stream immediately with
// zero steady-state polling.
func (b *tsnetBackend) Watch(ctx context.Context, onChange func(StatusSnapshot)) {
	mask := ipn.NotifyInitialState | ipn.NotifyInitialStatus | ipn.NotifyPeerChanges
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
				onChange(snap)
				continue
			}
			changed := n.State != nil ||
				n.BrowseToURL != nil ||
				n.LoginFinished != nil ||
				n.SelfChange != nil ||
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

// run orchestrates the sidecar lifecycle: credentials, SOCKS5, HTTP control API, WatchIPNBus,
// single-line JSON announcement on stdout, and clean exit on context cancel, /shutdown, or stdin EOF.
func run(ctx context.Context, backend tailnetBackend, stdout io.Writer, stdin io.Reader) error {
	ctx, cancel := context.WithCancel(ctx)
	defer cancel()

	user, err := randomHex(12)
	if err != nil {
		return err
	}
	pass, err := randomHex(24)
	if err != nil {
		return err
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
	hub := newEventHub(initialSnap)

	socks, err := newSocksServer(user, pass, backend.Dial)
	if err != nil {
		return fmt.Errorf("listen socks5: %w", err)
	}
	ctl, err := newControlServer(token, backend, hub, cancel)
	if err != nil {
		_ = socks.Close()
		return fmt.Errorf("listen control: %w", err)
	}

	var wg sync.WaitGroup
	wg.Add(3)
	go func() {
		defer wg.Done()
		backend.Watch(ctx, func(snap StatusSnapshot) {
			hub.Publish(snap)
		})
	}()
	go func() {
		defer wg.Done()
		_ = socks.Serve(ctx)
	}()
	go func() {
		defer wg.Done()
		_ = ctl.Serve()
	}()

	// Exit cleanly when parent closes stdin (or crashes). Guard against invalid stdin
	// handles when a -H=windowsgui binary is launched standalone without a redirected pipe.
	if stdin != nil {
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

	// Emit the single startup JSON line on stdout.
	info := startupInfo{
		Socks: socks.Addr(),
		User:  user,
		Pass:  pass,
		Ctl:   ctl.URL(),
		Token: token,
	}
	line, err := json.Marshal(info)
	if err != nil {
		cancel()
		return err
	}
	if _, err := fmt.Fprintf(stdout, "%s\n", line); err != nil {
		cancel()
		return err
	}

	<-ctx.Done()
	hub.Close()
	_ = ctl.Close()
	_ = socks.Close()
	_ = backend.Close()
	wg.Wait()
	return nil
}

func main() {
	stateDir := flag.String("state-dir", "", "directory for Tailscale node state and lockfile")
	hostname := flag.String("hostname", "darpan-windows", "Tailscale machine hostname")
	flag.Parse()

	if *stateDir == "" {
		fmt.Fprintln(os.Stderr, "darpan-net: --state-dir is required")
		os.Exit(2)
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

	if err := run(ctx, backend, os.Stdout, os.Stdin); err != nil {
		fmt.Fprintf(os.Stderr, "darpan-net: %v\n", err)
		os.Exit(1)
	}
}
