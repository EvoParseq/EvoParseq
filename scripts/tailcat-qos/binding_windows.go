// Package evowave is installed only in the temporary Windows Tailcat build.
package evowave

import (
    "net"
    "net/netip"
    "sync"
    "syscall"
)

// Set before any Tailcat handle is created. No IP or socket data is retained
// by the callback. A successful registration returns its release operation.
var Attach func(uintptr, netip.AddrPort) func()

type Binding struct {
    mu sync.Mutex
    sockets []syscall.Conn
    peer netip.AddrPort
    tcp, dirty, running bool
    release []func()
}

func (b *Binding) Peer(peer netip.AddrPort) {
    b.mu.Lock()
    defer b.mu.Unlock()
    if b.peer != peer {
        b.peer = peer
        b.schedule()
    }
}

func Sockets[T any](b *Binding, sockets []T) {
    b.mu.Lock()
    defer b.mu.Unlock()
    b.tcp = false
    b.sockets = nil
    for _, c := range sockets {
        if s, ok := any(c).(syscall.Conn); ok {
            b.sockets = append(b.sockets, s)
        }
    }
    b.schedule()
}

func (b *Binding) TCP(c net.Conn) {
    b.mu.Lock()
    defer b.mu.Unlock()
    b.tcp = true
    b.peer = netip.AddrPort{}
    b.sockets = nil
    if t, ok := c.(interface{ NetConn() net.Conn }); ok {
        c = t.NetConn()
    }
    if s, ok := c.(syscall.Conn); ok {
        b.sockets = []syscall.Conn{s}
    }
    b.schedule()
}

func (b *Binding) Clear() {
    Sockets[syscall.Conn](b, nil)
}

// Coalesce route changes outside magicsock and DERP locks. No permanent
// goroutine, per-packet work, media queue, or change to socket ownership.
func (b *Binding) schedule() {
    if b.running {
        b.dirty = true
        return
    }
    if len(b.release)==0 && (len(b.sockets)==0 || (!b.tcp && !b.peer.IsValid())) {
        return
    }
    b.running = true
    go b.apply()
}

// A failed optional socket operation must not strand the route worker.
// Isolate each operation so a failing socket cannot skip other releases.
func optional(operation func()) {
    defer func() { _ = recover() }()
    operation()
}

func (b *Binding) apply() {
    b.mu.Lock()
    for {
        sockets, peer, tcp, old := b.sockets, b.peer, b.tcp, b.release
        b.dirty = false
        b.mu.Unlock()
        for _, closeFlow := range old {
            optional(closeFlow)
        }
        var acquired []func()
        if Attach != nil && (tcp || peer.IsValid()) {
            for _, socket := range sockets {
                optional(func() {
                raw, err := socket.SyscallConn()
                if err != nil {
                    return
                }
                // Control pins the actual socket only for this call. A
                // concurrent close can reject Control without failing I/O.
                _ = raw.Control(func(fd uintptr) {
                    if release := Attach(fd, peer); release != nil {
                        acquired = append(acquired, release)
                    }
                })
                })
            }
        }
        b.mu.Lock()
        b.release = acquired
        if !b.dirty {
            b.running = false
            b.mu.Unlock()
            return
        }
    }
}
