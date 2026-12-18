// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Terminal rendering for CLI results.

use crate::cli::CliError;
use crate::color::{self, Tone};
use crate::protocol::PortInfoResponse;
use crate::reader::{ConnectionState, OpenLine};
use crate::storage::{BufferStats, StoredLine};

/// Write one line to stdout.
///
/// `println!` panics when the reader has gone, as in
/// `devserial read PORT --follow | head`. A closed pipe is how a reader says
/// it has enough, so that ends the program quietly with success.
fn emit(args: std::fmt::Arguments<'_>) {
    use std::io::Write as _;

    if let Err(error) = writeln!(std::io::stdout().lock(), "{args}") {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        eprintln!("error: cannot write to stdout: {error}");
        std::process::exit(1);
    }
}

/// `println!` that ends the program quietly on a closed pipe.
macro_rules! out {
    ($($arg:tt)*) => {
        emit(format_args!($($arg)*))
    };
}

/// How `read --bytes` prints what it reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, clap::ValueEnum)]
pub enum BytesFormat {
    /// Offset, hex and text, sixteen bytes a row, as `hexdump -C` prints
    #[default]
    Dump,
    /// One line per chunk: its id, then the hex without separators
    Hex,
    /// The bytes themselves, for a pipe or a file
    Binary,
}

/// Prints the raw log, keeping the offset across chunks.
#[derive(Debug, Default)]
pub struct BytesPrinter {
    format: BytesFormat,
    json: bool,
    timestamps: bool,
    offset: u64,
}

impl BytesPrinter {
    #[must_use]
    pub const fn new(format: BytesFormat, json: bool, timestamps: bool) -> Self {
        Self {
            format,
            json,
            timestamps,
            offset: 0,
        }
    }

    /// Print one chunk.
    pub fn print(&mut self, chunk: &crate::protocol::RawChunk) {
        if self.json {
            out!("{}", crate::export::chunk_object(chunk));
            return;
        }
        match self.format {
            BytesFormat::Binary => emit_bytes(&chunk.data),
            // The id leads, because it is what `--after` takes to go on.
            BytesFormat::Hex => {
                if self.timestamps {
                    out!(
                        "{} {} {}",
                        chunk.id,
                        crate::export::format_timestamp(chunk.timestamp_ns),
                        crate::hex::encode(&chunk.data)
                    );
                } else {
                    out!("{} {}", chunk.id, crate::hex::encode(&chunk.data));
                }
            }
            BytesFormat::Dump => {
                if self.timestamps {
                    out!(
                        "# chunk {} at {}, {} bytes",
                        chunk.id,
                        crate::export::format_timestamp(chunk.timestamp_ns),
                        chunk.data.len()
                    );
                }
                for row in crate::hex::format_rows(&chunk.data, self.offset) {
                    out!("{row}");
                }
            }
        }
        self.offset = self.offset.saturating_add(chunk.data.len() as u64);
    }
}

/// Write bytes to stdout as they are, ending quietly on a closed pipe.
fn emit_bytes(bytes: &[u8]) {
    use std::io::Write as _;

    let mut stdout = std::io::stdout().lock();
    if let Err(error) = stdout.write_all(bytes).and_then(|()| stdout.flush()) {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            std::process::exit(0);
        }
        eprintln!("error: cannot write to stdout: {error}");
        std::process::exit(1);
    }
}

/// How `read` prints a line.
///
/// Four independent switches from the command line, which is what the bools
/// are; a state machine would only hide that.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, Default)]
pub struct LineStyle {
    /// Put the time of day in front of each line.
    pub timestamps: bool,
    /// One JSON object per line, with the payload exactly as captured.
    pub json: bool,
    /// Colour by what the line says.
    pub color: bool,
    /// Show terminal control codes as received instead of interpreting them.
    pub raw: bool,
}

/// Print a stored serial line as text, timestamped text, or JSON.
pub fn print_line(line: &StoredLine, style: LineStyle) {
    out!("{}", format_line(line, style));
}

/// Print the text received after the last stored line.
///
/// It has no line ending yet. As JSON it is an object with `"open": true` and
/// no `id`, because it becomes a line with an id only when its delimiter
/// arrives.
pub fn print_open_line(open: &OpenLine, style: LineStyle) {
    if style.json {
        let object = serde_json::json!({
            "open": true,
            "timestamp_ns": open.timestamp_ns,
            "payload": open.payload,
        });
        out!("{object}");
    } else {
        out!("{}", format_text(open.timestamp_ns, &open.payload, style));
    }
}

