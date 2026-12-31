#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Exercise the exact DriverKit filter without an SDK, entitlements or hardware.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
"${CXX:-c++}" -std=c++17 -Wall -Wextra -Werror -c usb-control.cpp -o "$tmp/filter.o"
rustc --edition 2024 --test usb-control.rs -C "link-arg=$tmp/filter.o" -o "$tmp/test"
"$tmp/test"
