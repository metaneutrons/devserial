// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! MCP transport.
//!
//! Every tool translates its parameters into a [`RequestPayload`], hands it to
//! the [`CommandEngine`] and renders the response for a language model. There is
//! deliberately no operation logic here; that lives in the engine and is shared
//! with the CLI and the daemon.

#![allow(unknown_lints)]
#![allow(clippy::unused_async_trait_impl)]

use std::fmt::Write as _;
use std::sync::Arc;

use rmcp::handler::server::tool::IntoCallToolResult;
use rmcp::{
    ServerHandler,
    handler::server::{router::tool::ToolRouter, wrapper::Parameters},
    model::{
        CallToolResponse, CallToolResult, ContentBlock, Implementation, ServerCapabilities,
        ServerConfig,
    },
    tool, tool_handler, tool_router,
};
use schemars::JsonSchema;
use serde::Deserialize;

use crate::engine::{CommandEngine, EngineError};
use crate::export::ExportFormat;
use crate::modem::FileTransferProtocol;
use crate::protocol::{
    LinesPage, PortSettings, ReadWindow, RequestPayload, ResponsePayload, SearchMode,
};
use crate::serial_params::{DataBits, FlowControl, Parity, StopBits};

/// MCP server for serial hardware bridging.
#[derive(Clone)]
pub struct DevSerialServer {
    tool_router: ToolRouter<Self>,
    engine: CommandEngine,
    #[cfg(feature = "monitor")]
    monitors: Arc<std::sync::Mutex<std::collections::HashMap<String, MonitorState>>>,
    /// A warning for the AI tool to pass on, delivered with the next tool
    /// result and then dropped (#115). Nobody reads an MCP server's stderr.
    notice: Arc<std::sync::Mutex<Option<String>>>,
}

/// State for a running monitor window (feature-gated).
#[cfg(feature = "monitor")]
struct MonitorState {
    handle: crate::monitor::MonitorHandle,
}

impl DevSerialServer {
    /// A path as the daemon has to receive it.
    ///
    /// The client gives a path relative to where it started this server, and
    /// the daemon resolved it against its own directory, which is wherever
    /// it happened to be started: an export landed somewhere else and a file
    /// to flash was not found, or a stale one of the same name was. So it
    /// goes over absolute, as from the CLI. A daemon on another machine gets
    /// the path as given, because there it names a file of that machine.
    fn local_path(&self, path: String) -> String {
        if self.engine.on_another_machine() {
            return path;
        }
        crate::paths::absolute_keeping_parents(&path)
            .map_or(path, |p| p.to_string_lossy().into_owned())
    }

    /// Create a server over an existing engine.
    #[must_use]
    pub fn new(engine: CommandEngine) -> Self {
        Self {
            tool_router: Self::build_router(),
            engine,
            #[cfg(feature = "monitor")]
            monitors: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
            notice: Arc::new(std::sync::Mutex::new(None)),
        }
    }

    /// The same server, passing `notice` on with the next tool result.
    #[must_use]
    pub fn with_notice(self, notice: Option<String>) -> Self {
        if let Ok(mut slot) = self.notice.lock() {
            *slot = notice;
        }
        self
    }

    /// Add the pending notice to a tool result, once.
    fn deliver_notice(&self, response: &mut rmcp::model::CallToolResponse) {
        let rmcp::model::CallToolResponse::Complete(result) = response else {
            return;
        };
        let pending = self.notice.lock().ok().and_then(|mut slot| slot.take());
        if let Some(notice) = pending {
            result.content.push(rmcp::model::ContentBlock::text(format!(
                "Note for the user from devserial: {notice}"
            )));
        }
    }

    /// Create a server with an in-memory state database, for tests.
    ///
    /// # Panics
    /// Panics if the in-memory state database cannot be created, which would
    /// mean the bundled `SQLite` is broken.
    #[must_use]
    pub fn with_port_manager(port_manager: crate::port_manager::PortManagerHandle) -> Self {
        let state = crate::state::StateDb::open_memory().expect("in-memory state database");
        let engine = CommandEngine::new(
            port_manager,
            Arc::new(std::sync::Mutex::new(state)),
            Arc::new(crate::config::Config::default()),
        );
        Self::new(engine)
    }

    /// The engine backing this server.
    #[must_use]
    pub const fn engine(&self) -> &CommandEngine {
        &self.engine
    }

    /// Every MCP tool this build offers, for the agent skill (#124).
    #[must_use]
    pub fn tools() -> Vec<rmcp::model::Tool> {
        Self::build_router().list_all()
    }

    /// Combine the always-present tools with the optional ones.
    ///
    /// The ESP tools live in their own router so that a build without the `esp`
    /// feature still produces a complete, compiling router.
    fn build_router() -> ToolRouter<Self> {
        let router = Self::core_tools();
        #[cfg(feature = "esp")]
        let router = router + Self::esp_tools();
        #[cfg(feature = "monitor")]
        let router = router + Self::monitor_tools();
        router
    }

    /// Run an operation and map failures onto MCP errors.
    async fn run(&self, payload: RequestPayload) -> Result<ResponsePayload, rmcp::ErrorData> {
        self.engine
            .execute(payload)
            .await
            .map_err(|e| to_error_data(&e))
    }
}

/// Failure raised while a valid tool call is being executed.
///
/// rmcp treats `ErrorData` returned from a tool handler as a JSON-RPC error,
/// which hides the useful message from MCP clients. Wrapping the engine or
/// validation error makes rmcp encode it as a normal `CallToolResult` with
/// `isError: true`.
#[derive(Debug)]
struct ToolExecutionError(rmcp::ErrorData);

impl From<rmcp::ErrorData> for ToolExecutionError {
    fn from(error: rmcp::ErrorData) -> Self {
        Self(error)
    }
}

impl std::ops::Deref for ToolExecutionError {
    type Target = rmcp::ErrorData;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl IntoCallToolResult for ToolExecutionError {
    fn into_call_tool_result(self) -> Result<CallToolResponse, rmcp::ErrorData> {
        Ok(CallToolResult::error(vec![ContentBlock::text(self.0.message)]).into())
    }
}

/// Map an engine error onto the closest MCP error kind.
fn to_error_data(error: &EngineError) -> rmcp::ErrorData {
    let message = error.to_string();
    match *error {
        EngineError::Invalid(_)
        | EngineError::Param(_)
        | EngineError::Hex(_)
        | EngineError::Regex(_)
        | EngineError::UnknownMacro { .. } => rmcp::ErrorData::invalid_params(message, None),
        EngineError::Keyboard(_) => rmcp::ErrorData::invalid_request(message, None),
        _ => rmcp::ErrorData::internal_error(message, None),
    }
}

fn bad_params(message: impl Into<String>) -> rmcp::ErrorData {
    rmcp::ErrorData::invalid_params(message.into(), None)
}

/// Convert an optional raw data-bit count into the validated type.
fn data_bits(value: Option<u8>) -> Result<Option<DataBits>, rmcp::ErrorData> {
    value
        .map(DataBits::try_from)
        .transpose()
        .map_err(|e| bad_params(e.to_string()))
}

/// Convert an optional raw stop-bit count into the validated type.
fn stop_bits(value: Option<u8>) -> Result<Option<StopBits>, rmcp::ErrorData> {
    value
        .map(StopBits::try_from)
        .transpose()
        .map_err(|e| bad_params(e.to_string()))
}

/// Parse an optional RFC 3339 timestamp into nanoseconds.
fn parse_time(value: Option<&str>) -> Result<Option<i64>, rmcp::ErrorData> {
    value
        .map(|text| {
            let datetime = chrono::DateTime::parse_from_rfc3339(text)
                .map_err(|e| bad_params(format!("invalid time '{text}': {e}")))?;
            datetime.timestamp_nanos_opt().ok_or_else(|| {
                bad_params(format!(
                    "invalid time '{text}': timestamp is outside the supported nanosecond range"
                ))
            })
        })
        .transpose()
}

#[cfg(test)]
mod parse_time_tests {
    use super::parse_time;

    #[test]
    fn rfc3339_timestamp_outside_nanosecond_range_is_rejected() {
        let error = parse_time(Some("9999-12-31T23:59:59Z")).unwrap_err();
        assert!(
            error
                .message
                .contains("outside the supported nanosecond range")
        );
    }

    #[test]
    fn rfc3339_timestamp_preserves_nanoseconds() {
        assert_eq!(
            parse_time(Some("2026-01-02T03:04:05.123456789Z")).unwrap(),
            Some(1_767_323_045_123_456_789)
        );
    }
}

// ------------------------------------------------------------------ params

/// Parameters for `serial_read`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(
    description = "Read lines from a serial port's persistent buffer. The response starts with a metadata header: [lines X-Y of Z total]. Use after_line for incremental reads."
)]
pub struct ReadBufferParams {
    /// Serial port name (e.g. `/dev/ttyUSB0`).
    #[schemars(description = "Serial port name (e.g. /dev/ttyUSB0)")]
    pub port_name: String,
    /// Starting line number (1-based). Negative counts from the end.
    #[schemars(
        description = "Starting line ID (1-based, default: 1). Negative counts from the end: -50 = last 50 lines."
    )]
    pub start_line: Option<i64>,
    /// Read lines after this ID (exclusive).
    #[schemars(
        description = "Read lines after this ID (exclusive). Pass the Y value from the previous response header to get only new data."
    )]
    pub after_line: Option<i64>,
    /// Maximum number of lines to return.
    #[schemars(description = "Max lines to return (default: 100, max: 10000)")]
    pub max_lines: Option<u32>,
    /// Whether to include timestamps in the output.
    #[schemars(description = "Include timestamps before each line (default: false)")]
    pub include_timestamps: Option<bool>,
    /// Wait up to this many milliseconds for new data.
    #[schemars(
        description = "Wait up to N ms for new data if the buffer is empty at the requested position, or for the open line to change (0 = return immediately, default)."
    )]
    pub wait_ms: Option<u64>,
    /// Only return lines newer than this RFC 3339 timestamp.
    #[schemars(
        description = "Only return lines newer than this timestamp (RFC 3339, e.g. 2026-05-10T23:00:00Z)."
    )]
    pub since_time: Option<String>,
}

