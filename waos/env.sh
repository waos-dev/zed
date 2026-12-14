# Source with WASI_SDK=/path/to/wasi-sdk-34 . ./waos/env.sh before building zed_waos.
# Rust and native dependencies need the same libc for cooperative std::threads.
if [ -z "${WASI_SDK:-}" ] || [ ! -f "$WASI_SDK/share/wasi-sysroot/experimental-coop-threads/lib/wasm32-wasip3/crt1-command.o" ]; then
  echo "waos/env.sh: set WASI_SDK to a wasi-sdk 34 or newer with cooperative threads for wasm32-wasip3" >&2
  return 1 2>/dev/null || exit 1
fi

export WASI_SYSROOT="$WASI_SDK/share/wasi-sysroot/experimental-coop-threads"
export CC_wasm32_wasip3="$WASI_SDK/bin/clang"
export CXX_wasm32_wasip3="$WASI_SDK/bin/clang++"
export AR_wasm32_wasip3="$WASI_SDK/bin/llvm-ar"
export CFLAGS_wasm32_wasip3="--sysroot=$WASI_SYSROOT"
export CXXFLAGS_wasm32_wasip3="--sysroot=$WASI_SYSROOT"

coop_libs="$WASI_SYSROOT/lib/wasm32-wasip3"
export CARGO_TARGET_WASM32_WASIP3_RUSTFLAGS="-C link-self-contained=no -L native=$coop_libs -C link-arg=$coop_libs/crt1-command.o"
unset coop_libs
