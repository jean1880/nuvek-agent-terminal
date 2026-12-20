#!/usr/bin/env bash
# shellcheck source=packaging/common.sh
source "$(dirname "${BASH_SOURCE[0]}")/common.sh"

export DEBIAN_FRONTEND=noninteractive
apt-get update
apt-get install -y --no-install-recommends \
    ca-certificates curl build-essential pkg-config dpkg-dev python3 \
    libgtk-4-dev libadwaita-1-dev libvte-2.91-gtk4-dev libgtksourceview-5-dev \
    libglib2.0-dev-bin

ensure_rust
stage_source
cargo build --release --locked
make delegation-smoke DELEGATION_BINARY=target/release/agent-terminal
cargo install cargo-deb --locked
cargo deb --no-build --locked --deb-version "1:$(version)-1" -o "$WORK/pkg/"

deb="$(ls "$WORK"/pkg/*.deb)"
named="$WORK/pkg/agent-terminal_$(version)-1_amd64.deb"
mv "$deb" "$named"
deb="$named"
dpkg-deb --info "$deb"
[[ "$(dpkg-deb --field "$deb" Version)" == "1:$(version)-1" ]] || { echo "wrong package version" >&2; exit 1; }
dpkg-deb --contents "$deb"
for lib in libgtk-4-1 libadwaita-1-0 libvte-2.91-gtk4-0 libgtksourceview-5-0; do
    dpkg-deb --field "$deb" Depends | grep -q "$lib" || { echo "missing dependency: $lib" >&2; exit 1; }
done
collect "$deb"