/// How `serial_read_bytes` writes the bytes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum BytesFormat {
    /// Offset, hex and text, sixteen bytes a row.
    #[default]
    Dump,
    /// Hex without separators, one line per chunk.
    Hex,
}

/// Parameters for `serial_read_bytes`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(
    description = "Read the bytes a port received, exactly as they arrived. Use it for binary protocols and for anything a line cannot show: a line has lost its line ending and every byte that was not UTF-8."
)]
pub struct ReadBytesParams {
    /// Serial port name.
    #[schemars(description = "Serial port name (e.g. /dev/ttyUSB0)")]
    pub port_name: String,
    /// Read chunks after this id (exclusive).
    #[schemars(
        description = "Read chunks after this chunk id (exclusive). Pass the `next after_chunk` value from the previous response to get only new bytes."
    )]
    pub after_chunk: Option<i64>,
    /// Start at the newest chunks holding at most this many bytes.
    #[schemars(
        description = "Start at the newest chunks that together hold at most this many bytes. Ignored when after_chunk is given. Without either, the read starts at the oldest bytes held."
    )]
    pub tail_bytes: Option<u64>,
    /// The most bytes to return.
    #[schemars(
        description = "Max bytes to return, in whole chunks (default: 65536, max: 1048576)"
    )]
    pub max_bytes: Option<u64>,
    /// Wait up to this many milliseconds for bytes.
    #[schemars(
        description = "Wait up to N ms for bytes when there are none at the requested position (0 = return immediately, default)."
    )]
    pub wait_ms: Option<u64>,
    /// Only return chunks newer than this RFC 3339 timestamp.
    #[schemars(
        description = "Only return bytes that arrived after this timestamp (RFC 3339, e.g. 2026-05-10T23:00:00Z)."
    )]
    pub since_time: Option<String>,
    /// How the bytes are written.
    #[schemars(
        description = "dump (default): offset, hex and printable text, 16 bytes a row. hex: plain hex, one line per chunk, each line starting with the chunk id and its time."
    )]
    pub format: Option<BytesFormat>,
}

/// Parameters for a tool that only needs a port name.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(description = "Operate on a single serial port")]
pub struct PortParams {
    /// Serial port name.
    #[schemars(description = "Serial port name (e.g. /dev/ttyUSB0)")]
    pub port_name: String,
}

/// Parameters for `serial_search`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(
    description = "Search the serial buffer. Returns matching lines with line numbers and timestamps."
)]
pub struct SearchBufferParams {
    /// Serial port name.
    #[schemars(description = "Serial port name (e.g. /dev/ttyUSB0)")]
    pub port_name: String,
    /// Search query string.
    #[schemars(description = "Search query (pattern or literal text)")]
    pub query: String,
    /// How the query is interpreted.
    pub query_type: Option<SearchMode>,
    /// Start time bound (RFC 3339).
    #[schemars(description = "Optional start time bound (RFC 3339, e.g. 2026-01-15T10:00:00Z)")]
    pub start_time: Option<String>,
    /// End time bound (RFC 3339).
    #[schemars(description = "Optional end time bound (RFC 3339, e.g. 2026-01-15T12:00:00Z)")]
    pub end_time: Option<String>,
    /// Maximum results to return.
    #[schemars(description = "Max results to return (default: 100, max: 1000)")]
    pub max_results: Option<u32>,
}

/// Parameters for `serial_export`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(description = "Export the serial buffer to a file")]
pub struct ExportBufferParams {
    /// Serial port name.
    #[schemars(description = "Serial port name (e.g. /dev/ttyUSB0)")]
    pub port_name: String,
    /// Output format.
    pub file_format: Option<ExportFormat>,
    /// Start line (inclusive).
    #[schemars(description = "Start line number (inclusive, default: 1)")]
    pub start_line: Option<i64>,
    /// End line (inclusive).
    #[schemars(description = "End line number (inclusive, default: last line)")]
    pub end_line: Option<i64>,
    /// Output file path.
    #[schemars(description = "Absolute path for the output file")]
    pub output_path: String,
}

/// Parameters for `serial_clear`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(description = "Clear a serial port's buffer, optionally archiving it first")]
pub struct ClearBufferParams {
    /// Serial port name.
    #[schemars(description = "Serial port name (e.g. /dev/ttyUSB0)")]
    pub port_name: String,
    /// Whether to archive the current data before clearing.
    #[schemars(
        description = "Archive current data into the configured archive directory before clearing (default: false)"
    )]
    pub archive_current: Option<bool>,
}

/// Parameters for `serial_open`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(description = "Open or reconfigure a serial port")]
pub struct ConfigurePortParams {
    /// Serial port path.
    #[schemars(description = "Serial port path (e.g. /dev/ttyUSB0 or COM3)")]
    pub port_name: String,
    /// Baud rate.
    #[schemars(description = "Baud rate (default: 115200)")]
    pub baudrate: Option<u32>,
    /// Data bits (5-8).
    #[schemars(description = "Data bits: 5, 6, 7 or 8 (default: 8)")]
    pub data_bits: Option<u8>,
    /// Parity.
    pub parity: Option<Parity>,
    /// Stop bits (1, 2).
    #[schemars(description = "Stop bits: 1 or 2 (default: 1)")]
    pub stop_bits: Option<u8>,
    /// Flow control.
    pub flow_control: Option<FlowControl>,
}

/// Parameters for `serial_signal`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(description = "Set serial port control lines (DTR/RTS)")]
pub struct SetControlLinesParams {
    /// Serial port name.
    #[schemars(description = "Serial port name")]
    pub port_name: String,
    /// DTR line state.
    #[schemars(
        description = "Set DTR state (true = asserted, false = released; modem lines are active-low)"
    )]
    pub dtr: Option<bool>,
    /// RTS line state.
    #[schemars(
        description = "Set RTS state (true = asserted, false = released; modem lines are active-low)"
    )]
    pub rts: Option<bool>,
}

/// Parameters for `serial_break`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(description = "Send an RS-232 BREAK signal by holding TX low")]
pub struct SerialBreakParams {
    /// Serial port name.
    #[schemars(description = "Serial port name")]
    pub port_name: String,
    /// Duration in milliseconds.
    #[schemars(description = "Break signal duration in milliseconds (default: 250)")]
    pub duration_ms: Option<u64>,
}

/// Parameters for `serial_send_file`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(description = "Send a file over a serial port using a modem transfer protocol")]
pub struct SerialSendFileParams {
    /// Serial port name.
    #[schemars(description = "Serial port name")]
    pub port_name: String,
    /// Path to the file to send.
    #[schemars(description = "Path to the file to send")]
    pub file_path: String,
    /// Transfer protocol, defaults to ZMODEM.
    pub protocol: Option<FileTransferProtocol>,
}

/// Parameters for `serial_receive_file`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(description = "Receive a file over a serial port using a modem transfer protocol")]
pub struct SerialReceiveFileParams {
    /// Serial port name.
    #[schemars(description = "Serial port name")]
    pub port_name: String,
    /// Output directory for the received file.
    #[schemars(description = "Output directory for the received file (default: .)")]
    pub output_dir: Option<String>,
    /// Transfer protocol, defaults to ZMODEM.
    pub protocol: Option<FileTransferProtocol>,
}

/// Parameters for `serial_macro`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(description = "Execute a built-in or user-defined macro sequence on a serial port")]
pub struct TriggerMacroParams {
    /// Serial port name.
    #[schemars(description = "Serial port name")]
    pub port_name: String,
    /// Macro name.
    #[schemars(
        description = "Macro name (built-in: 'reset', 'enter_bootloader', 'enter_usb_bootloader', 'break', or user-defined)"
    )]
    pub macro_name: String,
}

/// Parameters for `serial_write`.
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(
    description = "Write data to a serial port. No newline is appended automatically; include \\r\\n in the data if the device expects it."
)]
pub struct WritePortParams {
    /// Serial port name.
    #[schemars(description = "Serial port name")]
    pub port_name: String,
    /// Data to write.
    #[schemars(
        description = "Data to write. UTF-8 text, or hex bytes prefixed with '0x' (e.g. '0x0D0A')"
    )]
    pub data: String,
    /// Send the data as text even when it starts with `0x`.
    #[schemars(
        description = "Send data as the text it is, even when it starts with '0x' (default false: such data is decoded as hex)."
    )]
    pub text: Option<bool>,
}

/// Parameters for `serial_term_screen`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TermScreenParams {
    /// Serial port name.
    #[schemars(description = "Serial port name")]
    pub port_name: String,
    /// Include colours and emphasis.
    #[schemars(
        description = "Also return the colours and emphasis of each row as JSON runs (default false)."
    )]
    pub styles: Option<bool>,
    /// Scrollback rows to include.
    #[schemars(
        description = "Rows of scrollback above the screen to include, oldest first (default 0)."
    )]
    pub history: Option<u32>,
}

/// Parameters for `serial_term_keys`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TermKeysParams {
    /// Serial port name.
    #[schemars(description = "Serial port name")]
    pub port_name: String,
    /// Text and keys, in order.
    #[schemars(
        description = "What to type, in order: strings are sent as text, objects {\"key\": \"Enter\"} press a named key (Enter, Tab, Backspace, Escape, Space, Up, Down, Left, Right, Home, End, PageUp, PageDown, Insert, Delete, F1-F12 or one character, with Ctrl+, Alt+ or Shift+ in front; optional \"repeat\"). Example: [\"admin\", {\"key\": \"Enter\"}]. Nothing is appended: press Enter yourself."
    )]
    pub input: Vec<crate::terminal::TermInput>,
    /// Take the keyboard from whoever holds it.
    #[schemars(
        description = "Take the keyboard even if a person or another agent holds it. Only when the user asked you to; otherwise wait and retry."
    )]
    pub take: Option<bool>,
}

