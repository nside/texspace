#!/usr/bin/env bash
set -euo pipefail

# Build TexspaceFFI.xcframework for iOS (device + simulator) and macOS (universal arm64 + x86_64).
# Prerequisites:
#   rustup target add aarch64-apple-ios aarch64-apple-ios-sim x86_64-apple-ios aarch64-apple-darwin x86_64-apple-darwin
#   Xcode Command Line Tools installed (`xcodebuild`, `lipo`)

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
OUT_DIR="$ROOT/mobile/ios/build"
HEADERS_STAGE="$OUT_DIR/headers"

mkdir -p "$OUT_DIR" "$HEADERS_STAGE"
cp "$ROOT/crates/ffi/include/texspace.h" "$HEADERS_STAGE/texspace.h"
cat > "$HEADERS_STAGE/module.modulemap" <<'EOF'
module TexspaceFFI {
    header "texspace.h"
    export *
}
EOF

echo "[ios] building aarch64-apple-ios (device)..."
cargo build --manifest-path "$ROOT/Cargo.toml" --release -p texspace-ffi --target aarch64-apple-ios

echo "[ios] building aarch64-apple-ios-sim + x86_64-apple-ios (simulator)..."
cargo build --manifest-path "$ROOT/Cargo.toml" --release -p texspace-ffi --target aarch64-apple-ios-sim
cargo build --manifest-path "$ROOT/Cargo.toml" --release -p texspace-ffi --target x86_64-apple-ios

echo "[macos] building aarch64-apple-darwin + x86_64-apple-darwin (universal)..."
cargo build --manifest-path "$ROOT/Cargo.toml" --release -p texspace-ffi --target aarch64-apple-darwin
cargo build --manifest-path "$ROOT/Cargo.toml" --release -p texspace-ffi --target x86_64-apple-darwin

mkdir -p "$OUT_DIR/sim-fat" "$OUT_DIR/macos-fat"
lipo -create \
  "$ROOT/target/aarch64-apple-ios-sim/release/libtexspace_ffi.a" \
  "$ROOT/target/x86_64-apple-ios/release/libtexspace_ffi.a" \
  -output "$OUT_DIR/sim-fat/libtexspace_ffi.a"

lipo -create \
  "$ROOT/target/aarch64-apple-darwin/release/libtexspace_ffi.a" \
  "$ROOT/target/x86_64-apple-darwin/release/libtexspace_ffi.a" \
  -output "$OUT_DIR/macos-fat/libtexspace_ffi.a"

echo "[ios] packaging TexspaceFFI.xcframework..."
rm -rf "$OUT_DIR/TexspaceFFI.xcframework"
xcodebuild -create-xcframework \
  -library "$ROOT/target/aarch64-apple-ios/release/libtexspace_ffi.a" -headers "$HEADERS_STAGE" \
  -library "$OUT_DIR/sim-fat/libtexspace_ffi.a" -headers "$HEADERS_STAGE" \
  -library "$OUT_DIR/macos-fat/libtexspace_ffi.a" -headers "$HEADERS_STAGE" \
  -output "$OUT_DIR/TexspaceFFI.xcframework"

echo "[ios] built $OUT_DIR/TexspaceFFI.xcframework"
ls -lh "$OUT_DIR/TexspaceFFI.xcframework"
