# Contributing

## The one command before you push

```bash
just check
```

That runs the same three gates CI runs: `cargo fmt --check`, clippy over all
targets and features with warnings denied, and the test suite with all features.
CI runs those same tests through `cargo nextest`, one process per test; the test
set is identical. If `just check` passes locally it passes in CI, apart from the
platform matrix and the per-feature-set clippy runs.

The toolchain is not your choice: [rust-toolchain.toml](rust-toolchain.toml)
pins it and rustup installs that version automatically, locally and in CI.

One further gate is CI only because it needs the network:

```bash
just audit          # cargo deny check: advisories, licences, duplicates, registries
```

## Commit messages

[Conventional Commits](https://www.conventionalcommits.org), without exception.
release-please derives the next version and the changelog from the commit types,
so a message outside the scheme produces a wrong version or a missing changelog
entry.

Allowed types: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`,
`build`, `ci`, `chore`, `revert`. The scope is optional and lowercase. The
subject line is at most 100 characters.

A breaking change gets a `!` after the type and a `BREAKING CHANGE:` paragraph
in the body.

**The pull request title matters more than the individual commits.** Merges are
squashes, and the PR title becomes the subject line on `main`, which is what
release-please reads. The messages of individual commits on a feature branch are
discarded by the squash.

**English, everywhere a message is kept.** Commit subjects and bodies, pull
request titles and bodies, branch names, changelog entries and release notes.
The repository is the audience, not the author. A subject is frozen the moment
it is pushed, and correcting it later means rewriting history, which moves every
later commit, re-points every tag and breaks every changelog link.

**One pull request carries changes of one kind.** The squash subject decides the
changelog rubric, so a `feat` subject files a fix that travelled with it under
Features, where nobody looks for it. Split the work and merge the parts one
after the other.

No AI attribution trailers. Specifically no `Co-authored-by:` naming Claude or
Anthropic, no `Generated with Claude Code` line and no `noreply@anthropic.com`
as author or committer. A real human co-author is welcome.

## Plans for substantial changes

A feature that needs several independently reviewable pull requests gets a plan
in `docs/plans/`, an epic issue as its entry point and one issue per milestone.
The plan owns the requirements and the acceptance criteria; the issues own the
execution state. Neither duplicates the other, and a requirement changes through
a reviewed change to the plan rather than through an edit to an issue.

One bounded fix or a small feature needs only an issue and a pull request.

## Branches

`<type>/<short-description>`, with the same types as the commit messages, for
example `fix/daemon-stop-signal` or `refactor/audit-remediation`. Work goes
through a pull request; `main` is not a branch to commit to directly.

## Hooks

```bash
brew install lefthook gitleaks
just setup
```

`just setup` refuses to continue if either binary is missing, then runs
`lefthook install`. The configuration is [lefthook.yml](lefthook.yml) and the
checks themselves are three POSIX shell scripts under `scripts/hooks/`, so they
also work under `core.hooksPath` or husky if you prefer a different manager.

| Hook | Runs | Measured |
| --- | --- | --- |
| `commit-msg` | Conventional Commits, subject length, no AI attribution trailer | under 100 ms |
| `pre-commit` | branch and file-size guards, `gitleaks --staged`, `cargo fmt --check` on staged Rust files | 0.06 s |
| `pre-push` | `gitleaks` over the commits being pushed, `cargo clippy --all-targets -- -D warnings` | 5.9 s |

Two deliberate omissions. `cargo nextest` is configured in `pre-push` but
skipped: the run itself takes 3 seconds, the test-profile rebuild it needs takes
23, and together with clippy that would put the hook at the 30 second budget
with no margin. The tests run in CI on three operating systems instead.
`cargo deny check` needs the network and is CI only.

The `pre-push` secret scan is deliberately incremental. It scans `@{upstream}..HEAD`,
so a secret already in pushed history does not block you forever; the full
history scan runs in CI on every pull request.

Two documented ways out, so nobody reaches for `--no-verify`:

- `ALLOW_COMMIT_ON_DEFAULT=1 git commit …` to commit on the default branch
- `MAX_STAGED_BYTES=<bytes> git commit …` to stage something above 5 MiB.
  Consider whether the file belongs in git first.

`git commit --no-verify` bypasses the hooks and buys nothing: everything a hook
checks is checked again in CI, so the only result is a later and slower failure.

## What runs where

| Gate | Local hook | CI |
| --- | --- | --- |
| `cargo fmt --check` | pre-commit, staged files | yes |
| clippy with warnings denied | pre-push | yes, eight feature and platform cells |
| tests via `cargo nextest` | configured, skipped | yes, three operating systems |
| line coverage, floor 50% | no | yes, on the all-features cell |
| documentation with warnings denied | no | yes |
| `cargo deny check` | no | yes |
| secret scan | pre-commit staged, pre-push incremental | yes, full history |
| Conventional Commits | commit-msg, per commit | yes, on the pull request title |
| `lefthook validate` | no | yes |

Full test matrices, coverage thresholds and anything needing the network belong
in CI, not in a hook. A hook that needs the network fails on a train and teaches
people to bypass it.

## Code

Match the surrounding code. Two rules are worth stating because they are load
bearing rather than stylistic:

- `engine.rs` is the only place operations are carried out. The CLI, the daemon,
  the MCP server, the GUI and the TUI are transports over the vocabulary in
  `protocol.rs` and contain no operation logic. That is what keeps their
  behaviour identical.
- Facts live in exactly one module. Paths and file names in `paths.rs`, serial
  parameters in `serial_params.rs`, hex in `hex.rs`, export formats in
  `export.rs`, platform IPC in `transport.rs`. A second copy of one of these is
  a defect even when both copies agree today.

Clippy runs with `pedantic`, `nursery` and `cargo` at `deny`. A blanket
`#![allow(clippy::pedantic)]` in a source file is not an acceptable answer; if a
lint genuinely does not fit, the exception goes into `[lints.clippy]` in
`Cargo.toml` with a comment saying why.

## Contribution licence

You license your contributions to everyone under
[Apache-2.0](licenses/Apache-2.0.txt) and retain your copyright. Apache-2.0
allows reuse under its terms, including in proprietary products. The project
as a whole is distributed under [GPL-3.0-or-later](LICENSE).

Read the full [English Contribution Licence](CONTRIBUTION-LICENSE.md) and the
[German version](CONTRIBUTION-LICENSE.de.md) before submitting code.

1. As an external pull request author, commit author, or named co-author,
   post the exact declaration as an unedited top-level comment from your own
   GitHub account.

   `I accept CONTRIBUTION-LICENSE v1 and license my contribution to this pull request under Apache-2.0.`

2. Sign off on every commit containing your material using `git commit -s`.
   Every named co-author adds a matching `Signed-off-by:` trailer. Use an
   email address GitHub links to your account for the commit or co-author
   trailer. If the check reports an unlinked author, correct the attribution
   and push again.
3. Identify third-party and AI-assisted material, including applicable sources
   and licences. Obtain permission for employer-owned or confidential material
   before submission.

GitHub requires the `contribution-licence/v1` status to pass before merging into
`main`. The check runs on pull request updates and when comments are posted,
edited, or deleted. To fix a typo in a declaration, post a fresh comment.
The check verifies GitHub's author attribution and reports on the current
pull request head. Use a unique head commit for each open pull request.
The project owner and approved project bots are exempt for their own work on
same-repository pull requests. External authors on those pull requests still
need their own declarations and sign-offs.

For distributions that include Apache-2.0 contributions, include the
[Apache-2.0 licence text](licenses/Apache-2.0.txt) and preserve applicable
notices as required by section 4 of that licence.

## Embedded assets

An embedded asset with its own licence goes into
[THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md), its licence text into
`licenses/`, and both into every packaging channel. `deny.toml` needs the
licence in its allow list as well.

The macOS bundle icon is authored in `resources/devserial.icon`. The bundle
script compiles it with Apple's `actool` for both the notarized and App Store
variants, which supplies the asset catalog, the `.icns` fallback and the icon
keys in `Info.plist`. Other platforms and standalone macOS development runs
continue to use the embedded PNG at runtime.

## Licences of Rust dependencies

The licence texts of the crates linked into a release are generated, not
committed. `about.toml` lists the accepted licences and the released targets,
`about.hbs` is the template, and the release workflow writes the result to
`licenses/THIRD-PARTY-LICENSES.txt` (git-ignored), from where every package
takes it. When `deny.toml` gains a licence, add it to `accepted` in
`about.toml` as well. CI runs the generation with `--fail`, so a dependency
with an unaccepted licence, or with no licence text that `cargo-about` can
find, fails the pull request. To generate the file locally (needed for
`scripts/release/make-macos-app.sh` and `build-deb.sh`):

```sh
cargo install --locked cargo-about --features cli
cargo about generate --locked --fail --no-default-features --features full \
  --output-file licenses/THIRD-PARTY-LICENSES.txt about.hbs
```

The iOS library has its own lock file, so its text comes from a second run
with `--manifest-path ios/rust/Cargo.toml`. Where a crate's licence file is not
detected correctly, add a `clarify` entry to `about.toml` only after reading
the licence from the crate's own files.