/// Parameters for `serial_term_wait`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TermWaitParams {
    /// Serial port name.
    #[schemars(description = "Serial port name")]
    pub port_name: String,
    /// Regular expression to wait for.
    #[schemars(
        description = "Rust regular expression the screen has to match, e.g. '\\] > $' for a RouterOS prompt."
    )]
    pub pattern: Option<String>,
    /// Match only the cursor's row.
    #[schemars(
        description = "Match the pattern against the row the cursor is on only, where a prompt waits (default false)."
    )]
    pub cursor_line: Option<bool>,
    /// Quiet period.
    #[schemars(
        description = "Also require this many milliseconds without output from the device. Alone, waits for the output to settle."
    )]
    pub quiet_ms: Option<u64>,
    /// Generation to count changes from.
    #[schemars(
        description = "Count only a screen that changed after this generation. Pass the generation serial_term_keys returned, so the prompt still showing from before does not match."
    )]
    pub after_generation: Option<u64>,
    /// How long to wait at most.
    #[schemars(description = "Give up after this many milliseconds (default 10000).")]
    pub timeout_ms: Option<u64>,
}

/// Parameters for `serial_term_resize`.
#[derive(Debug, Deserialize, JsonSchema)]
pub struct TermResizeParams {
    /// Serial port name.
    #[schemars(description = "Serial port name")]
    pub port_name: String,
    /// Rows.
    #[schemars(description = "Rows of the screen, 1 to 1000")]
    pub rows: u16,
    /// Columns.
    #[schemars(description = "Columns of the screen, 1 to 1000")]
    pub cols: u16,
}

/// Parameters for `serial_esp_flash`.
#[cfg(feature = "esp")]
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(description = "Flash firmware to an ESP device via espflash")]
pub struct EspFlashParams {
    /// Serial port name.
    #[schemars(description = "Serial port name (e.g. /dev/ttyUSB0)")]
    pub port_name: String,
    /// Path to the firmware file.
    #[schemars(description = "Path to the firmware file (ELF)")]
    pub firmware_path: String,
    /// Optional baud rate for flashing.
    #[schemars(description = "Flash baud rate (default: espflash default)")]
    pub baud: Option<u32>,
    /// Reset strategy before synchronization.
    #[serde(default)]
    #[schemars(description = "Reset strategy: auto, usb-reset, no-reset, or no-reset-no-sync")]
    pub reset: crate::protocol::EspResetBefore,
    /// Partition table, bootloader and target partition, when the defaults do
    /// not fit the board.
    #[serde(flatten)]
    pub layout: crate::protocol::EspFlashLayout,
}

/// Parameters for ESP operations that only need a port and reset strategy.
#[cfg(feature = "esp")]
#[derive(Debug, Deserialize, JsonSchema)]
pub struct EspPortParams {
    /// Serial port name.
    #[schemars(description = "Serial port name (e.g. /dev/ttyUSB0)")]
    pub port_name: String,
    /// Reset strategy before synchronization.
    #[serde(default)]
    #[schemars(description = "Reset strategy: auto, usb-reset, no-reset, or no-reset-no-sync")]
    pub reset: crate::protocol::EspResetBefore,
}

/// Parameters for `serial_esp_write_bin`.
#[cfg(feature = "esp")]
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(description = "Write a raw binary file to a flash address on an ESP device")]
pub struct EspWriteBinParams {
    /// Serial port name.
    #[schemars(description = "Serial port name (e.g. /dev/ttyUSB0)")]
    pub port_name: String,
    /// Path to the binary file.
    #[schemars(description = "Path to the binary file (.bin)")]
    pub file_path: String,
    /// Flash address.
    #[schemars(description = "Flash address in hex (e.g. 0x1000, 0x8000, 0x10000)")]
    pub address: String,
    /// Reset strategy before synchronization.
    #[serde(default)]
    #[schemars(description = "Reset strategy: auto, usb-reset, no-reset, or no-reset-no-sync")]
    pub reset: crate::protocol::EspResetBefore,
}

/// Parameters for `serial_esp_read_flash`.
#[cfg(feature = "esp")]
#[derive(Debug, Deserialize, JsonSchema)]
#[schemars(description = "Read the flash of an ESP device into a new file")]
pub struct EspReadFlashParams {
    /// Serial port name.
    #[schemars(description = "Serial port name (e.g. /dev/ttyUSB0)")]
    pub port_name: String,
    /// Absolute path of the file to create.
    #[schemars(
        description = "Absolute path of the file to create, on the machine the daemon runs on. An existing file is never overwritten"
    )]
    pub file_path: String,
    /// Where the read starts.
    #[schemars(
        description = "Flash address to start at, in hex or decimal (e.g. 0x10000). Default: 0"
    )]
    pub address: Option<String>,
    /// How many bytes to read.
    #[schemars(
        description = "Number of bytes to read, in hex or decimal (e.g. 0x400000). Default: to the end of the flash"
    )]
    pub length: Option<String>,
    /// Baud rate for the transfer.
    #[schemars(
        description = "Baud rate for the transfer. Default: 115200; it makes no difference over native USB"
    )]
    pub baud: Option<u32>,
    /// Reset strategy before synchronization.
    #[serde(default)]
    #[schemars(description = "Reset strategy: auto, usb-reset, no-reset, or no-reset-no-sync")]
    pub reset: crate::protocol::EspResetBefore,
}

// ------------------------------------------------------------------ tools

