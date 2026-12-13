# Mac App Store build

The release workflow builds a second macOS bundle for the Mac App Store next to
the notarized one (job `macos-app-store`). It is the same universal program
from the same archives. It differs in what the store takes over:

- no `Sparkle.framework` and none of the `SU…` feed keys, because the store
  updates the app (the app shows no "Check for Updates…" item when the
  framework is absent);
- `LSApplicationCategoryType` is `public.app-category.developer-tools`;
- it is signed with `resources/app-store.entitlements`, because the store
  requires the App Sandbox.

`scripts/release/make-macos-app.sh --variant app-store` assembles it and
refuses a Sparkle framework for this variant.

## Entitlements

| Entitlement | Why |
|---|---|
| `com.apple.security.app-sandbox` | required by the store |
| `com.apple.security.device.serial` | opening `/dev/cu.*` |
| `com.apple.security.device.usb` | USB devices the ESP tools work with |
| `com.apple.security.network.client` | SSH to other daemons, mDNS browsing |
| `com.apple.security.network.server` | HTTP interface, SSH server, mDNS announcement |
| `com.apple.security.files.user-selected.read-write` | firmware, exports and flash backups the user picks |
| `com.apple.security.files.bookmarks.app-scope` | keeping access to a picked folder across launches |

`device.usb` alone does not allow opening a serial port: a sandboxed `open` of
`/dev/cu.*` fails with `EPERM` until `device.serial` is present. I measured this
with a sandboxed test program on macOS 27.

The entitlements file must not contain XML comments; `codesign` rejects them
("AMFIUnserializeXML: syntax error").

## Inside the sandbox

`HOME` is the app's container, `~/Library/Containers/com.metaneutrons.devserial/Data`,
and macOS sets `APP_SANDBOX_CONTAINER_ID`. Data and configuration land in the
container. The daemon socket sits at the container root (`devserial.sock`),
because the usual path under `Library/Application Support` is longer than the
103 bytes a Unix socket path may have. The daemon is the same executable and
runs in the same sandbox.

What the sandbox changes for users of this build:

- The Homebrew CLI and the store app run separate daemons with separate data.
- A file named by path in the CLI or by an MCP client is reachable only inside
  the container or after the user picked it in a dialog.
- The `ssh-agent` socket lies outside the container.

## Not done yet

- Signing with the Apple Distribution identity and the embedded provisioning
  profile, packaging with `productbuild` and the Mac Installer Distribution
  identity, and the upload to App Store Connect. The job builds and checks the
  bundle and keeps it as a workflow artifact, not as a release asset.
- `NSLocalNetworkUsageDescription` and `NSBonjourServices` for the mDNS
  discovery, in both variants, once discovery is in `main`.
