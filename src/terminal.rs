// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! The terminal of a port: the screen a terminal attached to it would show.
//!
//! The capture is a log of lines. That suits a device that prints a boot log,
//! and fails one that draws: a router console that clears the screen, moves the
//! cursor and redraws a menu leaves a log of fragments that no longer say what
//! the screen looked like. The daemon therefore keeps a terminal emulator per
//! port next to the capture, fed with the same bytes, at a fixed size. Every
//! surface and every agent reads that one screen, which is why it lives in the
//! daemon and not in a window.
//!
//! The emulator is `vt100`. `alacritty_terminal` is the more complete one, but
//! it compiles a pseudo-terminal and signal layer this program never uses, and
//! `egui_term` builds on it and owns its terminal itself, while the screen here
//! has to stay in the daemon. `vt100` is the parser and the screen and nothing
//! else, and it hands every sequence it does not handle itself to a callback,
//! which is where the daemon answers what a device asks its terminal.
//!
//! Keyboard ownership is decided here as well. A person in a monitor and an
//! agent over MCP can both type into the same terminal, and interleaved keys
//! from two of them produce input neither meant. Whoever types first holds the
//! keyboard until they release it or stop typing for [`KEYBOARD_TTL`]; anyone
//! else is refused until then, unless they take it over explicitly.

use std::collections::VecDeque;
use std::fmt;
use std::num::NonZeroU16;
use std::str::FromStr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

/// Rows of a terminal nobody configured.
pub const DEFAULT_ROWS: u16 = 24;
/// Columns of a terminal nobody configured.
pub const DEFAULT_COLS: u16 = 80;
/// Rows kept above the screen once they scroll off.
pub const DEFAULT_SCROLLBACK: usize = 1000;
/// The largest side a terminal may have, in rows or columns.
///
/// Far beyond any screen, and small enough that a typo cannot make the daemon
/// allocate a grid of gigabytes.
pub const MAX_SIDE: u16 = 1000;
/// Raw bytes kept per port for rebuilding the screen, unless configured.
pub const DEFAULT_RAW_LOG_BYTES: u64 = 16 * 1024 * 1024;
/// How much of the raw log is replayed into a new emulator.
///
/// A screen depends on what was drawn last, not on the whole history, and a
/// megabyte covers many full redraws of any console. Replaying more would only
/// make opening a port slower.
pub const REPLAY_BYTES: u64 = 1024 * 1024;
/// How long a holder keeps the keyboard without typing.
///
/// Long enough for an agent to send a command, wait for its output and send
/// the next one; short enough that a person who walked away does not lock an
/// agent out for long, and the other way round.
pub const KEYBOARD_TTL: Duration = Duration::from_secs(30);
/// History rows one snapshot returns at most.
pub const MAX_HISTORY: u32 = 10_000;

/// Terminal settings of one port.
///
/// A size out of range is refused when the configuration is read, like every
/// other value there, rather than replaced by the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields, try_from = "RawTerminalConfig")]
pub struct TerminalConfig {
    /// Rows of the screen.
    pub rows: u16,
    /// Columns of the screen.
    pub cols: u16,
    /// Rows kept above the screen once they scroll off.
    pub scrollback: usize,
    /// Raw bytes kept in the capture database to rebuild the screen; `0`
    /// keeps none.
    pub raw_log_bytes: u64,
}

impl Default for TerminalConfig {
    fn default() -> Self {
        Self {
            rows: DEFAULT_ROWS,
            cols: DEFAULT_COLS,
            scrollback: DEFAULT_SCROLLBACK,
            raw_log_bytes: DEFAULT_RAW_LOG_BYTES,
        }
    }
}

/// [`TerminalConfig`] as written, before its size is checked.
#[derive(Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
struct RawTerminalConfig {
    /// Rows of the screen, 1 to 1000.
    rows: u16,
    /// Columns of the screen, 1 to 1000.
    cols: u16,
    /// Rows kept above the screen once they scroll off.
    scrollback: usize,
    /// Raw bytes kept in the capture database to rebuild the screen; `0`
    /// keeps none.
    raw_log_bytes: u64,
}

impl Default for RawTerminalConfig {
    fn default() -> Self {
        let TerminalConfig {
            rows,
            cols,
            scrollback,
            raw_log_bytes,
        } = TerminalConfig::default();
        Self {
            rows,
            cols,
            scrollback,
            raw_log_bytes,
        }
    }
}

impl TryFrom<RawTerminalConfig> for TerminalConfig {
    type Error = String;

    fn try_from(raw: RawTerminalConfig) -> Result<Self, Self::Error> {
        checked_size(raw.rows, raw.cols)?;
        Ok(Self {
            rows: raw.rows,
            cols: raw.cols,
            scrollback: raw.scrollback,
            raw_log_bytes: raw.raw_log_bytes,
        })
    }
}

/// A screen size that is not one.
fn checked_size(rows: u16, cols: u16) -> Result<(NonZeroU16, NonZeroU16), String> {
    let side = |value: u16, name: &str| {
        NonZeroU16::new(value)
            .filter(|v| v.get() <= MAX_SIDE)
            .ok_or_else(|| format!("{name} must be between 1 and {MAX_SIDE}, not {value}"))
    };
    Ok((side(rows, "rows")?, side(cols, "columns")?))
}

// ------------------------------------------------------------------ clients

/// What kind of client types into a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TermClientKind {
    /// A person at the terminal monitor.
    Tui,
    /// A person at a window of the desktop monitor.
    Gui,
    /// The command line.
    Cli,
    /// An agent over MCP.
    Mcp,
    /// A caller of the HTTP interface.
    Http,
}

impl TermClientKind {
    /// Whether a person sits behind this kind of client.
    #[must_use]
    pub const fn is_person(self) -> bool {
        matches!(self, Self::Tui | Self::Gui | Self::Cli)
    }
}