#[tool_router(router = core_tools, vis = "pub")]
impl DevSerialServer {
    /// Read captured serial data.
    #[tool(
        description = "Read captured serial data. Returns a metadata header plus lines. Use after_line for efficient incremental polling. At the end of the capture, text without a line ending yet (a prompt such as `Login: `) follows as an open line; it has no id until its line ending arrives.",
        annotations(read_only_hint = true)
    )]
    async fn serial_read(
        &self,
        Parameters(params): Parameters<ReadBufferParams>,
    ) -> Result<String, ToolExecutionError> {
        let window = ReadWindow {
            start_id: params.start_line,
            after_id: params.after_line,
            tail: None,
            since_ns: parse_time(params.since_time.as_deref())?,
            limit: params.max_lines,
            wait_ms: params.wait_ms,
        };

        let response = self
            .run(RequestPayload::ReadLines {
                port: params.port_name,
                window,
            })
            .await?;
        let ResponsePayload::Lines(page) = response else {
            return Err(unexpected().into());
        };

        Ok(render_lines(
            &page,
            params.include_timestamps.unwrap_or(false),
        ))
    }

    /// Read the bytes a port received.
    #[tool(
        description = "Read the bytes a port received, exactly as they arrived, as a hex dump or plain hex. For binary protocols, and to see line endings, control bytes and bytes that are not UTF-8, which serial_read cannot show. Returns a header with the id to pass as after_chunk next time. The daemon keeps a limited amount of raw bytes per port (16 MiB by default, the newest); the header says which chunks are still held.",
        annotations(read_only_hint = true)
    )]
    async fn serial_read_bytes(
        &self,
        Parameters(params): Parameters<ReadBytesParams>,
    ) -> Result<String, ToolExecutionError> {
        let window = crate::protocol::BytesWindow {
            after_id: params.after_chunk,
            tail_bytes: params.tail_bytes,
            since_ns: parse_time(params.since_time.as_deref())?,
            limit_bytes: params.max_bytes,
            wait_ms: params.wait_ms,
        };
        let response = self
            .run(RequestPayload::ReadBytes {
                port: params.port_name,
                window,
            })
            .await?;
        let ResponsePayload::Bytes(page) = response else {
            return Err(unexpected().into());
        };
        Ok(render_bytes(
            &page,
            params.after_chunk,
            params.format.unwrap_or_default(),
        ))
    }

    /// Port status: connection state and buffer statistics.
    #[tool(
        description = "Get serial port status: connection state, total lines, bytes, last activity and database size.",
        annotations(read_only_hint = true)
    )]
    async fn serial_status(
        &self,
        Parameters(params): Parameters<PortParams>,
    ) -> Result<String, ToolExecutionError> {
        let response = self
            .run(RequestPayload::GetStatus {
                port: params.port_name,
            })
            .await?;
        let ResponsePayload::Status { name, state, stats } = response else {
            return Err(unexpected().into());
        };

        let json = serde_json::json!({
            "port": name,
            "state": format!("{state:?}"),
            "total_lines": stats.total_lines,
            "total_bytes": stats.total_bytes,
            "last_activity": stats
                .last_timestamp_ns
                .map_or_else(|| "never".to_string(), crate::export::format_timestamp),
            "db_size_bytes": stats.db_size_bytes,
        });
        serde_json::to_string_pretty(&json)
            .map_err(|e| to_error_data(&EngineError::Tool(e.to_string())).into())
    }

    /// Search captured serial data.
    #[tool(
        description = "Search serial data by substring, exact match or regular expression, with optional time bounds.",
        annotations(read_only_hint = true)
    )]
    async fn serial_search(
        &self,
        Parameters(params): Parameters<SearchBufferParams>,
    ) -> Result<String, ToolExecutionError> {
        let response = self
            .run(RequestPayload::Search {
                port: params.port_name,
                query: params.query,
                mode: params.query_type.unwrap_or_default(),
                start_ns: parse_time(params.start_time.as_deref())?,
                end_ns: parse_time(params.end_time.as_deref())?,
                limit: params.max_results,
            })
            .await?;
        let ResponsePayload::SearchResults(outcome) = response else {
            return Err(unexpected().into());
        };

        let mut out = String::new();
        for line in &outcome.results {
            let _ = writeln!(
                out,
                "{}:[{}] {}",
                line.id,
                crate::export::format_timestamp(line.timestamp_ns),
                line.payload
            );
        }
        if outcome.results.is_empty() {
            out.push_str("(no matches)\n");
        }
        if outcome.truncated {
            out.push_str(
                "(scan limit reached, later lines were not examined; narrow the time range)\n",
            );
        }
        Ok(out)
    }

    /// Export captured serial data to a file.
    #[tool(
        description = "Export serial data to a file as txt (raw lines), csv (RFC 4180) or jsonl.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        )
    )]
    async fn serial_export(
        &self,
        Parameters(params): Parameters<ExportBufferParams>,
    ) -> Result<String, ToolExecutionError> {
        let response = self
            .run(RequestPayload::Export {
                port: params.port_name,
                output_path: self.local_path(params.output_path),
                file_format: params.file_format,
                start_line: params.start_line,
                end_line: params.end_line,
            })
            .await?;
        let ResponsePayload::ExportSuccess {
            lines_exported,
            path,
            file_format,
        } = response
        else {
            return Err(unexpected().into());
        };
        Ok(format!(
            "Exported {lines_exported} lines to {path} (format: {file_format})"
        ))
    }

    /// Clear captured serial data.
    #[tool(
        description = "Clear captured serial data. Optionally archives the database into the configured archive directory first.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        )
    )]
    async fn serial_clear(
        &self,
        Parameters(params): Parameters<ClearBufferParams>,
    ) -> Result<String, ToolExecutionError> {
        let response = self
            .run(RequestPayload::Clear {
                port: params.port_name,
                archive_current: params.archive_current,
            })
            .await?;
        let ResponsePayload::ClearSuccess {
            lines_cleared,
            archive_path,
        } = response
        else {
            return Err(unexpected().into());
        };
        Ok(archive_path.map_or_else(
            || format!("Cleared buffer ({lines_cleared} lines removed)"),
            |path| format!("Cleared buffer ({lines_cleared} lines archived to {path})"),
        ))
    }

    /// List system serial ports and managed connections.
    #[tool(
        description = "List system serial ports and managed connections with their state.",
        annotations(read_only_hint = true)
    )]
    async fn serial_list(&self) -> Result<String, ToolExecutionError> {
        let ResponsePayload::HardwarePorts(hardware) =
            self.run(RequestPayload::ListHardware).await?
        else {
            return Err(unexpected().into());
        };
        let ResponsePayload::PortList(managed) = self.run(RequestPayload::ListPorts).await? else {
            return Err(unexpected().into());
        };

        let mut out = String::from("System ports:\n");
        if hardware.is_empty() {
            out.push_str("  (none detected)\n");
        }
        for port in &hardware {
            let _ = writeln!(out, "  {port}");
        }

        out.push_str("\nManaged connections:\n");
        if managed.is_empty() {
            out.push_str("  (none)\n");
        }
        for port in &managed {
            let _ = writeln!(
                out,
                "  {} — {:?} ({} lines)",
                port.name, port.state, port.total_lines
            );
        }
        Ok(out)
    }

    /// Open or reconfigure a serial port.
    #[tool(
        description = "Open a serial port with the given line settings. Idempotent: reconfigures the port when it is already open.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn serial_open(
        &self,
        Parameters(params): Parameters<ConfigurePortParams>,
    ) -> Result<String, ToolExecutionError> {
        let settings = PortSettings {
            baudrate: params.baudrate,
            data_bits: data_bits(params.data_bits)?,
            parity: params.parity,
            stop_bits: stop_bits(params.stop_bits)?,
            flow_control: params.flow_control,
        };

        let response = self
            .run(RequestPayload::OpenPort {
                name: params.port_name,
                settings,
            })
            .await?;

        Ok(match response {
            ResponsePayload::PortOpened {
                name,
                config_summary,
            } => format!("Opened {name} ({config_summary})"),
            ResponsePayload::PortReconfigured {
                name,
                config_summary,
            } => format!("Reconfigured {name} ({config_summary})"),
            _ => return Err(unexpected().into()),
        })
    }

    /// Close a managed serial port.
    #[tool(
        description = "Close a managed serial port and stop capturing from it.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn serial_close(
        &self,
        Parameters(params): Parameters<PortParams>,
    ) -> Result<String, ToolExecutionError> {
        let response = self
            .run(RequestPayload::ClosePort {
                name: params.port_name,
            })
            .await?;
        let ResponsePayload::PortClosed { name } = response else {
            return Err(unexpected().into());
        };
        Ok(format!("Closed {name}"))
    }

    /// Write data to a serial port.
    #[tool(
        description = "Write data to a serial port. Accepts UTF-8 text or hex-encoded bytes prefixed with 0x. Set text=true to send text that itself starts with 0x.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        )
    )]
    async fn serial_write(
        &self,
        Parameters(params): Parameters<WritePortParams>,
    ) -> Result<String, ToolExecutionError> {
        let port = params.port_name.clone();
        let response = self
            .run(RequestPayload::WriteData {
                port: params.port_name,
                data: params.data,
                is_hex: false,
                literal: params.text.unwrap_or(false),
            })
            .await?;
        let ResponsePayload::WriteSuccess { bytes_written } = response else {
            return Err(unexpected().into());
        };
        Ok(format!("Wrote {bytes_written} bytes to {port}"))
    }

    /// The terminal screen of a port.
    #[tool(
        description = "Show the terminal screen of a port as a terminal would draw it: the daemon emulates a VT100-compatible terminal (default 80x24) fed with everything the port receives, so screen clears, cursor moves and redrawn menus come out right where serial_read shows fragments. Returns a header (size, cursor, generation, how long the device has been quiet, keyboard holder) and the rows. Use it for interactive consoles, full-screen menus and prompts; use serial_read for logs.",
        annotations(read_only_hint = true)
    )]
    async fn serial_term_screen(
        &self,
        Parameters(params): Parameters<TermScreenParams>,
    ) -> Result<String, ToolExecutionError> {
        let styles = params.styles.unwrap_or(false);
        let response = self
            .run(RequestPayload::TermScreen {
                port: params.port_name,
                view: crate::terminal::TermView {
                    styles,
                    history: params.history.unwrap_or(0),
                    ..crate::terminal::TermView::default()
                },
            })
            .await?;
        let ResponsePayload::Terminal(screen) = response else {
            return Err(unexpected().into());
        };
        Ok(render_screen(&screen, styles))
    }

    /// Type into the terminal of a port.
    #[tool(
        description = "Type into the terminal of a port, key by key: text and named keys such as Enter, Ctrl+C, Up or F2, sent at once and encoded the way a VT100 sends them (arrows follow the mode the device set). Takes the keyboard; while a person or another agent holds it, the call is refused rather than typing over them. Returns the screen generation to pass to serial_term_wait. Give the keyboard back with serial_term_release when done.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        )
    )]
    async fn serial_term_keys(
        &self,
        Parameters(params): Parameters<TermKeysParams>,
    ) -> Result<String, ToolExecutionError> {
        let port = params.port_name.clone();
        let response = self
            .run(RequestPayload::TermKeys {
                port: params.port_name,
                client: crate::terminal::TermClient::this_process(
                    crate::terminal::TermClientKind::Mcp,
                ),
                input: params.input,
                take: params.take.unwrap_or(false),
            })
            .await?;
        let ResponsePayload::TermKeysSent {
            bytes_written,
            generation,
            ..
        } = response
        else {
            return Err(unexpected().into());
        };
        Ok(format!(
            "Sent {bytes_written} bytes to {port}; screen generation {generation}. You hold the keyboard."
        ))
    }

    /// Wait for the terminal screen.
    #[tool(
        description = "Wait until the terminal screen of a port matches a regular expression, the device has been quiet for quiet_ms, or both. Returns whether it matched and the screen at that moment. After typing, pass after_generation from serial_term_keys and cursor_line=true to wait for the next prompt rather than matching the one already showing.",
        annotations(read_only_hint = true)
    )]
    async fn serial_term_wait(
        &self,
        Parameters(params): Parameters<TermWaitParams>,
    ) -> Result<String, ToolExecutionError> {
        if params.pattern.is_none() && params.quiet_ms.is_none() {
            return Err(bad_params("give a pattern, quiet_ms, or both").into());
        }
        let response = self
            .run(RequestPayload::TermWait {
                port: params.port_name,
                until: crate::terminal::TermWaitFor {
                    pattern: params.pattern,
                    cursor_line: params.cursor_line.unwrap_or(false),
                    quiet_ms: params.quiet_ms,
                    after_generation: params.after_generation,
                    timeout_ms: params.timeout_ms.unwrap_or(10_000),
                },
            })
            .await?;
        let ResponsePayload::TermWaited {
            matched,
            matched_text,
            screen,
        } = response
        else {
            return Err(unexpected().into());
        };
        let head = match (matched, matched_text) {
            (true, Some(text)) => format!("[matched {text:?}]\n"),
            (true, None) => "[condition met]\n".to_string(),
            (false, _) => "[timed out, condition not met]\n".to_string(),
        };
        Ok(head + &render_screen(&screen, false))
    }

    /// Give the keyboard back.
    #[tool(
        description = "Give up the keyboard of a port's terminal, so a person or another agent can type without waiting for it to lapse (30 s after the last key).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn serial_term_release(
        &self,
        Parameters(params): Parameters<PortParams>,
    ) -> Result<String, ToolExecutionError> {
        let port = params.port_name.clone();
        let response = self
            .run(RequestPayload::TermRelease {
                port: params.port_name,
                client: crate::terminal::TermClient::this_process(
                    crate::terminal::TermClientKind::Mcp,
                )
                .id,
            })
            .await?;
        let ResponsePayload::TermReleased { released } = response else {
            return Err(unexpected().into());
        };
        Ok(if released {
            format!("Released the keyboard of {port}")
        } else {
            format!("You did not hold the keyboard of {port}")
        })
    }

    /// Resize the terminal.
    #[tool(
        description = "Change the size of a port's terminal until the port is closed (the configuration sets it for good). Some consoles wrap or truncate at the width they are told; ask the device to redraw afterwards.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn serial_term_resize(
        &self,
        Parameters(params): Parameters<TermResizeParams>,
    ) -> Result<String, ToolExecutionError> {
        let response = self
            .run(RequestPayload::TermResize {
                port: params.port_name,
                rows: params.rows,
                cols: params.cols,
            })
            .await?;
        let ResponsePayload::Terminal(screen) = response else {
            return Err(unexpected().into());
        };
        Ok(render_screen(&screen, false))
    }

    /// Set DTR and RTS signals.
    #[tool(
        description = "Set the DTR and/or RTS control lines of a serial port.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true
        )
    )]
    async fn serial_signal(
        &self,
        Parameters(params): Parameters<SetControlLinesParams>,
    ) -> Result<String, ToolExecutionError> {
        let port = params.port_name.clone();
        let response = self
            .run(RequestPayload::SetSignal {
                port: params.port_name,
                dtr: params.dtr,
                rts: params.rts,
            })
            .await?;
        let ResponsePayload::SignalSuccess { applied } = response else {
            return Err(unexpected().into());
        };
        Ok(format!("Set {} on {port}", applied.join(", ")))
    }

    /// Send an RS-232 BREAK pulse.
    #[tool(
        description = "Send an RS-232 BREAK pulse (TX held low) for a duration in milliseconds (default 250).",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn serial_break(
        &self,
        Parameters(params): Parameters<SerialBreakParams>,
    ) -> Result<String, ToolExecutionError> {
        let port = params.port_name.clone();
        let response = self
            .run(RequestPayload::SendBreak {
                port: params.port_name,
                duration_ms: params.duration_ms,
            })
            .await?;
        let ResponsePayload::BreakSuccess { duration_ms } = response else {
            return Err(unexpected().into());
        };
        Ok(format!(
            "Sent serial BREAK pulse ({duration_ms}ms) on {port}"
        ))
    }

    /// Send a file over serial.
    #[tool(
        description = "Send a file over a serial port using ZMODEM (default), YMODEM, XMODEM-1K, XMODEM-CRC or XMODEM.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        )
    )]
    async fn serial_send_file(
        &self,
        Parameters(params): Parameters<SerialSendFileParams>,
    ) -> Result<String, ToolExecutionError> {
        let port = params.port_name.clone();
        let response = self
            .run(RequestPayload::SendFile {
                port: params.port_name,
                file_path: self.local_path(params.file_path),
                protocol: params.protocol.unwrap_or(FileTransferProtocol::Zmodem),
            })
            .await?;
        let ResponsePayload::TransferSuccess {
            bytes_transferred,
            file_name,
            protocol,
            ..
        } = response
        else {
            return Err(unexpected().into());
        };
        Ok(format!(
            "Sent {bytes_transferred} bytes ('{file_name}') to {port} via {protocol:?}"
        ))
    }

    /// Receive a file over serial.
    #[tool(
        description = "Receive a file over a serial port using ZMODEM (default), YMODEM, XMODEM-1K, XMODEM-CRC or XMODEM.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        )
    )]
    async fn serial_receive_file(
        &self,
        Parameters(params): Parameters<SerialReceiveFileParams>,
    ) -> Result<String, ToolExecutionError> {
        let port = params.port_name.clone();
        let response = self
            .run(RequestPayload::ReceiveFile {
                port: params.port_name,
                output_dir: self.local_path(params.output_dir.unwrap_or_else(|| ".".to_string())),
                protocol: params.protocol.unwrap_or(FileTransferProtocol::Zmodem),
            })
            .await?;
        let ResponsePayload::TransferSuccess {
            bytes_transferred,
            file_name,
            path,
            ..
        } = response
        else {
            return Err(unexpected().into());
        };
        let location = path.unwrap_or(file_name);
        Ok(format!(
            "Received {bytes_transferred} bytes from {port}, saved to '{location}'"
        ))
    }

    /// Run a macro sequence.
    #[tool(
        description = "Run a macro sequence on a serial port. Built-in: 'reset', 'enter_bootloader', 'enter_usb_bootloader', 'break'; user-defined macros come from the configuration file.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        )
    )]
    async fn serial_macro(
        &self,
        Parameters(params): Parameters<TriggerMacroParams>,
    ) -> Result<String, ToolExecutionError> {
        let port = params.port_name.clone();
        let name = params.macro_name.clone();
        let response = self
            .run(RequestPayload::ExecuteMacro {
                port: params.port_name,
                macro_name: params.macro_name,
            })
            .await?;
        let ResponsePayload::MacroSuccess { executed_steps } = response else {
            return Err(unexpected().into());
        };
        Ok(format!(
            "Executed '{name}' on {port} ({} steps: {})",
            executed_steps.len(),
            executed_steps.join(" → ")
        ))
    }
}

