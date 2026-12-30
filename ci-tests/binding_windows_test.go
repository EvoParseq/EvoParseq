package evowave

import (
    "net"
    "net/netip"
    "testing"
    "time"
)

func TestRebindAndClose(t *testing.T) {
    conn, err := net.ListenUDP("udp4", &net.UDPAddr{IP: net.IPv4(127,0,0,1)})
    if err != nil { t.Fatal(err) }
    defer conn.Close()
    events := make(chan string, 12)
    Attach = func(_ uintptr, peer netip.AddrPort) func() {
        events <- peer.String()
        return func(){ events <- "released" }
    }
    expect := func(want string) {
        t.Helper()
        select {
        case got := <- events:
            if got != want { t.Fatalf("got %s, expected %s",got,want) }
        case <-time.After(5*time.Second):
            t.Fatalf("missing %s",want)
        }
    }
    var b Binding
    dst := netip.MustParseAddrPort("192.0.2.1:99")
    Sockets(&b, []*net.UDPConn{conn})
    b.Peer(dst)
    expect(dst.String())
    b.Peer(dst)
    Sockets(&b, []*net.UDPConn{conn})
    expect("released")
    expect(dst.String())
    b.Clear()
    expect("released")
    listener, err := net.Listen("tcp4", "127.0.0.1:0")
    if err != nil { t.Fatal(err) }
    defer listener.Close()
    stream, err := net.Dial("tcp4", listener.Addr().String())
    if err != nil { t.Fatal(err) }
    defer stream.Close()
    b.TCP(stream)
    expect(netip.AddrPort{}.String())
    b.Clear()
    expect("released")
    Sockets(&b, []*net.UDPConn{conn})
    b.Peer(dst)
    expect(dst.String())
    b.Clear()
    expect("released")
    if conn.RemoteAddr() != nil { t.Fatal("socket was connected") }
}

func TestOptionalFailureIsIsolated(t *testing.T) {
    optional(func() { panic("fixture") })
    called := false
    optional(func() { called = true })
    if !called { t.Fatal("next operation skipped") }
}
