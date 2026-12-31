//! Searching the send history of a port.
//!
//! The windows show the history in a list that narrows as one types. What
//! matches and how an entry's age reads is decided here, apart from any
//! window, so that it can be tested.

use crate::storage::SendHistoryEntry;

/// The prefix that turns a query into a regular expression.
pub const REGEX_PREFIX: &str = "re:";

/// How a query was understood.
#[derive(Debug)]
pub enum Query {
    /// Everything matches.
    All,
    /// A case-insensitive substring, already in lower case.
    Text(String),
    /// A regular expression, given after [`REGEX_PREFIX`].
    Regex(regex::Regex),
    /// A regular expression that does not compile, with the reason.
    Invalid(String),
}

impl Query {
    /// Read what was typed into the search field.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        if let Some(pattern) = text.strip_prefix(REGEX_PREFIX) {
            if pattern.is_empty() {
                return Self::All;
            }
            return match regex::RegexBuilder::new(pattern)
                .case_insensitive(true)
                .build()
            {
                Ok(re) => Self::Regex(re),
                Err(e) => Self::Invalid(e.to_string()),
            };
        }
        if text.is_empty() {
            Self::All
        } else {
            Self::Text(text.to_lowercase())
        }
    }

    /// Whether a command matches.
    #[must_use]
    pub fn matches(&self, command: &str) -> bool {
        match self {
            Self::All => true,
            Self::Text(needle) => command.to_lowercase().contains(needle.as_str()),
            Self::Regex(re) => re.is_match(command),
            Self::Invalid(_) => false,
        }
    }
}

/// Whether a line from the device asks for something secret, such as
/// `Password:`, `[sudo] password for pi:` or `Enter passphrase:`. What is
/// typed in answer is sent, but kept out of the history and not shown.
#[must_use]
pub fn asks_for_secret(line: &str) -> bool {
    let prompt = strip_ansi(line).trim_end().to_lowercase();
    let Some(question) = prompt.strip_suffix(':') else {
        return false;
    };
    [
        "password",
        "passphrase",
        "pass phrase",
        "passwort",
        "kennwort",
        "secret",
    ]
    .iter()
    .any(|word| question.contains(word))
        || question == "pin"
        || question.ends_with(" pin")
}

/// Remove ANSI CSI sequences and control characters from display text.
///
/// The capture stores received bytes as text, including terminal colour and
/// cursor sequences. Native surfaces use this when showing a captured line as
/// plain text, while [`asks_for_secret`] uses the same normalization before it
/// examines a prompt.
#[must_use]
pub fn strip_ansi(line: &str) -> String {
    let mut plain = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else if !c.is_control() {
            plain.push(c);
        }
    }
    plain
}

/// The positions in `entries` of those that match `query`, in their order.
#[must_use]
pub fn matching(entries: &[SendHistoryEntry], query: &Query) -> Vec<usize> {
    entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| query.matches(&entry.command))
        .map(|(index, _)| index)
        .collect()
}

/// How long ago something happened, in a few characters: "now", "5m", "3h",
/// "2d", "6w". A time in the future, from a clock that was set back, reads
/// as "now".
#[must_use]
pub fn age(timestamp_ns: i64, now_ns: i64) -> String {
    let seconds = now_ns.saturating_sub(timestamp_ns) / 1_000_000_000;
    match seconds {
        ..60 => "now".to_string(),
        60..3_600 => format!("{}m", seconds / 60),
        3_600..86_400 => format!("{}h", seconds / 3_600),
        86_400..1_209_600 => format!("{}d", seconds / 86_400),
        _ => format!("{}w", seconds / 604_800),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(commands: &[&str]) -> Vec<SendHistoryEntry> {
        commands
            .iter()
            .map(|command| SendHistoryEntry {
                command: (*command).to_string(),
                timestamp_ns: 0,
            })
            .collect()
    }

    #[test]
    fn empty_query_matches_everything() {
        let list = entries(&["ls", "df -h"]);
        assert_eq!(matching(&list, &Query::parse("")), [0, 1]);
        assert_eq!(matching(&list, &Query::parse("re:")), [0, 1]);
    }

    #[test]
    fn text_query_is_a_case_insensitive_substring() {
        let list = entries(&["AT+CGMR", "at+csq", "reboot"]);
        assert_eq!(matching(&list, &Query::parse("at+c")), [0, 1]);
        assert_eq!(matching(&list, &Query::parse("BOOT")), [2]);
        // Regex characters in a plain query are taken literally.
        assert_eq!(matching(&list, &Query::parse("at.c")), Vec::<usize>::new());
    }

    #[test]
    fn regex_query_after_the_prefix() {
        let list = entries(&["AT+CGMR", "at+csq", "reboot"]);
        assert_eq!(
            matching(&list, &Query::parse("re:^at\\+c(gmr|sq)$")),
            [0, 1]
        );
        let invalid = Query::parse("re:(");
        assert!(matches!(invalid, Query::Invalid(_)));
        assert_eq!(matching(&list, &invalid), Vec::<usize>::new());
    }

    #[test]
    fn secret_prompts_are_recognised_and_nothing_else() {
        for prompt in [
            "Password: ",
            "[sudo] password for pi:",
            "Enter passphrase for key '/root/.ssh/id_ed25519':",
            "\u{1b}[1mPasswort:\u{1b}[0m ",
            "Enter PIN:",
        ] {
            assert!(asks_for_secret(prompt), "{prompt:?}");
        }
        for line in [
            "devserial-demo login:",
            "demo@devserial-demo:~$",
            "ping:",
            "password changed",
            "",
        ] {
            assert!(!asks_for_secret(line), "{line:?}");
        }
    }

    #[test]
    fn strip_ansi_removes_colour_sequences() {
        assert_eq!(strip_ansi("\u{1b}[32mgreen\u{1b}[0m text"), "green text");
    }

    #[test]
    fn age_reads_in_the_largest_whole_unit() {
        let s = 1_000_000_000_i64;
        assert_eq!(age(0, 59 * s), "now");
        assert_eq!(age(0, 5 * 60 * s), "5m");
        assert_eq!(age(0, 3 * 3_600 * s), "3h");
        assert_eq!(age(0, 2 * 86_400 * s), "2d");
        assert_eq!(age(0, 6 * 604_800 * s), "6w");
        assert_eq!(age(10 * s, 0), "now");
    }
}