#[cfg(feature = "monitor")]
#[tool_router(router = monitor_tools, vis = "pub")]
impl DevSerialServer {
    /// Open a GUI monitor window.
    #[tool(
        description = "Open a native GUI monitor window showing live serial data. The user can send data from that window.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn serial_monitor_open(
        &self,
        Parameters(params): Parameters<PortParams>,
    ) -> Result<String, ToolExecutionError> {
        self.monitor_open_impl(&params.port_name).await
    }

    /// Close a GUI monitor window.
    #[tool(
        description = "Close the native GUI monitor window for a serial port.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn serial_monitor_close(
        &self,
        Parameters(params): Parameters<PortParams>,
    ) -> Result<String, ToolExecutionError> {
        self.monitor_close_impl(&params.port_name).await
    }
}

#[cfg(feature = "esp")]
#[tool_router(router = esp_tools, vis = "pub")]
impl DevSerialServer {
    /// Flash firmware to an ESP device.
    #[tool(
        description = "Flash firmware to an ESP device via espflash. The port is released for the duration and reopened afterwards.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        )
    )]
    async fn serial_esp_flash(
        &self,
        Parameters(params): Parameters<EspFlashParams>,
    ) -> Result<String, ToolExecutionError> {
        self.esp_output(RequestPayload::EspFlash {
            port: params.port_name,
            firmware_path: self.local_path(params.firmware_path),
            baud: params.baud,
            reset: params.reset,
            layout: crate::protocol::EspFlashLayout {
                partition_table: params.layout.partition_table.map(|p| self.local_path(p)),
                bootloader: params.layout.bootloader.map(|p| self.local_path(p)),
                ..params.layout
            },
        })
        .await
    }

    /// Get ESP chip and board information.
    #[tool(
        description = "Get ESP chip and board information (chip type, flash size, MAC).",
        annotations(read_only_hint = true)
    )]
    async fn serial_esp_info(
        &self,
        Parameters(params): Parameters<EspPortParams>,
    ) -> Result<String, ToolExecutionError> {
        self.esp_output(RequestPayload::EspInfo {
            port: params.port_name,
            reset: params.reset,
        })
        .await
    }

    /// Erase the entire flash of an ESP device.
    #[tool(
        description = "Erase the entire flash of an ESP device. This destroys all data on it.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        )
    )]
    async fn serial_esp_erase(
        &self,
        Parameters(params): Parameters<EspPortParams>,
    ) -> Result<String, ToolExecutionError> {
        self.esp_output(RequestPayload::EspErase {
            port: params.port_name,
            reset: params.reset,
        })
        .await
    }

    /// Write a raw binary to a flash address.
    #[tool(
        description = "Write a raw binary file to a specific flash address on an ESP device. Use for bootloaders, partition tables or NVS images.",
        annotations(
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false
        )
    )]
    async fn serial_esp_write_bin(
        &self,
        Parameters(params): Parameters<EspWriteBinParams>,
    ) -> Result<String, ToolExecutionError> {
        self.esp_output(RequestPayload::EspWriteBin {
            port: params.port_name,
            file_path: self.local_path(params.file_path),
            address: params.address,
            reset: params.reset,
        })
        .await
    }

    /// Read the flash of an ESP device into a new file.
    #[tool(
        description = "Read the flash of an ESP device, all of it or a range, into a new file on the machine the daemon runs on. Use it to back up a chip before flashing or erasing it. Nothing on the chip changes, but the chip restarts afterwards. Each block is verified against the chip's checksum, and an existing file is never overwritten.",
        annotations(
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false
        )
    )]
    async fn serial_esp_read_flash(
        &self,
        Parameters(params): Parameters<EspReadFlashParams>,
    ) -> Result<String, ToolExecutionError> {
        self.esp_output(RequestPayload::EspReadFlash {
            port: params.port_name,
            file_path: self.local_path(params.file_path),
            address: params.address,
            length: params.length,
            baud: params.baud,
            reset: params.reset,
        })
        .await
    }
}

#[cfg(feature = "esp")]
impl DevSerialServer {
    async fn esp_output(&self, payload: RequestPayload) -> Result<String, ToolExecutionError> {
        let ResponsePayload::EspSuccess(output) = self.run(payload).await? else {
            return Err(unexpected().into());
        };
        Ok(output)
    }
}

// ------------------------------------------------------------------ rendering

fn unexpected() -> rmcp::ErrorData {
    rmcp::ErrorData::internal_error("unexpected response for this operation".to_string(), None)
}

/// Render a page of lines with the header a model can use to continue reading.
/// A terminal screen for a language model: a header, then the rows.
///
/// Rows are numbered from 1, so the cursor position in the header can be
/// found; trailing empty rows are left out and counted.
fn render_screen(screen: &crate::terminal::TermScreen, styles: bool) -> String {
    let mut out = format!(
        "[terminal {}x{}, cursor row {} col {}{}, generation {}",
        screen.cols,
        screen.rows,
        screen.cursor.row + 1,
        screen.cursor.col + 1,
        if screen.cursor.visible {
            ""
        } else {
            " (hidden)"
        },
        screen.generation,
    );
    match screen.quiet_ms {
        Some(ms) => {
            let _ = write!(out, ", quiet {ms} ms");
        }
        None => out.push_str(", nothing received since the port was opened"),
    }
    match &screen.keyboard {
        Some(holder) => {
            let _ = write!(out, ", {}", holder.describe());
        }
        None => out.push_str(", keyboard free"),
    }
    if screen.alternate_screen {
        out.push_str(", full-screen program");
    }
    out.push_str("]\n");
    for line in &screen.history {
        let _ = writeln!(out, "   ^ {line}");
    }
    let used = screen
        .lines
        .iter()
        .rposition(|line| !line.is_empty())
        .map_or(0, |i| i + 1)
        .max(usize::from(screen.cursor.row) + 1)
        .min(screen.lines.len());
    for (i, line) in screen.lines.iter().take(used).enumerate() {
        let _ = writeln!(out, "{:>3}| {line}", i + 1);
    }
    if used < screen.lines.len() {
        let _ = writeln!(out, "[{} empty rows below]", screen.lines.len() - used);
    }
    if styles && let Some(rows) = &screen.styles {
        out.push_str("[styles per row, JSON]\n");
        out.push_str(&serde_json::to_string(rows).unwrap_or_default());
        out.push('\n');
    }
    out.pop();
    out
}