impl fmt::Display for TermClientKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Tui => "terminal monitor",
            Self::Gui => "window",
            Self::Cli => "command line",
            Self::Mcp => "MCP agent",
            Self::Http => "HTTP client",
        })
    }
}

/// Who types into a terminal.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TermClient {
    /// Identifies one client across its requests, such as `mcp-4711`.
    pub id: String,
    /// What kind of client it is.
    pub kind: TermClientKind,
}

impl TermClient {
    /// A client of `kind` named after this process, which is what a surface
    /// or the MCP server is.
    #[must_use]
    pub fn this_process(kind: TermClientKind) -> Self {
        let prefix = match kind {
            TermClientKind::Tui => "tui",
            TermClientKind::Gui => "gui",
            TermClientKind::Cli => "cli",
            TermClientKind::Mcp => "mcp",
            TermClientKind::Http => "http",
        };
        Self {
            id: format!("{prefix}-{}", std::process::id()),
            kind,
        }
    }
}

impl fmt::Display for TermClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.kind, self.id)
    }
}

/// Who holds the keyboard of a terminal, and for how much longer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct KeyboardHolder {
    /// The holder.
    pub client: TermClient,
    /// Milliseconds since the holder last typed.
    pub idle_ms: u64,
    /// Milliseconds until the keyboard is free again without a release.
    pub expires_in_ms: u64,
}

impl KeyboardHolder {
    /// One line for a status bar, such as `keyboard: MCP agent (mcp-4711), 25 s`.
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "keyboard: {}, free in {} s",
            self.client,
            self.expires_in_ms.div_ceil(1000)
        )
    }
}

/// A key typed into the terminal is refused because someone else holds it.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "the keyboard of this terminal is held by the {holder} for another {} s. Wait, or take it over explicitly (`take`)",
    remaining.as_secs().max(1)
)]
pub struct KeyboardBusy {
    /// Who holds it.
    pub holder: TermClient,
    /// How long until it is free without a release.
    pub remaining: Duration,
}

// --------------------------------------------------------------------- keys

/// A key that is not a character, or a character with modifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyCode {
    /// A character, typed with modifiers.
    Char(char),
    Enter,
    Tab,
    Backspace,
    Escape,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    Insert,
    Delete,
    /// A function key, 1 to 12.
    F(u8),
}

/// A named key with its modifiers, written like `Ctrl+C`, `Up`, `Alt+F4` or
/// `Shift+Tab`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::struct_excessive_bools)]
pub struct TermKey {
    pub code: KeyCode,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl TermKey {
    /// The key without modifiers.
    #[must_use]
    pub const fn plain(code: KeyCode) -> Self {
        Self {
            code,
            ctrl: false,
            alt: false,
            shift: false,
        }
    }

    /// The bytes a VT100-compatible terminal sends for this key.
    ///
    /// `application_cursor` is the mode a program on the device can switch
    /// on (DECCKM); full-screen programs do, and expect arrows as `ESC O A`
    /// then.
    #[must_use]
    pub fn encode(self, application_cursor: bool) -> Vec<u8> {
        let modifier = 1 + u8::from(self.shift) + 2 * u8::from(self.alt) + 4 * u8::from(self.ctrl);
        let cursor = |letter: char| -> Vec<u8> {
            if modifier > 1 {
                format!("\x1b[1;{modifier}{letter}").into_bytes()
            } else if application_cursor {
                format!("\x1bO{letter}").into_bytes()
            } else {
                format!("\x1b[{letter}").into_bytes()
            }
        };
        let tilde = |number: u8| -> Vec<u8> {
            if modifier > 1 {
                format!("\x1b[{number};{modifier}~").into_bytes()
            } else {
                format!("\x1b[{number}~").into_bytes()
            }
        };
        let mut bytes = match self.code {
            KeyCode::Char(c) => return self.encode_char(c),
            KeyCode::Enter => vec![b'\r'],
            KeyCode::Tab if self.shift => b"\x1b[Z".to_vec(),
            KeyCode::Tab => vec![b'\t'],
            KeyCode::Backspace if self.ctrl => vec![0x08],
            KeyCode::Backspace => vec![0x7f],
            KeyCode::Escape => vec![0x1b],
            KeyCode::Up => return cursor('A'),
            KeyCode::Down => return cursor('B'),
            KeyCode::Right => return cursor('C'),
            KeyCode::Left => return cursor('D'),
            KeyCode::Home => return cursor('H'),
            KeyCode::End => return cursor('F'),
            KeyCode::Insert => return tilde(2),
            KeyCode::Delete => return tilde(3),
            KeyCode::PageUp => return tilde(5),
            KeyCode::PageDown => return tilde(6),
            KeyCode::F(n @ 1..=4) => {
                let letter = char::from(b'P' + n - 1);
                if modifier > 1 {
                    format!("\x1b[1;{modifier}{letter}").into_bytes()
                } else {
                    format!("\x1bO{letter}").into_bytes()
                }
            }
            KeyCode::F(n) => {
                // The numbers skip 16 and 22, as the VT220 did.
                let number = match n {
                    5 => 15,
                    6 => 17,
                    7 => 18,
                    8 => 19,
                    9 => 20,
                    10 => 21,
                    11 => 23,
                    _ => 24,
                };
                return tilde(number);
            }
        };
        if self.alt && !matches!(self.code, KeyCode::F(_)) {
            bytes.insert(0, 0x1b);
        }
        bytes
    }

    fn encode_char(self, c: char) -> Vec<u8> {
        let mut bytes = if self.ctrl {
            let control = match c.to_ascii_lowercase() {
                letter @ 'a'..='z' => Some(letter as u8 - b'a' + 1),
                '@' | ' ' | '2' => Some(0),
                '[' | '3' => Some(0x1b),
                '\\' | '4' => Some(0x1c),
                ']' | '5' => Some(0x1d),
                '^' | '6' => Some(0x1e),
                '_' | '/' | '7' => Some(0x1f),
                '?' | '8' => Some(0x7f),
                _ => None,
            };
            control.map_or_else(|| c.to_string().into_bytes(), |b| vec![b])
        } else if self.shift {
            c.to_uppercase().to_string().into_bytes()
        } else {
            c.to_string().into_bytes()
        };
        if self.alt {
            bytes.insert(0, 0x1b);
        }
        bytes
    }
}

impl FromStr for TermKey {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        let mut key = Self::plain(KeyCode::Enter);
        // `Ctrl++` is Ctrl and the plus key, so the last part is taken whole.
        let (modifiers, name) = text
            .strip_suffix("++")
            .map(|head| (head, "+"))
            .or_else(|| text.rsplit_once(['+', '-']).filter(|(_, n)| !n.is_empty()))
            .unwrap_or(("", text));
        for modifier in modifiers.split(['+', '-']).filter(|m| !m.is_empty()) {
            match modifier.to_ascii_lowercase().as_str() {
                "ctrl" | "control" | "c" => key.ctrl = true,
                "alt" | "meta" | "m" | "option" => key.alt = true,
                "shift" | "s" => key.shift = true,
                other => return Err(format!("unknown modifier '{other}' in key '{text}'")),
            }
        }
        key.code = match name.to_ascii_lowercase().as_str() {
            "enter" | "return" | "cr" => KeyCode::Enter,
            "tab" => KeyCode::Tab,
            "backtab" => {
                key.shift = true;
                KeyCode::Tab
            }
            "backspace" | "bs" => KeyCode::Backspace,
            "escape" | "esc" => KeyCode::Escape,
            "space" => KeyCode::Char(' '),
            "up" => KeyCode::Up,
            "down" => KeyCode::Down,
            "left" => KeyCode::Left,
            "right" => KeyCode::Right,
            "home" => KeyCode::Home,
            "end" => KeyCode::End,
            "pageup" | "pgup" => KeyCode::PageUp,
            "pagedown" | "pgdn" => KeyCode::PageDown,
            "insert" | "ins" => KeyCode::Insert,
            "delete" | "del" => KeyCode::Delete,
            lower => {
                if let Some(n) = lower
                    .strip_prefix('f')
                    .and_then(|n| n.parse::<u8>().ok())
                    .filter(|n| (1..=12).contains(n))
                {
                    KeyCode::F(n)
                } else {
                    let mut chars = name.chars();
                    match (chars.next(), chars.next()) {
                        (Some(c), None) => KeyCode::Char(c),
                        _ => {
                            return Err(format!(
                                "unknown key '{text}'. Keys are Enter, Tab, Backspace, Escape, Space, Up, Down, Left, Right, Home, End, PageUp, PageDown, Insert, Delete, F1 to F12, or one character, with Ctrl+, Alt+ or Shift+ in front"
                            ));
                        }
                    }
                }
            }
        };
        Ok(key)
    }
}

