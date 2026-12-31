#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Fabian Schmieder
#
# Assemble devserial.app from the two macOS release binaries.
#
# The bundle carries the same program as the archives, fused into one universal
# binary. Launched from the Finder it gets no command and no terminal on stdin;
# src/cli/mod.rs recognises the bundle by its own path and opens the GUI instead
# of starting an MCP server nobody can see.
#
# This script only builds the tree. Signing, notarization and stapling happen in
# the release workflow, which has the credentials; the result of this script is
# their input and is deliberately reproducible on its own.
#
# Two variants share everything but the updater:
#   direct     the notarized download. Embeds Sparkle when --sparkle-framework
#              is given and carries the feed keys Sparkle reads.
#   app-store  the Mac App Store build. The store updates it, so it carries no
#              Sparkle.framework and no feed keys; it gets the App Store category
#              and is meant to be signed with resources/app-store.entitlements.
#              It is for Apple silicon only: it takes --arm64 and refuses
#              --x86_64, so the store offers it to no Intel Mac.
#
# Usage:
#   make-macos-app.sh --version 1.2.3 [--variant direct] \
#                     --arm64 path/to/devserial --x86_64 path/to/devserial \
#                     --output-dir dist
#   make-macos-app.sh --version 1.2.3 --variant app-store \
#                     --arm64 path/to/devserial --output-dir dist
#
# Produces "$output_dir/devserial.app".

set -euo pipefail

# The direct build keeps the identifier existing installations carry, so their
# settings, keychain items and privacy grants survive updates. The store build
# is a separate app record in App Store Connect with its own identifier.
DIRECT_BUNDLE_ID="com.metaneutrons.devserial"
STORE_BUNDLE_ID="cc.metaneutrons.devserial"
MIN_MACOS="12.0"

die() { printf '%s\n' "$*" >&2; exit 1; }

version=""; arm64_bin=""; x86_64_bin=""; output_dir=""; sparkle_framework=""; variant="direct"
while [[ $# -gt 0 ]]; do
  case "$1" in
    --version)    version=${2:?}; shift 2 ;;
    --arm64)      arm64_bin=${2:?}; shift 2 ;;
    --x86_64)     x86_64_bin=${2:?}; shift 2 ;;
    --output-dir) output_dir=${2:?}; shift 2 ;;
    --sparkle-framework) sparkle_framework=${2:?}; shift 2 ;;
    --variant)    variant=${2:?}; shift 2 ;;
    *) die "unknown argument: $1" ;;
  esac
done

[[ -n "$version" ]]    || die "--version is required"
[[ -n "$output_dir" ]] || die "--output-dir is required"
[[ -f "$arm64_bin" ]]  || die "--arm64 does not name a file: $arm64_bin"
case "$variant" in
  direct)
    bundle_id=$DIRECT_BUNDLE_ID
    archs=(arm64 x86_64)
    [[ -f "$x86_64_bin" ]] || die "--x86_64 does not name a file: $x86_64_bin"
    ;;
  app-store)
    bundle_id=$STORE_BUNDLE_ID
    archs=(arm64)
    [[ -z "$x86_64_bin" ]] || die "the app-store variant is for Apple silicon only"
    # The store forbids an app that replaces its own code, and Sparkle would
    # find no feed keys in this bundle anyway.
    [[ -z "$sparkle_framework" ]] || die "the app-store variant cannot embed Sparkle"
    ;;
  *) die "--variant must be direct or app-store, not: $variant" ;;
esac

# CFBundleShortVersionString takes at most three dot-separated numbers, so a
# prerelease suffix has to come off. The full tag stays the release identity
# everywhere else; here it would make the bundle unreadable to Launch Services.
short_version=${version%%-*}
build_number="$short_version"
if [[ "$variant" == app-store ]]; then
  build_number=${APP_STORE_BUILD_NUMBER:-$short_version}
  [[ "$build_number" =~ ^[0-9]+(\.[0-9]+){0,2}$ ]] || die "Invalid App Store build number"
fi
[[ "$short_version" =~ ^[0-9]+(\.[0-9]+){0,2}$ ]] \
  || die "cannot derive CFBundleShortVersionString from '$version'"

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/../.." && pwd -P)
icon_source="$repo_root/resources/devserial.icon"
[[ -f "$icon_source/icon.json" ]] || die "the Icon Composer source is missing: $icon_source"

app="$output_dir/devserial.app"
rm -rf -- "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
if [[ -n "$sparkle_framework" ]]; then
  [[ -d "$sparkle_framework" ]] || die "Sparkle.framework is missing: $sparkle_framework"
  mkdir -p "$app/Contents/Frameworks"
  ditto "$sparkle_framework" "$app/Contents/Frameworks/Sparkle.framework"
  [[ -f "$(dirname "$sparkle_framework")/Sparkle-LICENSE" ]] \
    || die 'Sparkle licence is missing'
  cp "$(dirname "$sparkle_framework")/Sparkle-LICENSE" \
    "$app/Contents/Resources/Sparkle-LICENSE"
fi

# One universal binary, not two bundles. `lipo` discards the per-architecture
# ad-hoc signature the linker applied, so the result is unsigned here and gets
# its Developer ID signature in the workflow.
if [[ "$variant" == direct ]]; then
  lipo -create -output "$app/Contents/MacOS/devserial" "$arm64_bin" "$x86_64_bin"
else
  lipo -create -output "$app/Contents/MacOS/devserial" "$arm64_bin"
fi
chmod 0755 "$app/Contents/MacOS/devserial"