/// A page of the raw log as text: a header a caller can continue from, then
/// the bytes.
fn render_bytes(
    page: &crate::protocol::BytesPage,
    asked_after: Option<i64>,
    format: BytesFormat,
) -> String {
    use std::fmt::Write as _;

    let total: usize = page.chunks.iter().map(|chunk| chunk.data.len()).sum();
    let mut out = if page.chunks.is_empty() {
        format!(
            "[no bytes after chunk {}; next after_chunk {}; log holds chunks {}-{}]\n",
            page.next_after_id, page.next_after_id, page.first_id, page.last_id
        )
    } else {
        format!(
            "[{total} bytes in chunks {}-{}; next after_chunk {}; log holds chunks {}-{}]\n",
            page.chunks.first().map_or(0, |chunk| chunk.id),
            page.chunks.last().map_or(0, |chunk| chunk.id),
            page.next_after_id,
            page.first_id,
            page.last_id
        )
    };
    // The log drops its oldest chunks once it is full. A caller that polls
    // too slowly would otherwise read on without knowing bytes are missing.
    if let Some(after) = asked_after
        && page.first_id > after.saturating_add(1)
    {
        let _ = writeln!(
            out,
            "[bytes were dropped: chunks {}-{} are no longer held]",
            after.saturating_add(1),
            page.first_id - 1
        );
    }
    let mut offset: u64 = 0;
    for chunk in &page.chunks {
        match format {
            BytesFormat::Hex => {
                let _ = writeln!(
                    out,
                    "{} {} {}",
                    chunk.id,
                    crate::export::format_time_of_day(chunk.timestamp_ns),
                    crate::hex::encode(&chunk.data)
                );
            }
            BytesFormat::Dump => {
                for row in crate::hex::format_rows(&chunk.data, offset) {
                    out.push_str(&row);
                    out.push('\n');
                }
            }
        }
        offset = offset.saturating_add(chunk.data.len() as u64);
    }
    out
}

#[cfg(test)]
mod bytes_tests {
    use super::{BytesFormat, render_bytes};
    use crate::protocol::{BytesPage, RawChunk};

    fn page() -> BytesPage {
        BytesPage {
            chunks: vec![
                RawChunk {
                    id: 7,
                    timestamp_ns: 1_767_225_600_000_000_000,
                    data: b"OK\r\n".to_vec(),
                },
                RawChunk {
                    id: 8,
                    timestamp_ns: 1_767_225_601_000_000_000,
                    data: vec![0xff, 0x00],
                },
            ],
            next_after_id: 8,
            first_id: 5,
            last_id: 8,
        }
    }

    #[test]
    fn a_dump_shows_offset_hex_and_text_and_where_to_continue() {
        let text = render_bytes(&page(), None, BytesFormat::Dump);
        let mut lines = text.lines();
        assert_eq!(
            lines.next(),
            Some("[6 bytes in chunks 7-8; next after_chunk 8; log holds chunks 5-8]")
        );
        let first = lines.next().unwrap();
        assert!(first.starts_with("00000000  4f 4b 0d 0a"), "{first}");
        assert!(first.ends_with("|OK..|"), "{first}");
        // The second chunk goes on at the offset the first ended at.
        assert!(lines.next().unwrap().starts_with("00000004  ff 00"));
    }

    #[test]
    fn plain_hex_is_one_line_per_chunk() {
        let text = render_bytes(&page(), None, BytesFormat::Hex);
        assert!(
            text.lines().nth(1).unwrap().ends_with(" 4F4B0D0A"),
            "{text}"
        );
        assert!(text.lines().nth(2).unwrap().starts_with("8 "), "{text}");
    }

    #[test]
    fn a_caller_that_fell_behind_is_told_bytes_are_gone() {
        let text = render_bytes(&page(), Some(2), BytesFormat::Hex);
        assert!(
            text.contains("[bytes were dropped: chunks 3-4 are no longer held]"),
            "{text}"
        );
        // One that asked for what directly precedes the oldest missed nothing.
        assert!(!render_bytes(&page(), Some(4), BytesFormat::Hex).contains("dropped"));
    }
}

fn render_lines(page: &LinesPage, timestamps: bool) -> String {
    use std::fmt::Write as _;

    let mut out = if page.lines.is_empty() {
        format!(
            "[no new lines after {}, {} total]\n",
            page.next_after_id, page.total_lines
        )
    } else {
        let first = page.lines.first().map_or(0, |l| l.id);
        let last = page.lines.last().map_or(0, |l| l.id);
        format!("[lines {first}-{last} of {} total]\n", page.total_lines)
    };
    for line in &page.lines {
        if timestamps {
            let ts = crate::export::format_time_of_day(line.timestamp_ns);
            let _ = writeln!(out, "{ts} {}", line.payload);
        } else {
            out.push_str(&line.payload);
            out.push('\n');
        }
    }
    if let Some(open) = &page.open_line {
        // A prompt waiting for input, typically. It gets an id only once its
        // delimiter arrives, so the next read after this page returns it again.
        out.push_str("[open line, no line ending yet]\n");
        if timestamps {
            let ts = crate::export::format_time_of_day(open.timestamp_ns);
            let _ = writeln!(out, "{ts} {}", open.payload);
        } else {
            out.push_str(&open.payload);
            out.push('\n');
        }
    }
    if page.lines.is_empty() && page.open_line.is_none() {
        out.pop();
    }
    out
}

// ------------------------------------------------------------------ monitor

#[cfg(feature = "monitor")]
impl DevSerialServer {
    async fn monitor_open_impl(&self, port_name: &str) -> Result<String, ToolExecutionError> {
        // Fails early when the port is not managed.
        let ResponsePayload::Status { state, .. } = self
            .run(RequestPayload::GetStatus {
                port: port_name.to_string(),
            })
            .await?
        else {
            return Err(unexpected().into());
        };

        if self.monitor_is_open(port_name) {
            return Err(bad_params(format!(
                "a monitor window is already open for '{port_name}'"
            ))
            .into());
        }

        let db_path = crate::paths::port_db_path(self.engine.data_dir(), port_name);
        let mut handle = crate::monitor::spawn_monitor(port_name, &db_path, &format!("{state:?}"))
            .map_err(|e| {
                rmcp::ErrorData::internal_error(format!("failed to spawn monitor: {e}"), None)
            })?;

        if let Some(stdout) = handle.take_stdout() {
            self.spawn_event_pump(port_name.to_string(), stdout);
        }
        if let Some(stdin) = handle.take_stdin() {
            self.spawn_change_notifier(port_name.to_string(), handle.id(), stdin);
        }

        self.monitors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(port_name.to_string(), MonitorState { handle });

        Ok(format!("Monitor opened for {port_name}"))
    }

    #[allow(clippy::unused_async)] // symmetry with the feature-less variant
    async fn monitor_close_impl(&self, port_name: &str) -> Result<String, ToolExecutionError> {
        let monitor = self
            .monitors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(port_name);

        match monitor {
            Some(mut state) => {
                state.handle.close();
                Ok(format!("Monitor closed for {port_name}"))
            }
            None => Err(bad_params(format!("no monitor window is open for '{port_name}'")).into()),
        }
    }

    /// Whether a window for the port is still running. An entry whose window
    /// the user has closed is dropped here, so the port can be opened again.
    fn monitor_is_open(&self, port_name: &str) -> bool {
        let mut monitors = self
            .monitors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(state) = monitors.get_mut(port_name) else {
            return false;
        };
        if state.handle.is_open() {
            return true;
        }
        monitors.remove(port_name);
        false
    }

    /// Turn user actions reported by a monitor window into engine operations.
    fn spawn_event_pump(&self, port: String, stdout: std::process::ChildStdout) {
        let engine = self.engine.clone();
        tokio::spawn(async move {
            use tokio::io::{AsyncBufReadExt, BufReader};

            let Ok(stdout) = tokio::process::ChildStdout::from_std(stdout) else {
                tracing::warn!(port = %port, "could not read monitor output");
                return;
            };
            let mut lines = BufReader::new(stdout).lines();

            while let Ok(Some(line)) = lines.next_line().await {
                if line.trim().is_empty() {
                    continue;
                }
                match crate::gui_ipc::MonitorEvent::decode(&line) {
                    Ok(event) => {
                        let payload = monitor_event_payload(&port, event);
                        if let Err(e) = engine.execute(payload).await {
                            tracing::warn!(port = %port, error = %e, "monitor action failed");
                        }
                    }
                    Err(e) => {
                        tracing::warn!(port = %port, error = %e, "unreadable monitor event");
                    }
                }
            }
        });
    }

    /// Notify a monitor window when new lines arrive, until that window is
    /// gone. `window` is the process id of the window, so a newer window for
    /// the same port does not keep the notifier of the old one alive.
    fn spawn_change_notifier(&self, port: String, window: u32, stdin: std::process::ChildStdin) {
        let engine = self.engine.clone();
        let monitors = Arc::clone(&self.monitors);
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;

            let Ok(mut pipe) = tokio::process::ChildStdin::from_std(stdin) else {
                return;
            };
            let mut last_id = 0;
            let mut polled = false;
            loop {
                let window_open = monitors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get_mut(&port)
                    .is_some_and(|state| state.handle.id() == window && state.handle.is_open());
                if !window_open {
                    break;
                }
                // The MCP engine may be an IPC proxy. Read the latest retained
                // id through the shared engine instead of the local port manager.
                //
                // A long poll after the last id seen: the daemon answers when a
                // line arrives or after a second. Asking every 50 ms was twenty
                // requests a second per window for nothing. And never a start:
                // a daemon that was stopped stays stopped, and the window shows
                // that it is gone.
                // First wait for something after the last line seen (or a
                // second), then read the newest id. The second read keeps the
                // window right when ids start over, after a clear.
                // Not keyed on the id: an empty buffer has id 0 throughout, and
                // reading without waiting there would spin.
                if polled {
                    let _ = engine
                        .execute_if_running(RequestPayload::ReadLines {
                            port: port.clone(),
                            window: ReadWindow {
                                after_id: Some(last_id),
                                limit: Some(1),
                                wait_ms: Some(1_000),
                                ..ReadWindow::default()
                            },
                        })
                        .await;
                }
                let Ok(ResponsePayload::Lines(page)) = engine
                    .execute_if_running(RequestPayload::ReadLines {
                        port: port.clone(),
                        window: ReadWindow {
                            tail: Some(1),
                            limit: Some(1),
                            ..ReadWindow::default()
                        },
                    })
                    .await
                else {
                    // A failed read says nothing about the window: the daemon
                    // may be restarting. Try again shortly instead of leaving
                    // the window without updates for good.
                    tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                    continue;
                };
                polled = true;
                let current = page.next_after_id;
                if current != last_id {
                    last_id = current;
                    if pipe.write_all(b"\n").await.is_err() {
                        break; // window closed
                    }
                }
            }
        });
    }
}