impl fmt::Display for TermKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.alt {
            f.write_str("Alt+")?;
        }
        if self.shift {
            f.write_str("Shift+")?;
        }
        match self.code {
            KeyCode::Char(' ') => f.write_str("Space"),
            KeyCode::Char(c) => write!(f, "{c}"),
            KeyCode::F(n) => write!(f, "F{n}"),
            other => write!(f, "{other:?}"),
        }
    }
}

impl Serialize for TermKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for TermKey {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        text.parse().map_err(serde::de::Error::custom)
    }
}

/// One piece of terminal input: text as typed, or a named key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum TermInput {
    /// Text, sent as UTF-8 exactly as given. A line break in it is sent as
    /// it is, so use the `Enter` key for the key a person presses.
    Text(String),
    /// A named key, pressed `repeat` times (once when left out).
    Key {
        /// `Enter`, `Tab`, `Backspace`, `Escape`, `Space`, `Up`, `Down`,
        /// `Left`, `Right`, `Home`, `End`, `PageUp`, `PageDown`, `Insert`,
        /// `Delete`, `F1` to `F12`, or one character, each optionally with
        /// `Ctrl+`, `Alt+` or `Shift+` in front, such as `Ctrl+C`.
        #[schemars(with = "String")]
        key: TermKey,
        /// How often to press it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        repeat: Option<u16>,
    },
}

/// Turn input into the bytes for the device.
///
/// # Errors
/// Returns an error if a key is repeated an absurd number of times.
pub fn encode_input(input: &[TermInput], application_cursor: bool) -> Result<Vec<u8>, String> {
    const MAX_REPEAT: u16 = 1000;
    let mut bytes = Vec::new();
    for item in input {
        match item {
            TermInput::Text(text) => bytes.extend_from_slice(text.as_bytes()),
            TermInput::Key { key, repeat } => {
                let times = repeat.unwrap_or(1);
                if times > MAX_REPEAT {
                    return Err(format!(
                        "{key} repeated {times} times; at most {MAX_REPEAT}"
                    ));
                }
                let one = key.encode(application_cursor);
                for _ in 0..times {
                    bytes.extend_from_slice(&one);
                }
            }
        }
    }
    Ok(bytes)
}

// ---------------------------------------------------------------- snapshots

/// What a snapshot of the screen should contain, and when to take it.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(default)]
pub struct TermView {
    /// Include colours and emphasis per row.
    pub styles: bool,
    /// Rows of scrollback above the screen to include, oldest first.
    pub history: u32,
    /// Wait until the screen is at another generation than this one. Left
    /// out, the snapshot is taken at once.
    pub after_generation: Option<u64>,
    /// How long to wait for that change, in milliseconds.
    pub wait_ms: Option<u64>,
}

