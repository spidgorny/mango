#!/usr/bin/env bash
# Cross-compile Mango Browser (with QuickJS JavaScript engine + pure-Rust TLS)
# for Raspberry Pi Zero 1 / Zero W (BCM2835, ARMv6KZ + VFPv2, 32-bit hard-float).
set -euo pipefail

# Prefer rustup's cargo/rustc over Homebrew Rust when both are installed.
if [[ -x "$HOME/.cargo/bin/cargo" ]]; then
  export PATH="$HOME/.cargo/bin:$PATH"
fi

TOOLCHAIN_DIR="${RPI_ZERO_TOOLCHAIN:-$HOME/opt/x-tools/armv6-rpi-linux-gnueabihf}"
CC_BIN="$TOOLCHAIN_DIR/bin/armv6-rpi-linux-gnueabihf-gcc"
AR_BIN="$TOOLCHAIN_DIR/bin/armv6-rpi-linux-gnueabihf-ar"

HOST_OS="$(uname -s)"
SYSROOT=""

# Use the GCC cross-toolchain only if explicitly not disabled and runnable on this host.
if [[ "${RPI_ZERO_USE_ZIG:-0}" != "1" && -x "$CC_BIN" ]] && SYSROOT="$("$CC_BIN" -print-sysroot 2>/dev/null)"; then
  echo "Using GCC ARMv6 toolchain: $TOOLCHAIN_DIR"
  export CC_arm_unknown_linux_gnueabihf="$CC_BIN"
  export AR_arm_unknown_linux_gnueabihf="$AR_BIN"
  export CARGO_TARGET_ARM_UNKNOWN_LINUX_GNUEABIHF_LINKER="$CC_BIN"
  export BINDGEN_EXTRA_CLANG_ARGS="--target=armv6-unknown-linux-gnueabihf --sysroot=$SYSROOT"
elif command -v zig >/dev/null 2>&1; then
  GLIBC_VER="${RPI_ZERO_GLIBC_VERSION:-2.31}"
  GLIBC_MINOR="${GLIBC_VER#*.}"
  ZIG_LIB_DIR="$(zig env | sed -n -e 's/.*"lib_dir": *"\([^"]*\)".*/\1/p' -e 's/.*\.lib_dir *= *"\([^"]*\)".*/\1/p' | head -n 1)"
  if [[ -z "$ZIG_LIB_DIR" || ! -d "$ZIG_LIB_DIR/libc/include" ]]; then
    echo "Failed to determine Zig lib_dir (got: '${ZIG_LIB_DIR:-empty}')" >&2
    exit 1
  fi

  WRAPPER_DIR="$PWD/target/rpi-zero-zig-wrappers"
  mkdir -p "$WRAPPER_DIR"

  ZIG_CC_WRAPPER="$WRAPPER_DIR/zig-cc-armv6.sh"
  cat >"$ZIG_CC_WRAPPER" <<EOF
#!/usr/bin/env bash
set -euo pipefail
is_preprocess=0
skip_next=0
args=()
for arg in "\$@"; do
  if [[ "\$skip_next" -eq 1 ]]; then
    skip_next=0
    continue
  fi
  case "\$arg" in
    -E)
      is_preprocess=1
      args+=("\$arg")
      ;;
    -target|--target)
      skip_next=1
      ;;
    -march=*|-mcpu=*|-latomic|--target=*)
      continue
      ;;
    *)
      args+=("\$arg")
      ;;
  esac
done
if [[ "\$is_preprocess" -eq 1 ]]; then
  exec zig cc -target "arm-linux-gnueabihf.${GLIBC_VER}" \${args[@]+"\${args[@]}"}
else
  exec zig cc -target "arm-linux-gnueabihf.${GLIBC_VER}" -mcpu=arm1176jzf_s -fno-sanitize=undefined \${args[@]+"\${args[@]}"}
fi
EOF
  chmod +x "$ZIG_CC_WRAPPER"

  ZIG_AR_WRAPPER="$WRAPPER_DIR/zig-ar-armv6.sh"
  cat >"$ZIG_AR_WRAPPER" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
