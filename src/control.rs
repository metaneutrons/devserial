// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Terminal control codes in captured text, for the surfaces that show it.
//!
//! A device console sends more than text. `ESC [ 1 ; 31 m` makes what follows
//! bold and red, `ESC [ 1 ; 1 H` moves the cursor, `ESC [ J` clears the
//! screen, `ESC c` resets the terminal, and a line editor answers a backspace
//! with `BS`. The capture keeps these bytes as they came. A screen that shows
//! the capture as a log interprets what fits a log and drops the rest:
//!
//! - select graphic rendition (SGR, `ESC [ … m`) becomes a [`Style`] on the
//!   text that follows: bold, dim, italic, underline, reverse, and the
//!   foreground and background colour from the 16 named colours, the
//!   256-colour palette or 24-bit RGB,
//! - every other escape sequence (cursor moves, screen clears, character
//!   sets, OSC and DCS strings, `ESC c`) is removed, because a log has no
//!   cursor to move,
//! - a backspace removes the character before it, as on the device's screen,
//! - a tab stays, every other C0 control and DEL are removed.
//!
//! The style starts plain on every line. Consoles that colour their log end
//! each line with a reset, and a line read on its own, out of a filter or a
//! scrolled view, cannot know what an earlier line left behind.

/// A colour as a terminal names it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Color {
    /// An entry of the 256-colour palette; 0 to 15 are the named colours.
    Indexed(u8),
    /// A 24-bit colour.
    Rgb(u8, u8, u8),
}

impl Color {
    /// The colour as RGB, with the named colours as xterm shows them.
    #[must_use]
    pub const fn rgb(self) -> (u8, u8, u8) {
        const NAMED: [(u8, u8, u8); 16] = [
            (0, 0, 0),
            (205, 0, 0),
            (0, 205, 0),
            (205, 205, 0),
            (0, 0, 238),
            (205, 0, 205),
            (0, 205, 205),
            (229, 229, 229),
            (127, 127, 127),
            (255, 0, 0),
            (0, 255, 0),
            (255, 255, 0),
            (92, 92, 255),
            (255, 0, 255),
            (0, 255, 255),
            (255, 255, 255),
        ];
        const fn cube(v: u8) -> u8 {
            if v == 0 { 0 } else { 55 + v * 40 }
        }
        match self {
            Self::Rgb(r, g, b) => (r, g, b),
            Self::Indexed(i) if i < 16 => NAMED[i as usize],
            Self::Indexed(i) if i < 232 => {
                let i = i - 16;
                (cube(i / 36), cube((i / 6) % 6), cube(i % 6))
            }
            Self::Indexed(i) => {
                let level = 8 + (i - 232) * 10;
                (level, level, level)
            }
        }
    }
}

/// How a piece of text is drawn, as SGR sequences set it.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Style {
    pub fg: Option<Color>,
    pub bg: Option<Color>,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub reverse: bool,
}

impl Style {
    /// Whether this is the style of text no sequence has touched.
    #[must_use]
    pub fn is_plain(&self) -> bool {
        *self == Self::default()
    }

    /// Apply the parameters of one SGR sequence.
    fn apply(&mut self, params: &str) {
        let mut codes = params.split([';', ':']).map(|p| {
            if p.is_empty() {
                0
            } else {
                p.parse::<u16>().unwrap_or(u16::MAX)
            }
        });
        while let Some(code) = codes.next() {
            match code {
                0 => *self = Self::default(),
                1 => self.bold = true,
                2 => self.dim = true,
                3 => self.italic = true,
                4 => self.underline = true,
                7 => self.reverse = true,
                22 => {
                    self.bold = false;
                    self.dim = false;
                }
                23 => self.italic = false,
                24 => self.underline = false,
                27 => self.reverse = false,
                30..=37 => self.fg = Some(Color::Indexed(byte(code - 30))),
                38 => self.fg = extended(&mut codes),
                39 => self.fg = None,
                40..=47 => self.bg = Some(Color::Indexed(byte(code - 40))),
                48 => self.bg = extended(&mut codes),
                49 => self.bg = None,
                90..=97 => self.fg = Some(Color::Indexed(byte(code - 90 + 8))),
                100..=107 => self.bg = Some(Color::Indexed(byte(code - 100 + 8))),
                // Blink, hidden, strike-through, fonts: nothing a log shows.
                _ => {}
            }
        }
    }

