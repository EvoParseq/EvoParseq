#!/usr/bin/env bash
# Build the official shared library only on packaging runners.
set -euo pipefail
[[ "${GITHUB_ACTIONS:-}" == true ]]
revision=99a157626aa205966c71d416d581069b551a178e
src="$RUNNER_TEMP/tailcat"
git init -q "$src"
cd "$src"
git fetch --depth=1 https://github.com/tailscale/tailcat.git "$revision"
git checkout -q --detach FETCH_HEAD
[[ "$(git rev-parse HEAD)" == "$revision" ]]
case "$RUNNER_OS" in
 Windows) name=libtailcat.dll ;;
 Linux) name=libtailcat.so ;;
 *) exit 1 ;;
esac
export CGO_ENABLED=1 CC=gcc GOTOOLCHAIN=go1.27.4
if [[ "$RUNNER_OS" == Windows ]]; then
  prepare="$GITHUB_WORKSPACE/scripts/tailcat-qos/prepare.py"
  if [[ "${EVO_TAILCAT_COVERAGE:-}" == 1 ]]; then
    mkdir -p "$GITHUB_WORKSPACE/coverage"
    python -m coverage run "$prepare"
    go test -mod=readonly -coverprofile=binding.out tailscale.com/evowave
    # Map the staged module path back to the byte-identical tracked source.
    sed 's|^tailscale.com/evowave/|scripts/tailcat-qos/|' binding.out > "$GITHUB_WORKSPACE/coverage/binding.out"
    grep -q '^scripts/tailcat-qos/binding_windows.go:' "$GITHUB_WORKSPACE/coverage/binding.out"
    (
      cd "$GITHUB_WORKSPACE"
      python -m coverage xml --data-file="$src/.coverage" -o coverage/tailcat.xml
      # The scanner runs on Linux, outside the Windows checkout.
      python - <<'PY'
import xml.etree.ElementTree as ET
from pathlib import Path
report = ET.parse("coverage/tailcat.xml")
script = Path("scripts/tailcat-qos/prepare.py")
for entry in report.iter("class"):
    if Path(entry.attrib["filename"]).resolve() == script.resolve():
        entry.set("filename", script.as_posix())
        break
else:
    raise RuntimeError("Missing Tailcat packaging coverage")
report.find("sources/source").text = "."
report.write("coverage/tailcat.xml", encoding="utf-8", xml_declaration=True)
PY
    )
  else
    python "$prepare"
    go test -mod=readonly tailscale.com/evowave
  fi
fi
go build -mod=readonly -trimpath -tags "$(tr -d '\r\n' <build-tags.txt)" -buildmode=c-shared -o "$name" ./cmd/libtailcat
# Flatpak debugedit cannot parse Go's DWARF line tables. Strip only
# the packaged shared object before verifying its exported C ABI.
if [[ "$RUNNER_OS" == Linux ]]; then
  strip --strip-unneeded "$name"
fi
[[ -s "$name" ]]
python - "$name" <<'PY'
import ctypes as c
from pathlib import Path
import sys
import os
notices = Path(os.environ["GITHUB_WORKSPACE"],"THIRD-PARTY.txt").read_text(encoding="utf-8")
if Path("LICENSE").read_text(encoding="utf-8").strip() not in notices:
    raise RuntimeError("The complete upstream Tailcat license is required")
lib = c.CDLL(str(Path(sys.argv[1]).resolve()))
if lib.tc_abi_version() != 1:
    raise RuntimeError("Unsupported Tailcat ABI")
if os.name == "nt":
    getattr(lib, "tc_evo_qwave_v1")
for fn in ("token_new", "close", "free", "client_new", "server_new",
           "server_listen", "listener_accept", "client_dial", "info",
           "client_disco_ping", "address_parse", "conn_read", "conn_write"):
    getattr(lib, "tc_" + fn)
handle = c.c_uint64()
if lib.tc_server_new(b"{}", c.byref(handle), None) or not handle.value:
    raise RuntimeError("Tailcat server creation failed")
if lib.tc_close(handle, None):
    raise RuntimeError("Tailcat server cleanup failed")
PY
cp "$name" "$GITHUB_WORKSPACE/$name"
