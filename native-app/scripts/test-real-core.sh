#!/usr/bin/env bash
# Runs the checks of src/connection/wire/testing against the real Rust core, relay and test computer,
# which it builds first. Needs cargo, zig and the ghostty submodule (src-tauri/vendor/ghostty).
#
#   bun run test:real-core [jest arguments]
set -euo pipefail
cd "$(dirname "$0")/.."
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$PWD/../target}"
cargo build --manifest-path src/connection/core-host/Cargo.toml
cargo build --manifest-path modules/ferryx-core/test-peer/Cargo.toml
cargo build --manifest-path ../crates/ferryx-relay/Cargo.toml --bin ferryx-relay
# Stands in for react-native-webrtc, and only here, so the app does not depend on it.
werift=$(mktemp -d)
trap 'rm -rf "$werift"' EXIT
(cd "$werift" && echo '{}' >package.json && bun add --exact werift@0.29.5)
export CORE_HOST="$CARGO_TARGET_DIR/debug/ferryx-core-host" TEST_PEER="$CARGO_TARGET_DIR/debug/ferryx-core-test-peer" \
  RELAY="$CARGO_TARGET_DIR/debug/ferryx-relay" WERIFT="$werift/node_modules/werift"
bun --preload ./jest/bun-preload.cjs node_modules/jest/bin/jest.js --testMatch '**/*.check.ts' "$@"