    /// The SGR sequence that sets this style from plain, for a terminal.
    #[must_use]
    pub fn to_sgr(&self) -> String {
        use std::fmt::Write as _;

        let mut codes = String::from("0");
        for (on, code) in [
            (self.bold, "1"),
            (self.dim, "2"),
            (self.italic, "3"),
            (self.underline, "4"),
            (self.reverse, "7"),
        ] {
            if on {
                let _ = write!(codes, ";{code}");
            }
        }
        for (color, base) in [(self.fg, 38), (self.bg, 48)] {
            match color {
                Some(Color::Indexed(i)) => {
                    let _ = write!(codes, ";{base};5;{i}");
                }
                Some(Color::Rgb(r, g, b)) => {
                    let _ = write!(codes, ";{base};2;{r};{g};{b}");
                }
                None => {}
            }
        }
        format!("\x1b[{codes}m")
    }
}

/// A colour given as `5;n` or `2;r;g;b` after 38 or 48.
fn extended(codes: &mut impl Iterator<Item = u16>) -> Option<Color> {
    match codes.next()? {
        5 => Some(Color::Indexed(byte(codes.next()?))),
        2 => Some(Color::Rgb(
            byte(codes.next()?),
            byte(codes.next()?),
            byte(codes.next()?),
        )),
        _ => None,
    }
}

fn byte(value: u16) -> u8 {
    u8::try_from(value).unwrap_or(u8::MAX)
}

/// A run of text drawn in one style.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Segment {
    pub text: String,
    pub style: Style,
}

/// Interpret the control codes of one line into styled text.
///
/// Neighbouring runs in the same style are merged, and empty runs are left
/// out, so plain text comes back as a single plain segment.
#[must_use]
pub fn segments(text: &str) -> Vec<Segment> {
    let mut out: Vec<Segment> = Vec::new();
    let mut style = Style::default();
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => {
                if let Some(params) = read_escape(&mut chars) {
                    style.apply(&params);
                }
            }
            // The 8-bit CSI, which some devices send instead of `ESC [`.
            '\u{9b}' => {
                if let Some(params) = read_csi(&mut chars) {
                    style.apply(&params);
                }
            }
            '\u{8}' => {
                // Erase the last character drawn, whatever its style.
                while let Some(last) = out.last_mut() {
                    if last.text.pop().is_some() {
                        if last.text.is_empty() {
                            out.pop();
                        }
                        break;
                    }
                    out.pop();
                }
            }
            c if is_control(c) => {}
            c => match out.last_mut() {
                Some(last) if last.style == style => last.text.push(c),
                _ => out.push(Segment {
                    text: c.to_string(),
                    style,
                }),
            },
        }
    }
    out
}

/// Whether any part of `text` carries colour or emphasis of its own.
#[must_use]
pub fn is_styled(text: &str) -> bool {
    text.contains(['\x1b', '\u{9b}']) && segments(text).iter().any(|s| !s.style.is_plain())
}

/// Remove terminal control codes from `text` for display, keeping only text.
///
/// The words of [`segments`] without their style: what a filter matches,
/// what is copied, and what a surface without colour shows. Returns the text
/// unchanged when it holds no control character, which is the common case,
/// without allocating.
#[must_use]
pub fn interpret(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.chars().any(is_control) {
        return std::borrow::Cow::Borrowed(text);
    }
    std::borrow::Cow::Owned(segments(text).into_iter().map(|s| s.text).collect())
}

