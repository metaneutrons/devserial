<p align="center">
  <img src="resources/icon-512.png" width="128" height="128" alt="devserial icon" />
</p>

<h1 align="center">devserial</h1>

<p align="center">
  <strong>Serial terminal with SQLite-buffered output and CLI, TUI, GUI, REST and MCP. One binary to rule them all. ;)</strong>
</p>

<p align="center">
  <a href="https://github.com/metaneutrons/devserial/actions/workflows/ci.yml?query=branch%3Amain"><img src="https://img.shields.io/github/actions/workflow/status/metaneutrons/devserial/ci.yml?branch=main&amp;event=push&amp;label=ci&amp;logo=github" alt="CI status on main" /></a>
  <a href="https://github.com/metaneutrons/devserial/releases/latest"><img src="https://img.shields.io/github/v/release/metaneutrons/devserial?label=release&amp;color=blue&amp;logo=github" alt="Latest release" /></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0--or--later-blue" alt="License: GPL-3.0-or-later" /></a>
  <img src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-lightgrey" alt="Platforms: macOS, Linux, Windows" />
  <a href="https://modelcontextprotocol.io"><img src="https://img.shields.io/badge/MCP-server-6f4ee8" alt="Model Context Protocol server" /></a>
</p>

---

## What it is

A serial terminal usually forgets everything the moment you close it, and only the person sitting in front of it can read it. `devserial` captures the port into a SQLite database instead, then hands that capture to whoever needs it.

Every line is written with a nanosecond timestamp. Four front ends read from the same capture and drive the same hardware.

| Front end | For | Started with |
|-----------|-----|--------------|
| MCP server | AI agents over stdio | `devserial mcp`, or automatically when stdin is a pipe |
| CLI | scripts and shells | `devserial read`, `devserial write`, … |
| GUI monitor | interactive work on the desktop | `devserial`, or `devserial monitor PORT` |
| TUI monitor | interactive work over SSH | `devserial tui PORT` |

**The daemon holds every port.** A serial port can be opened once, so there is one holder and everything else talks to it. `devserial monitor PORT` and `devserial tui PORT` start the daemon if it is not running, ask it to open the line, then read the capture and send their actions back to it, exactly as the CLI and the MCP server do. One consequence worth knowing: closing a monitor does not stop the capture. The daemon keeps reading, and opening the monitor again continues the same log. `devserial close PORT` is what releases the hardware.

Unplugging a device does not lose the log, and reconnecting resumes into the same buffer.

---

## Quick start

```bash
# What is connected?
devserial list

# Start capturing. The daemon starts itself.
devserial open /dev/ttyUSB0 --baud 115200

# Watch it live, or read the last 50 lines
devserial read /dev/ttyUSB0 --follow
devserial read /dev/ttyUSB0 --tail 50

# Ask a question of the whole history
devserial search /dev/ttyUSB0 "Guru Meditation"
```

The port stays open and keeps recording after the command returns. Reboot the device, flash it, close your laptop lid: the buffer keeps growing, and it survives a daemon restart.

---

## Installation

### macOS

The command line tool:

```bash
brew install metaneutrons/tap/devserial
```

The graphical monitor as an application, signed and notarized by Apple:

```bash
brew install --cask metaneutrons/tap/devserial-app
```

Two packages because they are two things. The formula puts `devserial` on your
`PATH`; the cask puts `devserial.app` in `/Applications`, where double-clicking
it opens the port manager instead of an MCP server. They can be installed side
by side, and the bundle carries the same program as the archives, fused into one
universal binary.

