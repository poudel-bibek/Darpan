package main

import (
	"context"
	"crypto/subtle"
	"encoding/binary"
	"errors"
	"io"
	"net"
	"strconv"
	"sync"
	"time"
)

const (
	socksVersion5       = 0x05
	socksAuthUserPass   = 0x02
	socksAuthNoAccepted = 0xFF
	socksUserPassVer    = 0x01
	socksCmdConnect     = 0x01
	socksAtypIPv4       = 0x01
	socksAtypDomain     = 0x03
	socksAtypIPv6       = 0x04

	socksSocketBufBytes = 256 << 10 // 256 KiB socket buffers on loopback
	socksCopyBufBytes   = 64 << 10  // 64 KiB pooled relay buffers
)

var copyBufPool = sync.Pool{
	New: func() any {
		b := make([]byte, socksCopyBufBytes)
		return &b
	},
}

type dialContextFunc func(ctx context.Context, network, addr string) (net.Conn, error)

type closeWriter interface {
	CloseWrite() error
}

// socksServer is a minimal authenticated loopback SOCKS5 CONNECT proxy tuned for low-latency
// streaming (TCP_NODELAY, 256 KiB buffers, pooled 64 KiB io.CopyBuffer).
type socksServer struct {
	ln               net.Listener
	user             []byte
	pass             []byte
	dial             dialContextFunc
	halfCloseTimeout time.Duration

	wg sync.WaitGroup
}

func newSocksServer(user, pass string, dial dialContextFunc) (*socksServer, error) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		return nil, err
	}
	return &socksServer{
		ln:               ln,
		user:             []byte(user),
		pass:             []byte(pass),
		dial:             dial,
		halfCloseTimeout: 2 * time.Second,
	}, nil
}

func (s *socksServer) Addr() string {
	return s.ln.Addr().String()
}

func (s *socksServer) Serve(ctx context.Context) error {
	go func() {
		<-ctx.Done()
		_ = s.ln.Close()
	}()
	for {
		c, err := s.ln.Accept()
		if err != nil {
			if ctx.Err() != nil || errors.Is(err, net.ErrClosed) {
				s.wg.Wait()
				return nil
			}
			continue
		}
		tuneTCP(c)
		s.wg.Add(1)
		go func(conn net.Conn) {
			defer s.wg.Done()
			s.handleConn(ctx, conn)
		}(c)
	}
}

func (s *socksServer) Close() error {
	return s.ln.Close()
}

func tuneTCP(c net.Conn) {
	tc, ok := c.(*net.TCPConn)
	if !ok {
		return
	}
	_ = tc.SetNoDelay(true)
	_ = tc.SetReadBuffer(socksSocketBufBytes)
	_ = tc.SetWriteBuffer(socksSocketBufBytes)
}

