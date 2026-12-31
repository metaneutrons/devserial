#!/bin/bash
set -euo pipefail
out=$1
case "$2" in
  aarch64) arch=arm64 ;;
  x86_64) arch=x86_64 ;;
  *) echo "Unsupported macOS architecture: $2" >&2; exit 1 ;;
esac
swiftc=$(xcrun --find swiftc)
toolchain=$(dirname "$(dirname "$swiftc")")
sdk=$(xcrun --sdk macosx --show-sdk-path)
flags=(-Onone)
if [[ $3 == release ]]; then flags=(-O); fi
"$swiftc" -swift-version 5 -parse-as-library -whole-module-optimization \
    -module-name devserialUI -target "$arch-apple-macosx12.0" -sdk "$sdk" \
    -import-objc-header apple/Monitor.h -emit-object apple/*.swift \
    "${flags[@]}" -o "$out/Monitor.o"
xcrun libtool -static -o "$out/libMonitorUI.a" "$out/Monitor.o"
echo "cargo:rustc-link-search=native=$out"
echo "cargo:rustc-link-search=native=$toolchain/lib/swift/macosx"
echo "cargo:rustc-link-search=native=$sdk/usr/lib/swift"
echo 'cargo:rustc-link-lib=static=MonitorUI'
echo 'cargo:rustc-link-lib=framework=SwiftUI'
echo 'cargo:rustc-link-lib=framework=AppKit'
echo 'cargo:rustc-link-arg=-Wl,-rpath,/usr/lib/swift'