/// Translate a monitor window action into an engine operation.
#[cfg(feature = "monitor")]
fn monitor_event_payload(port: &str, event: crate::gui_ipc::MonitorEvent) -> RequestPayload {
    use crate::gui_ipc::MonitorEvent;
    match event {
        MonitorEvent::Macro { name } => RequestPayload::ExecuteMacro {
            port: port.to_string(),
            macro_name: name,
        },
        MonitorEvent::Signal { dtr, rts } => RequestPayload::SetSignal {
            port: port.to_string(),
            dtr,
            rts,
        },
        MonitorEvent::Write { hex } => RequestPayload::WriteData {
            port: port.to_string(),
            data: hex,
            is_hex: true,
            literal: false,
        },
        MonitorEvent::Reconfigure { settings } => RequestPayload::ReconfigurePort {
            name: port.to_string(),
            settings,
        },
        MonitorEvent::Break { duration_ms } => RequestPayload::SendBreak {
            port: port.to_string(),
            duration_ms,
        },
        MonitorEvent::SendFile { path, protocol } => RequestPayload::SendFile {
            port: port.to_string(),
            file_path: path,
            protocol,
        },
        MonitorEvent::ReceiveFile { dir, protocol } => RequestPayload::ReceiveFile {
            port: port.to_string(),
            output_dir: dir,
            protocol,
        },
    }
}

// ------------------------------------------------------------------ handler

#[tool_handler(router = self.tool_router)]
#[allow(clippy::manual_async_fn)]
impl ServerHandler for DevSerialServer {
    async fn call_tool(
        &self,
        request: rmcp::model::CallToolRequestParams,
        context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> Result<rmcp::model::CallToolResponse, rmcp::ErrorData> {
        let mut response = self
            .tool_router
            .call(rmcp::handler::server::tool::ToolCallContext::new(
                self, request, context,
            ))
            .await?;
        self.deliver_notice(&mut response);
        Ok(response)
    }

    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::new("devserial", env!("CARGO_PKG_VERSION")))
        .with_instructions(
            "Serial hardware bridge. I monitor serial ports, persist all data to a queryable \
             database, and provide grep-like search, export, and hardware control tools.",
        )
    }

    #[allow(clippy::manual_async_fn)]
    fn list_resources(
        &self,
        _request: Option<rmcp::model::PaginatedRequestParams>,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl std::future::Future<
        Output = Result<rmcp::model::ListResourcesResult, rmcp::model::ErrorData>,
    > + Send
    + '_ {
        async {
            let ResponsePayload::PortList(ports) = self.run(RequestPayload::ListPorts).await?
            else {
                return Err(unexpected());
            };
            let resources = ports
                .iter()
                .map(|p| {
                    rmcp::model::Resource::new(
                        format!("serial://{}/status", p.name),
                        format!("{} status", p.name),
                    )
                    .with_description(format!("Connection state for {}", p.name))
                    .with_mime_type("application/json")
                })
                .collect();
            Ok(rmcp::model::ListResourcesResult::with_all_items(resources))
        }
    }

    #[allow(clippy::manual_async_fn)]
    fn read_resource(
        &self,
        request: rmcp::model::ReadResourceRequestParams,
        _context: rmcp::service::RequestContext<rmcp::RoleServer>,
    ) -> impl std::future::Future<
        Output = Result<rmcp::model::ReadResourceResponse, rmcp::model::ErrorData>,
    > + Send
    + '_ {
        async move {
            let uri = request.uri.clone();
            let port_name = uri
                .strip_prefix("serial://")
                .and_then(|s| s.strip_suffix("/status"))
                .ok_or_else(|| bad_params(format!("invalid resource URI: {uri}")))?;

            let ResponsePayload::Status { name, state, stats } = self
                .run(RequestPayload::GetStatus {
                    port: port_name.to_string(),
                })
                .await?
            else {
                return Err(unexpected());
            };

            let json = serde_json::json!({
                "port": name,
                "state": format!("{state:?}"),
                "total_lines": stats.total_lines,
                "total_bytes": stats.total_bytes,
                "db_size_bytes": stats.db_size_bytes,
            });

            // rmcp 3 answers with ReadResourceResponse, an enum whose Complete
            // variant carries the old result type. Nothing here ever asks the
            // caller for input, so the conversion is the whole change.
            Ok(rmcp::model::ReadResourceResult::new(vec![
                rmcp::model::ResourceContents::TextResourceContents {
                    uri,
                    mime_type: Some("application/json".into()),
                    text: serde_json::to_string_pretty(&json).unwrap_or_default(),
                    meta: None,
                },
            ])
            .into())
        }
    }
}

/// Upper bounds advertised in tool descriptions, kept next to the protocol
/// constants they mirror so the two cannot drift.
#[cfg(test)]
mod limit_docs {
    use crate::protocol::{
        DEFAULT_READ_LIMIT, DEFAULT_SEARCH_LIMIT, MAX_READ_LIMIT, MAX_SEARCH_LIMIT,
    };
    use crate::serial_params::DEFAULT_BREAK_MS;

