# Mac App Store build

The release workflow builds a second macOS bundle for the Mac App Store next to
the notarized one (job `macos-app-store`). It is the same program from the
same release archive. It differs in what the store takes over:

- it is for Apple silicon only: the binary is the `aarch64-apple-darwin` build
  alone, so the store offers it to no Intel Mac, and the script refuses an
  `--x86_64` binary for this variant. The notarized build stays universal;

- no `Sparkle.framework` and none of the `SU…` feed keys, because the store
  updates the app (the app shows no "Check for Updates…" item when the
  framework is absent);
- its bundle identifier is `cc.metaneutrons.devserial`, the App Store Connect
  record; the notarized build keeps `com.metaneutrons.devserial`, so existing
  installations keep their settings and privacy grants;
- `LSApplicationCategoryType` is `public.app-category.developer-tools`;
- both Apple store builds set `ITSAppUsesNonExemptEncryption` to `false`,
  matching the export compliance result recorded by App Store Connect for
  devserial 0.3.0 on both platforms. This covers the current standard
  SSH and TLS implementations with the French storefront disabled.
  Reassess the declaration before enabling France or changing encryption.
  If Apple requires a code, set `ITSAppUsesNonExemptEncryption` to `true`
  and include the approved `ITSEncryptionExportComplianceCode` for the
  applicable platform in the same build.
- it is signed with `resources/app-store.entitlements`, because the store
  requires the App Sandbox.

`scripts/release/make-macos-app.sh --variant app-store` assembles it and
refuses a Sparkle framework for this variant.
It compiles `resources/devserial.icon` into the bundle so the App Store build
uses the same layered Finder and Dock icon as the notarized application.

## Entitlements

| Entitlement | Why |
|---|---|
| `com.apple.security.app-sandbox` | required by the store |
| `com.apple.security.device.serial` | opening `/dev/cu.*` |
| `com.apple.security.device.usb` | USB devices the ESP tools work with |
| `com.apple.security.network.client` | SSH to other daemons, mDNS browsing |
| `com.apple.security.network.server` | HTTP interface, SSH server, mDNS announcement |
| `com.apple.security.files.user-selected.read-write` | the open, folder and save panels behind the Browse… buttons (firmware images, exports, transfer files) |

`device.usb` alone does not allow opening a serial port: a sandboxed `open` of
`/dev/cu.*` fails with `EPERM` until `device.serial` is present. I measured this
with a sandboxed test program on macOS 27.

The entitlements file must not contain XML comments; `codesign` rejects them
("AMFIUnserializeXML: syntax error").

I dropped `com.apple.security.files.bookmarks.app-scope`. Nothing stores a
security-scoped bookmark, so no access survives a launch, and the entitlement
had no code behind it.

## Picking files

The window has no typed-path fallback that works in the sandbox, so every path
field has a Browse… button (`platform::choose_path`, `devserial_choose_path` in
`resources/macos.m`) that shows an `NSOpenPanel` or `NSSavePanel`. The access a
panel grants belongs to the process that showed it, for the life of that
process. The flash dialog and the export dialog read and write in the window's
own process, so they use the picked path as it is. A path that was typed and
lies outside the container fails with a permission error, and the dialog then
says to use Browse….

I do not rely on the daemon inheriting that access. It is a child process, and
a file it has to read or write cannot be reached through a picked path. For
that case `src/staging.rs` copies an input into `<data dir>/staging/in/<unique>/`
and hands out an output directory under `staging/out/`, which both processes
share because it lies in the container. An output is moved to the picked
destination after the operation succeeded, and a leftover older than a day is
swept before the next transfer. The transfer dialog uses this: a file to send
is copied in first, and received files are moved into the folder that was
picked. A daemon on another machine gets the path as it was typed, since
neither the sandbox nor the container means anything there.

## Inside the sandbox

`HOME` is the app's container, `~/Library/Containers/cc.metaneutrons.devserial/Data`,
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

## Keys

The store build is the same binary as the other macOS builds. What differs is
decided at run time from `APP_SANDBOX_CONTAINER_ID`, which macOS sets for every
sandboxed process (`paths::in_app_sandbox`), not by a separate compilation:

- **The client key** goes to the app's own keychain, the data protection
  keychain in the access group of the app identifier, with the policy "after
  first unlock, this device only": it stays on this Mac, is not synchronized,
  and the daemon can read it once the user has logged in. That keychain
  belongs to the app, not to one build, so macOS shows no dialog, and every
  surface uses it without `DEVSERIAL_SSH_KEYCHAIN`. A key file in the
  container still wins, as everywhere.
- **No agent and no `~/.ssh`**: both lie outside the container, so the client
  offers only devserial's own key there. A key that is already set up
  elsewhere is not used; the store build pairs with its own key.
- **Host key, allowed keys, `known_hosts`** stay files in the container. Since
  macOS 14 another process cannot read the container without the user's
  consent; I saw `Operation not permitted` from a terminal on macOS 27.

Tested on 13 December 2026 with a build signed with a development profile
for this Mac: `devserial remote key` made the key in the app's keychain, read
the same key back on the second run, wrote no key file, and left the login
keychain untouched.

## Network

Both variants carry `NSLocalNetworkUsageDescription` and `NSBonjourServices`
(`_devserial._tcp`). macOS asks the user once before the app reaches devices on
the local network; without the description it refuses without asking. In the
store build, `network.client` allows outgoing connections (SSH to another
daemon, mDNS queries) and `network.server` allows listening (HTTP interface,
SSH server, mDNS announcement). The application firewall may still ask the
user once whether to accept incoming connections.

The automated check of App Review does not see the listening code and
rejected 0.2.23 for `network.server`. The entitlement is needed, so the answer
was a reply and the same text under App Review Information: the daemon's SSH
server is how the iPhone and iPad app, which has no serial ports of its own,
and other machines reach the Mac's ports; the HTTP interface (the REST button
in the status bar) listens on `127.0.0.1:9600` by default for scripts and
agents; and the daemon announces itself as `_devserial._tcp` over Bonjour.

## Private API

The same review found `_CGSSetWindowBackgroundBlurRadius`. winit 0.30.13
calls it for every window, so devserial builds against a patched copy in
`vendor/winit` (see `vendor/README.md`). The store job fails when `nm -u`
lists a private `CGS` or `SLS` function in the binary.

## Signing and upload

The job then signs the bundle for the store and uploads it. Everything it needs
lives in the GitHub environment `app-store`:

| Name | Kind | Content |
|---|---|---|
| `MAS_CERT_P12_BASE64`, `MAS_CERT_PASSWORD` | secret | P12 with exactly one Apple Distribution and one 3rd Party Mac Developer Installer identity, both current; the release stops if a name occurs twice |
| `MAS_PROVISIONING_PROFILE_BASE64` | secret | Mac App Store profile for `cc.metaneutrons.devserial` |
| `APPLE_API_KEY_CONTENT` | secret | App Store Connect API key |
| `APPLE_API_KEY`, `APPLE_API_ISSUER`, `APPLE_TEAM_ID` | variable | key id, issuer, team |

1. The profile is embedded as `Contents/embedded.provisionprofile` after a check
   that it grants exactly this team and bundle identifier.
2. The bundle is signed with the Apple Distribution identity. The entitlements
   are `resources/app-store.entitlements` plus `com.apple.application-identifier`
   and `com.apple.developer.team-identifier`; those two only hold together with
   the profile, so the ad hoc sandbox test before runs without them.
3. `productbuild` wraps it into an installer package signed with the 3rd Party
   Mac Developer Installer identity.
4. `altool` validates and uploads the package. The build then appears in
   TestFlight. Submitting it for review stays a manual step in App Store
   Connect. Only stable releases are uploaded.

Cargo, both lockfiles and the iOS project must agree on the marketing
version. Store builds use 100 plus the release workflow run number on both
platforms. The direct macOS download keeps its semantic Sparkle version.

## Not done yet

- The first upload and the review. Whether Apple accepts the device and server
  entitlements without questions shows only there.
- The profile expires on 8 June 2027, together with the Apple Distribution
  certificate. Both have to be renewed and the secrets replaced before then.