# Compile the layered Icon Composer source for both distribution variants.
# actool writes the native asset catalog, an .icns compatibility fallback and
# the plist keys that name the icon in the bundle.
for catalog in "$repo_root"/apple/Localizable.xcstrings "$repo_root"/resources/InfoPlist.xcstrings; do
  xcrun xcstringstool compile "$catalog" --output-directory "$app/Contents/Resources"
done
icon_info=$(mktemp "${TMPDIR:-/tmp}/devserial-icon.XXXXXX")
trap 'rm -f -- "$icon_info"' EXIT
xcrun actool "$icon_source" --compile "$app/Contents/Resources" \
  --platform macosx --minimum-deployment-target "$MIN_MACOS" \
  --app-icon devserial --output-partial-info-plist "$icon_info" \
  --output-format human-readable-text
[[ -s "$app/Contents/Resources/Assets.car" ]] || die 'actool did not write Assets.car'
[[ -s "$app/Contents/Resources/devserial.icns" ]] || die 'actool did not write devserial.icns'

# The licence, the notices of the bundled third-party software and the full
# licence texts they refer to travel with the app, as in the archives.
for notice in LICENSE THIRD-PARTY-NOTICES.md; do
  [[ -f "$repo_root/$notice" ]] || die "$notice is missing"
  cp "$repo_root/$notice" "$app/Contents/Resources/$notice"
  chmod 0644 "$app/Contents/Resources/$notice"
done
[[ -d "$repo_root/licenses" ]] || die 'the licenses directory is missing'
# The licence texts of the Rust crates are generated, not committed (see
# about.toml). Without them the bundle would ship binaries that need them and
# carry none.
[[ -f "$repo_root/licenses/THIRD-PARTY-LICENSES.txt" ]] \
  || die 'licenses/THIRD-PARTY-LICENSES.txt is missing, generate it with: cargo about generate --locked --fail --no-default-features --features full --output-file licenses/THIRD-PARTY-LICENSES.txt about.hbs'
mkdir -p "$app/Contents/Resources/licenses"
for text in "$repo_root"/licenses/*.txt; do
  [[ -f "$text" ]] || die 'the licenses directory holds no texts'
  cp "$text" "$app/Contents/Resources/licenses/"
  chmod 0644 "$app/Contents/Resources/licenses/$(basename -- "$text")"
done

# The only keys in which the variants differ.
if [[ "$variant" == direct ]]; then
  variant_keys='	<key>SUFeedURL</key>
	<string>https://updates.metaneutrons.cc/devserial/appcast.xml</string>
	<key>SUPublicEDKey</key>
	<string>FrwLhvSMcMvuRFsyivyt5Vf59lVHekpT9NRaY8iRyAQ=</string>
	<key>SUEnableAutomaticChecks</key>
	<true/>
	<key>SUScheduledCheckInterval</key>
	<integer>86400</integer>
'
else
  variant_keys='	<key>LSApplicationCategoryType</key>
	<string>public.app-category.developer-tools</string>
	<key>ITSAppUsesNonExemptEncryption</key>
	<false/>
'
fi

cat > "$app/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleDevelopmentRegion</key>
	<string>en</string>
	<key>CFBundleExecutable</key>
	<string>devserial</string>
	<key>CFBundleIdentifier</key>
	<string>${bundle_id}</string>
	<key>CFBundleInfoDictionaryVersion</key>
	<string>6.0</string>
	<key>CFBundleName</key>
	<string>devserial</string>
	<key>CFBundlePackageType</key>
	<string>APPL</string>
	<key>CFBundleShortVersionString</key>
	<string>${short_version}</string>
	<key>CFBundleVersion</key>
	<string>${build_number}</string>
	<key>LSMinimumSystemVersion</key>
	<string>${MIN_MACOS}</string>
	<key>NSHighResolutionCapable</key>
	<true/>
	<key>NSLocalNetworkUsageDescription</key>
	<string>devserial finds other devserial daemons on your network and lets them reach the serial ports on this Mac.</string>
	<key>NSBonjourServices</key>
	<array>
		<string>_devserial._tcp</string>
	</array>
${variant_keys}	<key>NSHumanReadableCopyright</key>
	<string>Copyright (C) 2026 Fabian Schmieder. GPL-3.0-or-later.</string>
</dict>
</plist>
PLIST
chmod 0644 "$app/Contents/Info.plist"
/usr/libexec/PlistBuddy -c "Merge '$icon_info'" "$app/Contents/Info.plist"

# What is claimed above has to hold for the tree that was just written.
plutil -lint "$app/Contents/Info.plist" >/dev/null
icon_name=$(/usr/libexec/PlistBuddy -c 'Print :CFBundleIconName' "$app/Contents/Info.plist")
[[ "$icon_name" == devserial ]] || die "the bundle names the wrong icon: $icon_name"
if [[ "$variant" == app-store ]]; then
  [[ ! -e "$app/Contents/Frameworks" ]] || die "the app-store bundle must not carry frameworks"
  ! grep -q '<key>SU' "$app/Contents/Info.plist" \
    || die "the app-store bundle must not carry Sparkle keys"
fi
present=$(lipo -archs "$app/Contents/MacOS/devserial" | tr ' ' '\n' | sort | xargs)
[[ "$present" == "$(printf '%s\n' "${archs[@]}" | sort | xargs)" ]] \
  || die "the binary has the architectures '$present', expected '${archs[*]}'"
"$app/Contents/MacOS/devserial" --version >/dev/null

printf '%s\n' "$app"