/// A colour of a cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum TermColor {
    /// An entry of the 256-colour palette; 0 to 15 are the named colours.
    Index(u8),
    /// A 24-bit colour, as red, green and blue.
    Rgb(u8, u8, u8),
}

impl From<TermColor> for crate::control::Color {
    fn from(color: TermColor) -> Self {
        match color {
            TermColor::Index(i) => Self::Indexed(i),
            TermColor::Rgb(r, g, b) => Self::Rgb(r, g, b),
        }
    }
}

/// How a run of cells is drawn. Fields at their default are left out.
#[allow(clippy::struct_excessive_bools)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(default)]
pub struct TermStyle {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fg: Option<TermColor>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bg: Option<TermColor>,
    #[serde(skip_serializing_if = "is_false")]
    pub bold: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub dim: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub italic: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub underline: bool,
    #[serde(skip_serializing_if = "is_false")]
    pub inverse: bool,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a reference
const fn is_false(value: &bool) -> bool {
    !*value
}

impl From<TermStyle> for crate::control::Style {
    fn from(style: TermStyle) -> Self {
        Self {
            fg: style.fg.map(Into::into),
            bg: style.bg.map(Into::into),
            bold: style.bold,
            dim: style.dim,
            italic: style.italic,
            underline: style.underline,
            reverse: style.inverse,
        }
    }
}

/// A run of cells in one style, starting at a column.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TermSpan {
    /// Column of the first cell, from 0.
    pub col: u16,
    /// The text of the cells; a wide character occupies two columns.
    pub text: String,
    /// How the run is drawn.
    #[serde(flatten)]
    pub style: TermStyle,
}

/// Where the cursor is, counted from 0.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct TermCursor {
    pub row: u16,
    pub col: u16,
    /// Whether the program on the device shows it.
    pub visible: bool,
}

/// The screen of a terminal at one moment.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TermScreen {
    pub rows: u16,
    pub cols: u16,
    pub cursor: TermCursor,
    /// The rows of the screen as text, trailing blanks removed.
    pub lines: Vec<String>,
    /// Rows of scrollback above the screen, oldest first, as asked for.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub history: Vec<String>,
    /// Rows of scrollback there are in all.
    #[serde(default)]
    pub history_len: u32,
    /// Per row of the screen, its runs of cells, when styles were asked for.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub styles: Option<Vec<Vec<TermSpan>>>,
    /// Counts every change to the screen; pass it back to wait for the next.
    pub generation: u64,
    /// Milliseconds since the device last sent anything, if it has since the
    /// port was opened. A screen rebuilt from the raw log does not count.
    pub quiet_ms: Option<u64>,
    /// Whether a full-screen program switched to the alternate screen.
    #[serde(default)]
    pub alternate_screen: bool,
    /// Whether arrow keys are sent in application mode.
    #[serde(default)]
    pub application_cursor: bool,
    /// The window title the device set, if it set one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Who holds the keyboard, if anyone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard: Option<KeyboardHolder>,
}

impl TermScreen {
    /// The screen as one text, rows separated by line breaks.
    #[must_use]
    pub fn text(&self) -> String {
        self.lines.join("\n")
    }

    /// The row the cursor is on.
    #[must_use]
    pub fn cursor_line(&self) -> &str {
        self.lines
            .get(usize::from(self.cursor.row))
            .map_or("", String::as_str)
    }
}

/// What to wait for on a screen.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default)]
pub struct TermWaitFor {
    /// A regular expression the screen has to match.
    pub pattern: Option<String>,
    /// Match the pattern against the row the cursor is on only, which is
    /// where a prompt waits.
    pub cursor_line: bool,
    /// Milliseconds without output from the device. With a pattern, both
    /// have to hold.
    pub quiet_ms: Option<u64>,
    /// Count only a screen at another generation than this one, so a prompt
    /// still showing from before the last input does not match.
    pub after_generation: Option<u64>,
    /// Give up after this many milliseconds.
    pub timeout_ms: u64,
}

/// The longest a wait may be asked to last, in milliseconds.
pub const MAX_WAIT_MS: u64 = 10 * 60 * 1000;

// ----------------------------------------------------------------- emulator

/// Collects what the device asks its terminal, and answers it.
#[derive(Default)]
struct Responder {
    /// Bytes to send back to the device.
    replies: Vec<u8>,
    /// Off while replaying the raw log: those questions were answered when
    /// they were asked.
    answering: bool,
    title: Option<String>,
}

impl Responder {
    fn answer(&mut self, reply: &str) {
        if self.answering {
            self.replies.extend_from_slice(reply.as_bytes());
        }
    }
}

impl vt100::Callbacks for Responder {
    fn set_window_title(&mut self, _: &mut vt100::Screen, title: &[u8]) {
        self.title = Some(String::from_utf8_lossy(title).into_owned());
    }

