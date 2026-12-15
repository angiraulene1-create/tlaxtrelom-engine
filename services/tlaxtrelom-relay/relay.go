// SPDX-License-Identifier: MIT
// Copyright (c) 2026 angiraulene1-create

package main

import (
	"context"
	"errors"
	"flag"
	"log"
	"net"
	"os"
	"os/signal"
	"sync"
	"syscall"
	"time"
)

type Session struct {
	UserID       uint64
	LastAddr     *net.UDPAddr
	LastSequence uint32
	LastSeen     time.Time
	InPanic      bool
}

type RelayServer struct {
	mu          sync.RWMutex
	sessions    map[uint64]*Session
	conn        *net.UDPConn
	panicCount  uint64
	packetCount uint64
}

func NewRelayServer(port int) (*RelayServer, error) {
	return NewRelayServerAt(&net.UDPAddr{IP: net.ParseIP("127.0.0.1"), Port: port})
}

// NewRelayServerAt binds to an explicit address. Callers that bind beyond
// loopback must provide their own network isolation: TLX1 has CRC, not auth.
func NewRelayServerAt(addr *net.UDPAddr) (*RelayServer, error) {
	if addr == nil || addr.Port < 0 || addr.Port > 65535 {
		return nil, errors.New("invalid UDP listen address")
	}
	conn, err := net.ListenUDP("udp", addr)
	if err != nil {
		return nil, err
	}
	return &RelayServer{
		sessions: make(map[uint64]*Session),
		conn:     conn,
	}, nil
}

func (s *RelayServer) Addr() *net.UDPAddr {
	addr, _ := s.conn.LocalAddr().(*net.UDPAddr)
	if addr == nil {
		return nil
	}
	return addr
}

func (s *RelayServer) Close() error { return s.conn.Close() }

// Serve receives valid TLX1 datagrams until ctx is cancelled or the socket
// fails. Emergency packets are sent to the other currently active sessions.
func (s *RelayServer) Serve(ctx context.Context, staleAfter time.Duration) error {
	buf := make([]byte, 65535)
	nextPrune := time.Now().Add(time.Second)
	for {
		if ctx.Err() != nil {
			return nil
		}
		if err := s.conn.SetReadDeadline(time.Now().Add(250 * time.Millisecond)); err != nil {
			return err
		}
		n, src, err := s.conn.ReadFromUDP(buf)
		if err != nil {
			if ne, ok := err.(net.Error); ok && ne.Timeout() {
				if ctx.Err() != nil {
					return nil
				}
				if time.Now().After(nextPrune) {
					s.PruneStale(staleAfter)
					nextPrune = time.Now().Add(time.Second)
				}
				continue
			}
			if ctx.Err() != nil {
				return nil
			}
			return err
		}

		if time.Now().After(nextPrune) {
			s.PruneStale(staleAfter)
			nextPrune = time.Now().Add(time.Second)
		}
		response, err := s.ProcessPacket(buf[:n], src)
		if err != nil {
			continue // malformed datagrams are dropped; the daemon remains available.
		}
		if response != nil {
			s.broadcastToPeers(src, response)
		}
	}
}

func (s *RelayServer) broadcastToPeers(source *net.UDPAddr, packet []byte) {
	s.mu.RLock()
	peers := make([]*net.UDPAddr, 0, len(s.sessions))
	for _, sess := range s.sessions {
		if sess.LastAddr == nil || (sess.LastAddr.IP.Equal(source.IP) && sess.LastAddr.Port == source.Port) {
			continue
		}
		addr := *sess.LastAddr
		peers = append(peers, &addr)
	}
	s.mu.RUnlock()
	for _, peer := range peers {
		_, _ = s.conn.WriteToUDP(packet, peer)
	}
}

func (s *RelayServer) ProcessPacket(data []byte, src *net.UDPAddr) ([]byte, error) {
	pkt, err := DecodePacket(data)
	if err != nil {
		return nil, err
	}

	s.mu.Lock()
	defer s.mu.Unlock()
	s.packetCount++

	sess, exists := s.sessions[pkt.Header.UserID]
	if !exists {
		sess = &Session{
			UserID:   pkt.Header.UserID,
			LastAddr: src,
		}
		s.sessions[pkt.Header.UserID] = sess
	}
	sess.LastAddr = src
	sess.LastSequence = pkt.Header.Sequence
	sess.LastSeen = time.Now()

	if pkt.Header.Type == TypeBiometricPanic {
		sess.InPanic = true
		s.panicCount++
		// Broadcast inmediato de parada a todos los pares
		return s.broadcastEmergency(sess.UserID), nil
	}

	return nil, nil
}

func (s *RelayServer) broadcastEmergency(userId uint64) []byte {
	hdr := PacketHeader{
		Type:      TypeBiometricPanic,
		Sequence:  0,
		UserID:    userId,
		Timestamp: uint64(time.Now().UnixNano()),
	}
	return EncodePacket(hdr, []byte("EMERGENCY_ESTOP_TRIGGERED"))
}

func (s *RelayServer) PruneStale(timeout time.Duration) int {
	s.mu.Lock()
	defer s.mu.Unlock()
	now := time.Now()
	pruned := 0
	for id, sess := range s.sessions {
		if now.Sub(sess.LastSeen) > timeout {
			delete(s.sessions, id)
			pruned++
		}
	}
	return pruned
}

func main() {
	listen := flag.String("listen", "127.0.0.1:39100", "UDP listen address (TLX1 has no authentication)")
	staleAfter := flag.Duration("stale-after", 30*time.Second, "session expiry timeout")
	flag.Parse()
	if *staleAfter <= 0 {
		log.Fatal("-stale-after must be positive")
	}
	addr, err := net.ResolveUDPAddr("udp", *listen)
	if err != nil {
		log.Fatalf("invalid -listen address: %v", err)
	}
	server, err := NewRelayServerAt(addr)
	if err != nil {
		log.Fatalf("listen %s: %v", addr, err)
	}
	defer server.Close()
	if !addr.IP.IsLoopback() {
		log.Printf("WARNING: listening on %s without packet authentication; isolate this network", server.Addr())
	}
	log.Printf("Tlaxtrelom relay listening on %s", server.Addr())
	ctx, stop := signal.NotifyContext(context.Background(), os.Interrupt, syscall.SIGTERM)
	defer stop()
	if err := server.Serve(ctx, *staleAfter); err != nil {
		log.Fatalf("relay stopped: %v", err)
	}
}
