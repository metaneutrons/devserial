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
- `ITSAppUsesNonExemptEncryption` is `true`: devserial brings its own SSH
  implementation with standard algorithms instead of the encryption of iOS and
  macOS. Apple's export compliance table asks such an app to upload a French
  encryption declaration in App Store Connect when it is sold in France. Once
  Apple has approved that documentation it issues a key, which goes into
  `ITSEncryptionExportComplianceCode` (iOS: `ios/project.yml`, macOS:
  `scripts/release/make-macos-app.sh`) so builds stop asking the export
  question;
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

## Signing and upload

The job then signs the bundle for the store and uploads it. Everything it needs
lives in the GitHub environment `app-store`:

| Name | Kind | Content |
|---|---|---|
| `MAS_CERT_P12_BASE64`, `MAS_CERT_PASSWORD` | secret | P12 with exactly one Apple Distribution and one 3rd Party Mac Developer Installer identity, both current; the release stops if a name occurs twice |
| `MAS_PROVISIONING_PROFILE_BASE64` | secret | Mac App Store profile for `cc.metaneutrons.devserial` |
| `APPLE_API_KEY_CONTENT` | secret | App Store Connect API key |
| `APPLE_API_KEY`, `APPLE_API_ISSUER`, `APPLE_TEAM_ID`, `ASC_APP_ID` | variable | key id, issuer, team, app record |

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
   Connect. A prerelease is signed and packaged but not uploaded, because it
   would take the build number of the release after it.

The steps 1 to 3 and the validation passed locally with the 0.2.20 archives
(13 December 2026). The upload itself first runs with the next release.

## Not done yet

- The first upload and the review. Whether Apple accepts the device and server
  entitlements without questions shows only there.
- The profile expires on 8 June 2027, together with the Apple Distribution
  certificate. Both have to be renewed and the secrets replaced before then.
