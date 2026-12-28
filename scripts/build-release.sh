#!/usr/bin/env bash
# Build dist/rex-agent-monitor-<version>-linux-x86_64.tar.gz: a static binary that runs on any x86_64 distro.
# Needs the x86_64-unknown-linux-musl Rust target and musl-gcc (Ubuntu: musl-tools, Arch: musl).
set -euo pipefail
cd "$(dirname "$0")/.."

version="$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml | head -1)"
target=x86_64-unknown-linux-musl
name="rex-agent-monitor-$version-linux-x86_64"
out="${CARGO_TARGET_DIR:-target}/$target/release/rex-agent-monitor"

# Keep the build machine's paths out of the binary.
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=$PWD=/build --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo"
cargo build --release --locked --features packaged --target "$target"

rm -rf "dist/$name"
mkdir -p "dist/$name"
cp "$out" packaging/linux/install.sh packaging/linux/rex-agent-monitor.service \
  rex/agent-monitor.lua README.md CHANGELOG.md LICENSE "dist/$name/"
chmod 755 "dist/$name/install.sh"
tar -C dist -czf "dist/$name.tar.gz" --owner=0 --group=0 "$name"
rm -rf "dist/$name"
echo "dist/$name.tar.gz"
