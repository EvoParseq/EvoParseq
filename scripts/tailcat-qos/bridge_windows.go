package main

/*
#include <stdint.h>
typedef void *(*evo_attach)(uintptr_t, uint64_t, uint64_t, uint16_t, uint32_t);
typedef void (*evo_release)(void *);
static inline void *evo_mark(evo_attach f, uintptr_t fd, uint64_t hi, uint64_t lo, uint16_t port, uint32_t scope) {
    return f(fd, hi, lo, port, scope);
}
static inline void evo_drop(evo_release f, void *p) { f(p); }
*/
import "C"

import (
    "encoding/binary"
    "net"
    "net/netip"
    "strconv"
    "tailscale.com/evowave"
)

//export tc_evo_qwave_v1
func tc_evo_qwave_v1(add C.evo_attach, drop C.evo_release) {
    if add == nil || drop == nil { return }
    evowave.Attach = func(fd uintptr, dst netip.AddrPort) func() {
        var ip [16]byte
        var scope uint32
        if dst.IsValid() {
            if dst.Port() == 0 { return nil }
            ip = dst.Addr().As16()
            if zone := dst.Addr().Zone(); zone != "" {
                if index, err := strconv.ParseUint(zone,10,32); err == nil {
                    scope = uint32(index)
                } else if iface, err := net.InterfaceByName(zone); err == nil {
                    scope = uint32(iface.Index)
                } else { return nil }
            }
        }
        flow := C.evo_mark(add,C.uintptr_t(fd),C.uint64_t(binary.BigEndian.Uint64(ip[:8])),
            C.uint64_t(binary.BigEndian.Uint64(ip[8:])),C.uint16_t(dst.Port()),C.uint32_t(scope))
        if flow == nil { return nil }
        return func(){ C.evo_drop(drop,flow) }
    }
}
