#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Build the iOS app's Rust part (ios/rust) for the platform and configuration
# Xcode builds, and put libdevserial_ios.a where the app target links it from.
# Run by Xcode as a build phase; it sets PLATFORM_NAME, CONFIGURATION and
# BUILT_PRODUCTS_DIR.
set -euo pipefail

case "${PLATFORM_NAME:?}" in
  iphoneos) target=aarch64-apple-ios ;;
  iphonesimulator) target=aarch64-apple-ios-sim ;;
  *) echo "error: no Rust target for platform ${PLATFORM_NAME}" >&2; exit 1 ;;
esac
case "${CONFIGURATION:?}" in
  Release) profile=release; flag=--release ;;
  *) profile=debug; flag= ;;
esac

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
export PATH="${HOME}/.cargo/bin:${PATH}"

# Xcode's SDK settings are for the app; the build scripts of dependencies run
# on this Mac and must not see them.
env -u SDKROOT -u SDK_DIR -u PLATFORM_DIR -u LLVM_TARGET_TRIPLE_SUFFIX \
  cargo build --locked --manifest-path "${root}/ios/rust/Cargo.toml" --target "${target}" ${flag}

mkdir -p "${BUILT_PRODUCTS_DIR:?}"
cp -f "${root}/ios/rust/target/${target}/${profile}/libdevserial_ios.a" "${BUILT_PRODUCTS_DIR}/libdevserial_ios.a"