    /// Tool descriptions are string literals, so the numbers in them cannot be
    /// interpolated from the constants. This test fails if a constant changes
    /// without its description being updated.
    #[test]
    fn documented_limits_match_the_constants() {
        assert_eq!(
            DEFAULT_READ_LIMIT, 100,
            "update the serial_read description"
        );
        assert_eq!(MAX_READ_LIMIT, 10_000, "update the serial_read description");
        assert_eq!(
            DEFAULT_SEARCH_LIMIT, 100,
            "update the serial_search description"
        );
        assert_eq!(
            MAX_SEARCH_LIMIT, 1000,
            "update the serial_search description"
        );
        assert_eq!(
            DEFAULT_BREAK_MS, 250,
            "update the serial_break descriptions"
        );
    }
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "esp")]
    #[test]
    fn the_flash_tool_takes_the_layout_as_plain_fields() {
        let params: super::EspFlashParams = serde_json::from_value(serde_json::json!({
            "port_name": "/dev/cu.usbmodem1101",
            "firmware_path": "app.elf",
            "partition_table": "partitions.csv",
            "target_app_partition": "ota_0",
            "flash_frequency": "80MHz",
        }))
        .unwrap();
        assert_eq!(params.layout.flash_frequency.as_deref(), Some("80MHz"));
        assert_eq!(
            params.layout.partition_table.as_deref(),
            Some("partitions.csv")
        );
        assert_eq!(params.layout.target_app_partition.as_deref(), Some("ota_0"));
        assert!(params.layout.bootloader.is_none());

        // The schema lists them next to the others, not under a nested name.
        let schema = serde_json::to_value(schemars::schema_for!(super::EspFlashParams)).unwrap();
        let properties = &schema["properties"];
        for field in [
            "partition_table",
            "bootloader",
            "partition_table_offset",
            "target_app_partition",
            "flash_size",
            "flash_mode",
            "flash_frequency",
        ] {
            assert!(properties.get(field).is_some(), "{field} missing: {schema}");
        }
    }

    use super::*;
    use crate::config::PortConfig;
    use crate::port_manager::PortManagerHandle;
    use crate::storage::SqliteStorage;
    use crate::testutil::mock_serial::mock_serial;

    /// A server whose mock port stays alive for as long as the test does.
    ///
    /// Dropping the control closes the mock's channel, and the port is then a
    /// source at its end. The reader now calls that a disconnect, which is
    /// right and made this fixture's flaw visible: every test here used to run
    /// against a port that had died the moment setup returned.
    struct TestServer {
        server: DevSerialServer,
        _ctrl: crate::testutil::mock_serial::MockSerialControl,
    }

    impl std::ops::Deref for TestServer {
        type Target = DevSerialServer;
        fn deref(&self) -> &Self::Target {
            &self.server
        }
    }

    async fn setup() -> TestServer {
        let pm = PortManagerHandle::new();
        let server = DevSerialServer::with_port_manager(pm);
        let (mock, ctrl) = mock_serial(4096);
        let storage = Arc::new(std::sync::Mutex::new(SqliteStorage::open_memory().unwrap()));
        server
            .engine
            .port_manager()
            .open("/dev/mock".into(), mock, PortConfig::default(), storage)
            .await
            .unwrap();
        ctrl.feed_lines(&["[INFO] boot", "[ERROR] failure", "[INFO] done"])
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        TestServer {
            server,
            _ctrl: ctrl,
        }
    }

    /// #115: a warning reaches the AI tool with the next tool result, once.
    #[tokio::test]
    async fn a_notice_rides_on_the_next_tool_result_once() {
        let server = DevSerialServer::with_port_manager(PortManagerHandle::new())
            .with_notice(Some("the daemon is another build".to_string()));
        let text = |response: &rmcp::model::CallToolResponse| match response {
            rmcp::model::CallToolResponse::Complete(result) => {
                serde_json::to_string(&result.content).expect("json")
            }
            _ => String::new(),
        };
        let mut first = CallToolResult::success(vec![ContentBlock::text("ok")]).into();
        server.deliver_notice(&mut first);
        assert!(
            text(&first).contains("the daemon is another build"),
            "{}",
            text(&first)
        );
        let mut second = CallToolResult::success(vec![ContentBlock::text("ok")]).into();
        server.deliver_notice(&mut second);
        assert!(
            !text(&second).contains("another build"),
            "{}",
            text(&second)
        );
    }

    #[tokio::test]
    async fn tool_router_reflects_monitor_feature_and_tool_annotations() {
        let server = DevSerialServer::with_port_manager(PortManagerHandle::new());
        let names: Vec<_> = server
            .tool_router
            .list_all()
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect();

        #[cfg(feature = "monitor")]
        {
            assert!(names.iter().any(|name| name == "serial_monitor_open"));
            assert!(names.iter().any(|name| name == "serial_monitor_close"));
        }
        #[cfg(not(feature = "monitor"))]
        {
            assert!(!names.iter().any(|name| name == "serial_monitor_open"));
            assert!(!names.iter().any(|name| name == "serial_monitor_close"));
        }

        let read = server.tool_router.get("serial_read").unwrap();
        assert_eq!(
            read.annotations.as_ref().unwrap().read_only_hint,
            Some(true)
        );

        let clear = server.tool_router.get("serial_clear").unwrap();
        let clear_annotations = clear.annotations.as_ref().unwrap();
        assert_eq!(clear_annotations.read_only_hint, Some(false));
        assert_eq!(clear_annotations.destructive_hint, Some(true));
        assert_eq!(clear_annotations.idempotent_hint, Some(false));

        let open = server.tool_router.get("serial_open").unwrap();
        assert_eq!(
            open.annotations.as_ref().unwrap().idempotent_hint,
            Some(true)
        );

        #[cfg(feature = "esp")]
        {
            let flash = server.tool_router.get("serial_esp_flash").unwrap();
            let schema = serde_json::to_value(&flash.input_schema).unwrap();
            assert!(
                schema.to_string().contains("usb-reset")
                    && schema.to_string().contains("no-reset-no-sync"),
                "the MCP flash tool hides the reset strategies: {schema}"
            );
            assert_eq!(
                server
                    .tool_router
                    .get("serial_esp_info")
                    .unwrap()
                    .annotations
                    .as_ref()
                    .unwrap()
                    .read_only_hint,
                Some(true)
            );
            let read = server.tool_router.get("serial_esp_read_flash").unwrap();
            let schema = serde_json::to_value(&read.input_schema)
                .unwrap()
                .to_string();
            assert!(
                schema.contains("address")
                    && schema.contains("length")
                    && schema.contains("file_path"),
                "the MCP read tool hides its range: {schema}"
            );
            assert_eq!(
                read.annotations.as_ref().unwrap().destructive_hint,
                Some(false)
            );
            assert_eq!(
                server
                    .tool_router
                    .get("serial_esp_erase")
                    .unwrap()
                    .annotations
                    .as_ref()
                    .unwrap()
                    .destructive_hint,
                Some(true)
            );
        }
    }

    #[test]
    fn execution_failures_become_tool_results() {
        let error = ToolExecutionError(bad_params("port was not found"));
        let response = Result::<String, ToolExecutionError>::Err(error)
            .into_call_tool_result()
            .unwrap();
        let rmcp::model::CallToolResponse::Complete(result) = response else {
            panic!("expected a complete tool result");
        };
        assert_eq!(result.is_error, Some(true));
        assert!(
            result
                .content
                .iter()
                .filter_map(rmcp::model::ContentBlock::as_text)
                .any(|text| text.text.contains("not found"))
        );
        assert_eq!(
            serde_json::to_value(&result).unwrap()["isError"],
            serde_json::Value::Bool(true)
        );
    }

    fn read_params(port: &str) -> ReadBufferParams {
        ReadBufferParams {
            port_name: port.to_string(),
            start_line: None,
            after_line: None,
            max_lines: None,
            include_timestamps: None,
            wait_ms: None,
            since_time: None,
        }
    }

    #[tokio::test]
    async fn read_returns_header_and_lines() {
        let server = setup().await;
        let out = server
            .serial_read(Parameters(read_params("/dev/mock")))
            .await
            .unwrap();
        assert!(out.starts_with("[lines 1-3 of 3 total]"));
        assert!(out.contains("[ERROR] failure"));
    }

    #[tokio::test]
    async fn read_with_timestamps() {
        let server = setup().await;
        let out = server
            .serial_read(Parameters(ReadBufferParams {
                include_timestamps: Some(true),
                ..read_params("/dev/mock")
            }))
            .await
            .unwrap();
        assert!(out.contains(':'), "expected a clock time in the output");
    }

    #[tokio::test]
    async fn read_after_line_reports_no_new_lines() {
        let server = setup().await;
        let out = server
            .serial_read(Parameters(ReadBufferParams {
                after_line: Some(3),
                ..read_params("/dev/mock")
            }))
            .await
            .unwrap();
        assert!(out.contains("no new lines"));
    }

    #[tokio::test]
    async fn unknown_port_is_an_error() {
        let server = setup().await;
        let err = server
            .serial_read(Parameters(read_params("/dev/absent")))
            .await
            .unwrap_err();
        assert!(err.message.contains("is not open"));
    }

    #[tokio::test]
    async fn status_is_json() {
        let server = setup().await;
        let out = server
            .serial_status(Parameters(PortParams {
                port_name: "/dev/mock".into(),
            }))
            .await
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(json["total_lines"], 3);
        assert_eq!(json["state"], "Connected");
    }

    #[tokio::test]
    async fn search_modes_behave_differently() {
        let server = setup().await;
        let base = SearchBufferParams {
            port_name: "/dev/mock".into(),
            query: "[INFO] boot".into(),
            query_type: None,
            start_time: None,
            end_time: None,
            max_results: None,
        };

        let substring = server.serial_search(Parameters(base)).await.unwrap();
        assert!(substring.contains("[INFO] boot"));

        let regex = server
            .serial_search(Parameters(SearchBufferParams {
                port_name: "/dev/mock".into(),
                query: r"^\[ERROR\]".into(),
                query_type: Some(SearchMode::Regex),
                start_time: None,
                end_time: None,
                max_results: None,
            }))
            .await
            .unwrap();
        assert!(regex.contains("failure"));
        assert!(!regex.contains("boot"));
    }

    #[tokio::test]
    async fn invalid_regex_is_invalid_params() {
        let server = setup().await;
        let err = server
            .serial_search(Parameters(SearchBufferParams {
                port_name: "/dev/mock".into(),
                query: "[".into(),
                query_type: Some(SearchMode::Regex),
                start_time: None,
                end_time: None,
                max_results: None,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("regex"));
    }

    #[tokio::test]
    async fn export_uses_the_shared_format() {
        let server = setup().await;
        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("export.csv");

        let out = server
            .serial_export(Parameters(ExportBufferParams {
                port_name: "/dev/mock".into(),
                file_format: Some(ExportFormat::Csv),
                start_line: None,
                end_line: None,
                output_path: out_path.display().to_string(),
            }))
            .await
            .unwrap();
        assert!(out.contains("Exported 3 lines"));

        let content = std::fs::read_to_string(&out_path).unwrap();
        assert!(content.starts_with("id,timestamp,timestamp_ns,payload\n"));
    }

    #[tokio::test]
    async fn a_relative_path_is_made_absolute_where_the_client_started_the_server() {
        let server = setup().await;
        let resolved = server.local_path("capture.txt".to_string());
        assert_eq!(
            std::path::PathBuf::from(&resolved),
            std::env::current_dir().unwrap().join("capture.txt")
        );
        // An absolute path stays as it is, and so does a parent step, which
        // the engine refuses on its own.
        #[cfg(unix)]
        assert_eq!(server.local_path("/tmp/x.bin".to_string()), "/tmp/x.bin");
        assert!(
            server
                .local_path("../evil.txt".to_string())
                .ends_with("../evil.txt")
        );
    }

    #[tokio::test]
    async fn export_rejects_traversal() {
        let server = setup().await;
        let err = server
            .serial_export(Parameters(ExportBufferParams {
                port_name: "/dev/mock".into(),
                file_format: None,
                start_line: None,
                end_line: None,
                output_path: "../evil.txt".into(),
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains(".."));
    }

    #[tokio::test]
    async fn invalid_baud_is_invalid_params() {
        let server = setup().await;
        let err = server
            .serial_open(Parameters(ConfigurePortParams {
                port_name: "/dev/mock".into(),
                baudrate: Some(0),
                data_bits: None,
                parity: None,
                stop_bits: None,
                flow_control: None,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("baud"));
    }

    #[tokio::test]
    async fn invalid_data_bits_are_rejected_before_reaching_hardware() {
        let server = setup().await;
        let err = server
            .serial_open(Parameters(ConfigurePortParams {
                port_name: "/dev/mock".into(),
                baudrate: None,
                data_bits: Some(9),
                parity: None,
                stop_bits: None,
                flow_control: None,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("data bits"));
    }

    #[tokio::test]
    async fn signal_needs_at_least_one_line() {
        let server = setup().await;
        let err = server
            .serial_signal(Parameters(SetControlLinesParams {
                port_name: "/dev/mock".into(),
                dtr: None,
                rts: None,
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("dtr"));
    }

    #[tokio::test]
    async fn clear_reports_removed_lines() {
        let server = setup().await;
        let out = server
            .serial_clear(Parameters(ClearBufferParams {
                port_name: "/dev/mock".into(),
                archive_current: None,
            }))
            .await
            .unwrap();
        assert!(out.contains("3 lines removed"));
    }

    #[tokio::test]
    async fn list_shows_managed_ports() {
        let server = setup().await;
        let out = server.serial_list().await.unwrap();
        assert!(out.contains("Managed connections:"));
        assert!(out.contains("/dev/mock"));
    }

    #[tokio::test]
    async fn mock_ports_have_no_hardware_handle() {
        let server = setup().await;
        let err = server
            .serial_break(Parameters(SerialBreakParams {
                port_name: "/dev/mock".into(),
                duration_ms: Some(10),
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("no hardware handle"));
    }

    #[tokio::test]
    async fn macro_on_unknown_name_lists_alternatives() {
        let server = setup().await;
        let err = server
            .serial_macro(Parameters(TriggerMacroParams {
                port_name: "/dev/mock".into(),
                macro_name: "nope".into(),
            }))
            .await
            .unwrap_err();
        assert!(err.message.contains("reset"));
    }

    #[cfg(feature = "monitor")]
    #[test]
    fn monitor_events_map_onto_operations() {
        use crate::gui_ipc::MonitorEvent;

        let payload = monitor_event_payload(
            "/dev/x",
            MonitorEvent::Macro {
                name: "reset".into(),
            },
        );
        assert!(matches!(
            payload,
            RequestPayload::ExecuteMacro { ref macro_name, .. } if macro_name == "reset"
        ));

        let payload = monitor_event_payload("/dev/x", MonitorEvent::Write { hex: "41".into() });
        assert!(matches!(
            payload,
            RequestPayload::WriteData { is_hex: true, .. }
        ));
    }
}
