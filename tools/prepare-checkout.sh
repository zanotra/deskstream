#!/usr/bin/env bash
# Gets a fresh checkout or worktree ready for work: the pinned Rust toolchain, the locked crates
# and the workspace's tests compiled, so the first check does not wait on a cold build. Each step
# keeps what is already there, so it is safe to run again. The cross toolchain installs itself on
# first use of tools/cross.sh.
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."
# With no name given, rustup installs the toolchain rust-toolchain.toml pins.
rustup toolchain install
cargo fetch --locked
cargo test --locked --workspace --tests --no-run
