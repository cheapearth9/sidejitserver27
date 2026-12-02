#!/bin/sh
# Builds jitserverd on Debian/Ubuntu/Mint. Run as your normal user (not root).
set -e
sudo apt install -y build-essential pkg-config curl git usbmuxd libimobiledevice-utils
if ! command -v cargo >/dev/null 2>&1 || [ "$(cargo --version | cut -d' ' -f2 | cut -d. -f2)" -lt 88 ]; then
  echo "Installing a current Rust toolchain with rustup (apt's Rust is too old for edition 2024)..."
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
fi
. "$HOME/.cargo/env"
cd "$(dirname "$0")"
# -j2 keeps memory use reasonable on a 4 GB machine
cargo build --release -j2
echo
echo "Built: $(pwd)/target/release/jitserverd"
echo "Install:  sudo install -m 0755 target/release/jitserverd /usr/local/bin/jitserverd"
