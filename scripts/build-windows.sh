#!/bin/sh
# Cross-compile the gateway for 64-bit Windows from Linux (MSVC ABI, static CRT).
#
# The older MinGW / x86_64-pc-windows-gnu cross build crashed at startup on Windows 11
# (0xC0000005 in the Rust std TLS init, even for a hello-world built the same way), so
# the release binary is now built for x86_64-pc-windows-msvc with rust-lld + static CRT.
# The result imports only Windows system DLLs (KERNEL32, ntdll,
# api-ms-win-core-synch-l1-2-0, bcryptprimitives, WS2_32).
#
# Needs:
#   rustup target add x86_64-pc-windows-msvc
#   An MSVC CRT + Windows SDK import-library sysroot (headers are not needed for Rust),
#   e.g. the prebuilt windows-msvc-sysroot:
#     mkdir -p /tmp/opencode/msvc && cd /tmp/opencode/msvc
#     curl -L -O https://github.com/trcrsired/windows-msvc-sysroot/releases/download/2026-12-19/windows-msvc-sysroot.tar.xz
#     tar -xf windows-msvc-sysroot.tar.xz
#   rust-lld ships with the Rust toolchain, so no clang / Visual Studio install is needed.
#
# Usage: scripts/build-windows.sh [MSVC_SYSROOT]   (or set MSVC_SYSROOT)
set -eu
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
SYSROOT="${1:-${MSVC_SYSROOT:-/tmp/opencode/msvc/windows-msvc-sysroot}}"
if [ ! -d "$SYSROOT/lib/x86_64-unknown-windows-msvc" ]; then
    echo "error: MSVC sysroot not found at $SYSROOT (pass its path or set MSVC_SYSROOT; see header)" >&2
    exit 1
fi
cd "$ROOT"
PATH="$HOME/.cargo/bin:$PATH" \
CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER=rust-lld \
CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_RUSTFLAGS="-C target-feature=+crt-static -L native=$SYSROOT/lib/x86_64-unknown-windows-msvc" \
    cargo build --release --target x86_64-pc-windows-msvc
mkdir -p dist
cp target/x86_64-pc-windows-msvc/release/inference-gateway.exe dist/inference-gateway-windows-x86_64.exe
ls -l dist/inference-gateway-windows-x86_64.exe
