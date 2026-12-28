#!/usr/bin/env bash
# Build the official shared library only on packaging runners.
set -euo pipefail
test "${GITHUB_ACTIONS:-}" = true
revision=99a157626aa205966c71d416d581069b551a178e
src="$RUNNER_TEMP/tailcat"
git init -q "$src"
cd "$src"
git fetch --depth=1 https://github.com/tailscale/tailcat.git "$revision"
git checkout -q --detach FETCH_HEAD
test "$(git rev-parse HEAD)" = "$revision"
case "$RUNNER_OS" in
 Windows) name=libtailcat.dll ;;
 Linux) name=libtailcat.so ;;
 *) exit 1 ;;
esac
export CGO_ENABLED=1 CC=gcc GOTOOLCHAIN=go1.27.4
go build -mod=readonly -trimpath -tags "$(tr -d '\r\n' <build-tags.txt)" -buildmode=c-shared -o "$name" ./cmd/libtailcat
test -s "$name"
cp "$name" "$GITHUB_WORKSPACE/$name"