/// The text with its colour and emphasis as SGR sequences, and nothing else.
///
/// For a terminal that should show the device's colours but not its cursor
/// moves and screen clears.
#[must_use]
pub fn colored(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.chars().any(is_control) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut styled = false;
    for segment in segments(text) {
        if segment.style.is_plain() {
            if styled {
                out.push_str("\x1b[0m");
                styled = false;
            }
        } else {
            out.push_str(&segment.style.to_sgr());
            styled = true;
        }
        out.push_str(&segment.text);
    }
    if styled {
        out.push_str("\x1b[0m");
    }
    std::borrow::Cow::Owned(out)
}

/// Make control codes visible instead of acting on them, as `\x1b`.
///
/// For a screen that shows the capture as received: writing an ESC to a
/// terminal would move that terminal's own cursor, and a window shows
/// nothing for it at all.
#[must_use]
pub fn visible(text: &str) -> std::borrow::Cow<'_, str> {
    use std::fmt::Write as _;

    if !text.chars().any(is_control) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if is_control(c) {
            let _ = write!(out, "\\x{:02x}", u32::from(c));
        } else {
            out.push(c);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// What [`segments`] acts on: C0 controls except tab, DEL and the C1 range.
const fn is_control(c: char) -> bool {
    matches!(c, '\0'..='\x1f' | '\x7f' | '\u{80}'..='\u{9f}') && c != '\t'
}

/// Read the rest of an escape sequence whose `ESC` has been read.
///
/// Returns the parameters when it was an SGR sequence, so the caller can
/// apply them, and `None` for any other sequence, which is dropped.
fn read_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    match chars.next() {
        Some('[') => read_csi(chars),
        // OSC, DCS, SOS, PM and APC run until BEL or the string terminator.
        Some(']' | 'P' | 'X' | '^' | '_') => {
            skip_string(chars);
            None
        }
        // Intermediate bytes, as in `ESC ( B` (character set), then one final byte.
        Some(' '..='/') => {
            while chars.next_if(|c| matches!(c, ' '..='/')).is_some() {}
            chars.next();
            None
        }
        // A two-byte sequence such as `ESC c` or `ESC 7`, or a lone ESC at
        // the end of the text: either way nothing more belongs to it.
        Some(_) | None => None,
    }
}

/// Read a control sequence after `ESC [`: parameters, intermediates, final
/// byte. Returns the parameters of an SGR sequence (final byte `m`).
fn read_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) -> Option<String> {
    let mut params = String::new();
    while let Some(c) = chars.next_if(|c| matches!(c, '0'..='?')) {
        params.push(c);
    }
    let mut intermediates = false;
    while chars.next_if(|c| matches!(c, ' '..='/')).is_some() {
        intermediates = true;
    }
    let last = chars.next_if(|c| matches!(c, '@'..='~'));
    // A private sequence (`ESC [ ? …`) or one with intermediates is not SGR.
    (last == Some('m') && !intermediates && !params.starts_with(['<', '=', '>', '?']))
        .then_some(params)
}