    fn unhandled_escape(&mut self, _: &mut vt100::Screen, i1: Option<u8>, _i2: Option<u8>, b: u8) {
        // DECID, the VT52-era way of asking what the terminal is.
        if i1.is_none() && b == b'Z' {
            self.answer(PRIMARY_ATTRIBUTES);
        }
    }

    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        _i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let first = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        match (i1, c, first) {
            // Device status: "I am fine".
            (None, 'n', 5) => self.answer("\x1b[0n"),
            // Cursor position report, the question behind most "how big is
            // my terminal" probes: move far right and down, then ask.
            (None, 'n', 6) => {
                let (row, col) = screen.cursor_position();
                self.answer(&format!("\x1b[{};{}R", row + 1, col + 1));
            }
            (Some(b'?'), 'n', 6) => {
                let (row, col) = screen.cursor_position();
                self.answer(&format!("\x1b[?{};{}R", row + 1, col + 1));
            }
            (None, 'c', 0) => self.answer(PRIMARY_ATTRIBUTES),
            // Secondary attributes: a VT100, firmware version 0.
            // Only a request without parameters (or a single 0): the reply
            // itself is `ESC [ > 0;0;0 c` and must not answer itself when it
            // loops back.
            (Some(b'>'), 'c', 0) if params.len() <= 1 && params.iter().all(|p| p.len() <= 1) => {
                self.answer("\x1b[>0;0;0c");
            }
            // The text area in characters.
            (None, 't', 18) => {
                let (rows, cols) = screen.size();
                self.answer(&format!("\x1b[8;{rows};{cols}t"));
            }
            _ => {}
        }
    }
}

/// A VT100 with advanced video, which is what nearly every device expects.
const PRIMARY_ATTRIBUTES: &str = "\x1b[?1;2c";

struct State {
    parser: vt100::Parser<Responder>,
    config: TerminalConfig,
    generation: u64,
    last_output: Option<Instant>,
    holder: Option<(TermClient, Instant)>,
}

impl State {
    fn holder(&self, now: Instant) -> Option<KeyboardHolder> {
        let (client, since) = self.holder.as_ref()?;
        let idle = now.saturating_duration_since(*since);
        let remaining = KEYBOARD_TTL.checked_sub(idle)?;
        Some(KeyboardHolder {
            client: client.clone(),
            idle_ms: millis(idle),
            expires_in_ms: millis(remaining).max(1),
        })
    }
}

fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// The terminal of one port.
pub struct Terminal {
    state: Mutex<State>,
    changed: watch::Sender<u64>,
}

impl fmt::Debug for Terminal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Terminal")
            .field("generation", &*self.changed.borrow())
            .finish_non_exhaustive()
    }
}

impl Terminal {
    /// A blank terminal.
    ///
    /// A size outside 1 to [`MAX_SIDE`] falls back to the default, so a bad
    /// configuration costs the screen its size rather than the port.
    #[must_use]
    pub fn new(config: TerminalConfig) -> Self {
        let mut config = config;
        let (rows, cols) = checked_size(config.rows, config.cols).unwrap_or_else(|e| {
            tracing::warn!("terminal size: {e}; using {DEFAULT_COLS}x{DEFAULT_ROWS}");
            config.rows = DEFAULT_ROWS;
            config.cols = DEFAULT_COLS;
            checked_size(DEFAULT_ROWS, DEFAULT_COLS).unwrap_or((NonZeroU16::MIN, NonZeroU16::MIN))
        });
        let parser = vt100::Parser::new_with_callbacks(
            rows,
            cols,
            config.scrollback,
            Responder {
                answering: true,
                ..Responder::default()
            },
        );
        Self {
            state: Mutex::new(State {
                parser,
                config,
                generation: 0,
                last_output: None,
                holder: None,
            }),
            changed: watch::channel(0).0,
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The settings the terminal runs with.
    #[must_use]
    pub fn config(&self) -> TerminalConfig {
        self.lock().config
    }

    /// Rebuild the screen from bytes received earlier.
    ///
    /// Questions in them are not answered again, and they do not count as
    /// output for a wait.
    pub fn replay<'a>(&self, chunks: impl IntoIterator<Item = &'a [u8]>) {
        let mut state = self.lock();
        state.parser.callbacks_mut().answering = false;
        for chunk in chunks {
            state.parser.process(chunk);
        }
        state.parser.callbacks_mut().answering = true;
        let generation = Self::bump(&mut state);
        drop(state);
        self.changed.send_replace(generation);
    }

    /// Process bytes the device sent, and return what the terminal answers.
    pub fn feed(&self, bytes: &[u8]) -> Vec<u8> {
        let mut state = self.lock();
        state.parser.process(bytes);
        state.last_output = Some(Instant::now());
        let replies = std::mem::take(&mut state.parser.callbacks_mut().replies);
        let generation = Self::bump(&mut state);
        drop(state);
        self.changed.send_replace(generation);
        replies
    }

    /// Start over with a blank screen and no scrollback, keeping the size.
    pub fn reset(&self) {
        let mut state = self.lock();
        let (rows, cols) = state.parser.screen().size();
        let (rows, cols) = (rows.get(), cols.get());
        let scrollback = state.config.scrollback;
        state.parser = vt100::Parser::new_with_callbacks(
            NonZeroU16::new(rows).unwrap_or(NonZeroU16::MIN),
            NonZeroU16::new(cols).unwrap_or(NonZeroU16::MIN),
            scrollback,
            Responder {
                answering: true,
                ..Responder::default()
            },
        );
        let generation = Self::bump(&mut state);
        drop(state);
        self.changed.send_replace(generation);
    }

    /// Change the size of the screen.
    ///
    /// # Errors
    /// Returns an error if a side is 0 or larger than [`MAX_SIDE`].
    pub fn resize(&self, rows: u16, cols: u16) -> Result<(), String> {
        let (r, c) = checked_size(rows, cols)?;
        let mut state = self.lock();
        state.parser.set_size(r, c);
        state.config.rows = rows;
        state.config.cols = cols;
        let generation = Self::bump(&mut state);
        drop(state);
        self.changed.send_replace(generation);
        Ok(())
    }

    /// Count a change. The caller publishes the result once it has let go
    /// of the state, so a woken waiter does not block on the lock.
    const fn bump(state: &mut State) -> u64 {
        state.generation = state.generation.wrapping_add(1);
        state.generation
    }

    /// A receiver that wakes on every change to the screen.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changed.subscribe()
    }

