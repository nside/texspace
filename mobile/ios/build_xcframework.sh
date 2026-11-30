#!/usr/bin/env bash
set -euo pipefail

# Build TexspaceFFI.xcframework for iOS (device + simulator) and macOS (Apple Silicon).
# Prerequisites:
#   rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios aarch64-apple-darwin
#   Xcode Command Line Tools installed (`xcodebuild`, `lipo`)

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT_DIR="$ROOT/mobile/ios/build"
HEADERS_DIR="$ROOT/crates/ffi/include"

mkdir -p "$OUT_DIR"

echo "[ios] building aarch64-apple-ios (device)..."
cargo build --manifest-path "$ROOT/Cargo.toml" --release -p texspace-ffi --target aarch64-apple-ios

echo "[ios] building aarch64-apple-ios-sim + x86_64-apple-ios (simulator)..."
cargo build --manifest-path "$ROOT/Cargo.toml" --release -p texspace-ffi --target aarch64-apple-ios-sim
cargo build --manifest-path "$ROOT/Cargo.toml" --release -p texspace-ffi --target x86_64-apple-ios

mkdir -p "$OUT_DIR/sim-fat"
lipo -create \
  "$ROOT/target/aarch64-apple-ios-sim/release/libtexspace_ffi.a" \
  "$ROOT/target/x86_64-apple-ios/release/libtexspace_ffi.a" \
  -output "$OUT_DIR/sim-fat/libtexspace_ffi.a"

echo "[ios] packaging TexspaceFFI.xcframework..."
rm -rf "$OUT_DIR/TexspaceFFI.xcframework"
xcodebuild -create-xcframework \
  -library "$ROOT/target/aarch64-apple-ios/release/libtexspace_ffi.a" -headers "$HEADERS_DIR" \
  -library "$OUT_DIR/sim-fat/libtexspace_ffi.a" -headers "$HEADERS_DIR" \
  -output "$OUT_DIR/TexspaceFFI.xcframework"

echo "[ios] built $OUT_DIR/TexspaceFFI.xcframework"
ls -lh "$OUT_DIR/TexspaceFFI.xcframework"
