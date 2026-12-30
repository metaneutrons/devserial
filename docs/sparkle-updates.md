# macOS app updates

The notarized `devserial.app` supports macOS 12 or newer and embeds Sparkle
2.10.0. The CLI archives and Homebrew formula do not contain Sparkle.

New builds embed `https://updates.metaneutrons.cc/devserial/appcast.xml` in `SUFeedURL`.
Older builds continue to poll `https://devserial.metaneutrons.cc/appcast.xml`.
Both serve the same object from the `devserial-updates` R2 bucket. Keep the
original feed and all archive URLs available indefinitely. After an older app
installs a new build, Sparkle reads the new URL from that build. The publisher
preserves historical enclosures and checks both public paths before promotion.
The site repository contains the scoped Cloudflare routes and Vercel fallbacks.

The release job downloads a SHA-256-pinned Sparkle distribution, embeds the
framework, signs its nested helpers and the outer app, then notarizes and
staples the bundle.
The update payload is the exact notarized `.app.zip` also staged on GitHub.

`publish-sparkle` runs after GitHub staging and the Homebrew and AUR channels,
before the release is promoted to Latest. It signs that ZIP with the dedicated
Sparkle Ed25519 key, verifies the signature against `SUPublicEDKey` in the
bundle, and rejects a corrupted-byte probe. Before announcing the update, it downloads
the public versioned GitHub release asset and compares its SHA-256 with the
signed ZIP. Only appcast.xml is written to R2, using a conditional write.
Both public feeds and the GitHub download are checked again afterwards.
Keep the versioned assets public even after a newer release is promoted. Re-running an identical
release is idempotent; a conflicting or older release is rejected. A failed
Sparkle publication prevents Latest promotion.

The protected `release-sparkle` GitHub environment accepts only
`devserial-v*` tags. It contains `SPARKLE_ED_PRIVATE_KEY` (the original
Sparkle-exported base64 seed), plus `R2_ACCESS_KEY_ID` and
`R2_SECRET_ACCESS_KEY` from a token scoped to this bucket. These values are
never committed. The private Sparkle key is backed up offline; retain it for
all future updates of installed versions. Rotating the key requires a
separately qualified transition release.

The feed is first created with the first Sparkle-enabled stable release; an
empty bucket therefore returns HTTP 404 before that release. Do not publish a
manual feed entry or replace a signed archive to recover a failed release.
Repair the cause and rerun the same immutable release workflow.
