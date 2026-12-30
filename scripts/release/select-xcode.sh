#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# The xcode-27 runner can default to an older toolchain.
set -euo pipefail

export DEVELOPER_DIR=/Applications/Xcode_27.3.app/Contents/Developer
version=$(xcodebuild -version)
sdk=$(xcrun --sdk iphoneos --show-sdk-version)
printf '%s\niOS SDK %s\n' "$version" "$sdk"
if [[ "$version" != $'Xcode 27.3\nBuild version 27C47' || "$sdk" != 27.3 ]]; then
  echo '::error::Expected stable Xcode 27.3 (27C47) with the iOS 27.3 SDK'
  exit 1
fi
printf 'DEVELOPER_DIR=%s\nIOS_SDK_NAME=iphoneos%s\n' "$DEVELOPER_DIR" "$sdk" >> "$GITHUB_ENV"