/// Skip a control string up to BEL or `ESC \`.
fn skip_string(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while let Some(c) = chars.next() {
        match c {
            '\x07' => return,
            '\x1b' => {
                chars.next_if_eq(&'\\');
                return;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_text_is_borrowed() {
        assert!(matches!(
            interpret("MikroTik 7.24.5"),
            std::borrow::Cow::Borrowed(_)
        ));
    }

    #[test]
    fn routeros_screen_reset_disappears() {
        // What RouterOS sends before its login banner.
        let raw = "\x1b[1;1H\x1b[H\x1b[J\x1bcMikroTik 7.24.5 (stable)\r\r";
        assert_eq!(interpret(raw), "MikroTik 7.24.5 (stable)");
    }

    #[test]
    fn colours_become_styles_and_the_text_stays_whole() {
        let line = segments("\x1b[1;31mE\x1b[0m (12) boot");
        assert_eq!(line.len(), 2);
        assert_eq!(line[0].text, "E");
        assert_eq!(
            line[0].style,
            Style {
                fg: Some(Color::Indexed(1)),
                bold: true,
                ..Style::default()
            }
        );
        assert_eq!(line[1].text, " (12) boot");
        assert!(line[1].style.is_plain());
        assert!(is_styled("\x1b[1;31mE\x1b[0m"));
        assert!(!is_styled("\x1b[1;1H\x1b[JMikroTik"));
    }

    #[test]
    fn every_colour_form_is_understood() {
        let style = |seq: &str| segments(&format!("{seq}x"))[0].style;
        assert_eq!(style("\x1b[32m").fg, Some(Color::Indexed(2)));
        assert_eq!(style("\x1b[92m").fg, Some(Color::Indexed(10)));
        assert_eq!(style("\x1b[44m").bg, Some(Color::Indexed(4)));
        assert_eq!(style("\x1b[103m").bg, Some(Color::Indexed(11)));
        assert_eq!(style("\x1b[38;5;208m").fg, Some(Color::Indexed(208)));
        assert_eq!(style("\x1b[38;2;1;2;3m").fg, Some(Color::Rgb(1, 2, 3)));
        assert_eq!(style("\x1b[48:2:9:8:7m").bg, Some(Color::Rgb(9, 8, 7)));
        let all = style("\x1b[1;2;3;4;7m");
        assert!(all.bold && all.dim && all.italic && all.underline && all.reverse);
        assert!(style("\x1b[1m\x1b[22m").is_plain());
        assert!(style("\x1b[31m\x1b[39m").is_plain());
        assert!(style("\x1b[1;31m\x1b[m").is_plain(), "an empty SGR resets");
    }

    #[test]
    fn palette_colours_resolve_to_rgb() {
        assert_eq!(Color::Indexed(1).rgb(), (205, 0, 0));
        assert_eq!(Color::Indexed(16).rgb(), (0, 0, 0));
        assert_eq!(Color::Indexed(196).rgb(), (255, 0, 0));
        assert_eq!(Color::Indexed(232).rgb(), (8, 8, 8));
        assert_eq!(Color::Indexed(255).rgb(), (238, 238, 238));
    }

    #[test]
    fn a_terminal_gets_the_colours_without_the_cursor_moves() {
        assert_eq!(
            colored("\x1b[H\x1b[J\x1b[1;31mE\x1b[0m ok"),
            "\x1b[0;1;38;5;1mE\x1b[0m ok"
        );
        assert_eq!(colored("plain"), "plain");
    }

    #[test]
    fn backspace_erases_across_a_style_change() {
        assert_eq!(interpret("ab\x1b[31mc\x08\x08d"), "ad");
    }

    #[test]
    fn colours_and_cursor_moves_leave_only_the_text() {
        assert_eq!(interpret("\x1b[1;31mE\x1b[0m (12) boot"), "E (12) boot");
        assert_eq!(interpret("a\x1b[2Kb\x1b[?25lc"), "abc");
        assert_eq!(interpret("\u{9b}31mred"), "red");
    }

    #[test]
    fn character_set_and_osc_sequences_are_removed() {
        assert_eq!(interpret("\x1b(Bx"), "x");
        assert_eq!(interpret("\x1b]0;title\x07rest"), "rest");
        assert_eq!(interpret("\x1b]0;title\x1b\\rest"), "rest");
    }

    #[test]
    fn backspace_erases_the_character_before_it() {
        assert_eq!(interpret("adm\x08\x08dmin"), "admin");
        assert_eq!(interpret("\x08x"), "x");
    }

    #[test]
    fn tabs_stay_and_other_controls_go() {
        assert_eq!(interpret("a\tb\0\0c\x07\x7f"), "a\tbc");
    }

    #[test]
    fn a_lone_escape_at_the_end_is_dropped() {
        assert_eq!(interpret("text\x1b"), "text");
        assert_eq!(interpret("text\x1b["), "text");
    }

    #[test]
    fn visible_spells_out_what_interpret_would_act_on() {
        assert_eq!(visible("\x1b[J\x1bcOK\r"), "\\x1b[J\\x1bcOK\\x0d");
        assert_eq!(visible("a\tb \"q\""), "a\tb \"q\"");
    }

    #[test]
    fn non_ascii_text_survives() {
        assert_eq!(interpret("Grüße \x1b[0m→ ok"), "Grüße → ok");
    }
}
