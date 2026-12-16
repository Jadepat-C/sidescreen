#!/bin/bash
# Builds dist/sidescreen-<version>-1.x86_64.rpm. Needs `cargo install cargo-generate-rpm`
# and the build dependencies from the README.
set -euo pipefail
root=$(cd "$(dirname "$0")/.." && pwd)
cd "$root"

# Rust bakes source paths into panic messages; keep the builder's home out of the package.
cargo_home=${CARGO_HOME:-$HOME/.cargo}
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$cargo_home=/cargo --remap-path-prefix=$root=/src --remap-path-prefix=$HOME=/home/user"

cargo build --release --locked -p sidescreen-host
mkdir -p dist
cargo generate-rpm -p crates/host --auto-req auto -o dist/
ls -1 dist/*.rpm
