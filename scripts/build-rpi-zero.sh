#!/usr/bin/env bash
# Cross-compile Mango Browser (with QuickJS JavaScript engine + pure-Rust TLS)
# for Raspberry Pi Zero 1 / Zero W (BCM2835, ARMv6KZ + VFPv2, 32-bit hard-float).
set -euo pipefail

TOOLCHAIN_DIR="${RPI_ZERO_TOOLCHAIN:-$HOME/opt/x-tools/armv6-rpi-linux-gnueabihf}"
CC_BIN="$TOOLCHAIN_DIR/bin/armv6-rpi-linux-gnueabihf-gcc"
AR_BIN="$TOOLCHAIN_DIR/bin/armv6-rpi-linux-gnueabihf-ar"

if [[ ! -x "$CC_BIN" ]]; then
  echo "ARMv6 Raspberry Pi toolchain not found at: $CC_BIN" >&2
  echo "Install it with:" >&2
  echo "  mkdir -p ~/opt" >&2
  echo "  curl -fsSL https://github.com/tttapa/toolchains/releases/download/1.4.0/x-tools-armv6-rpi-linux-gnueabihf-gcc14.tar.xz | tar xJ -C ~/opt" >&2
  exit 1
fi

SYSROOT="$("$CC_BIN" -print-sysroot)"

# Locate libclang for rquickjs-sys bindgen on arm-unknown-linux-gnueabihf
if [[ -z "${LIBCLANG_PATH:-}" ]]; then
  for d in /usr/lib/llvm-18/lib /usr/lib/llvm-17/lib /usr/lib/llvm-16/lib /usr/lib/x86_64-linux-gnu; do
    if ls "$d"/libclang*.so* >/dev/null 2>&1; then
      export LIBCLANG_PATH="$d"
      break
    fi
  done
fi

export CC_arm_unknown_linux_gnueabihf="$CC_BIN"
export AR_arm_unknown_linux_gnueabihf="$AR_BIN"
export CARGO_TARGET_ARM_UNKNOWN_LINUX_GNUEABIHF_LINKER="$CC_BIN"
export BINDGEN_EXTRA_CLANG_ARGS="--target=armv6-unknown-linux-gnueabihf --sysroot=$SYSROOT"

PROFILE="${1:---release}"
shift || true

echo "Building Mango for Raspberry Pi Zero 1 (arm-unknown-linux-gnueabihf, QuickJS, pure-Rust TLS)..."
if [[ $# -eq 0 ]]; then
  set -- --bin mango --bin headless
fi
cargo build \
  --target arm-unknown-linux-gnueabihf \
  --no-default-features \
  --features rpi-zero \
  "$PROFILE" \
  "$@"