    /// The generation of the screen now.
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.lock().generation
    }

    /// How long the device has been quiet, if it ever sent anything.
    #[must_use]
    pub fn quiet_for(&self) -> Option<Duration> {
        self.lock().last_output.map(|at| at.elapsed())
    }

    /// Whether arrows go out in application mode now.
    #[must_use]
    pub fn application_cursor(&self) -> bool {
        self.lock().parser.screen().application_cursor()
    }

    /// Take the keyboard for `client`, or keep it.
    ///
    /// # Errors
    /// Returns [`KeyboardBusy`] if someone else holds it and `take` is off.
    pub fn claim(&self, client: &TermClient, take: bool) -> Result<(), KeyboardBusy> {
        let now = Instant::now();
        let mut state = self.lock();
        if let Some(current) = state.holder(now)
            && current.client.id != client.id
            && !take
        {
            return Err(KeyboardBusy {
                holder: current.client,
                remaining: Duration::from_millis(current.expires_in_ms),
            });
        }
        let changed = state
            .holder
            .as_ref()
            .is_none_or(|(held, _)| held.id != client.id);
        state.holder = Some((client.clone(), now));
        // The holder is part of what a surface shows.
        let generation = changed.then(|| Self::bump(&mut state));
        drop(state);
        if let Some(generation) = generation {
            self.changed.send_replace(generation);
        }
        Ok(())
    }

    /// Give the keyboard up, if `client_id` holds it. Returns whether it did.
    pub fn release(&self, client_id: &str) -> bool {
        let mut state = self.lock();
        let held = state
            .holder
            .as_ref()
            .is_some_and(|(client, _)| client.id == client_id);
        let generation = held.then(|| {
            state.holder = None;
            Self::bump(&mut state)
        });
        drop(state);
        if let Some(generation) = generation {
            self.changed.send_replace(generation);
        }
        held
    }

    /// Who holds the keyboard now.
    #[must_use]
    pub fn keyboard(&self) -> Option<KeyboardHolder> {
        self.lock().holder(Instant::now())
    }

    /// The screen as it is now.
    #[must_use]
    pub fn snapshot(&self, view: &TermView) -> TermScreen {
        let now = Instant::now();
        let mut state = self.lock();
        let history = read_history(&mut state.parser, view.history.min(MAX_HISTORY));
        let screen = state.parser.screen();
        let (rows, cols) = screen.size();
        let (rows, cols) = (rows.get(), cols.get());
        let (row, col) = screen.cursor_position();
        let lines = screen
            .rows(0, cols)
            .map(|line| line.trim_end().to_owned())
            .collect();
        let styles = view.styles.then(|| {
            (0..rows)
                .map(|r| row_spans(screen, r, cols))
                .collect::<Vec<_>>()
        });
        TermScreen {
            rows,
            cols,
            cursor: TermCursor {
                row,
                col,
                visible: !screen.hide_cursor(),
            },
            lines,
            history,
            history_len: u32::try_from(screen.scrollback_len()).unwrap_or(u32::MAX),
            styles,
            generation: state.generation,
            quiet_ms: state
                .last_output
                .map(|at| millis(now.saturating_duration_since(at))),
            alternate_screen: screen.alternate_screen(),
            application_cursor: screen.application_cursor(),
            title: state
                .parser
                .callbacks()
                .title
                .clone()
                .filter(|t| !t.is_empty()),
            keyboard: state.holder(now),
        }
    }
}

/// The last `count` rows of scrollback, oldest first.
///
/// `vt100` shows scrollback by moving its view up, so this moves the view a
/// screen at a time and puts it back at the bottom afterwards.
fn read_history(parser: &mut vt100::Parser<Responder>, count: u32) -> Vec<String> {
    if count == 0 {
        return Vec::new();
    }
    let screen = parser.screen_mut();
    let total = screen.scrollback_len();
    let wanted = total.min(usize::try_from(count).unwrap_or(usize::MAX));
    let (rows, cols) = screen.size();
    let (rows, cols) = (rows.get(), cols.get());
    let mut out = VecDeque::with_capacity(wanted);
    // Index of the oldest row still to read, counted from the oldest row kept.
    let mut next = total - wanted;
    while next < total {
        let offset = total - next;
        screen.set_scrollback(offset);
        let take = offset.min(usize::from(rows));
        out.extend(
            screen
                .rows(0, cols)
                .take(take)
                .map(|line| line.trim_end().to_owned()),
        );
        next += take;
    }
    screen.set_scrollback(0);
    out.into()
}

/// The runs of one row, each in one style.
///
/// Trailing blank cells in the default style are left out, so an empty row
/// has no runs.
fn row_spans(screen: &vt100::Screen, row: u16, cols: u16) -> Vec<TermSpan> {
    let mut spans: Vec<TermSpan> = Vec::new();
    for col in 0..cols {
        let Some(cell) = screen.cell(row, col) else {
            continue;
        };
        if cell.is_wide_continuation() {
            continue;
        }
        let style = cell_style(cell);
        let text = if cell.has_contents() {
            cell.contents()
        } else {
            " "
        };
        match spans.last_mut() {
            Some(last) if last.style == style => last.text.push_str(text),
            _ => spans.push(TermSpan {
                col,
                text: text.to_owned(),
                style,
            }),
        }
    }
    if let Some(last) = spans.last_mut()
        && last.style.bg.is_none()
        && !last.style.inverse
        && !last.style.underline
    {
        let trimmed = last.text.trim_end().len();
        last.text.truncate(trimmed);
        if last.text.is_empty() {
            spans.pop();
        }
    }
    spans
}