exec zig ar "$@"
EOF
  chmod +x "$ZIG_AR_WRAPPER"

  echo "Using Zig ARMv6 toolchain (glibc ${GLIBC_VER}, arm1176jzf_s): $(command -v zig)"
  export CC_arm_unknown_linux_gnueabihf="$ZIG_CC_WRAPPER"
  export AR_arm_unknown_linux_gnueabihf="$ZIG_AR_WRAPPER"
  export CARGO_TARGET_ARM_UNKNOWN_LINUX_GNUEABIHF_LINKER="$ZIG_CC_WRAPPER"
  export MANGO_NO_LIBATOMIC=1
  export BINDGEN_EXTRA_CLANG_ARGS="--target=armv6kz-unknown-linux-gnueabihf -mfloat-abi=hard -nostdinc -isystem $ZIG_LIB_DIR/include -isystem $ZIG_LIB_DIR/libc/include/arm-linux-gnueabihf -isystem $ZIG_LIB_DIR/libc/include/generic-glibc -isystem $ZIG_LIB_DIR/libc/include/arm-linux-any -isystem $ZIG_LIB_DIR/libc/include/any-linux-any -D__GLIBC_MINOR__=$GLIBC_MINOR"
else
  echo "No runnable ARMv6 cross-compiler found." >&2
  if [[ "$HOST_OS" == "Darwin" ]]; then
    echo "On macOS, install Zig and LLVM via Homebrew:" >&2
    echo "  brew install zig llvm" >&2
  else
    echo "Install the tttapa ARMv6 GCC toolchain:" >&2
    echo "  mkdir -p ~/opt" >&2
    echo "  curl -fsSL https://github.com/tttapa/toolchains/releases/download/1.4.0/x-tools-armv6-rpi-linux-gnueabihf-gcc14.tar.xz | tar xJ -C ~/opt" >&2
    echo "Or install zig for cross-compilation." >&2
  fi
  exit 1
fi

# Work around arm64-only CLT libxcrun.dylib when rustup runs under x86_64 Rosetta.
RUSTC_HOST=""
if [[ "$HOST_OS" == "Darwin" ]]; then
  RUSTC_HOST="$(rustc -vV | awk '/^host:/{print $2}')"
  if [[ "$RUSTC_HOST" == "x86_64-apple-darwin" && "$(uname -m)" == "arm64" && -x /Library/Developer/CommandLineTools/usr/bin/clang ]]; then
    if [[ -z "${SDKROOT:-}" ]]; then
      export SDKROOT="$(xcrun --show-sdk-path)"
    fi
    if [[ -z "${CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER:-}" ]]; then
      export CARGO_TARGET_X86_64_APPLE_DARWIN_LINKER="/Library/Developer/CommandLineTools/usr/bin/clang"
    fi
    if [[ -z "${HOST_CC:-}" ]]; then
      export HOST_CC="/Library/Developer/CommandLineTools/usr/bin/clang"
    fi
  fi
fi

# Locate libclang for rquickjs-sys bindgen on arm-unknown-linux-gnueabihf
if [[ -z "${LIBCLANG_PATH:-}" ]]; then
  if [[ "$HOST_OS" == "Darwin" ]]; then
    case "$RUSTC_HOST" in
      aarch64-*) REQ_ARCH="arm64" ;;
      x86_64-*)  REQ_ARCH="x86_64" ;;
      *)         REQ_ARCH="" ;;
    esac
    for d in \
      /opt/homebrew/opt/llvm/lib \
      /usr/local/opt/llvm/lib \
      /Library/Developer/CommandLineTools/usr/lib \
      /Applications/Xcode.app/Contents/Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib; do
      if [[ -f "$d/libclang.dylib" ]]; then
        ARCHS="$(lipo -archs "$d/libclang.dylib" 2>/dev/null || true)"
        if [[ -z "$REQ_ARCH" ]] || [[ " $ARCHS " == *" $REQ_ARCH "* ]]; then
          export LIBCLANG_PATH="$d"
          break
        fi
      fi
    done
    if [[ -z "${LIBCLANG_PATH:-}" ]]; then
      echo "No libclang.dylib matching rustc host architecture '${REQ_ARCH:-unknown}' ($RUSTC_HOST) found." >&2
      echo "Available macOS libclang.dylib copies may have a different architecture (e.g. arm64 vs x86_64)." >&2
      echo "Install matching LLVM (e.g. via Homebrew) or set LIBCLANG_PATH explicitly." >&2
      exit 1
    fi
  else
    for d in \
      /usr/lib/llvm-21/lib \
      /usr/lib/llvm-20/lib \
      /usr/lib/llvm-19/lib \
      /usr/lib/llvm-18/lib \
      /usr/lib/llvm-17/lib \
      /usr/lib/llvm-16/lib \
      /usr/lib/x86_64-linux-gnu \
      /usr/lib/aarch64-linux-gnu; do
      if ls "$d"/libclang*.so* >/dev/null 2>&1; then
        export LIBCLANG_PATH="$d"
        break
      fi
    done
  fi
fi

if [[ -n "${LIBCLANG_PATH:-}" ]]; then
  echo "Using LIBCLANG_PATH=$LIBCLANG_PATH"
fi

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
