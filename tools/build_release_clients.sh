#!/bin/sh
set -eu

output=$1
matrix=$(takeoff-xtask release-targets)
targets=$(printf '%s\n' "$matrix" | cut -d ' ' -f 2 | sort -u)
# Each line is a Rust target triple with no whitespace.
# shellcheck disable=SC2086
rustup target add $targets
export CARGO_PROFILE_RELEASE_STRIP=symbols
export MACOSX_DEPLOYMENT_TARGET=13.0

while read -r platform target cpu binary; do
    flags=
    case "$target" in *-musl*) flags='-C target-feature=+crt-static' ;; esac
    if [ "$cpu" != - ]; then
        flags="$flags -C target-cpu=$cpu"
    fi
    if [ "$target" = armv5te-unknown-linux-musleabi ]; then
        # Zig lacks the Linux kernel-backed __sync intrinsics on pre-ARMv6.
        # Rust supplies the musl libc and startup objects; GCC supplies libgcc.
        CC_armv5te_unknown_linux_musleabi=arm-linux-gnueabi-gcc \
        CFLAGS_armv5te_unknown_linux_musleabi=-march=armv5te \
        CARGO_TARGET_ARMV5TE_UNKNOWN_LINUX_MUSLEABI_LINKER=arm-linux-gnueabi-gcc \
        RUSTFLAGS="$flags -C link-arg=-lgcc" \
            cargo build --locked --release -p deploy-client --target "$target"
    else
        RUSTFLAGS=$flags cargo zigbuild --locked --release -p deploy-client --target "$target"
    fi
    case "$platform" in windows-*) binary=$binary.exe ;; esac
    mkdir -p "$output/$platform"
    cp "${CARGO_TARGET_DIR:-target}/$target/release/$binary" "$output/$platform/$binary"
done <<EOF_MATRIX
$matrix
EOF_MATRIX
