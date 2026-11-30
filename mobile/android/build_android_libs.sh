#!/usr/bin/env bash
set -euo pipefail

# Build Android native shared libraries (`libtexspace_ffi.so`) for arm64-v8a, armeabi-v7a, x86_64.
# Prerequisites:
#   cargo install cargo-ndk
#   rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
#   ANDROID_NDK_HOME set to Android NDK r25+

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
JNILIBS="$ROOT/mobile/android/src/main/jniLibs"

mkdir -p "$JNILIBS"
cp "$ROOT/crates/ffi/include/texspace.h" "$ROOT/mobile/android/src/main/cpp/texspace.h"

cargo ndk \
  -t arm64-v8a \
  -t armeabi-v7a \
  -t x86_64 \
  -o "$JNILIBS" \
  build --manifest-path "$ROOT/Cargo.toml" --release -p texspace-ffi

echo "[android] built native libraries under $JNILIBS"
find "$JNILIBS" -name "*.so" -exec ls -lh {} \;