The app requires macOS 12 or newer. Its native app menu includes **Check for
Updates…**. Sparkle checks the
[macOS update feed](https://updates.metaneutrons.cc/devserial/appcast.xml)
daily. The [original feed](https://devserial.metaneutrons.cc/appcast.xml)
remains available for earlier builds. GitHub Releases hosts the signed ZIPs.
The Homebrew cask supports in-app updates.
Update the CLI formula separately through Homebrew.
See the [update and signing procedure](docs/sparkle-updates.md).

The bundle is notarized and the ticket is stapled, so Gatekeeper accepts it
without a network. The plain archives below are **not** notarized; on macOS
either use Homebrew or clear the quarantine flag by hand.

### Debian and Ubuntu

```bash
curl -fsSL -o /tmp/metaneutrons-archive-keyring.pgp \
  https://deb.metaneutrons.cc/metaneutrons-archive-keyring.pgp
gpg --show-keys --with-fingerprint /tmp/metaneutrons-archive-keyring.pgp
sudo install -m 0644 /tmp/metaneutrons-archive-keyring.pgp \
  /usr/share/keyrings/metaneutrons-archive-keyring.pgp

sudo tee /etc/apt/sources.list.d/deb.metaneutrons.cc.sources >/dev/null <<'SOURCES'
Types: deb
URIs: https://deb.metaneutrons.cc
Suites: rolling
Components: main
Signed-By: /usr/share/keyrings/metaneutrons-archive-keyring.pgp
SOURCES
sudo apt update && sudo apt install devserial
```

The keyring goes to a temporary file first so you can look at it before it
becomes trusted. `gpg` has to print exactly these two fingerprints, the offline
primary key and the signing subkey; anything else is not this archive.

```
1B7B 7941 7383 648B BFBE  282E 01AB 8296 EF0F CD76
A0C2 1782 FC50 7CCB D666  F3ED 2420 72FE C8BE 54A4
```

The archive serves one shared root for every project of the domain, so the URI
carries no `/devserial`, and the source declares no `Architectures`: the signed
`Release` announces them and `apt` takes it from there.

The repository is not devserial's own. devserial builds the `.deb`, attests it
and attaches it to its GitHub release; the archive at `deb.metaneutrons.cc`
fetches it from there, verifies the attestation against this repository's
workflow and signs the repository indices. devserial holds neither a signing key
nor write access to the archive, so a compromised release workflow could not
produce a validly signed index.

After a release becomes stable, its workflow asks the archive to import the
package and checks the public by-hash indexes and delivered `.deb` files for
both architectures. A failed import is reported as a failed release workflow;
the GitHub release remains available while the archive continues to serve the
previous package version.

The packages are built on Debian 12, so they install on Debian 12 and newer and
on Ubuntu 22.04 and newer, for `amd64` and `arm64`. The GUI libraries are
listed as `Recommends`: they are pulled in by default and can be left out with
`--no-install-recommends` on a headless machine, where the CLI, the daemon, the
MCP server and the TUI work without them.

A single `.deb` also hangs on every GitHub release if you prefer not to add a
repository.

### Arch Linux (AUR)

```bash
yay -S devserial-bin   # installs the released binary
yay -S devserial       # builds from the tagged sources
```

Both recipes are generated at release time from one script, the binary one with
checksums measured from the published archives. Both are built, installed and
run in CI before they are pushed.

### Pre-built binaries

Download an archive for your platform from [GitHub Releases](https://github.com/metaneutrons/devserial/releases). Every published binary carries the full feature set, so no download is missing a subcommand. Each release carries a `SHA256SUMS` file:

```bash
sha256sum --check --ignore-missing SHA256SUMS
```

A checksum only proves the file is intact, not who built it. Every payload also
carries a keyless [Sigstore](https://www.sigstore.dev) bundle and a GitHub build
attestation, both bound to this repository's release workflow and to the exact
tag. Verifying either one tells you the archive came from that workflow and not
from someone who merely recomputed a checksum:

```bash
# Provenance, against GitHub's attestation store
gh attestation verify devserial-<version>-<target>.tar.gz --repo metaneutrons/devserial

# Or the Sigstore bundle, without gh
cosign verify-blob \
  --bundle devserial-<version>-<target>.tar.gz.sigstore.json \
  --certificate-identity-regexp '^https://github.com/metaneutrons/devserial/\.github/workflows/release\.yml@refs/tags/devserial-v' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  devserial-<version>-<target>.tar.gz
```

Each payload additionally carries an SPDX software bill of materials as
`<payload>.spdx.json`.

| Platform | Targets |
|----------|---------|
| macOS | `aarch64-apple-darwin`, `x86_64-apple-darwin` |
| Linux glibc | `aarch64-unknown-linux-gnu`, `x86_64-unknown-linux-gnu` |
| Linux musl | `aarch64-unknown-linux-musl`, `x86_64-unknown-linux-musl` |
| Windows | `aarch64-pc-windows-msvc`, `x86_64-pc-windows-msvc` |
| Debian package | `devserial_<version>-1_amd64.deb`, `devserial_<version>-1_arm64.deb` |

These archives are not code-signed or notarized; the notarized application is
the cask above. On macOS, install through Homebrew or clear the quarantine flag
after downloading:

```bash
xattr -d com.apple.quarantine devserial
```

The musl builds are statically linked. That is what makes them portable, and it also means they cannot load the X11 or Wayland client libraries at run time, so use a glibc build if you want the GUI window on Linux. Everything else works.

### From source

```bash
cargo install --path . --no-default-features --features full
```

The toolchain is pinned in `rust-toolchain.toml` and rustup installs that version on its own, so there is nothing to choose. There is no supported-MSRV promise: devserial is not published to crates.io, so no consumer needs a documented floor, and the pinned toolchain is the only one it is built and tested against. Building the GUI on Linux needs `libxcb-render0-dev`, `libxcb-shape0-dev`, `libxcb-xfixes0-dev` and `libxkbcommon-dev`.

---

## The GUI monitor

### Apple platforms

SwiftUI is the default on macOS 12 and later. iPhone and iPad use the
same SwiftUI views with an iOS 18 deployment target. Linux and Windows
use egui. The [Apple build guide](apple/README.md) covers Xcode,
localization and the boundary between the native UI and Rust.

An optional [USBDriverKit development build](docs/ipad-usb.md) adds direct
USB serial on M-series iPads. It requires separate signing capabilities
and physical qualification. The regular mobile build stays network-based.

On macOS, choose a local port or enter a remote host. On iPhone and iPad,
use a remote daemon or the built-in demo. Select **Find nearby hosts**,
choose the daemon, then pair by code or use an existing pairing. The native
console shows the current prompt, supports search and command history,
and offers reconnect and device controls in the actions menu. Closing a
viewer releases its session. Disconnect explicitly to close a port.

Use the View menu to switch between the line monitor, terminal and raw
bytes. On Mac, use the Device menu to adjust serial settings, control
signals, transfer files or inspect ESP firmware options. File paths refer
to the host running the daemon. Review the selected port and image before
confirming any write. Command-F searches the console and Command-L moves
focus to the command field. Clearing the display keeps captured data.
Clearing a capture affects other viewers of the same port.


### egui desktop controls

The detailed desktop shortcuts and menus below describe the egui frontend.
On macOS the compatibility UI remains available with `DEVSERIAL_EGUI=1 devserial gui`.

Open a local port or choose **Try the demo board**. Expand **Connect to
another computer** for SSH and discovery, or **Data bits, parity and flow
control** to change the line format. In the monitor, **Device** groups
hardware actions, **View** groups display options, and **Tools** holds file
transfer, firmware and export. Hardware controls are hidden for the demo.

The open dialog checks for local ports every two seconds. Select the new
port explicitly. Unplugging a device never selects a different port.
The monitor distinguishes a missing device from a missing status response.
For a cable interruption, reconnect the same device to the same port.
If the name changed, choose the new port. If the daemon stopped, **Connect**
checks for a restored session before opening the original port. Check the
timeline for gaps after recovery. An unsent draft needs a new send action.

Desktop text uses the local SF and SF Mono faces on macOS. Linux and Windows
include Inter and Inter Mono. The fonts require no separate installation.

```bash
# Opens the port connection manager
devserial          # from a terminal
devserial gui      # explicitly, for a desktop launcher

# Or go straight to a port
devserial monitor /dev/cu.usbmodem1101 --baud 115200 --parity none --data-bits 8 --stop-bits 1

# A port of another machine's daemon, over SSH
devserial gui --remote buildbox
```

**Daemon.** The connection form starts on the daemon the command line names: the local one, or the one `--socket`, `--config` or `--remote` points at. Its *SSH destination* field takes any SSH destination as `--remote` does, and *Find* lists the daemons that announce themselves on the network (see "Finding daemons on the network"). The port list then comes from that machine. A window on another machine's port says so in its status bar and title.

Every device is offered once. On macOS a port exists twice in `/dev`, as a callout node (`cu.`) and a dial-in node (`tty.`); the callout node is the correct one for outgoing use, so it is the one you get.

**Windows and sessions.** All sessions live in one process with one Dock icon. A second `devserial monitor` invocation opens a window in the running instance instead of starting a second application. Ports already shown are marked and cannot be opened twice. A port the daemon already holds keeps its line settings when a monitor attaches to it; use the settings dialog or `devserial open` to change them.

**Live controls.** Reset, Bootloader and USB Bootloader macros (the last is the native USB Serial/JTAG sequence of chips such as the ESP32-P4), a BREAK pulse, DTR and RTS buttons with an indicator beside each (a filled dot when the window asserted the line, a ring when it released it, a dash when it does not know, as after a macro or when the port was opened again; the level of an output line cannot be read back), timestamp, hex and color views, pause and auto-follow, clearing the view without touching the capture (Clear > Clear display), and emptying the stored capture (Clear > Clear capture…, also in the context menu of the buffer), which asks first, shows how many lines it would delete and offers a copy in the archive folder (on by default), deleting the lines above or below a line (right-click it: Delete Lines Above… and Delete Lines Below…, with the same question, the count and the copy; the line itself stays, and a deletion below a line stops at the last line the window had seen, so lines that arrived meanwhile are not taken), and a filter bar that takes a substring or, written as `/pattern/`, a regular expression.

**Terminal view.** The **View → Terminal** checkbox swaps the lines for the screen the daemon keeps for the port (see "The terminal view"). Click the screen and every key goes to the device, `Ctrl` combinations, arrows and function keys included; click outside it to stop. The bar below names who holds the keyboard and has *Take keyboard* and *Let go*. Off macOS, `Ctrl+C`, `Ctrl+X`, `Ctrl+K` and `Ctrl+E` go to the device while the screen has the focus, and `Ctrl+V` pastes. Leaving the view lets go of the keyboard.

**Runtime reconfiguration.** Baud rate, framing and flow control can be changed while the session is open, without losing the buffer. The change is recorded as a marker line in the capture.

**Transfers and export.** File transfer over ZMODEM, YMODEM and XMODEM from a dialog, and export of the whole database, the visible buffer or a line range to TXT, CSV or JSONL, either to a file or to the clipboard.

**Firmware.** Flashing an ESP device, reading its chip information and erasing its flash from the toolbar, with the tool's output streamed into the window while it runs. A *Reset before connect* choice in the dialog selects how the ROM loader is entered (see "Writing, signals and transfers"). Seven optional fields name a partition table, a bootloader, the table's address, the application partition, and the flash size, mode and frequency, for boards that are not the default one. The `espflash` library is built in, so no separate tool has to be installed. The port is released while it runs and opened again afterwards, and a port that cannot be opened again is reported in the result.

**Interface scale.** View > Zoom In, Zoom Out and Actual Size, the same two steps and a readout at the right end of the status bar, and `Cmd+Plus`, `Cmd+Minus` and `Cmd+0` on the keyboard. The scale is remembered between runs. Off macOS there is no menu bar, so the keyboard and the status bar are the way there.

**macOS integration.** Native menu bar, About panel, Dock icon, and the system text editing shortcuts. Menu commands:

| Shortcut | Action |
|----------|--------|
| `Cmd+O`, `Cmd+N` | Open a port in a window |
| `Cmd+K` | Connect or disconnect |
| `Cmd+Shift+P` | Port settings |
| `Cmd+E` | Export buffer |
| `Cmd+F` | Filter output: puts the cursor in the filter field and selects its text (Edit > Filter Output) |
| `Cmd+L` | Send field: puts the cursor in the send field from anywhere in the window, leaving the terminal view (Edit > Send Field) |
| `Cmd+Y` | Send history: everything sent on the port, searchable (Edit > Send History) |
| `Cmd+Plus`, `Cmd+Minus` | Enlarge or shrink the interface |
| `Cmd+0` | Back to 100 % |
| `Cmd+Ctrl+F` | Full screen |
| `Cmd+W` | Close window |
| `Cmd+Q` | Quit, asking about the daemon unless the quit setting says otherwise |

Off macOS the same shortcuts are `Ctrl+F` and `Ctrl+L`, and the send history is `Ctrl+H`, because `Ctrl+Y` is redo there. While the terminal view holds the keyboard there, these keys go to the device. Both keys for opening a port reach the same dialog, which raises the existing window when the port is already shown. The dialog offers a port that can actually be opened rather than the first one in the list.

**Send history.** `Up` and `Down` in the send field step through what was sent. The clock button next to Send, `Cmd+Y` or `Ctrl+R` in the send field open the whole history of the port in a list above the field, each command once and newest first, with its age. Typing narrows the list, case-insensitively; a query starting with `re:` is a regular expression. `Up` and `Down` choose, `Enter` puts the command into the send field to be edited, `Cmd+Enter` or a double click sends it at once, and `Esc` or a click outside closes the list. A command can be deleted from the history, or the whole history of the port cleared. The history belongs to the port's capture database, so each port has its own. The answer to a prompt that asks for a secret, such as `Password:`, `[sudo] password for pi:` or `Enter passphrase:`, is sent but kept out of the history, and the window shows it as dots. On an iPad with a keyboard, `Cmd+F`, `Cmd+L` and `Cmd+Y` are listed when Cmd is held.

The buffer view is virtualized and keeps the most recent 100 000 lines on screen. The full history stays in the database and is reachable through search and export.

---

## The TUI monitor

For a headless machine or an SSH session:

```bash
devserial tui /dev/ttyUSB0 --baud 115200
devserial tui --remote buildbox /dev/ttyUSB0       # a port of another machine
```

| Key | Action |
|-----|--------|
| `F1` | About |
| `F2` | Port settings: baud, data bits, parity, stop bits, flow control, line ending |
| `F3` | Set DTR and RTS (a line is `ASSERTED` or `RELEASED`); a line shows `unknown` until it is set from here, and again after a macro or when the port is taken back |
| `F4` or `Ctrl+B` | Send a BREAK pulse |
| `F5` | Run a configured macro |
| `F6` | Flash firmware to an ESP device; `Tab` in the dialog moves between the image and the seven layout and flash setting lines, `Up` and `Down` choose how the ROM loader is entered |
| `F7` | HTTP interface: address, port and token for the next start; `Tab` moves between the fields, `Enter` starts it, `Ctrl+K` stops it |
| `F8` | Toggle semantic colors in the capture display |
| `F9` | Daemon: idle period, what holds it, and what quitting does; `Enter` applies, `Ctrl+D` saves as default, `Tab` changes the quit setting |
| `Ctrl+K` | Release the port, or take it back |
| `Ctrl+F` | Filter the view, `Esc` clears the filter |
| `Ctrl+L` | Clear the view; the capture on disk is untouched |
| `Ctrl+X` | Clear the stored capture, after asking: `a` copies it to the archive folder first and clears it, `d` clears it without a copy, `Esc` keeps it. `Enter` does nothing there |
| `Ctrl+G` | Mark a line of the capture (`↑` `↓` `PgUp` `PgDn` `Home` `End` move the mark, `Esc` or `Ctrl+G` leaves) and delete the lines above it (`a`) or below it (`b`). It asks first, with the count and the line that stays: `a` copies the capture to the archive folder first and deletes, `d` deletes without a copy, `Esc` keeps them, `Enter` does nothing there. A deletion below the line stops at the last line the screen had seen, so lines that arrived meanwhile are not taken. The mark is the line's place in the capture, so it holds under a filter |
| `Ctrl+E` | Export the capture, format chosen with `↑` `↓` |
| `Ctrl+S` / `Ctrl+R` | Send or receive a file, protocol chosen with `↑` `↓` |
| `Ctrl+T` | Show or hide timestamps |
| `Ctrl+H` | Switch between text and hex dump |
| `Ctrl+O` | Interpret terminal control codes (on by default) or show them as received, spelled out as `\x1b` |
| `Ctrl+]` | Terminal view: the screen the daemon keeps for the port, and every key goes to the device, as in picocom. In there `Ctrl+]` is the one key that stays here: followed by `q` (or any other key) it returns to the lines, by `t` it takes the keyboard over, by `r` it lets go, and by `Ctrl+]` again it sends that key itself. Leaving the view lets go of the keyboard; the status bar names who holds it |
| `Ctrl+P` / `Ctrl+N` | Previous and next line of the send history |
| `↑` `↓` `PgUp` `PgDn` `End` | Scroll, `End` returns to auto-follow |
| `Enter` | Send the typed line with the selected line ending (CR by default, what a terminal sends; a login prompt reads the LF of CRLF as a second Enter). On an empty line it sends the line ending alone |
| `Esc` | Leave the current mode |
| `Ctrl+C`, or `q` on an empty input line | Exit, asking about the daemon unless the quit setting says otherwise |

**Text without a line ending shows up as it arrives.** A prompt such as `Login: ` or `Password: ` ends without a line ending, and the echo of what is typed into it follows on the same line. Both monitors show that text on the last row while it grows; once the line ending arrives it becomes a stored line with an id, like every other. In the capture it is only ever stored whole.

**Control codes are interpreted for display.** Consoles colour text (`ESC [ 1 ; 31 m`), clear the screen and move the cursor (`ESC [ 1 ; 1 H`, `ESC [ J`, `ESC c`) and answer a backspace with `BS`. Both monitors and `devserial read` show the colours and emphasis a device sends: bold, dim, italic, underline, reverse, the 16 named colours, the 256-colour palette and 24-bit colour. A line the device coloured keeps its colours instead of the colour devserial would give it from its content. Cursor moves, screen clears and other sequences cannot do in a log what they do on a screen, so they are removed, and backspace is applied. The style starts plain on every line. The window's `Codes` checkbox and `Ctrl+O` in the terminal switch to showing them as received; `devserial read --raw` does the same. The capture, JSON output, MCP and HTTP always carry the bytes as received.

The status bar shows the active view and the keys, and `on ssh <host>` behind the port when it belongs to another machine. Timestamps and the hex dump work the same way as in the GUI and produce the same output for the same bytes.

**The two monitors offer the same set.** Everything the window can do with a port, the terminal can do too. That is not a promise anybody keeps by hand: `src/surface.rs` names each capability once, both surfaces declare which ones they carry, and a test fails as soon as the two lists differ. Anything the window gains without the terminal has to be written into a ledger with a reason, and the ledger is currently empty. Interface scale is not in the list, because the size of a terminal belongs to the terminal.

The terminal is restored even if the program is killed or panics.

---

## The terminal view

The capture is a log of lines. A console that redraws its screen, such as a
menu, a pager, `vi` on the device or a progress bar, makes little sense as
lines. For those I keep a second picture of each port in the daemon: a
headless VT100/xterm emulator that receives every byte the port receives and
holds the screen as a terminal would show it, with colours, the cursor and
scrollback. The two monitors, MCP and HTTP all look at that one screen.

**Questions from the device are answered.** A program that asks where the
cursor is (`ESC [ 6 n`), what kind of terminal it talks to (`ESC [ c`,
`ESC [ > c`), whether it is all right (`ESC [ 5 n`) or how large the screen is
(`ESC [ 18 t`) gets its answer from the daemon, whether or not anybody looks
at the screen. That is what keeps `resize` or a shell that probes the cursor
from hanging.

**The screen survives a restart.** Next to the lines, the capture keeps the
raw bytes as received, in chunks with the time they arrived. When the daemon
opens the port again, it feeds the last megabyte of them through the emulator
before the first new byte, without answering the questions in them a second
time. The raw log is trimmed to 16 MiB by default, oldest first; emptying the
capture or deleting lines takes the matching raw bytes with it.

**One keyboard.** Keys typed into the terminal go to the device at once, one
request per batch, in order. So that a person and an agent do not type over
each other, the first one to type holds the keyboard; anyone else is refused
with the name of the holder until the holder lets go or has typed nothing for
30 seconds. A client can take the keyboard over explicitly (`take`), which is
meant for a person who wants it back, not for an agent that was refused. Both
monitors show who holds it. `devserial write`, `serial_write` and the line
input of the monitors are outside this rule: they send whole lines into the
log view, not keys into the screen.

**Waiting instead of sleeping.** A wait ends when a regular expression
matches the screen (or only the cursor's row, for a prompt), when the screen
has been quiet for a given time, or both. Each screen carries a generation that
counts its changes; passing the one you last saw makes sure a wait or a
snapshot is about output that came after your keys.

Size, scrollback and the raw log are set per port:

```toml
[ports."/dev/ttyUSB0".terminal]
rows = 24                     # 1 to 1000
cols = 80                     # 1 to 1000
scrollback = 1000             # rows kept above the screen
raw_log_bytes = 16777216      # raw bytes kept to rebuild the screen
```

The size can also be changed while the port is open (`serial_term_resize`,
`PUT /v1/ports/{port}/terminal/size`). Such a change lasts until the port is
closed: when it is opened again, the screen starts with the configured size.

I chose the `vt100` crate for the emulator. It is a parser and a screen model
and nothing else. `alacritty_terminal` is the more complete emulator, but it
brings its own PTY and event loop, which a serial port has no use for, and the
`egui_term` widget is built around that loop; it cannot show a screen that
lives in another process.

---

## The CLI

Every command talks to the background daemon and starts it if it is not running. Failures go to stderr and set a non-zero exit code, so commands compose in scripts.

| Command | Purpose |
|---------|---------|
| `list` | Managed ports and detected hardware |
| `open` | Open a port, or reconfigure an open one |
| `close` | Close a managed port |
| `read` | Read from the capture buffer |
| `write` | Send text or hex bytes |
| `break` | Send an RS-232 BREAK pulse |
| `send` / `recv` | File transfer over XMODEM, YMODEM or ZMODEM |
| `signal` | Set DTR and RTS |
| `macro` | Run a built-in or configured macro |
| `search` | Query the capture |
| `export` | Write the capture to a file |
| `clear` | Empty the buffer, optionally archiving it first |
| `delete` | Delete the lines above or below one line, which stays. A copy of the buffer comes first unless `--no-archive` is given; `--dry-run` only counts |
| `stats` | Connection state and buffer statistics |
| `flash` | Flash an ESP device with the built-in `espflash` library |
| `read-flash` | Read the flash of an ESP device, or a range of it, into a new file |
| `rest` | Show or change the HTTP interface of the daemon |
| `daemon` | Run, inspect, stop or restart the daemon, or change its idle period |
| `monitor` / `tui` | Interactive monitors |
| `mcp` | Run as an MCP server |
| `skill` | Show, install or remove the agent skill for AI tools |
| `discover` | List the daemons other machines announce on the network; needs no daemon here |
| `remote` | Keys of the daemon's own SSH server: `invite` and `pair` a machine, `allow`, `revoke` and `list` keys, print this machine's `key` |
| `about` | Version, author, license, repository |

Global options include `--socket` for the IPC endpoint, `--config` for a configuration file, `--remote` for the daemon of another machine (see "A device on another machine"), and `--color auto|always|never` (or `--no-color`) for human-readable output. `auto` is the default: colors appear on a terminal, not in a pipe. `NO_COLOR` also disables automatic coloring; explicit `--color always` overrides it. The GUI's Color checkbox and the TUI's `F8` key save a shared display preference. A command-line color override locks the interactive switch for that process.

Only recognized leading `[ERROR]`, `[PANIC]`, `[WARN]`, `[DEBUG]` and `[TRACE]` markers and application event separators receive semantic colors. Arbitrary device text, including a sentence containing “error”, stays neutral. JSON, exports, stored lines, REST and MCP responses never gain ANSI escapes.

### Ports

```bash
devserial list
devserial list --json

devserial open /dev/ttyUSB0 --baud 115200 --data-bits 8 --parity none --stop-bits 1 --flow-control none
devserial close /dev/ttyUSB0
```

`open` is idempotent. Applying it to an already open port reconfigures that port instead of failing. Invalid values are rejected by the parser, so a typo in `--parity` can never be silently downgraded to no parity.

**The demo port.** `list` always ends with `demo`, a simulated Linux board that the daemon plays itself, so devserial can be tried without a device. It boots, asks for a login (any name and password), answers a small shell (`help` lists what it knows) and logs a kernel message or a warning now and then. It is captured, searched and exported like any other port. It has no control lines: DTR, RTS, BREAK, the reset sequences and flashing are refused, and a new baud rate is taken without effect, so the GUI hides those controls for it and opens it without asking for line settings. The GUI calls it *Demo board*: the connect form lists it apart from the hardware and offers *Try the demo board* below the port list. The iPhone and iPad app, which has no serial ports of its own, starts with a *Try the demo* button above the daemon choice and runs a daemon inside the app for it.

### Reading

```bash
devserial read /dev/ttyUSB0 --tail 50               # the last 50 lines
devserial read /dev/ttyUSB0 --from 1050 --limit 100 # from a line ID
devserial read /dev/ttyUSB0 --from -20              # negative counts from the end
devserial read /dev/ttyUSB0 --after 1200            # everything after a known ID
devserial read /dev/ttyUSB0 --since 2026-01-15T10:00:00Z
devserial read /dev/ttyUSB0 --follow                # stream, like tail -f
devserial read /dev/ttyUSB0 --tail 20 --timestamps
devserial read /dev/ttyUSB0 --tail 10 --json
```

`--after` is the option to build a polling loop on: pass the highest ID you have seen and you get exactly what is new. Add `--wait-ms 2000` to have the daemon hold the request open until data arrives instead of returning empty.

A read that reaches the end of the capture also prints the open line: text that arrived after the last line ending, such as a prompt. It has no id yet, so the next `--after` read returns it again, as a line, once its line ending has arrived. With `--json` it is an object with `"open": true` and no `id`. `--wait-ms` returns when a line arrives or when the open line changes, so the echo of a prompt counts as an answer. `--follow` on a terminal draws the open line in place and redraws it as it grows.

**The bytes as they arrived.** Lines are text: bytes that are not UTF-8 are replaced, and a frame of a binary protocol is cut wherever it happens to hold a line ending. `--bytes` reads the raw log instead, the same bytes the terminal screen is rebuilt from, in the chunks the port delivered them in.

```bash
devserial read /dev/ttyUSB0 --bytes --tail 256        # the last 256 bytes, as a hex dump
devserial read /dev/ttyUSB0 --bytes hex --after 812   # one line per chunk: its id, then the hex
devserial read /dev/ttyUSB0 --bytes binary --follow > capture.bin
devserial read /dev/ttyUSB0 --bytes --json            # chunks with id, timestamp and data in hex
```

`--tail` and `--limit` count bytes here, and a chunk is never split, so a read returns whole chunks up to the limit (64 KiB by default, 1 MiB at most) and at least one. Chunk ids are a sequence of their own, separate from line ids. `hex` and `--json` print the id of every chunk, a dump prints it with `--timestamps`, and `--after` with the last id continues without a gap. The raw log is a ring of `raw_log_bytes` per port (16 MiB by default, see `[terminal]`), `clear` empties it, and with `raw_log_bytes = 0` there is nothing to read. An answer names the oldest chunk still held, so a reader that fell behind can tell that bytes are gone.

### Writing, signals and transfers

```bash
devserial write /dev/ttyUSB0 "help" --newline     # appends CR LF
devserial write /dev/ttyUSB0 "0xAABB" --hex       # raw bytes
devserial write /dev/ttyUSB0 "0x41" --text        # the four characters, not the byte
echo "AT+GMR" | devserial write /dev/ttyUSB0      # from standard input

devserial break /dev/ttyUSB0 --duration-ms 250
devserial signal /dev/ttyUSB0 --dtr true --rts false   # true asserts the line, false releases it; modem lines are active-low
devserial macro /dev/ttyUSB0 reset
devserial macro /dev/cu.usbmodem1101 enter_usb_bootloader

devserial send /dev/ttyUSB0 firmware.bin --protocol zmodem
devserial send /dev/ttyUSB0 boot.bin --protocol xmodem-1k
devserial recv /dev/ttyUSB0 --output ./downloads --protocol zmodem
```

Received YMODEM and ZMODEM filenames must be single file names. A received
file never replaces an existing file or symlink: a name that is taken gets a
number, `firmware (1).bin`. A transfer is rejected
once its payload exceeds 256 MiB. These limits also apply through REST and
MCP.

Built-in macros are `reset`, `enter_bootloader`, `enter_usb_bootloader` and
`break`. `enter_usb_bootloader` implements Espressif's native USB
Serial/JTAG sequence for devices such as the ESP32-P4. A macro of the same
name in the configuration file replaces the built-in one.

ESP operations expose the same reset policy on every surface. The CLI spells
it `devserial flash PORT IMAGE --before usb-reset`; REST and MCP use the
`reset` field. `auto` selects from the USB identity, `usb-reset` forces the
native USB Serial/JTAG sequence, and `no-reset` consumes a ROM loader entered
manually with BOOT plus RESET. `no-reset-no-sync` is reserved for an already
synchronized loader session.

`devserial read-flash PORT FILE` reads the flash into a new file, as a backup
before a flash or an erase. It reads all of the flash, or a range with
`--address` and `--length` (decimal or `0x` hexadecimal; the start of the flash
and the end of it when left out), and checks every block against the checksum
the chip computes for it. MCP calls it `serial_esp_read_flash`, with the fields
`file_path`, `address`, `length`, `baud` and `reset`, and REST
`POST /v1/ports/{port}/esp/read-flash`, with `path` in place of `file_path`.
The file is written by the daemon, so the path must be absolute (the CLI makes
it so), its folder must exist, and an existing file is never overwritten: a
backup is the last thing to replace by accident. The file appears under its
name only when the whole read has succeeded, and a failed read leaves nothing
behind. The chip is not changed, but it restarts afterwards, like after `info`.
Over a UART bridge the read runs at the baud rate given with `--baud`, 115200
by default, which takes close to an hour for 32 MiB; give the transfer a higher
rate there. Over native USB the baud rate makes no difference.

`flash` writes the bootloader, the partition table and the application with the
defaults of the `espflash` command: its own bootloader and partition table, the
first application partition as the target, the flash size the chip reports, and
the mode and frequency `espflash` uses for the chip. A board that differs names
what differs. `--partition-table FILE` takes a CSV or a binary table,
`--bootloader FILE` a second stage bootloader, `--partition-table-offset
ADDRESS` the address of the table, and `--target-app-partition NAME` the
application partition that receives the image, such as `ota_1`. `--flash-size
SIZE` (`16MB`), `--flash-mode MODE` (`qio`, `qout`, `dio` or `dout`) and
`--flash-frequency FREQUENCY` (`80MHz`) set what is written into the image
headers. REST and MCP take the same seven fields (`partition_table`,
`bootloader`, `partition_table_offset`, `target_app_partition`, `flash_size`,
`flash_mode`, `flash_frequency`), the window and the terminal monitor the same
seven lines in their flash form. Every field left out keeps the default.

The bootloader needs its own mention. Without `--bootloader`, `flash` writes
the second stage bootloader that is built into `espflash`, chosen for the chip,
its crystal and its minimum revision, and with the flash settings put into its
header. A board whose firmware was built with ESP-IDF has a bootloader of its
own, built with that project's configuration, and the flashed one replaces it.
Naming the file keeps the project's bootloader; `espflash` still writes the
flash settings into its header. For quad modes `espflash` leaves the
bootloader at dual I/O and puts the mode into the application's header, since
the bootloader has to start before it can switch.

The files and the address are checked before the chip is reset, and a table
that has no such partition, or a frequency the chip does not have, fails before
anything is written. The output names the partition table and the bootloader that
will be written, also when they are the defaults, and lists the other choices
that were made.

Every ESP operation starts its output with a line `Reset before connect:`, which
says what the choice came to for the USB identity it met. A connection that
fails names the same reset in the error and says that nothing was erased or
written; flashing starts only after the chip has answered. `flash` takes ELF
images only and refuses anything else before it touches the chip. A raw or
merged binary is written to a flash address with `serial_esp_write_bin` or
`POST /v1/ports/{port}/esp/write-bin`, and an image merged from bootloader,
partition table and application starts at address 0. After `info` and `erase`
devserial resets the chip, as a write does, so that it runs its application
again instead of staying in the loader. A native USB chip comes
back on the bus after an operation, sometimes under another path. devserial
waits up to eight seconds for it, finds it again by its USB vendor, product and
serial number when the path is gone, opens it there and says so. It does not
guess when two devices carry the same identity.

### Searching and exporting

```bash
devserial search /dev/ttyUSB0 "Guru Meditation"                  # substring, the default
devserial search /dev/ttyUSB0 "boot ok"          --mode exact    # whole line
devserial search /dev/ttyUSB0 "ERROR.*timeout"   --mode regex
devserial search /dev/ttyUSB0 "reset" --start 2026-01-15T10:00:00Z --end 2026-01-15T12:00:00Z

devserial export /dev/ttyUSB0 dump.txt   --format txt
devserial export /dev/ttyUSB0 dump.csv   --format csv --start 1000 --end 2000
devserial export /dev/ttyUSB0 dump.jsonl --format jsonl

devserial stats /dev/ttyUSB0
devserial clear /dev/ttyUSB0 --archive
devserial delete /dev/ttyUSB0 --above 1200     # drop the first 1199 lines, after a copy
devserial delete /dev/ttyUSB0 --below 5000 --dry-run   # only count
```

A filtering search reports when it stopped before the end of the buffer, so an empty result never silently means "did not look far enough".

Export writes one format, whichever front end asks for it. CSV carries the header `line,timestamp,timestamp_ns,payload` and quotes every payload; JSONL emits one object per line with the same four fields.

### The daemon

```bash
devserial daemon --status                  # running? which build, idle period, what holds it
devserial daemon --restart                 # replace it with one of this build
devserial daemon                           # run it in the foreground
devserial daemon --idle-timeout 2h         # ... with another idle period
devserial daemon --set-idle-timeout 30m    # change it on the running daemon
devserial daemon --stop                    # stop it
```

**One daemon for all ports.** There is one daemon per user, not one per port.
It holds every open port, writes each one into its own capture database, and
answers every client over a single endpoint: the CLI, the MCP server, the
terminal monitor and every window. A second daemon exists only when you ask for
one with `--socket` or `DEVSERIAL_SOCKET`, and then it is a separate world that
knows nothing of the first; a port either of them holds cannot be opened by the
other, because the operating system hands a serial port to one holder.

**It starts itself, and stops itself once idle.** Any command that needs the
daemon starts it. It stops by itself after **15 minutes** idle, which means all
of this at once:

- no request arrived, over the IPC socket or over HTTP, and none is still
  being served: a file transfer or a flash holds the daemon until it ends;
- no data came in on any open port;
- no window, terminal monitor, MCP session or `read --follow` is attached.

Listening is idle: an open port that stays silent does not keep the daemon
alive, and neither does a listening HTTP interface. An attached window,
terminal monitor, MCP session or `read --follow` does, for as long as it is
there, whatever else happens; each holds a lease that it renews every minute
and that lapses three minutes after a crash. Because an AI tool keeps its MCP
server running for its whole session, the daemon stays with it.

A request that arrives just as the daemon stops is not lost. The daemon answers
what it has already received before it ends, and a command that finds it gone
starts a new one and sends again.

The stop is the same as `devserial daemon --stop`: the ports stay recorded, and
the next start reopens them and continues the same capture databases. A port
whose device is not attached at that start is tried again every two seconds
until it appears; `devserial close` on it ends the wait and drops the record.
What a device sends while no daemon runs is lost. A board that stays silent for longer
than the idle period and then wakes up therefore talks into a closed port until
something starts the daemon again. If that matters, raise the period or set it
to `0`, which means never. The idle stop always concerns the one daemon with
all its ports: a silent port next to an active one stays open, because the
active port's data resets the timer, and no port is ever closed on its own for
being silent.

The period comes from, in rising precedence: the built-in 15 minutes,
`[daemon] idle_timeout` in the configuration, `--idle-timeout` when the daemon
starts, and `--set-idle-timeout` on the running daemon, which lasts until it
stops. `--status` says which of these is in force. Durations are written `90s`,
`15m`, `2h` or `0`.

**It says when it is another build.** Every client talks to whatever daemon
answers, and that can be a different build: a daemon started from a development
build keeps running after you go back to the installed release, and both may
report the same version number. Each build therefore knows its commit and
whether it was built from a modified tree, and a client compares itself with
the daemon. When they differ, the CLI prints one line on stderr, so stdout and
`--json` stay clean; the window shows a notice next to its Daemon button, the
terminal monitor in its status line and on `F9`, and the MCP server adds the
warning to its next tool result, where the AI tool can pass it on. A daemon too
old to say which build it is gets the same warning, as one that cannot tell.
The same commit built cleanly is the same code wherever it is installed, so a
Homebrew and a `cargo install` of one release do not warn. A build without git,
as from a source archive, has no commit; a client and a daemon are then the
same build when they share the version and the moment they were built, and a
daemon of the same version built at another moment gets the warning that cannot
tell.

Nothing restarts the daemon on its own, because a restart interrupts the
captures. `devserial daemon --restart` stops it and starts one from the calling
binary, which reopens the ports that were open. Set
`DEVSERIAL_NO_VERSION_WARNING=1` to silence the warning while you run another
build as the daemon on purpose.

**Quitting a monitor asks about the daemon.** Quitting the terminal monitor,
closing the last window or quitting the application (`Cmd+Q` on macOS) asks
whether the daemon should stop too, and names what that would end: the open
ports with their line counts, other attached clients, and a listening HTTP
interface. The answer can be remembered. `[daemon] on_quit` holds it, as `ask`,
`stop` or `keep`; with `stop` or `keep` nobody is asked.

Both are set in the monitors as well: `F9` in the terminal monitor, the
**Daemon** entry in the window's status bar. A change applies to the running
daemon at once; *save as default* writes it to the configuration file the
monitor read, or to your user file when there is none, keeping the rest of the
file as it was.

`devserial close PORT` releases one port and keeps the daemon running for the
others.

---

## The HTTP interface

Off unless you ask for it. Once on, it is a fourth transport over the same
execution core as everything else, so a request behaves the way the equivalent
CLI command does.

```bash
devserial rest                       # what is it doing
devserial rest --enable              # 127.0.0.1:9600 by default
devserial rest --enable --port 8422
devserial rest --enable --bind 0.0.0.0 --token-file /etc/devserial/token \
  --tls-cert /etc/devserial/cert.pem --tls-key /etc/devserial/key.pem
devserial rest --disable
```

Repeating `--enable` with the same address, token and certificate paths returns
the active listener. Changing the token on that same address requires disabling
the listener first; the old listener stays active if a replacement bind fails.

The switch is in all three surfaces and they show one state, because they all
ask the daemon: `devserial rest` on the command line, `F7` in the terminal
monitor, and a clickable **REST** status entry in each window's bottom bar. It
shows `REST off` when stopped and the listening port when active; click it to
open the separate REST API window.

That window and the `F7` screen set address, port and token for the next start,
the way `--bind`, `--port` and `--token-file` do on the command line. On the
`F7` screen, Tab moves between the three fields and the token shows as dots. A
blank field means the configured value. The address has to be an IP address,
because the daemon refuses a name. The token field is masked, never filled from
the daemon, and cleared after a successful start or when the window or screen
closes. Neither has a field for a certificate: for a network bind the daemon
takes `tls_cert` and `tls_key` from `[rest]` in its configuration file, and a
start without them is refused with a message that says so. To make a network
bind permanent, set `bind`, `token`, `tls_cert` and `tls_key` under `[rest]`.

**Port 9600, on `127.0.0.1`.** The number is the one a serial developer recalls
without looking it up. `/etc/services` assigns it to `micromuse-ncpw`; that
collision is known and accepted, which is why a bind failure is a first-class
case: the three reasons a person can act on are told apart, naming the port or
the address, and a failed start from the configuration file leaves the daemon
running with the reason retrievable rather than taking it down.

**No token on loopback.** A request to `127.0.0.1` is served as it stands. That
is a step down from the IPC socket, which is `0600` and refuses another user, and
it is a deliberate one: every local process can reach the interface.

**A token and TLS for anything else.** A bind to any other address refuses to
start without both. A bearer token sent over plain HTTP is a password every host
on the path can read and replay, and TLS without a token would encrypt the
traffic of anyone who connects. Do not expose the listener directly to the
public internet all the same. A TLS reverse proxy in front of a loopback
listener still works; it must send the listener's IP and port in its upstream
`Host` header.

```toml
[rest]
enabled  = false
bind     = "127.0.0.1"
port     = 9600
# Needed only for a bind that is not loopback. `--token-file` passes one for a
# single run without putting it in the shell history.
#token   = "…"
# Needed, both, for a bind that is not loopback; optional on loopback.
# Absolute paths, because the daemon reads them. `--tls-cert` and `--tls-key`
# pass a pair for a single run.
#tls_cert = "/etc/devserial/cert.pem"   # certificate, then any intermediates
#tls_key  = "/etc/devserial/key.pem"
```

### TLS

The certificate and key are PEM files. They are read and checked against each
other when the listener starts, so a wrong path or a key from another
certificate is the answer to `devserial rest --enable`. They are not reloaded
while it runs: after renewing them, `--disable` and `--enable` again.

A self-signed certificate is enough when the clients are yours. Put every name
and address they use in it; the listener accepts a `Host` header with its own
IP address or with a name the certificate covers, and refuses any other name.

```sh
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes \
  -days 825 -subj "/CN=devbox.example" \
  -addext "subjectAltName=DNS:devbox.example,IP:192.0.2.10" \
  -keyout key.pem -out cert.pem
chmod 600 key.pem
```

[mkcert](https://github.com/FiloSottile/mkcert) does the same with a local
certificate authority your machines already trust:
`mkcert -cert-file cert.pem -key-file key.pem devbox.example 192.0.2.10`.

A client then trusts that certificate and sends the token:

```sh
curl --cacert cert.pem -H "Authorization: Bearer $(cat token)" \
  https://devbox.example:9600/v1/ports
```

Client certificates, certificate reloading and ACME are not supported.

### Routes

| Method | Path | What it does |
|---|---|---|
| `GET` | `/v1/health` | Liveness. The one route that needs no token |
| `GET` | `/v1/version` | Version, features compiled in, the route list |
| `GET` | `/v1/ports` | Managed ports; `?hardware=true` adds what the system reports |
| `PUT` | `/v1/ports/{port}` | Open a port, or reconfigure one that is open |
| `DELETE` | `/v1/ports/{port}` | Close a managed port |
| `GET` | `/v1/ports/{port}` | Link state and buffer statistics |
| `GET` | `/v1/ports/{port}/stats` | Buffer statistics |
| `GET` | `/v1/ports/{port}/lines` | A page of captured lines |
| `GET` | `/v1/ports/{port}/lines/stream` | The same lines as they arrive, over SSE |
| `GET` | `/v1/ports/{port}/bytes` | The raw bytes in the chunks they arrived in, as hex: `after`, `tail`, `since`, `limit`, `wait_ms` |
| `GET` | `/v1/ports/{port}/bytes/stream` | The chunks as they arrive, over SSE, resuming from `Last-Event-ID` |
| `DELETE` | `/v1/ports/{port}/lines` | Discard the buffer; `?archive=true` snapshots first |
| `GET` | `/v1/ports/{port}/search` | `q`, `mode`, `from`, `to`, `limit` |
| `POST` | `/v1/ports/{port}/export` | Write the capture to a file |
| `POST` | `/v1/ports/{port}/write` | Write bytes, as text or as hex |
| `POST` | `/v1/ports/{port}/break` | Hold the line in the break condition |
| `POST` | `/v1/ports/{port}/signals` | Set `dtr`, `rts` or both |
| `POST` | `/v1/ports/{port}/macros/{name}` | Run a macro from the configuration |
| `POST` | `/v1/ports/{port}/transfers` | Send or receive a file, `direction` in the body |
| `GET` | `/v1/ports/{port}/terminal` | The terminal screen: `styles`, `history`, and `after_generation` with `wait_ms` to wait for the next change |
| `POST` | `/v1/ports/{port}/terminal/keys` | Type into the terminal: `input` is a list of text and `{"key": "Ctrl+C"}`, with `take` and a `client` name |
| `POST` | `/v1/ports/{port}/terminal/wait` | Wait for `pattern` (with `cursor_line`), for `quiet_ms` of quiet, or both |
| `DELETE` | `/v1/ports/{port}/terminal/keyboard` | Let go of the keyboard; `?client=` names who lets go |
| `PUT` | `/v1/ports/{port}/terminal/size` | Change the size of the terminal, `rows` and `cols` |
| `GET` | `/v1/openapi.json` | The interface as OpenAPI 3.1 |

With the `esp` feature, five more and the stream that follows a flash:

| Method | Path | What it does |
|---|---|---|
| `GET` | `/v1/ports/{port}/esp` | What the attached board says about itself |
| `POST` | `/v1/ports/{port}/esp/flash` | Start a flash; answers `202` with a job id |
| `POST` | `/v1/ports/{port}/esp/erase` | Erase the flash |
| `POST` | `/v1/ports/{port}/esp/write-bin` | Write a raw binary to an address |
| `POST` | `/v1/ports/{port}/esp/read-flash` | Read the flash, or a range of it, into a new file |
| `GET` | `/v1/jobs/{job}/stream` | The tool's output, line by line, ending with the outcome |

The port is percent-encoded in the path, because `/dev/cu.usbmodem1101` and
`COM3` are both port names. A test walks every request the daemon knows and
fails when one has neither a route nor a recorded reason for not having one, a
second one calls every advertised route and fails on a 404, and a third checks
the description against the route list.

`/v1/openapi.json` is generated from the route list and the handlers' input
schemas. It also describes response bodies and authentication. Its server URL
uses the validated request host and `https` when the listener serves TLS, so it
is usable on a wildcard bind.

```bash
PORT=%2Fdev%2Fcu.usbmodem1101

curl -s "http://127.0.0.1:9600/v1/ports/$PORT/lines?tail=5"
curl -s "http://127.0.0.1:9600/v1/ports/$PORT/search?q=Guru"

# Follow the capture, resuming after line 4211
curl -N -H 'Last-Event-ID: 4211' \
  "http://127.0.0.1:9600/v1/ports/$PORT/lines/stream"

# The last 64 raw bytes, then everything after chunk 812 as it arrives
curl -s "http://127.0.0.1:9600/v1/ports/$PORT/bytes?tail=64"
curl -N -H 'Last-Event-ID: 812' \
  "http://127.0.0.1:9600/v1/ports/$PORT/bytes/stream"

# Write, in text or in hex
curl -s -H 'Content-Type: application/json' \
  -d '{"data":"AT\r\n"}' "http://127.0.0.1:9600/v1/ports/$PORT/write"

# Type into the terminal, then wait for the prompt on the cursor's row
curl -s -H 'Content-Type: application/json' \
  -d '{"client":"ci","input":["ls",{"key":"Enter"}]}' \
  "http://127.0.0.1:9600/v1/ports/$PORT/terminal/keys"
curl -s -H 'Content-Type: application/json' \
  -d '{"pattern":"\\$ $","cursor_line":true,"timeout_ms":5000}' \
  "http://127.0.0.1:9600/v1/ports/$PORT/terminal/wait"
curl -s -H 'Content-Type: application/json' \
  -d '{"data":"41 42","hex":true}' "http://127.0.0.1:9600/v1/ports/$PORT/write"

# Send a file, and run a macro
curl -s -H 'Content-Type: application/json' \
  -d '{"direction":"send","path":"/tmp/app.bin","protocol":"zmodem"}' \
  "http://127.0.0.1:9600/v1/ports/$PORT/transfers"
curl -s -H 'Content-Type: application/json' -d '{}' \
  "http://127.0.0.1:9600/v1/ports/$PORT/macros/reset"

# Flash, and watch it
JOB=$(curl -s -H 'Content-Type: application/json' \
  -d '{"firmware":"/tmp/firmware.bin"}' \
  "http://127.0.0.1:9600/v1/ports/$PORT/esp/flash" | jq -r .job)
curl -N "http://127.0.0.1:9600/v1/jobs/$JOB/stream"
```

A body is JSON even where every field is optional, so a route that needs
nothing takes `{}`. Flashing is the one operation too slow to answer inside a
request: it returns a job id at once and the tool's output arrives on the job's
stream, ending with a `done` event carrying the outcome. A client that
reconnects gets the whole log, because the job is kept after it finishes.

The stream is server-sent events rather than a WebSocket: the channel only runs
one way, a plain `GET` reconnects on its own, and the event id is the line id, so
`Last-Event-ID` resumes exactly where a client left off. Writing is its own
request, so the return channel a WebSocket would add has nothing to carry.

A line on the wire is the record the `jsonl` export writes, from the same
function, so a file and a response carry the same fields. A page that reaches
the end of the capture adds `open_line`: the text received since the last line
ending, with `timestamp_ns` and `payload` and no id. The stream sends it as an
`open` event without an id whenever it changes; the next `line` event replaces
it. Page reads accept
`start`, `after`, `tail`, `since`, `limit` and `wait_ms`. The live stream accepts
`after` and `wait_ms`, or `Last-Event-ID` for resumption. The `since`, `from`
and `to` timestamps use RFC 3339.

**Two headers are checked** on loopback, and they are what make the missing token safe. A
body has to declare `Content-Type: application/json`, which a form POST cannot
set and a cross-origin `fetch` cannot send without a preflight this server never
grants. The `Host` header must name the listener: a loopback name for a local
bind, or an IP address for a network bind. This stops DNS rebinding because an
attacker's hostname remains in that header even when it resolves to the
listener's address. Errors are `application/problem+json` with a typed `type`.

**Files on a network bind.** A request that names a file (an export, a file to
send or the folder to receive into, firmware to flash, a flash backup) means
what it says on loopback, where the caller is someone on this machine. On a
network bind the caller is someone holding the token, and the token is for
the devices, not for the machine's files. There such a path is a plain file
name in `<data_dir>/ssh-files`, the folder the SSH server uses for the same
reason; an absolute path or one with a separator is answered with `403`
(`path-not-allowed`).

**One exclusive operation per port.** A file transfer, a macro and an ESP
operation each need the port alone. While one runs, another on the same port
is answered with `409` (`port-busy`) instead of taking the port from under it.

The plan for the rest is
[`docs/plans/rest-interface.md`](docs/plans/rest-interface.md).

---

## A device on another machine

The daemon owns the ports of the machine it runs on. For a device plugged
into another computer, the CLI and the MCP server can use that computer's
daemon over SSH:

```bash
devserial --remote buildbox list                    # a Host alias from ~/.ssh/config
devserial --remote ssh://ci@10.0.0.7:2222 read /dev/ttyUSB0
export DEVSERIAL_REMOTE=buildbox                    # the same for every command
```

Every request runs `ssh <host> devserial ipc-bridge` on the other machine,
which hands it to the daemon there and starts that daemon when needed. SSH
does the authentication and the encryption; there is no listener and no
token to set up. devserial shares one SSH connection between requests (a
control socket `~/.ssh/devserial-%C`, closed two minutes after the last
request), so only the first request pays for the login.

- devserial has to be installed on the other machine. When it is not on the
  `PATH` of a non-interactive SSH session (Homebrew on macOS often is not),
  name it with `DEVSERIAL_REMOTE_PROGRAM=/opt/homebrew/bin/devserial`.
- SSH runs with `BatchMode=yes`, so the key has to be in the agent or
  unencrypted. A password prompt would hang an MCP server that has no
  terminal to show it on.
- In remote mode devserial never starts a daemon on the local machine. A
  connection that fails is an error naming the host, not a quiet switch to
  the local ports.
- File paths given to the daemon (firmware, `export`, transfers) are paths on
  the other machine.
- `daemon` without `--status`, `--stop` or `--set-idle-timeout` starts a daemon
  on this machine and is refused with `--remote`. `--socket` names a local
  daemon and overrides `DEVSERIAL_REMOTE`.

### Windows and the terminal monitor

`devserial gui`, `devserial monitor` and `devserial tui` take `--remote` as
well, and the window's connection form can switch to another machine at any
time. The daemon there holds the port and writes the capture on its own disk,
which this machine cannot read, so the window and the terminal keep a local
copy: the newest 10 000 lines when the port opens, then every new line as it
arrives (a waiting read, so a line shows up within one SSH round trip). The
copy keeps the daemon's line ids, so deleting the lines around a line deletes
the right ones over there, and it is refreshed at once after a clear or a
deletion made from the window. A deletion made by someone else on the other
machine shows after the port is opened again. Export from the window or the
terminal writes the local copy to this machine. Three things differ from a
local port:

- Flashing from the window or the terminal runs espflash on this machine and
  is refused for a port on another one. `devserial --remote <host> flash
  <port> <image>` flashes it through that machine's daemon.
- The terminal offers only the built-in macros, because the daemon resolves a
  macro name against its own configuration file.
- Settings saved from the window or the terminal go to this machine's file,
  which the other daemon never reads, so saving is not offered there.

### A machine without an SSH server

`--remote host` needs an SSH server on the other machine, which Windows does
not have unless it is set up. For such a machine the daemon can run its own,
which serves devserial requests and nothing else. It is off unless the
daemon's configuration asks for it:

```toml
[ssh_server]
enabled = true
bind = "0.0.0.0"   # the address to listen on
port = 2222
```

After a restart of the daemon, the two machines get to know each other in one
step, by a code or by a link.

**By a code.** On the machine with the devices:

```bash
devserial remote code                         # shows six digits, valid for 5 minutes
```

On the other machine, name that daemon (its name on the network, its host, or
`devserial://host:port`) and type the code when asked:

```bash
devserial remote pair bench                   # or bench.local, or devserial://192.0.2.7:2222
```

The window does the same: pick the daemon after *Find*, and a field for the
code appears where the daemon turns the machine away. The code is never sent.
Both sides run SPAKE2 (RFC 9382) with the code as the password and the
daemon's host key as part of the exchange, then each proves to the other that
it got the same key. A wrong code is one try out of three, after which the
code is gone, and a machine in the middle learns nothing about the code and
cannot pass for the daemon. A new code replaces the pending one;
`devserial remote code --withdraw` ends it. Finding a daemon by name needs
`[discovery] advertise = true` on its machine.

**By a link**, which carries the host key and a long one-time token and is
copied rather than typed. On the machine with the devices:

```bash
devserial remote invite                       # prints a link, valid for 10 minutes
devserial remote invite --host 192.0.2.7 --valid 30m
```

On the other machine, with the link it printed:

```bash
devserial remote pair 'devserial://bench.local:2222#fp=SHA256:…&pair=…'
devserial --remote devserial://bench.local list
```

From then on `--remote devserial://bench.local`, the window's *Daemon*
field and `DEVSERIAL_REMOTE` all reach that daemon. The window also takes the
link itself, pasted into the *Daemon* field. A key that is already set up
needs no invitation; allow it on the machine with the devices and pair with
the link without a token that `remote list` prints, which names only the host
key:

```bash
devserial remote key                          # on the client: this machine's devserial key
devserial remote allow ~/.ssh/id_ed25519.pub  # on the daemon: a key, a .pub file, or -
devserial remote list                         # host key, server state, allowed keys
devserial remote revoke SHA256:…
```

It is still SSH, with host keys and public keys, and devserial keeps its own
records of both: the client's in its own `known_hosts`, the daemon's in its
own list of allowed keys, both below the data directory in `ssh/`. A user's
`~/.ssh` is only read, never changed. The client offers, in this order, its
devserial key, the keys of a running SSH agent (`SSH_AUTH_SOCK`, on Windows
the OpenSSH agent or Pageant) and the unencrypted Ed25519 and ECDSA keys in
`~/.ssh`. RSA keys are not accepted.

A machine has one devserial key, whichever surface uses it: a key paired from
the window is the key the CLI and the MCP server present. It is created on
first use, as an owner-only file below the data directory (as OpenSSH keeps
`~/.ssh/id_ed25519`), and in the Credential Manager on Windows. On macOS it
can live in the login keychain instead:

- **The key file wins.** Where it exists, it is the key, and the keychain is
  not consulted. A file beside it (`client_ed25519_key.in-store.pub`) says
  when the key is in the keychain instead, and carries its public half.
- **The window reads the keychain** when the key lives there. macOS ties a
  keychain item to the build that made it and may ask once per build; in the
  window somebody is there to answer.
- **The CLI, the MCP server and the HTTP interface** read the keychain only
  with `DEVSERIAL_SSH_KEYCHAIN=1`. Without it they stop with a message rather
  than wait on a dialog nobody answers, and never make a second key.
- **A new key** goes to the keychain only with `DEVSERIAL_SSH_KEYCHAIN=1`.
  `DEVSERIAL_SSH_KEYCHAIN=1 devserial remote key --to-file` moves a key from
  the keychain into the file, after which every surface reads it without the
  keychain and without pairing again.

The two ways are chosen per target and never stand in for each other:
`--remote host` is the machine's `ssh`, `--remote devserial://host` the
daemon's own server. A fallback from one to the other on a failed connection
would let anybody who can block a port decide which keys get checked.

#### Security of the daemon's SSH server

- **Who gets in.** Only keys on the daemon's list, proven by a signature.
  There are no passwords, no shell, no port forwarding and no file transfer:
  a connection can send devserial requests and nothing else. A stock client
  can do exactly that, `ssh -p 2222 host devserial ipc-bridge`.
- **Which files a request reaches.** A key here is for the devices, not for
  the machine's files. A request that names a file (firmware to flash, a
  file to send, an export, a flash backup) names a plain file in
  `<data_dir>/ssh-files` on the daemon's machine; an absolute path or one
  with a separator is refused. Put firmware there to flash it this way.
  Starting or stopping the HTTP interface is refused as well, since it would
  open or close another way in, and so are stopping the daemon and changing
  its idle period, since the SSH server would stop with it. Ports are opened
  by name as on the machine itself.
- **How a machine is trusted.** The client refuses a daemon whose host key it
  has not recorded, unless the key matches the fingerprint in a link. There
  is no accepting a key on first sight. A changed host key is refused with
  the line of `known_hosts` to remove if the machine was set up again.
- **The invitation.** The token in a link is 128 random bits, works once and
  expires (10 minutes unless `--valid` says otherwise). The daemon stores
  only its SHA-256. A link is as good as a key while it is valid, so it goes
  to the other machine the way a password would, not into a chat channel.
- **The process.** The server runs as a child process of the daemon, so a
  fault in the part that faces the network ends that process, which the
  daemon starts again, and not the one that holds the ports. It holds the
  daemon while it listens (`SSH server` in `daemon --status`) and ends when
  the daemon does.
- **What it does not do.** Expose the server to the internet: it is meant for
  a local network, like the daemon itself.

### Finding daemons on the network

A daemon can announce itself over mDNS (DNS-SD service `_devserial._tcp`), so
the window's *Find* button and `devserial discover` list it without anyone
typing a host name. It is off unless the daemon's configuration asks for it:

```toml
[discovery]
advertise = true
name = "lab bench"   # empty uses the host name
ssh_port = 22        # the port of this machine's SSH server
```

```bash
devserial discover                  # listens for three seconds
devserial discover --json --wait 5
```

The announcement is a hint and nothing else. It opens no listener: a client
that finds a daemon connects to it the way `--remote` always does, over SSH,
and an entry from the list is the same as typing its host name. A daemon that
runs its own SSH server announces that one, and is listed as
`devserial://host:port`. mDNS stays
within one network segment and does not cross a router or a VLAN unless a
reflector (an mDNS repeater on the router) forwards it. A daemon that does not
appear is reached by typing its host into the *Daemon* field or passing it to
`--remote`.

#### Security of discovery

- **What is announced.** The instance name, the devserial version and that the
  daemon is reached over SSH (the machine's, or the daemon's own), together with the host name and addresses that
  mDNS always carries. Never a port, a device, a serial number or a path:
  those are what an observer on the network would most want to know, and a
  client learns them only after it has logged in.
- **Who is trusted.** SSH, and only SSH. It authenticates both sides and
  encrypts the connection, exactly as for `--remote` with a host typed by
  hand. Anyone on the segment can send an announcement, so an announcement
  decides nothing.
- **Why a forged announcement does no harm.** A daemon picked from the list is
  reached with `StrictHostKeyChecking=yes`, which overrides whatever the
  user's `~/.ssh/config` says. `ssh` then refuses any host whose key it does
  not already know. A forged entry naming an unknown machine fails before a
  byte of devserial's protocol is sent, and a forged entry naming a known
  machine at another address meets that machine's recorded key and fails the
  same way. The price is that the first connection to a discovered machine
  has to be made once by hand (`ssh <host>`), where you see the key and
  accept it. What remains of a forgery is a cluttered list, which is capped at
  64 entries, and a public key offered to a host that is then refused, as
  `ssh` does for any mistyped host.
- **What it reveals.** That devserial runs on the machine, under which name,
  and in which version. That is why it is opt-in.

For an MCP client, pass the variables in the server entry:

```json
{
  "mcpServers": {
    "serial-buildbox": {
      "command": "devserial",
      "args": ["mcp"],
      "env": { "DEVSERIAL_REMOTE": "buildbox" }
    }
  }
}
```

## MCP server

`devserial` implements the Model Context Protocol over stdio. Invoked with a piped stdin it runs as an MCP server automatically; `devserial mcp` forces it.
The MCP process starts or attaches to the same daemon used by the CLI and
monitors. It does not open a second handle to the serial device. Global
`--socket` and `--config` options also apply to `devserial mcp`.

```json
{
  "mcpServers": {
    "serial": {
      "command": "devserial",
      "args": ["mcp"]
    }
  }
}
```

The configuration file lives at `~/Library/Application Support/Claude/claude_desktop_config.json` on macOS and `%APPDATA%\Claude\claude_desktop_config.json` on Windows.

| Tool | What it does |
|------|--------------|
| `serial_list` | System serial ports and managed connections |
| `serial_open` | Open a port, or reconfigure an open one |
| `serial_close` | Close a managed port |
| `serial_status` | Connection state, line and byte counts, last activity |
| `serial_read` | Read the capture, with `after_line` for incremental polling and `wait_ms` to avoid empty polls |
| `serial_read_bytes` | Read the bytes as they arrived, as a hex dump or plain hex, with `after_chunk` for incremental polling |
| `serial_search` | Substring, exact or regular expression query, with optional time bounds |
| `serial_export` | Write the capture to `txt`, `csv` or `jsonl` |
| `serial_clear` | Empty the buffer, optionally archiving it first |
| `serial_write` | Send UTF-8 text or `0x`-prefixed hex bytes |
| `serial_signal` | Set DTR and RTS |
| `serial_break` | Send a BREAK pulse |
| `serial_macro` | Run a built-in or configured macro |
| `serial_send_file` | Send a file over ZMODEM, YMODEM or XMODEM |
| `serial_receive_file` | Receive a file over the same protocols |
| `serial_term_screen` | The terminal screen with its cursor and who holds the keyboard; `styles` adds colours, `history` scrollback |
| `serial_term_keys` | Type text and named keys (`Enter`, `Ctrl+C`, `Up`, `F2`, …) into the terminal, in order |
| `serial_term_wait` | Wait for a pattern on the screen or its cursor's row, or for quiet, and return the screen |
| `serial_term_release` | Let go of the keyboard of the terminal |
| `serial_term_resize` | Change the size of the terminal |
| `serial_monitor_open` | Open a GUI window for a port the model is watching |
| `serial_monitor_close` | Close that window |
| `serial_esp_flash` | Flash firmware with the built-in `espflash` library |
| `serial_esp_info` | Chip type, flash size, MAC address |
| `serial_esp_erase` | Erase the entire flash |
| `serial_esp_write_bin` | Write a raw binary to a flash address |
| `serial_esp_read_flash` | Read the flash, or a range of it, into a new file |

Each port is also exposed as an MCP resource at `serial://PORT/status`.

The ESP tools release the port for the duration of the operation and reopen it afterwards, so a flash can be followed by reading the boot log without losing the first lines.

### The agent skill

An AI tool works better with devserial when it knows the tool is there and
how to use it. devserial ships an [Agent Skill](https://agentskills.io/specification) for
that: when to reach for devserial instead of `screen` or a pyserial script, the
usual sequence of commands, and what to ask the user before doing (flashing,
clearing a capture, closing a port). Its references list every command, MCP
tool and HTTP route, generated from the binary that installs it, so they match
the build.

```bash
devserial skill                  # where it is, and what devserial would do
devserial skill --install        # install where it is missing, after asking
devserial skill --decline        # stop offering it
devserial skill --remove         # take out the copies devserial installed
```

The GUI and the terminal monitor ask once when they start and find such a
place nobody decided on yet: install, not here, or ask next time.

It goes only into the skills folders of AI tools found on the machine, such as
`~/.claude/skills` for Claude Code and `~/.agents/skills`, which Codex, Gemini
CLI and GitHub Copilot read. Nothing is installed without your consent, and a
place you declined is not offered again, while a tool installed later is asked
about on its own; `--install` still installs where you declined when you ask
for it. A copy devserial installed and nobody changed since is brought
up to the running version without asking, whenever the GUI, the terminal
monitor, the daemon or the MCP server starts; one you edited is left alone.

---

## Configuration

The first of these that exists is used:

1. the file given with `--config`
2. the file named by `DEVSERIAL_CONFIG`
3. `./devserial.toml`
4. `~/.config/devserial/config.toml`, on Windows `%APPDATA%\devserial\config.toml`

An explicitly named file is validated straight away, so a typo is reported by the command you ran rather than by a background process. Unknown keys and out-of-range values are errors, never silent fallbacks.

```toml
[global]
# Capture databases and the port state database.
# Default: ~/Library/Application Support/devserial (macOS),
#          $XDG_STATE_HOME/devserial or ~/.local/state/devserial (Linux),
#          %LOCALAPPDATA%\devserial (Windows)
data_dir = "/Users/me/Library/Application Support/devserial"

# Where `clear --archive` and the GUI archive action put their snapshots.
archive_dir = "/Users/me/Library/Application Support/devserial/archive"

# A partially filled batch of captured lines is written after this long.
flush_interval_ms = 100

# This many buffered lines force an immediate write.
flush_batch_size = 1000

# trace, debug, info, warn, error, off. RUST_LOG overrides it.
log_level = "info"

[daemon]
# Stop after this long idle: no request, no data on any port, no window,
# terminal monitor, MCP session or `read --follow` attached. 0 means never.
idle_timeout = "15m"
# What quitting a monitor does to the daemon: ask, stop or keep.
on_quit = "ask"

[discovery]
# Announce this daemon over mDNS, so other machines can find it. Off unless
# set; clients still connect over SSH. See "Finding daemons on the network".
advertise = false
# Name shown to others. Empty uses the host name.
name = ""
# Port of this machine's SSH server, which is what a client connects to.
ssh_port = 22

[ssh_server]
# The daemon's own SSH server, for a machine without one. Off unless set.
# See "A machine without an SSH server".
enabled = false
bind = "0.0.0.0"
port = 2222

[ports."/dev/ttyUSB0"]
baudrate = 115200
data_bits = 8              # 5, 6, 7 or 8
parity = "none"            # none, odd, even
stop_bits = 1              # 1 or 2
flow_control = "none"      # none, software, hardware
delimiter = 10             # byte that ends a line, 10 is LF
auto_reconnect = true
reconnect_interval_ms = 1000
reconnect_max_backoff_ms = 30000
max_buffer_lines = 500000  # 0 keeps everything

[ports."/dev/ttyUSB0".terminal]  # see "The terminal view"
rows = 24
cols = 80

[macros.reset_esp32]
description = "Hardware reset an ESP32 through DTR"
steps = [
    { action = "dtr", value = false },
    { action = "delay", ms = 100 },
    { action = "dtr", value = true },
]
```

A `[ports."…"]` section supplies the defaults for that port. Values passed on the command line or through an MCP call override them.

Macro steps are `write` (UTF-8, or hex with a `0x` prefix), `dtr`, `rts` and `delay`.

Three environment variables override the defaults without a configuration file. They exist so that sandboxes and test runs never touch production state.

| Variable | Overrides |
|----------|-----------|
| `DEVSERIAL_DATA_DIR` | the data directory |
| `DEVSERIAL_SOCKET` | the IPC endpoint |
| `DEVSERIAL_CONFIG` | the configuration file |
| `DEVSERIAL_NO_VERSION_WARNING` | set to `1` to silence the warning about a daemon of another build |
| `DEVSERIAL_SSH_KEYCHAIN` | set to `1` on macOS to let the CLI, the MCP server and the HTTP interface read the devserial key from the login keychain, and to create a new one there |

---

## Files and endpoints

| What | Where |
|------|-------|
| Capture database, one per port | `<data_dir>/<port with / \ : replaced by _>.db` |
| Open-port state, restored on restart | `<data_dir>/config.db` |
| Archives from `clear --archive` | `<archive_dir>/<port>_<timestamp>.db` |
| IPC endpoint, macOS | `~/Library/Application Support/devserial/devserial.sock` |
| IPC endpoint, Linux | `$XDG_RUNTIME_DIR/devserial/devserial.sock`, otherwise under `~/.local/state` |
| IPC endpoint, Windows | `\\.\pipe\devserial-<account name>` |
| Window socket, so a second invocation opens a window in the running instance | `<name of the IPC endpoint>.gui.sock` beside it (`devserial.gui.sock` by default), `\\.\pipe\devserial-<account name>-gui` on Windows |
| SSH state: host key, allowed keys, pending invitations, `known_hosts`, the client key (except on Windows) | `<data_dir>/ssh/` |
| Files that requests through the daemon's SSH server may name | `<data_dir>/ssh-files/` |

The databases are ordinary SQLite files in WAL mode. Nothing stops you from querying them directly while devserial is running.

The socket directory is created with owner-only permissions, the socket itself is `0600`, and connections from another user are refused. On Windows the named pipe rejects remote clients.

---

## Platform notes

**Linux permissions.** Serial devices belong to a group, `dialout` on Debian and Ubuntu, `uucp` on Arch. Without membership you get "Permission denied" on every port:

```bash
sudo usermod -aG dialout "$USER"   # log out and back in afterwards
```

**macOS device nodes.** Use the `cu.` node. The `tty.` node of the same device blocks on open until carrier detect. `devserial list` and the GUI already offer only the `cu.` node.

**Windows.** Ports are named `COM3` and so on. The daemon uses a named pipe rather than a socket file; `--socket` accepts either a pipe name or an ordinary path, which is then mapped into the pipe namespace.

---

## Troubleshooting

**"Resource busy" or "Device or resource busy".** Something else holds the port. Another `devserial` window, a serial monitor in an IDE, or `screen`. `devserial list` shows what devserial itself has open.

**The daemon does not start.** Run it in the foreground to see why:

```bash
devserial daemon
```

**Too much or too little logging.** `RUST_LOG=debug devserial daemon`, or `log_level` in the configuration file.

**Starting over.** `devserial daemon --stop`, then delete the database for the port from the data directory. `devserial clear PORT` empties a buffer without touching anything else.

---

## Cargo features

| Feature | Default | Contents |
|---------|:-------:|----------|
| `esp` | yes | Flashing, chip info and flash erase with the `espflash` library |
| `monitor` | no | The desktop GUI (SwiftUI on macOS, egui on Linux and Windows) |
| `rest` | no | The HTTP interface (`axum` and `tower-http`) |
| `ssh` | no | The daemon's own SSH server and the client for `devserial://` targets (`russh`) |
| `tui` | no | The terminal monitor (`ratatui` and `crossterm`) |
| `full` | no | `esp`, `monitor`, `rest`, `ssh` and `tui` together: everything a release carries |
| `testutil` | no | Mock serial ports and generators, for tests |

Released binaries are built with `--no-default-features --features full`, which is everything above except `testutil`. That used to be `--all-features`, which swept the test scaffolding into an artefact that carries a Developer ID signature; the switch keeps it out. Building with fewer features removes the corresponding subcommands and MCP tools; the crate compiles and passes its tests with any combination, including `--no-default-features`.

---

## Development

```bash
# Tests
cargo test --all-targets --all-features

# Lints, with pedantic and nursery denied
cargo clippy --all-targets --all-features -- -D warnings

# Formatting
cargo fmt --all -- --check

# Documentation, warnings denied
RUSTDOCFLAGS="-D warnings" cargo doc --all-features --no-deps

# Every shipped feature combination has to compile
cargo check --no-default-features
cargo check --no-default-features --features esp,tui
cargo check --no-default-features --features full
```

Continuous integration runs lints, tests and documentation on Linux, macOS and Windows across four feature sets.

Architecture in one paragraph: `engine.rs` is the only place an operation is carried out. `protocol.rs` holds the vocabulary of requests and responses. The CLI, the IPC daemon, the MCP server and both monitors are transports over that vocabulary and contain no operation logic, which is what keeps their behaviour identical. `port_manager.rs` owns the open ports, `storage.rs` the SQLite layer, `transport.rs` the platform-specific IPC. `standalone.rs` turns an IPC endpoint into the writer and the three closures a surface needs, so neither the window nor the terminal knows it is not holding the port. `surface.rs` keeps the window and the terminal from drifting apart.

---

## License

GPL-3.0-or-later. Copyright (C) 2026 Fabian Schmieder. See [LICENSE](LICENSE) for the
text of version 3.

Releases 0.1.1 through 0.1.4 were distributed under GPL-3.0-only. That does not
change retroactively: whoever received one of those versions keeps those terms
for it. The `or later` option applies from the next release onwards.

The GUI embeds five typefaces under OFL-1.1, UFL-1.0 and MIT. Their notices and
licence texts, in [THIRD-PARTY-NOTICES.md](THIRD-PARTY-NOTICES.md) and
[licenses/](licenses), go with the release archives (`LICENSE` as well), the
macOS and iOS app bundles, the Debian package and both AUR packages. The
Homebrew formula installs the notices and `licenses/` into the formula's
documentation directory. The licence texts of the ordinary Rust dependencies
are in `licenses/THIRD-PARTY-LICENSES.txt`, which the release workflow
generates with `cargo-about` and adds to every one of those packages.

Contributions are licensed under Apache-2.0 through the
[Contribution Licence](CONTRIBUTION-LICENSE.md). See the
[contribution guide](CONTRIBUTING.md) for the acceptance process.
