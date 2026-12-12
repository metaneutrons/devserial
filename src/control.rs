// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Terminal control codes in captured text, for the surfaces that show it.
//!
//! A device console sends more than text: `ESC [ 1 ; 1 H` moves the cursor,
//! `ESC [ J` clears the screen, `ESC c` resets the terminal, and a line editor
//! answers a backspace with `BS`. The capture keeps these bytes as they came.
//! A screen that shows the capture as a log cannot move a cursor through its
//! history, so it interprets what fits a log and drops the rest:
//!
//! - escape sequences (CSI, OSC, DCS and the two- and three-byte forms) are
//!   removed,
//! - a backspace removes the character before it, as on the device's screen,
//! - a tab stays, every other C0 control and DEL are removed.
//!
//! Colour sequences are removed too; the surfaces colour lines themselves.

/// Remove terminal control codes from `text` for display.
///
/// Returns the text unchanged when it holds no control character, which is
/// the common case, without allocating.
#[must_use]
pub fn interpret(text: &str) -> std::borrow::Cow<'_, str> {
    if !text.chars().any(is_control) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\x1b' => skip_escape(&mut chars),
            // The 8-bit CSI, which some devices send instead of `ESC [`.
            '\u{9b}' => skip_csi(&mut chars),
            '\u{8}' => {
                out.pop();
            }
            '\t' => out.push(c),
            c if is_control(c) => {}
            c => out.push(c),
        }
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

/// What [`interpret`] acts on: C0 controls except tab, DEL and the C1 range.
const fn is_control(c: char) -> bool {
    matches!(c, '\0'..='\x1f' | '\x7f' | '\u{80}'..='\u{9f}') && c != '\t'
}

/// Skip the rest of an escape sequence whose `ESC` has been read.
fn skip_escape(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    match chars.next() {
        Some('[') => skip_csi(chars),
        // OSC, DCS, SOS, PM and APC run until BEL or the string terminator.
        Some(']' | 'P' | 'X' | '^' | '_') => skip_string(chars),
        // Intermediate bytes, as in `ESC ( B` (character set), then one final byte.
        Some(' '..='/') => {
            while chars.next_if(|c| matches!(c, ' '..='/')).is_some() {}
            chars.next();
        }
        // A two-byte sequence such as `ESC c` or `ESC 7`, or a lone ESC at
        // the end of the text: either way nothing more belongs to it.
        Some(_) | None => {}
    }
}

/// Skip a control sequence after `ESC [`: parameters, intermediates, final byte.
fn skip_csi(chars: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    while chars.next_if(|c| matches!(c, '0'..='?')).is_some() {}
    while chars.next_if(|c| matches!(c, ' '..='/')).is_some() {}
    chars.next_if(|c| matches!(c, '@'..='~'));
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
    fn colours_and_cursor_moves_are_removed() {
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