fn cell_style(cell: &vt100::Cell) -> TermStyle {
    let color = |c: vt100::Color| match c {
        vt100::Color::Default => None,
        vt100::Color::Idx(i) => Some(TermColor::Index(i)),
        vt100::Color::Rgb(r, g, b) => Some(TermColor::Rgb(r, g, b)),
    };
    TermStyle {
        fg: color(cell.fgcolor()),
        bg: color(cell.bgcolor()),
        bold: cell.bold(),
        dim: cell.dim(),
        italic: cell.italic(),
        underline: cell.underline(),
        inverse: cell.inverse(),
    }
}

/// Whether `screen` satisfies `wait`: `None` if not, otherwise the text the
/// pattern matched, if there was a pattern.
#[must_use]
pub fn matches(
    screen: &TermScreen,
    pattern: Option<&regex::Regex>,
    wait: &TermWaitFor,
) -> Option<Option<String>> {
    if wait.after_generation == Some(screen.generation) {
        return None;
    }
    // A device that never sent anything has been quiet all along.
    if let Some(quiet) = wait.quiet_ms
        && screen.quiet_ms.is_some_and(|q| q < quiet)
    {
        return None;
    }
    pattern.map_or(Some(None), |re| {
        let text = if wait.cursor_line {
            screen.cursor_line().to_owned()
        } else {
            screen.text()
        };
        re.find(&text).map(|m| Some(m.as_str().to_owned()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_size_out_of_range_is_refused_when_the_configuration_is_read() {
        let good: TerminalConfig = toml::from_str("rows = 40\ncols = 132").expect("valid");
        assert_eq!(
            (good.rows, good.cols, good.scrollback),
            (40, 132, DEFAULT_SCROLLBACK)
        );
        for bad in ["rows = 0", "cols = 1001"] {
            let error = toml::from_str::<TerminalConfig>(bad)
                .expect_err(bad)
                .to_string();
            assert!(error.contains("between 1 and 1000"), "{error}");
        }
    }

    fn term(rows: u16, cols: u16) -> Terminal {
        Terminal::new(TerminalConfig {
            rows,
            cols,
            ..TerminalConfig::default()
        })
    }

    fn key(text: &str) -> TermKey {
        text.parse().unwrap()
    }

    #[test]
    fn a_screen_that_is_cleared_and_redrawn_shows_the_last_drawing() {
        let t = term(5, 20);
        t.feed(b"boot log\r\nmore log\r\n");
        t.feed(b"\x1b[2J\x1b[H[admin@MikroTik] > ");
        let screen = t.snapshot(&TermView::default());
        assert_eq!(screen.lines[0], "[admin@MikroTik] >");
        assert!(screen.lines[1..].iter().all(String::is_empty));
        assert_eq!((screen.cursor.row, screen.cursor.col), (0, 19));
        assert_eq!(screen.cursor_line(), "[admin@MikroTik] >");
    }

    #[test]
    fn the_terminal_answers_what_the_device_asks() {
        let t = term(24, 80);
        // Far right and down, then "where am I": the usual size probe.
        let reply = t.feed(b"\x1b[999;999H\x1b[6n");
        assert_eq!(reply, b"\x1b[24;80R");
        assert_eq!(t.feed(b"\x1b[5n"), b"\x1b[0n");
        assert_eq!(t.feed(b"\x1b[c"), b"\x1b[?1;2c");
        assert_eq!(t.feed(b"\x1b[0c"), b"\x1b[?1;2c");
        assert_eq!(t.feed(b"\x1b[>c"), b"\x1b[>0;0;0c");
        assert_eq!(t.feed(b"\x1b[>0c"), b"\x1b[>0;0;0c");
        // The reply looped back is not a request.
        assert_eq!(t.feed(b"\x1b[>0;0;0c"), b"");
        assert_eq!(t.feed(b"\x1b[18t"), b"\x1b[8;24;80t");
        assert_eq!(t.feed(b"\x1bZ"), b"\x1b[?1;2c");
        assert_eq!(t.feed(b"plain text"), b"");
    }

    #[test]
    fn replayed_questions_are_not_answered_again() {
        let t = term(24, 80);
        t.replay([b"hello\x1b[6n".as_slice()]);
        assert_eq!(t.quiet_for(), None, "a replay is not output");
        assert_eq!(t.feed(b""), b"");
        assert_eq!(t.snapshot(&TermView::default()).lines[0], "hello");
        assert_eq!(t.feed(b"\x1b[6n"), b"\x1b[1;6R");
    }

    #[test]
    fn styles_come_as_runs_and_trailing_blanks_are_dropped() {
        let t = term(3, 20);
        t.feed(b"\x1b[1;31mred\x1b[0m plain   ");
        let screen = t.snapshot(&TermView {
            styles: true,
            ..TermView::default()
        });
        let spans = &screen.styles.as_ref().unwrap()[0];
        assert_eq!(spans.len(), 2);
        assert_eq!(spans[0].text, "red");
        assert_eq!(spans[0].style.fg, Some(TermColor::Index(1)));
        assert!(spans[0].style.bold);
        assert_eq!(spans[1].col, 3);
        assert_eq!(spans[1].text, " plain");
        assert_eq!(screen.styles.as_ref().unwrap()[1], []);
        // The wire leaves default fields out.
        let json = serde_json::to_string(&spans[1]).unwrap();
        assert_eq!(json, r#"{"col":3,"text":" plain"}"#);
    }

    #[test]
    fn history_returns_rows_that_scrolled_off_oldest_first() {
        let t = term(3, 10);
        for i in 0..10 {
            t.feed(format!("row {i}\r\n").as_bytes());
        }
        let screen = t.snapshot(&TermView {
            history: 5,
            ..TermView::default()
        });
        assert_eq!(screen.lines, ["row 8", "row 9", ""]);
        assert_eq!(screen.history_len, 8);
        assert_eq!(
            screen.history,
            ["row 3", "row 4", "row 5", "row 6", "row 7"]
        );
        // Reading history leaves the view at the bottom.
        assert_eq!(t.snapshot(&TermView::default()).lines[0], "row 8");
        let all = t.snapshot(&TermView {
            history: 100,
            ..TermView::default()
        });
        assert_eq!(all.history.len(), 8);
        assert_eq!(all.history[0], "row 0");
    }

    #[test]
    fn keys_are_encoded_as_a_vt100_sends_them() {
        assert_eq!(key("Enter").encode(false), b"\r");
        assert_eq!(key("Ctrl+C").encode(false), [0x03]);
        assert_eq!(key("ctrl-a").encode(false), [0x01]);
        assert_eq!(key("Ctrl+]").encode(false), [0x1d]);
        assert_eq!(key("Up").encode(false), b"\x1b[A");
        assert_eq!(key("Up").encode(true), b"\x1bOA");
        assert_eq!(key("Ctrl+Right").encode(true), b"\x1b[1;5C");
        assert_eq!(key("F1").encode(false), b"\x1bOP");
        assert_eq!(key("F5").encode(false), b"\x1b[15~");
        assert_eq!(key("F12").encode(false), b"\x1b[24~");
        assert_eq!(key("Delete").encode(false), b"\x1b[3~");
        assert_eq!(key("Shift+Tab").encode(false), b"\x1b[Z");
        assert_eq!(key("Alt+x").encode(false), b"\x1bx");
        assert_eq!(key("Backspace").encode(false), [0x7f]);
        assert_eq!(key("Space").encode(false), b" ");
        assert_eq!(key("Ctrl++").code, KeyCode::Char('+'));
        assert!("Hyper+X".parse::<TermKey>().is_err());
        assert!("Banana".parse::<TermKey>().is_err());
        assert_eq!(key("ctrl+c").to_string(), "Ctrl+c");
    }

    #[test]
    fn input_mixes_text_and_keys_in_order() {
        let input: Vec<TermInput> =
            serde_json::from_str(r#"["admin", {"key": "Enter"}, {"key": "Up", "repeat": 2}]"#)
                .unwrap();
        assert_eq!(encode_input(&input, false).unwrap(), b"admin\r\x1b[A\x1b[A");
        let wrong: Result<Vec<TermInput>, _> = serde_json::from_str(r#"[{"key": "Nope"}]"#);
        assert!(wrong.is_err());
    }

    #[test]
    fn the_keyboard_belongs_to_whoever_types_until_released() {
        let t = term(24, 80);
        let agent = TermClient {
            id: "mcp-1".into(),
            kind: TermClientKind::Mcp,
        };
        let person = TermClient {
            id: "tui-2".into(),
            kind: TermClientKind::Tui,
        };
        assert_eq!(t.keyboard(), None);
        t.claim(&agent, false).unwrap();
        t.claim(&agent, false).unwrap();
        let busy = t.claim(&person, false).unwrap_err();
        assert_eq!(busy.holder, agent);
        assert!(busy.to_string().contains("MCP agent (mcp-1)"));
        assert_eq!(t.keyboard().unwrap().client, agent);

        // A release by someone else changes nothing; the holder's does.
        assert!(!t.release("tui-2"));
        assert!(t.release("mcp-1"));
        t.claim(&person, false).unwrap();
        // Taking over is always possible, and explicit.
        t.claim(&agent, true).unwrap();
        assert_eq!(t.keyboard().unwrap().client, agent);
    }

    #[test]
    fn a_wait_counts_only_what_changed_after_the_given_generation() {
        let t = term(5, 30);
        t.feed(b"router > ");
        let before = t.snapshot(&TermView::default());
        let prompt = regex::Regex::new(r"> $|>$").unwrap();
        let wait = TermWaitFor {
            pattern: Some("unused".into()),
            cursor_line: true,
            after_generation: Some(before.generation),
            ..TermWaitFor::default()
        };
        assert_eq!(matches(&before, Some(&prompt), &wait), None);
        t.feed(b"print\r\nok\r\nrouter > ");
        let after = t.snapshot(&TermView::default());
        assert_eq!(
            matches(&after, Some(&prompt), &wait),
            Some(Some(">".into()))
        );
        // Quiet for a while is part of the condition when asked for.
        let quiet = TermWaitFor {
            quiet_ms: Some(60_000),
            ..TermWaitFor::default()
        };
        assert_eq!(matches(&after, None, &quiet), None);
    }

    #[test]
    fn resizing_keeps_the_screen_and_refuses_nonsense() {
        let t = term(24, 80);
        t.feed(b"hello");
        t.resize(40, 132).unwrap();
        let screen = t.snapshot(&TermView::default());
        assert_eq!((screen.rows, screen.cols), (40, 132));
        assert_eq!(screen.lines[0], "hello");
        assert_eq!(t.config().cols, 132);
        assert!(t.resize(0, 80).is_err());
        assert!(t.resize(24, MAX_SIDE + 1).is_err());
        // A broken configuration falls back instead of failing the port.
        let fallback = term(0, 80).snapshot(&TermView::default());
        assert_eq!((fallback.rows, fallback.cols), (DEFAULT_ROWS, DEFAULT_COLS));
    }

    #[test]
    fn the_title_and_the_modes_a_program_sets_are_reported() {
        let t = term(24, 80);
        t.feed(b"\x1b]0;router\x07\x1b[?1h\x1b[?1049h");
        let screen = t.snapshot(&TermView::default());
        assert_eq!(screen.title.as_deref(), Some("router"));
        assert!(screen.application_cursor);
        assert!(screen.alternate_screen);
        t.reset();
        let screen = t.snapshot(&TermView::default());
        assert!(!screen.alternate_screen);
        assert_eq!(screen.title, None);
    }
}
