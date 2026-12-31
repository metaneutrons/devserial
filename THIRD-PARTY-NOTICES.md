# Third-party notices

devserial is licensed under GPL-3.0-or-later. This file covers the third-party
works that are **embedded in the compiled binary** and therefore travel with
every copy of it. Their licences require their notices to be distributed
alongside them, which is what this file and the `licenses/` directory do.

Ordinary Rust dependencies are not listed here. They are linked rather than
embedded as data. Their licence texts are in
`licenses/THIRD-PARTY-LICENSES.txt`, which lists each licence text once with
the crates under it. I generate that file with `cargo-about` (configuration in
`about.toml` and `about.hbs`) at release time from `Cargo.lock`, so it matches
the dependencies of the binary it accompanies and is not committed. It sits
next to the other texts in `licenses/` and therefore travels with them. A
checkout has no copy until `cargo about generate` has run (see
[CONTRIBUTING.md](CONTRIBUTING.md)). `cargo deny check` tests every crate in the
dependency tree against the allow list in `deny.toml`, and CI runs
`cargo about generate --fail`, so a new dependency with a licence that neither
accepts fails the pull request. The one exception to the omission here is the
crate below, whose licence asks for a statement of where its source is.

## Font software

The GUI (`--features monitor`) includes JetBrains Mono and, on Linux and
Windows, Inter and Inter Mono. The macOS UI loads SF and SF Mono locally.
The fallback fonts come from the
`epaint_default_fonts` crate (0.38.1) and are compiled in through
`egui::FontDefinitions::default()`. The crate also ships `egui-icons.ttf`, a
subset of emoji-icon-font that holds only the five glyphs behind
`egui::special_emojis` (the Android, Windows and GitHub logos, the word `git`
and the Apple logo). It is bundled unconditionally and is under the licence of
emoji-icon-font.

| Typeface | Origin | Licence | Text |
| --- | --- | --- | --- |
| [Inter](https://github.com/google/fonts/tree/main/ofl/inter) | `resources/fonts/Inter.ttf` | OFL-1.1 | [licenses/Inter-OFL.txt](licenses/Inter-OFL.txt) |
| [Inter Mono v1.0.0-beta.2](https://github.com/lujstn/inter-mono/releases/tag/v1.0.0-beta.2) | `resources/fonts/InterMono-Regular.ttf` | OFL-1.1 | [licenses/InterMono-OFL.txt](licenses/InterMono-OFL.txt) |
| JetBrains Mono 2.305 | `resources/fonts/JetBrainsMono-Regular.ttf` | OFL-1.1 | [licenses/OFL-1.1.txt](licenses/OFL-1.1.txt) |
| Noto Emoji 1.05 | `epaint_default_fonts` | OFL-1.1 | [licenses/OFL-1.1.txt](licenses/OFL-1.1.txt) |
| Ubuntu Light 0.83 | `epaint_default_fonts` | UFL-1.0 | [licenses/UFL-1.0.txt](licenses/UFL-1.0.txt) |
| Hack 3.003 | `epaint_default_fonts` | MIT, over public-domain DejaVu and Bitstream Vera | [licenses/Hack.txt](licenses/Hack.txt) |
| emoji-icon-font 1.1 | `epaint_default_fonts` | MIT | [licenses/emoji-icon-font-MIT.txt](licenses/emoji-icon-font-MIT.txt) |
| egui-icons (subset of emoji-icon-font 1.1) | `epaint_default_fonts` | MIT, as emoji-icon-font | [licenses/emoji-icon-font-MIT.txt](licenses/emoji-icon-font-MIT.txt) |

Copyright, as stated by each work itself:

- JetBrains Mono: Copyright 2020 The JetBrains Mono Project Authors
  (<https://github.com/JetBrains/JetBrainsMono>)
- Noto Emoji: Copyright 2013 Google Inc. All Rights Reserved.
- Ubuntu Light: Copyright 2011 Canonical Ltd.
- Hack: Copyright (c) 2018 Source Foundry Authors / Copyright (c) 2003 by
  Bitstream, Inc. All Rights Reserved. The reserved font names are "Bitstream"
  and "Vera"; the DejaVu work the face builds on was committed to the public
  domain.
- emoji-icon-font: Copyright (c) 2014 John Slegers

OFL-1.1 and UFL-1.0 both carry a reserved-font-name clause. A modified copy of
one of these faces may not be distributed under its original name.

The four texts under `licenses/` that come from `epaint_default_fonts` are
byte for byte identical to the copies that crate 0.38.1 ships, and the font
versions in the table are those read from the font files of that release.

## Platform faces loaded at run time

On macOS the GUI prefers the system UI face and reads it from
`/System/Library/Fonts` at run time. Nothing is embedded or redistributed in
that case, so no notice applies.

## macOS application updater

The macOS application bundle includes Sparkle 2.10.0. Its complete licence,
including notices for bundled components, is in
`devserial.app/Contents/Resources/Sparkle-LICENSE`. The standalone CLI
archives do not include Sparkle.

## Software under the Mozilla Public License

The binary is built with `serialport` 4.10.1, which `espflash` uses to open the
serial port when it flashes an ESP device (`--features esp`, on by default).
It is under the Mozilla Public License 2.0, a licence that applies to its own
files and not to the program they are part of.

- The crate is used **unmodified**, as published on crates.io.
- Its Source Code Form is at <https://github.com/serialport/serialport-rs>
  and on crates.io as `serialport` 4.10.1. The licence text is at
  <https://mozilla.org/MPL/2.0/>.
- devserial is a Larger Work in the sense of section 3.3 of that licence and is
  distributed under GPL-3.0-or-later. The licence names the GPL among the
  licences a combination may be distributed under (section 1.12, which counts
  later versions of GPL-2.0), and the crate's files carry no notice that they
  are incompatible with them (section 1.5). Whoever receives the binary may
  therefore use the crate under either licence.


## USB serial protocol reference for iPadOS

The USB UART controls in `src/usb_protocol.rs` use the MIT-licensed
[usb-serial-for-android](https://github.com/mik3y/usb-serial-for-android/tree/18be5076eac9609e05fc6f8eb8364c4c97a34695)
drivers as a reference. Copyright 2011–2013 Google Inc., 2013 Mike Wakerly,
2014 Andreas Butti and 2020 Kai Morich. The [MIT licence](licenses/usb-serial-for-android-MIT.txt)
accompanies this distribution. See [protocol sources and implementation
notes](docs/usb-protocols.md) for individual file attribution. No Android
runtime or vendor binary driver is bundled.