/// The open line as a follow shows it: no line ending, so that the next
/// update can overwrite it in place.
#[must_use]
pub fn format_open_line(open: &OpenLine, style: LineStyle) -> String {
    format_text(open.timestamp_ns, &open.payload, style)
}

fn format_line(line: &StoredLine, style: LineStyle) -> String {
    if style.json {
        serde_json::to_string(line).unwrap_or_default()
    } else {
        format_text(line.timestamp_ns, &line.payload, style)
    }
}

fn format_text(timestamp_ns: i64, payload: &str, style: LineStyle) -> String {
    let body = if style.raw {
        payload.to_string()
    } else if style.color && crate::control::is_styled(payload) {
        // The device's own colours, without its cursor moves.
        crate::control::colored(payload).into_owned()
    } else {
        let text = crate::control::interpret(payload);
        color::ansi(&text, color::classify(&text), style.color)
    };
    if style.timestamps {
        let ts = crate::export::format_time_of_day(timestamp_ns);
        format!(
            "{} {body}",
            color::ansi(&format!("[{ts}]"), Tone::Muted, style.color)
        )
    } else {
        body
    }
}

/// Print managed ports and detected hardware.
///
/// # Errors
/// Returns an error if JSON serialization fails.
pub fn print_port_list(
    managed: Option<&[PortInfoResponse]>,
    hardware: &[String],
    json: bool,
) -> Result<(), CliError> {
    if json {
        let out = serde_json::json!({
            "managed": managed,
            "available_hardware": hardware,
        });
        out!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    out!("Managed Ports:");
    match managed {
        None => out!("  (daemon not running)"),
        Some([]) => out!("  (none)"),
        Some(ports) => {
            for port in ports {
                out!(
                    "  • {} ({}, {} lines)",
                    port.name,
                    describe_state(&port.state),
                    port.total_lines
                );
            }
        }
    }

    out!("\nAvailable Serial Hardware:");
    if hardware.is_empty() {
        out!("  (no hardware ports detected)");
    }
    for port in hardware {
        out!("  • {port}");
    }
    Ok(())
}

/// Print the daemons an mDNS search found.
///
/// # Errors
/// Returns an error if JSON serialization fails.
pub fn print_discovered(found: &[crate::discovery::Found], json: bool) -> Result<(), CliError> {
    if json {
        let out: Vec<_> = found
            .iter()
            .map(|f| {
                serde_json::json!({
                    "name": f.name,
                    "remote": f.destination(),
                    "version": f.version,
                    "addresses": f.addresses,
                })
            })
            .collect();
        out!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    if found.is_empty() {
        out!(
            "No daemon answered. Only daemons with `[discovery] advertise = true` do, and only \
             on this network segment."
        );
        return Ok(());
    }
    for f in found {
        out!(
            "  • {}  --remote {}  (devserial {})",
            f.name,
            f.destination(),
            f.version
        );
    }
    if found.iter().any(|f| !f.own_server) {
        out!(
            "\nA machine reached over ssh needs its host key known to ssh. \
             Connect once with `ssh <host>` to accept it."
        );
    }
    if found.iter().any(|f| f.own_server) {
        out!(
            "\nA devserial:// machine needs pairing once: `devserial remote invite` there, \
             then `devserial remote pair <link>` here."
        );
    }
    Ok(())
}

/// Print connection state and buffer statistics.
///
/// # Errors
/// Returns an error if JSON serialization fails.
pub fn print_status(
    port: &str,
    connection: &ConnectionState,
    stats: &BufferStats,
    json: bool,
) -> Result<(), CliError> {
    if json {
        let out = serde_json::json!({
            "port": port,
            "state": describe_state(connection),
            "total_lines": stats.total_lines,
            "total_bytes": stats.total_bytes,
            "db_size_bytes": stats.db_size_bytes,
            "last_timestamp_ns": stats.last_timestamp_ns,
        });
        out!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    out!("Statistics for {port}:");
    out!("  State:          {}", describe_state(connection));
    out!("  Total Lines:    {}", stats.total_lines);
    out!("  Total Bytes:    {}", stats.total_bytes);
    out!("  Database Size:  {} bytes", stats.db_size_bytes);
    if let Some(ts) = stats.last_timestamp_ns {
        // The one place that already named its zone, kept as the record form
        // it is: this is a reported fact, not a line on a live screen.
        out!("  Last Activity:  {}", crate::export::format_timestamp(ts));
    }
    Ok(())
}

/// Human-readable connection state.
#[must_use]
pub fn describe_state(state: &ConnectionState) -> String {
    match state {
        ConnectionState::Connected => "connected".to_string(),
        ConnectionState::Reconnecting => "reconnecting".to_string(),
        ConnectionState::Disconnected { since_ms, attempts } => {
            format!("disconnected for {since_ms}ms after {attempts} attempts")
        }
    }
}

/// Print program, author, license and repository information.
///
/// All values come from the package manifest, so they cannot drift from it.
pub fn print_about() {
    out!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    out!("{}", env!("CARGO_PKG_DESCRIPTION"));
    out!("");
    out!("Author:     {}", authors());
    out!("License:    {}", env!("CARGO_PKG_LICENSE"));
    out!("Repository: {}", env!("CARGO_PKG_REPOSITORY"));
}

/// Package authors, with the manifest separator replaced by a readable one.
#[must_use]
pub fn authors() -> String {
    env!("CARGO_PKG_AUTHORS").replace(':', ", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_descriptions_are_readable() {
        assert_eq!(describe_state(&ConnectionState::Connected), "connected");
        let text = describe_state(&ConnectionState::Disconnected {
            since_ms: 1500,
            attempts: 3,
        });
        assert!(text.contains("1500ms"));
        assert!(text.contains("3 attempts"));
    }

    #[test]
    fn about_metadata_comes_from_the_manifest() {
        assert!(!authors().is_empty(), "Cargo.toml must declare authors");
        assert_eq!(env!("CARGO_PKG_LICENSE"), "GPL-3.0-or-later");
        assert!(env!("CARGO_PKG_REPOSITORY").starts_with("https://"));
    }

    #[test]
    fn json_and_plain_lines_keep_their_exact_bytes_when_color_is_off() {
        let line = StoredLine {
            id: 7,
            timestamp_ns: 0,
            payload: "[ERROR] sensor fault".into(),
        };
        let plain = LineStyle::default();
        assert_eq!(format_line(&line, plain), line.payload);
        let json = format_line(
            &line,
            LineStyle {
                json: true,
                color: true,
                ..plain
            },
        );
        assert_eq!(json, serde_json::to_string(&line).unwrap());
        assert!(!json.contains('\x1b'));
        let colored = LineStyle {
            color: true,
            ..plain
        };
        assert!(format_line(&line, colored).contains("\x1b[31m"));
    }

    #[test]
    fn a_coloured_terminal_gets_the_device_colours_without_cursor_moves() {
        let line = StoredLine {
            id: 1,
            timestamp_ns: 0,
            payload: "\x1b[H\x1b[1;31mE (12) boot\x1b[0m".into(),
        };
        let colored = LineStyle {
            color: true,
            ..LineStyle::default()
        };
        assert_eq!(
            format_line(&line, colored),
            "\x1b[0;1;38;5;1mE (12) boot\x1b[0m"
        );
        assert_eq!(format_line(&line, LineStyle::default()), "E (12) boot");
    }

    #[test]
    fn control_codes_are_interpreted_unless_raw_is_asked_for() {
        let line = StoredLine {
            id: 1,
            timestamp_ns: 0,
            payload: "\x1b[1;1H\x1b[H\x1b[J\x1bcMikroTik 7.24.5 (stable)\r\r".into(),
        };
        assert_eq!(
            format_line(&line, LineStyle::default()),
            "MikroTik 7.24.5 (stable)"
        );
        let raw = LineStyle {
            raw: true,
            ..LineStyle::default()
        };
        assert_eq!(format_line(&line, raw), line.payload);
        // JSON is for programs: always the captured bytes.
        let json = LineStyle {
            json: true,
            ..LineStyle::default()
        };
        assert_eq!(
            format_line(&line, json),
            serde_json::to_string(&line).unwrap()
        );
    }
}
