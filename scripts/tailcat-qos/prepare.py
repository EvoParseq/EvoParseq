"""Apply the Windows-only hooks to a disposable copy of the verified module."""
import json
import os
from pathlib import Path
import shutil
import subprocess

here = Path(__file__).resolve().parent
version = "v1.107.0-pre.0.20261208232642-8610e7cc655a"
if os.environ.get("GITHUB_ACTIONS") != "true" or os.name != "nt":
    raise SystemExit("Windows packaging runner required")
module = json.loads(subprocess.check_output(["go", "mod", "download", "-json", "tailscale.com"]))
if module["Version"] != version or not module.get("Sum"):
    raise SystemExit("Review socket hooks before changing the pinned Tailscale module")
root = Path("evo-tailscale")
shutil.copytree(module["Dir"], root, copy_function=shutil.copyfile)
pkg = root / "evowave"
pkg.mkdir()
for file in ("binding_windows.go", "binding_windows_test.go"):
    shutil.copyfile(here / file, pkg / file)
shutil.copyfile(here / "bridge_windows.go", "cmd/libtailcat/bridge_windows.go")


def edit(relative, changes):
    path = root / relative
    text = path.read_text(encoding="utf-8")
    for needle, replacement, expected in changes:
        if text.count(needle) != expected:
            raise SystemExit(f"Unexpected socket lifecycle in {relative}: {needle}")
        text = text.replace(needle, replacement)
    path.write_text(text, encoding="utf-8")


use = ('import (', 'import (\n\t"tailscale.com/evowave"', 1)
edit("wgengine/magicsock/rebinding_conn.go", [
    use,
    ("type RebindingUDPConn struct {", "type RebindingUDPConn struct {\n\tevo evowave.Binding", 1),
    ("if hasUDPTransport {", "evowave.Sockets(&c.evo, ps)\n\tif hasUDPTransport {", 1),
    ("func (c *RebindingUDPConn) closeLocked() error {",
     "func (c *RebindingUDPConn) closeLocked() error {\n\tc.evo.Clear()", 1),
])
edit("wgengine/magicsock/endpoint.go", [
    ("de.bestAddr = v\n", """if v.ap != de.bestAddr.ap {
        var v4, v6 netip.AddrPort
        if v.ap.Addr().Unmap().Is4() {
            v4 = v.ap
        } else if v.ap.Addr().Is6() {
            v6 = v.ap
        }
        de.c.pconn4.evo.Peer(v4)
        de.c.pconn6.evo.Peer(v6)
    }
    de.bestAddr = v
""", 1),
])
edit("derp/derphttp/derphttp_client.go", [
    use,
    ("netConn      io.Closer", "evo evowave.Binding\n\tnetConn      io.Closer", 1),
    ("c.netConn = tcpConn", "c.netConn = tcpConn\n\tc.evo.TCP(tcpConn)", 1),
    ("c.netConn.Close()", "c.evo.Clear()\n\t\tc.netConn.Close()", 2),
])
subprocess.run(["gofmt", "-w", str(pkg), "cmd/libtailcat/bridge_windows.go"], check=True)
subprocess.run(["go", "mod", "edit", "-replace=tailscale.com=./evo-tailscale"], check=True)