func (s *socksServer) handleConn(ctx context.Context, client net.Conn) {
	defer client.Close()

	// Bound handshake duration so stalled clients never leak goroutines.
	_ = client.SetDeadline(time.Now().Add(15 * time.Second))

	// 1. Method negotiation (RFC 1928 §3): require username/password (0x02).
	var hdr [2]byte
	if _, err := io.ReadFull(client, hdr[:]); err != nil || hdr[0] != socksVersion5 {
		return
	}
	nMethods := int(hdr[1])
	if nMethods == 0 {
		return
	}
	methods := make([]byte, nMethods)
	if _, err := io.ReadFull(client, methods); err != nil {
		return
	}
	hasUserPass := false
	for _, m := range methods {
		if m == socksAuthUserPass {
			hasUserPass = true
			break
		}
	}
	if !hasUserPass {
		_, _ = client.Write([]byte{socksVersion5, socksAuthNoAccepted})
		return
	}
	if _, err := client.Write([]byte{socksVersion5, socksAuthUserPass}); err != nil {
		return
	}

	// 2. Username/Password subnegotiation (RFC 1929).
	var authHdr [2]byte
	if _, err := io.ReadFull(client, authHdr[:]); err != nil || authHdr[0] != socksUserPassVer {
		return
	}
	uLen := int(authHdr[1])
	userBuf := make([]byte, uLen)
	if _, err := io.ReadFull(client, userBuf); err != nil {
		return
	}
	var pLenBuf [1]byte
	if _, err := io.ReadFull(client, pLenBuf[:]); err != nil {
		return
	}
	passBuf := make([]byte, int(pLenBuf[0]))
	if _, err := io.ReadFull(client, passBuf); err != nil {
		return
	}
	userOK := subtle.ConstantTimeCompare(userBuf, s.user) == 1
	passOK := subtle.ConstantTimeCompare(passBuf, s.pass) == 1
	if !userOK || !passOK {
		_, _ = client.Write([]byte{socksUserPassVer, 0x01})
		return
	}
	if _, err := client.Write([]byte{socksUserPassVer, 0x00}); err != nil {
		return
	}

	// 3. CONNECT request (RFC 1928 §4).
	var req [4]byte
	if _, err := io.ReadFull(client, req[:]); err != nil || req[0] != socksVersion5 {
		return
	}
	if req[1] != socksCmdConnect {
		writeSocksReply(client, 0x07) // Command not supported
		return
	}
	var host string
	switch req[3] {
	case socksAtypIPv4:
		var ip [4]byte
		if _, err := io.ReadFull(client, ip[:]); err != nil {
			return
		}
		host = net.IP(ip[:]).String()
	case socksAtypDomain:
		var l [1]byte
		if _, err := io.ReadFull(client, l[:]); err != nil {
			return
		}
		domain := make([]byte, int(l[0]))
		if _, err := io.ReadFull(client, domain); err != nil {
			return
		}
		host = string(domain)
	case socksAtypIPv6:
		var ip [16]byte
		if _, err := io.ReadFull(client, ip[:]); err != nil {
			return
		}
		host = net.IP(ip[:]).String()
	default:
		writeSocksReply(client, 0x08) // Address type not supported
		return
	}
	var portBuf [2]byte
	if _, err := io.ReadFull(client, portBuf[:]); err != nil {
		return
	}
	port := binary.BigEndian.Uint16(portBuf[:])
	target := net.JoinHostPort(host, strconv.Itoa(int(port)))

	dialCtx, cancel := context.WithTimeout(ctx, 20*time.Second)
	remote, err := s.dial(dialCtx, "tcp", target)
	cancel()
	if err != nil {
		writeSocksReply(client, 0x05) // Connection refused / unreachable
		return
	}
	defer remote.Close()
	tuneTCP(remote)

	if err := writeSocksReply(client, 0x00); err != nil {
		return
	}
	// Clear handshake deadline before streaming.
	_ = client.SetDeadline(time.Time{})

	// 4. Bidirectional zero-polling relay using pooled 64 KiB buffers.
	// Use interface{ CloseWrite() error } so gVisor gonet.TCPConn (tsnet.Server.Dial) is
	// supported, and bound half-close drain so a quiet peer can never leak a goroutine/conn.
	done := make(chan bool, 2)
	relay := func(dst, src net.Conn) {
		bp := copyBufPool.Get().(*[]byte)
		_, _ = io.CopyBuffer(dst, src, *bp)
		copyBufPool.Put(bp)
		closedWrite := false
		if cw, ok := dst.(closeWriter); ok {
			closedWrite = cw.CloseWrite() == nil
		}
		done <- closedWrite
	}
	go relay(remote, client)
	go relay(client, remote)

	select {
	case cwOK := <-done:
		if !cwOK {
			_ = client.Close()
			_ = remote.Close()
			<-done
			return
		}
		drain := time.NewTimer(s.halfCloseTimeout)
		defer drain.Stop()
		select {
		case <-done:
		case <-drain.C:
			_ = client.Close()
			_ = remote.Close()
			<-done
		case <-ctx.Done():
			_ = client.Close()
			_ = remote.Close()
			<-done
		}
	case <-ctx.Done():
		_ = client.Close()
		_ = remote.Close()
		<-done
		<-done
	}
}

func writeSocksReply(w io.Writer, rep byte) error {
	// VER=5, REP, RSV=0, ATYP=IPv4, BND.ADDR=0.0.0.0, BND.PORT=0
	_, err := w.Write([]byte{socksVersion5, rep, 0x00, socksAtypIPv4, 0, 0, 0, 0, 0, 0})
	return err
}
