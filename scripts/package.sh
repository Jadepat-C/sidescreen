#!/bin/bash
# Builds the Linux release tarball: dist/sidescreen-<version>-linux-x86_64.tar.gz
# plus a SHA256SUMS file next to it. Run from anywhere; needs the build dependencies
# from the README.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)
name="sidescreen-$version-linux-x86_64"

# Rust bakes source paths into panic messages. Rewrite them so the published binary
# does not carry the builder's home directory or user name.
cargo_home=${CARGO_HOME:-$HOME/.cargo}
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$root=/src --remap-path-prefix=$HOME=/home/user"
cargo build --release --locked -p sidescreen-host
stage=$(mktemp -d)
pkg="$stage/$name"
mkdir -p "$pkg/extensions/gnome" "$pkg/docs"

install -m 755 target/release/sidescreen "$pkg/sidescreen"
strip "$pkg/sidescreen"
cp README.md LICENSE "$pkg/"
cp docs/gnome-extension.md docs/windows.md docs/stable-address.md "$pkg/docs/"
cp extensions/gnome/install.sh "$pkg/extensions/gnome/"
cp -r extensions/gnome/sidescreen@local "$pkg/extensions/gnome/"

mkdir -p dist
tar --sort=name --owner=0 --group=0 --numeric-owner --mtime='2026-01-01 00:00Z' \
    -C "$stage" -czf "dist/$name.tar.gz" "$name"
(cd dist && sha256sum "$name.tar.gz" > SHA256SUMS)
echo "built dist/$name.tar.gz"
cat dist/SHA256SUMS
