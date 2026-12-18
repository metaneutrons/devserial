// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! The devserial operation vocabulary.
//!
//! Every capability of the product appears here exactly once. The CLI, the IPC
//! daemon and the MCP server are transports over this vocabulary; none of them
//! may implement an operation of its own, because that is how the two sides
//! drifted apart before.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::export::ExportFormat;
use crate::modem::FileTransferProtocol;
use crate::reader::ConnectionState;
use crate::serial_params::{DataBits, FlowControl, Parity, StopBits};
use crate::storage::{BufferStats, StoredLine};

/// How an ESP operation enters the ROM loader before synchronization.
///
/// `Auto` lets espflash select USB Serial/JTAG for Espressif PID `0x1001`
/// and the UART-bridge sequence otherwise. `UsbReset` forces the official
/// USB Serial/JTAG control-line sequence. The no-reset modes consume a loader
/// that is already running, for example after BOOT/GPIO35 plus RESET.
#[cfg(feature = "esp")]
#[derive(
    Debug,
    Default,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Serialize,
    Deserialize,
    clap::ValueEnum,
    schemars::JsonSchema,
)]
#[serde(rename_all = "kebab-case")]
pub enum EspResetBefore {
    /// Detect the reset sequence from the USB identity.
    #[default]
    Auto,
    /// Force the native USB Serial/JTAG sequence used by Espressif tools.
    UsbReset,
    /// Do not change DTR/RTS; synchronize with an already running ROM loader.
    NoReset,
    /// Neither change DTR/RTS nor send the initial synchronization command.
    NoResetNoSync,
}

#[cfg(feature = "esp")]
impl EspResetBefore {
    /// The next choice shown by compact terminal and desktop selectors.
    #[must_use]
    pub const fn next(self) -> Self {
        match self {
            Self::Auto => Self::UsbReset,
            Self::UsbReset => Self::NoReset,
            Self::NoReset => Self::NoResetNoSync,
            Self::NoResetNoSync => Self::Auto,
        }
    }

    /// The preceding choice shown by compact terminal selectors.
    #[must_use]
    pub const fn previous(self) -> Self {
        match self {
            Self::Auto => Self::NoResetNoSync,
            Self::UsbReset => Self::Auto,
            Self::NoReset => Self::UsbReset,
            Self::NoResetNoSync => Self::NoReset,
        }
    }
}

#[cfg(feature = "esp")]
impl fmt::Display for EspResetBefore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Auto => "auto",
            Self::UsbReset => "usb-reset",
            Self::NoReset => "no-reset",
            Self::NoResetNoSync => "no-reset-no-sync",
        })
    }
}

/// Where the pieces of a flashed ESP image go, and how the flash is described
/// to the bootloader, when `espflash`'s defaults do not fit the board.
///
/// Every field is optional and left out means the default of the `espflash`
/// command: its own bootloader and partition table, the table at the chip's
/// usual offset, the first application partition as the target, the flash
/// size the chip reports, and the mode and frequency `espflash` uses for the
/// chip. A board with its own layout (a 32 MiB ESP32-P4 with two OTA slots,
/// say) names the partition table here, so the application lands in the
/// partition the board boots from.
#[cfg(feature = "esp")]
#[derive(
    Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, clap::Args,
)]
pub struct EspFlashLayout {
    /// Partition table, as a CSV file or a binary one, on the machine the
    /// daemon runs on.
    #[serde(default)]
    #[arg(long, value_name = "FILE")]
    pub partition_table: Option<String>,
    /// Second stage bootloader image, on the machine the daemon runs on.
    #[serde(default)]
    #[arg(long, value_name = "FILE")]
    pub bootloader: Option<String>,
    /// Flash address of the partition table, such as `0x8000`.
    #[serde(default)]
    #[arg(long, value_name = "ADDRESS")]
    pub partition_table_offset: Option<String>,
    /// Name of the application partition that receives the image, such as
    /// `ota_0`.
    #[serde(default)]
    #[arg(long, value_name = "NAME")]
    pub target_app_partition: Option<String>,
    /// Flash size written into the image headers, such as `16MB`. Left out,
    /// it is the size the chip reports.
    #[serde(default)]
    #[arg(long, value_name = "SIZE")]
    pub flash_size: Option<String>,
    /// SPI flash mode written into the image headers: `qio`, `qout`, `dio` or
    /// `dout`.
    #[serde(default)]
    #[arg(long, value_name = "MODE")]
    pub flash_mode: Option<String>,
    /// SPI flash frequency written into the image headers, such as `80MHz`.
    /// Which ones are possible depends on the chip.
    #[serde(default)]
    #[arg(long, alias = "flash-freq", value_name = "FREQUENCY")]
    pub flash_frequency: Option<String>,
}

#[cfg(feature = "esp")]
impl EspFlashLayout {
    /// The fields a window or a terminal form holds as lines of text, in the
    /// order of [`Self::FORM`].
    ///
    /// A line that is empty or only spaces is a field left at its default.
    #[must_use]
    pub fn from_text(lines: &[&str; 7]) -> Self {
        let field = |index: usize| {
            let text = lines[index].trim();
            (!text.is_empty()).then(|| text.to_owned())
        };
        Self {
            partition_table: field(0),
            bootloader: field(1),
            partition_table_offset: field(2),
            target_app_partition: field(3),
            flash_size: field(4),
            flash_mode: field(5),
            flash_frequency: field(6),
        }
    }

    /// The label and an example for each line of a form, in the order
    /// [`Self::from_text`] reads them.
    pub const FORM: [(&'static str, &'static str); 7] = [
        ("Partition table", "/path/to/partitions.csv or .bin"),
        ("Bootloader", "/path/to/bootloader.bin"),
        ("Table offset", "0x8000"),
        ("App partition", "ota_0"),
        ("Flash size", "32MB"),
        ("Flash mode", "dio"),
        ("Flash frequency", "80MHz"),
    ];

    /// Whether every field is at its default.
    #[must_use]
    pub const fn is_default(&self) -> bool {
        self.partition_table.is_none()
            && self.bootloader.is_none()
            && self.partition_table_offset.is_none()
            && self.target_app_partition.is_none()
            && self.flash_size.is_none()
            && self.flash_mode.is_none()
            && self.flash_frequency.is_none()
    }
}

/// Unique identifier for an RPC request/response pair.
pub type RequestId = u64;

/// Default number of lines returned by a read.
pub const DEFAULT_READ_LIMIT: u32 = 100;
/// Hard upper bound on lines returned by a single read.
pub const MAX_READ_LIMIT: u32 = 10_000;
/// Default number of search results.
pub const DEFAULT_SEARCH_LIMIT: u32 = 100;
/// Hard upper bound on search results.
pub const MAX_SEARCH_LIMIT: u32 = 1000;
/// Upper bound on lines inspected by a filtering search.
pub const MAX_SEARCH_SCAN: u64 = 5_000_000;

/// An RPC request envelope sent from client to daemon.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcRequest {
    pub id: RequestId,
    pub payload: RequestPayload,
}

/// An RPC response envelope returned from daemon to client.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RpcResponse {
    pub id: RequestId,
    pub result: Result<ResponsePayload, String>,
}

/// What the daemon reports about its HTTP interface.
#[cfg(feature = "rest")]
///
/// One shape for all three surfaces, so the window, the terminal and the
/// command line describe the same thing in the same words. `reason` is kept
/// after a failed bind, because the surfaces show it until the next attempt and
/// a state without it would look like a listener that simply is not there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestState {
    /// Whether a listener is accepting connections.
    pub listening: bool,
    /// Address the listener holds, or the one that was asked for.
    pub bind: String,
    /// Port the listener holds, or the one that was asked for.
    pub port: u16,
    /// Why the last attempt failed, if it did.
    pub reason: Option<String>,
    /// Whether a bearer token is required.
    pub token_required: bool,
    /// Whether the listener speaks TLS, or would once started.
    ///
    /// Defaulted so a newer surface still reads the state of an older daemon,
    /// which never served TLS.
    #[serde(default)]
    pub tls: bool,
}

#[cfg(feature = "rest")]
impl RestState {
    /// The address a caller reaches, for a surface that shows it.
    #[must_use]
    pub fn url(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://{}:{}/v1", self.bind, self.port)
    }
}

/// Information about a managed serial port.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PortInfoResponse {
    pub name: String,
    pub state: ConnectionState,
    pub total_lines: u64,
}

/// Serial line settings, all optional so a caller can change one of them.
#[derive(
    Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq, schemars::JsonSchema,
)]
pub struct PortSettings {
    pub baudrate: Option<u32>,
    pub data_bits: Option<DataBits>,
    pub parity: Option<Parity>,
    pub stop_bits: Option<StopBits>,
    pub flow_control: Option<FlowControl>,
}

/// Where a read starts.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReadWindow {
    /// First line id to return, 1-based. Negative counts back from the end.
    pub start_id: Option<i64>,
    /// Return lines after this id, exclusive. Ideal for incremental polling.
    pub after_id: Option<i64>,
    /// Return the last `tail` lines.
    pub tail: Option<u32>,
    /// Return only lines newer than this timestamp.
    pub since_ns: Option<i64>,
    /// Maximum number of lines to return.
    pub limit: Option<u32>,
    /// Wait up to this long for data when the window is empty.
    pub wait_ms: Option<u64>,
}

/// Bytes one read of the raw log returns when the caller sets no limit.
pub const DEFAULT_READ_BYTES: u64 = 64 * 1024;
/// The most bytes one read of the raw log returns. As hex it is twice that,
/// which stays well inside one frame.
pub const MAX_READ_BYTES: u64 = 1024 * 1024;

/// Where a read of the raw log starts.
///
/// The raw log holds the bytes as they arrived, in the chunks the reads of
/// the port returned. A line has lost its delimiter and whatever was not
/// UTF-8, so a binary protocol can only be read from here.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BytesWindow {
    /// Return chunks after this id, exclusive. For incremental polling.
    #[serde(default)]
    pub after_id: Option<i64>,
    /// Start at the newest chunks that together hold at most this many bytes.
    #[serde(default)]
    pub tail_bytes: Option<u64>,
    /// Return only chunks newer than this timestamp.
    #[serde(default)]
    pub since_ns: Option<i64>,
    /// The most bytes to return. Chunks are not split, so a page holds whole
    /// chunks up to this size, and one chunk even when it alone is larger.
    #[serde(default)]
    pub limit_bytes: Option<u64>,
    /// Wait up to this long for bytes when there are none.
    #[serde(default)]
    pub wait_ms: Option<u64>,
}

/// Bytes one read of the port returned.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct RawChunk {
    /// Increases with every chunk and is never used twice.
    pub id: i64,
    /// Nanosecond UTC timestamp at which the bytes arrived.
    pub timestamp_ns: i64,
    /// The bytes, as hex.
    #[serde(with = "crate::hex::serde_bytes")]
    pub data: Vec<u8>,
}

/// A page of the raw log.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct BytesPage {
    pub chunks: Vec<RawChunk>,
    /// Id to pass as `after_id` for the next read.
    pub next_after_id: i64,
    /// The oldest chunk still held, `0` when the log is empty. The log has a
    /// size limit and drops from the old end, so a caller that asked for
    /// chunks after an id below `first_id - 1` has missed bytes.
    pub first_id: i64,
    /// The newest chunk held, `0` when the log is empty.
    pub last_id: i64,
}

/// A page of captured lines together with the metadata a caller needs to
/// continue reading.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct LinesPage {
    pub lines: Vec<StoredLine>,
    /// Total number of lines currently buffered.
    pub total_lines: u64,
    /// Id to pass as `after_id` for the next read.
    pub next_after_id: i64,
    /// Text received after the last stored line and not yet ended by a
    /// delimiter, such as a prompt. Present only when the page reaches the
    /// end of the capture. It is not a line yet: it has no id, and it moves
    /// into the capture once the delimiter arrives.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_line: Option<crate::reader::OpenLine>,
}

/// How a search query is interpreted.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Default,
    Serialize,
    Deserialize,
    clap::ValueEnum,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
#[schemars(description = "Query type: substring (default), exact or regex")]
pub enum SearchMode {
    /// Payload contains the query.
    #[default]
    Substring,
    /// Payload equals the query.
    Exact,
    /// Payload matches the query as a Rust regular expression.
    Regex,
}

impl fmt::Display for SearchMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Substring => "substring",
            Self::Exact => "exact",
            Self::Regex => "regex",
        })
    }
}

impl FromStr for SearchMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "substring" | "contains" => Ok(Self::Substring),
            "exact" => Ok(Self::Exact),
            "regex" | "re" => Ok(Self::Regex),
            other => Err(format!(
                "unknown query type '{other}', expected one of: substring, exact, regex"
            )),
        }
    }
}

/// Search results plus whether the scan was cut short.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SearchOutcome {
    pub results: Vec<StoredLine>,
    /// True when scanning hit its budget before reaching the end of the buffer.
    pub truncated: bool,
}

/// How long a lease lasts without renewal (#114).
///
/// Three renewals' worth: a window frozen for a moment keeps its hold, and a
/// client that crashed releases the daemon within three minutes.
pub const LEASE_TTL_SECS: u64 = 180;

/// How often a long-lived client renews its lease.
pub const LEASE_RENEW_SECS: u64 = 60;

/// The kind of long-lived client holding a lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LeaseKind {
    /// A window of the desktop monitor.
    Gui,
    /// The terminal monitor.
    Tui,
    /// An MCP server session.
    Mcp,
    /// `devserial read --follow`.
    Follow,
    /// The daemon's own SSH server (`[ssh_server]`), which holds it for as
    /// long as it listens: a daemon that stopped through idleness would take
    /// the only way in from another machine with it.
    #[serde(rename = "ssh-server")]
    SshServer,
}

impl fmt::Display for LeaseKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Gui => "GUI",
            Self::Tui => "TUI",
            Self::Mcp => "MCP",
            Self::Follow => "read --follow",
            Self::SshServer => "SSH server",
        })
    }
}

/// Where the idle period in force came from, highest precedence last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IdleSource {
    /// The built-in default.
    Default,
    /// `[daemon] idle_timeout` in the configuration file.
    Config,
    /// `devserial daemon --idle-timeout` when the daemon was started.
    StartFlag,
    /// Changed on the running daemon.
    Runtime,
}

impl fmt::Display for IdleSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Default => "built-in default",
            Self::Config => "configuration",
            Self::StartFlag => "start flag",
            Self::Runtime => "changed at runtime",
        })
    }
}

/// When the daemon would stop by itself, and what holds it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "LifecycleWire", into = "LifecycleWire")]
pub struct LifecycleState {
    /// The idle period in seconds; `0` means never.
    pub idle_seconds: u64,
    /// Where that period came from.
    pub source: IdleSource,
    /// Seconds until an idle stop, when one is due at all: `None` while a
    /// lease holds the daemon or the period is `0`.
    pub stops_in_seconds: Option<u64>,
    /// The kinds of long-lived client attached, one entry per lease.
    pub leases: Vec<LeaseKind>,
}

/// [`LifecycleState`] as it is sent. A devserial from before the SSH server
/// fails to read a lease kind it does not know, so the SSH server's leases
/// travel in a field of their own, which such a client ignores, and are put
/// back into `leases` on arrival.
#[derive(Serialize, Deserialize)]
struct LifecycleWire {
    idle_seconds: u64,
    source: IdleSource,
    stops_in_seconds: Option<u64>,
    leases: Vec<LeaseKind>,
    #[serde(default, skip_serializing_if = "is_zero")]
    ssh_server_leases: u32,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a reference
const fn is_zero(count: &u32) -> bool {
    *count == 0
}

impl From<LifecycleState> for LifecycleWire {
    fn from(state: LifecycleState) -> Self {
        let (ssh, leases): (Vec<_>, Vec<_>) = state
            .leases
            .into_iter()
            .partition(|kind| *kind == LeaseKind::SshServer);
        Self {
            idle_seconds: state.idle_seconds,
            source: state.source,
            stops_in_seconds: state.stops_in_seconds,
            leases,
            ssh_server_leases: u32::try_from(ssh.len()).unwrap_or(u32::MAX),
        }
    }
}

impl From<LifecycleWire> for LifecycleState {
    fn from(wire: LifecycleWire) -> Self {
        let mut leases = wire.leases;
        leases.extend((0..wire.ssh_server_leases).map(|_| LeaseKind::SshServer));
        leases.sort();
        Self {
            idle_seconds: wire.idle_seconds,
            source: wire.source,
            stops_in_seconds: wire.stops_in_seconds,
            leases,
        }
    }
}

/// Request payloads supported by the devserial engine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "action", content = "params")]
pub enum RequestPayload {
    /// Liveness check.
    Ping,
    /// Which build the daemon is, so a client can tell a different one
    /// (#115). Separate from `Ping`, which stays as it is: a client has to be
    /// able to reach an older daemon to warn about it.
    Identify,
    /// List all currently managed ports.
    ListPorts,
    /// List serial ports the operating system reports.
    ListHardware,
    /// Open a serial port with optional configuration.
    OpenPort {
        name: String,
        settings: PortSettings,
    },
    /// Change settings of an already open port.
    ReconfigurePort {
        name: String,
        settings: PortSettings,
    },
    /// Close a managed serial port.
    ClosePort { name: String },
    /// Read lines from a port buffer.
    ReadLines { port: String, window: ReadWindow },
    /// Read the bytes of a port as they arrived.
    ReadBytes { port: String, window: BytesWindow },
    /// Connection state and buffer statistics of a port.
    GetStatus { port: String },
    /// The text received on a port since its last delimiter.
    GetOpenLine { port: String },
    /// Write data to a serial port (UTF-8 text or hex).
    WriteData {
        port: String,
        data: String,
        is_hex: bool,
        /// Send `data` as the text it is, even when it starts with `0x`.
        /// Without it such text is taken for hex, which is what a caller
        /// that passes `0x0D0A` means and what one that wants to type
        /// `0x10` into a prompt does not.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        literal: bool,
    },
    /// Send RS-232 serial break signal.
    SendBreak {
        port: String,
        duration_ms: Option<u64>,
    },
    /// Send a file via modem protocol (XMODEM, YMODEM, ZMODEM).
    SendFile {
        port: String,
        file_path: String,
        protocol: FileTransferProtocol,
    },
    /// Receive a file via modem protocol (XMODEM, YMODEM, ZMODEM).
    ReceiveFile {
        port: String,
        output_dir: String,
        protocol: FileTransferProtocol,
    },
    /// Set control signals (DTR, RTS) on a serial port.
    SetSignal {
        port: String,
        dtr: Option<bool>,
        rts: Option<bool>,
    },
    /// Execute a named macro sequence on a port.
    ExecuteMacro { port: String, macro_name: String },
    /// Search the buffer.
    Search {
        port: String,
        query: String,
        mode: SearchMode,
        start_ns: Option<i64>,
        end_ns: Option<i64>,
        limit: Option<u32>,
    },
    /// Export buffered lines to a file.
    Export {
        port: String,
        output_path: String,
        file_format: Option<ExportFormat>,
        start_line: Option<i64>,
        end_line: Option<i64>,
    },
    /// Clear buffered lines, optionally creating an archive first.
    Clear {
        port: String,
        archive_current: Option<bool>,
    },
    /// Delete the lines before or after one line, which stays. Exactly one of
    /// `above` and `below` is given. A copy of the buffer is made first unless
    /// `archive_current` is `false`, and `dry_run` only counts.
    DeleteLines {
        port: String,
        /// Delete the lines with a smaller id than this.
        above: Option<i64>,
        /// Delete the lines with a larger id than this.
        below: Option<i64>,
        /// With `below`: stop at this id, so lines that arrived after the
        /// caller looked are not taken.
        #[serde(default)]
        through: Option<i64>,
        archive_current: Option<bool>,
        dry_run: Option<bool>,
    },
    /// Get buffer statistics for a port.
    GetStats { port: String },
    /// Flash firmware via espflash.
    #[cfg(feature = "esp")]
    EspFlash {
        port: String,
        firmware_path: String,
        baud: Option<u32>,
        #[serde(default)]
        reset: EspResetBefore,
        #[serde(default)]
        layout: EspFlashLayout,
    },
    /// Query ESP board info via espflash.
    #[cfg(feature = "esp")]
    EspInfo {
        port: String,
        #[serde(default)]
        reset: EspResetBefore,
    },
    /// Erase ESP flash via espflash.
    #[cfg(feature = "esp")]
    EspErase {
        port: String,
        #[serde(default)]
        reset: EspResetBefore,
    },
    /// Write a raw binary to a flash address via espflash.
    #[cfg(feature = "esp")]
    EspWriteBin {
        port: String,
        file_path: String,
        address: String,
        #[serde(default)]
        reset: EspResetBefore,
    },
    /// Read ESP flash into a new file via espflash.
    #[cfg(feature = "esp")]
    EspReadFlash {
        port: String,
        /// Absolute path of the file to create, on the machine the daemon runs on.
        file_path: String,
        /// Where the read starts; the start of the flash when left out.
        address: Option<String>,
        /// How many bytes to read; to the end of the flash when left out.
        length: Option<String>,
        baud: Option<u32>,
        #[serde(default)]
        reset: EspResetBefore,
    },
    /// State of the HTTP interface.
    #[cfg(feature = "rest")]
    RestStatus,
    /// Start the HTTP interface, binding before the answer is sent.
    #[cfg(feature = "rest")]
    RestEnable {
        bind: Option<String>,
        port: Option<u16>,
        /// Bearer token for this run, required for a non-loopback bind.
        token: Option<String>,
        /// PEM certificate chain for this run, on the daemon's file system.
        ///
        /// With `tls_key`, replaces the configured pair; with neither, the
        /// configured pair applies. Defaulted so an older client that knows
        /// nothing of TLS still reaches a newer daemon.
        #[serde(default)]
        tls_cert: Option<std::path::PathBuf>,
        /// PEM private key belonging to `tls_cert`.
        #[serde(default)]
        tls_key: Option<std::path::PathBuf>,
    },
    /// Stop the HTTP interface.
    #[cfg(feature = "rest")]
    RestDisable,
    /// Keep the daemon from stopping while this long-lived client is attached.
    ///
    /// Sent once a minute. A lease that is not renewed lapses after
    /// [`LEASE_TTL_SECS`]; a renewal creates the lease if the daemon does not
    /// know it, so a client re-registers with a daemon that restarted.
    RenewLease { client: String, kind: LeaseKind },
    /// End a lease before it lapses, when the client quits normally.
    ReleaseLease { client: String },
    /// Change the running daemon's idle period. `0` means never stop by
    /// itself. Lasts until this daemon stops.
    SetIdleTimeout { seconds: u64 },
    /// The daemon's idle period, its source, and what holds it.
    GetLifecycle,
    /// The screen of the terminal the daemon keeps for a port.
    TermScreen {
        port: String,
        #[serde(default)]
        view: crate::terminal::TermView,
    },
    /// Type into the terminal of a port: text and named keys, in order.
    ///
    /// The sender takes the keyboard if nobody holds it, and is refused
    /// while someone else does, unless `take` is set. Empty input with
    /// `take` only takes the keyboard.
    TermKeys {
        port: String,
        client: crate::terminal::TermClient,
        input: Vec<crate::terminal::TermInput>,
        #[serde(default)]
        take: bool,
    },
    /// Wait until the screen shows a pattern, the device has gone quiet, or
    /// both.
    TermWait {
        port: String,
        until: crate::terminal::TermWaitFor,
    },
    /// Give up the keyboard of a terminal, if this client holds it.
    TermRelease { port: String, client: String },
    /// Change the size of a terminal until the port is closed.
    TermResize { port: String, rows: u16, cols: u16 },
    /// Request graceful daemon shutdown.
    Shutdown,
}

impl RequestPayload {
    /// Name of the port an operation targets, if it targets one.
    #[must_use]
    pub fn port(&self) -> Option<&str> {
        match self {
            Self::OpenPort { name, .. }
            | Self::ReconfigurePort { name, .. }
            | Self::ClosePort { name } => Some(name),
            Self::ReadLines { port, .. }
            | Self::ReadBytes { port, .. }
            | Self::GetStatus { port }
            | Self::GetOpenLine { port }
            | Self::WriteData { port, .. }
            | Self::SendBreak { port, .. }
            | Self::SendFile { port, .. }
            | Self::ReceiveFile { port, .. }
            | Self::SetSignal { port, .. }
            | Self::ExecuteMacro { port, .. }
            | Self::Search { port, .. }
            | Self::Export { port, .. }
            | Self::Clear { port, .. }
            | Self::DeleteLines { port, .. }
            | Self::GetStats { port }
            | Self::TermScreen { port, .. }
            | Self::TermKeys { port, .. }
            | Self::TermWait { port, .. }
            | Self::TermRelease { port, .. }
            | Self::TermResize { port, .. } => Some(port),
            #[cfg(feature = "esp")]
            Self::EspFlash { port, .. }
            | Self::EspInfo { port, .. }
            | Self::EspErase { port, .. }
            | Self::EspWriteBin { port, .. }
            | Self::EspReadFlash { port, .. } => Some(port),
            #[cfg(feature = "rest")]
            Self::RestStatus | Self::RestEnable { .. } | Self::RestDisable => None,
            Self::Ping
            | Self::ListPorts
            | Self::ListHardware
            | Self::RenewLease { .. }
            | Self::ReleaseLease { .. }
            | Self::SetIdleTimeout { .. }
            | Self::GetLifecycle
            | Self::Identify
            | Self::Shutdown => None,
        }
    }
}

/// Successful response payloads returned by the engine.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", content = "data")]
pub enum ResponsePayload {
    /// Ping acknowledgment.
    Pong,
    /// List of managed ports.
    PortList(Vec<PortInfoResponse>),
    /// Serial ports reported by the operating system.
    HardwarePorts(Vec<String>),
    /// Port opened successfully.
    PortOpened {
        name: String,
        config_summary: String,
    },
    /// Port reconfigured successfully.
    PortReconfigured {
        name: String,
        config_summary: String,
    },
    /// Port closed successfully.
    PortClosed { name: String },
    /// Lines retrieved from port buffer.
    Lines(LinesPage),
    /// A page of the raw log.
    Bytes(BytesPage),
    /// The text received since the last delimiter, if any.
    OpenLine(Option<crate::reader::OpenLine>),
    /// Connection state and buffer statistics.
    Status {
        name: String,
        state: ConnectionState,
        stats: BufferStats,
    },
    /// Data written successfully.
    WriteSuccess { bytes_written: usize },
    /// Serial break signal sent successfully.
    BreakSuccess { duration_ms: u64 },
    /// File transfer completed successfully.
    TransferSuccess {
        bytes_transferred: u64,
        file_name: String,
        protocol: FileTransferProtocol,
        path: Option<String>,
    },
    /// Control signal updated successfully.
    SignalSuccess { applied: Vec<String> },
    /// Macro executed successfully.
    MacroSuccess { executed_steps: Vec<String> },
    /// Search results matching query.
    SearchResults(SearchOutcome),
    /// Export completed.
    ExportSuccess {
        lines_exported: u64,
        path: String,
        file_format: ExportFormat,
    },
    /// Buffer cleared.
    ClearSuccess {
        lines_cleared: u64,
        archive_path: Option<String>,
    },
    /// Lines deleted around one line, or counted when it was a dry run.
    LinesDeleted {
        /// How many lines were deleted, or would be.
        lines: u64,
        /// Where the copy of the buffer went, when one was made.
        archive_path: Option<String>,
        /// Whether this only counted.
        dry_run: bool,
    },
    /// Buffer statistics.
    Stats(BufferStats),
    /// ESP tool command output.
    #[cfg(feature = "esp")]
    EspSuccess(String),
    /// State of the HTTP interface.
    #[cfg(feature = "rest")]
    RestState(RestState),
    /// The daemon's lifecycle state.
    Lifecycle(LifecycleState),
    /// The daemon's build (#115).
    Identity(crate::identity::BuildIdentity),
    /// The screen of a terminal.
    Terminal(crate::terminal::TermScreen),
    /// Input went to the terminal.
    TermKeysSent {
        bytes_written: usize,
        /// The generation of the screen when the input left; wait for a
        /// change after it to see the answer.
        generation: u64,
        /// Who holds the keyboard now.
        keyboard: Option<crate::terminal::KeyboardHolder>,
    },
    /// The end of a wait on a terminal.
    TermWaited {
        /// Whether the condition held, rather than the time running out.
        matched: bool,
        /// The text the pattern matched.
        matched_text: Option<String>,
        /// The screen at the end of the wait.
        screen: crate::terminal::TermScreen,
    },
    /// Whether the client held the keyboard it gave up.
    TermReleased { released: bool },
    /// Daemon shutdown initiated.
    ShutdownAck,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_older_client_reads_a_lifecycle_held_by_the_ssh_server() {
        let state = LifecycleState {
            idle_seconds: 900,
            source: IdleSource::Default,
            stops_in_seconds: None,
            leases: vec![LeaseKind::Gui, LeaseKind::SshServer],
        };
        let wire = serde_json::to_value(&state).expect("encode");
        // Only kinds every release knows are in the list an older one reads.
        assert_eq!(wire["leases"], serde_json::json!(["gui"]));
        assert_eq!(wire["ssh_server_leases"], 1);
        let back: LifecycleState = serde_json::from_value(wire).expect("decode");
        assert_eq!(back, state);

        let plain = LifecycleState {
            leases: vec![LeaseKind::Mcp],
            ..state
        };
        let wire = serde_json::to_value(&plain).expect("encode");
        assert!(wire.get("ssh_server_leases").is_none());
    }

    /// A client from before TLS sends no paths, and the daemon still reads it.
    #[cfg(feature = "rest")]
    #[test]
    fn a_rest_enable_without_tls_fields_still_reads() {
        let old =
            r#"{"action":"RestEnable","params":{"bind":"127.0.0.1","port":9600,"token":null}}"#;
        let RequestPayload::RestEnable {
            bind,
            port,
            token,
            tls_cert,
            tls_key,
        } = serde_json::from_str(old).unwrap()
        else {
            panic!("not a REST enable request");
        };
        assert_eq!(bind.as_deref(), Some("127.0.0.1"));
        assert_eq!(port, Some(9600));
        assert!(token.is_none() && tls_cert.is_none() && tls_key.is_none());

        // And a state from a daemon before TLS reads as plain HTTP.
        let state: RestState = serde_json::from_str(
            r#"{"listening":true,"bind":"127.0.0.1","port":9600,"reason":null,"token_required":false}"#,
        )
        .unwrap();
        assert!(!state.tls);
        assert_eq!(state.url(), "http://127.0.0.1:9600/v1");
    }

    #[cfg(feature = "esp")]
    #[test]
    fn a_flash_request_without_a_layout_still_reads() {
        // A client older than the layout sends none, and gets the defaults.
        let old = r#"{"action":"EspFlash","params":{"port":"p","firmware_path":"f","baud":null}}"#;
        let RequestPayload::EspFlash { layout, reset, .. } = serde_json::from_str(old).unwrap()
        else {
            panic!("not a flash request");
        };
        assert!(layout.is_default());
        assert_eq!(reset, EspResetBefore::Auto);

        let new = r#"{"action":"EspFlash","params":{"port":"p","firmware_path":"f","baud":null,
            "layout":{"partition_table":"t.csv","target_app_partition":"ota_0"}}}"#;
        let RequestPayload::EspFlash { layout, .. } = serde_json::from_str(new).unwrap() else {
            panic!("not a flash request");
        };
        assert_eq!(layout.partition_table.as_deref(), Some("t.csv"));
        assert_eq!(layout.target_app_partition.as_deref(), Some("ota_0"));
        assert!(!layout.is_default());
    }

    #[cfg(feature = "esp")]
    #[test]
    fn a_layout_typed_in_a_form_leaves_empty_lines_at_the_default() {
        let layout =
            EspFlashLayout::from_text(&[" /tmp/p.csv ", "", "   ", "ota_1", "", "dio", ""]);
        assert_eq!(layout.partition_table.as_deref(), Some("/tmp/p.csv"));
        assert_eq!(layout.bootloader, None);
        assert_eq!(layout.partition_table_offset, None);
        assert_eq!(layout.target_app_partition.as_deref(), Some("ota_1"));
        assert_eq!(layout.flash_mode.as_deref(), Some("dio"));
        assert_eq!(layout.flash_size, None);
        assert!(EspFlashLayout::from_text(&["", " ", "", "\t", "", "", " "]).is_default());
    }

    #[test]
    fn test_rpc_request_serde_roundtrip() {
        let req = RpcRequest {
            id: 42,
            payload: RequestPayload::OpenPort {
                name: "/dev/ttyUSB0".to_string(),
                settings: PortSettings {
                    baudrate: Some(115_200),
                    data_bits: Some(DataBits::EIGHT),
                    parity: Some(Parity::None),
                    stop_bits: Some(StopBits::ONE),
                    flow_control: None,
                },
            },
        };

        let json = serde_json::to_string(&req).unwrap();
        let deserialized: RpcRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(req, deserialized);
    }

    #[test]
    fn test_rpc_response_serde_roundtrip() {
        let resp = RpcResponse {
            id: 42,
            result: Ok(ResponsePayload::Lines(LinesPage {
                lines: vec![StoredLine {
                    id: 1,
                    timestamp_ns: 1_000_000,
                    payload: "test line".to_string(),
                }],
                total_lines: 1,
                next_after_id: 1,
                open_line: Some(crate::reader::OpenLine {
                    timestamp_ns: 2_000_000,
                    payload: "Login: ".to_string(),
                }),
            })),
        };

        let json = serde_json::to_string(&resp).unwrap();
        let deserialized: RpcResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(resp, deserialized);
    }

    #[test]
    fn a_page_from_an_older_daemon_has_no_open_line() {
        let json = r#"{"lines":[],"total_lines":0,"next_after_id":0}"#;
        let page: LinesPage = serde_json::from_str(json).unwrap();
        assert_eq!(page.open_line, None);
        // And a page without one leaves the field out for older clients.
        assert!(!serde_json::to_string(&page).unwrap().contains("open_line"));
    }

    #[test]
    fn test_rpc_error_response_serde_roundtrip() {
        let resp = RpcResponse {
            id: 99,
            result: Err("port not found".to_string()),
        };

        let json = serde_json::to_string(&resp).unwrap();
        let deserialized: RpcResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(resp, deserialized);
    }

    #[test]
    fn search_mode_parsing() {
        assert_eq!("exact".parse::<SearchMode>().unwrap(), SearchMode::Exact);
        assert_eq!("REGEX".parse::<SearchMode>().unwrap(), SearchMode::Regex);
        assert!("fuzzy".parse::<SearchMode>().is_err());
    }

    #[cfg(feature = "esp")]
    #[test]
    fn esp_reset_strategy_is_stable_and_old_requests_default_to_auto() {
        assert_eq!(
            serde_json::to_string(&EspResetBefore::UsbReset).unwrap(),
            "\"usb-reset\""
        );
        let request: RequestPayload = serde_json::from_value(serde_json::json!({
            "action": "EspInfo",
            "params": { "port": "/dev/cu.usbmodem1101" }
        }))
        .unwrap();
        assert_eq!(
            request,
            RequestPayload::EspInfo {
                port: "/dev/cu.usbmodem1101".into(),
                reset: EspResetBefore::Auto,
            }
        );
        assert_eq!(EspResetBefore::Auto.next(), EspResetBefore::UsbReset);
        assert_eq!(
            EspResetBefore::Auto.previous(),
            EspResetBefore::NoResetNoSync
        );
    }

    #[test]
    fn terminal_requests_read_with_their_defaults() {
        let screen: RequestPayload = serde_json::from_value(serde_json::json!({
            "action": "TermScreen",
            "params": { "port": "/dev/x" }
        }))
        .unwrap();
        assert_eq!(screen.port(), Some("/dev/x"));
        let keys: RequestPayload = serde_json::from_value(serde_json::json!({
            "action": "TermKeys",
            "params": {
                "port": "/dev/x",
                "client": { "id": "mcp-1", "kind": "mcp" },
                "input": ["admin", { "key": "Enter" }]
            }
        }))
        .unwrap();
        let RequestPayload::TermKeys { take, input, .. } = keys else {
            panic!("not keys");
        };
        assert!(!take);
        assert_eq!(input.len(), 2);
    }

    #[test]
    fn every_port_operation_reports_its_port() {
        let payload = RequestPayload::GetStats {
            port: "/dev/x".into(),
        };
        assert_eq!(payload.port(), Some("/dev/x"));
        assert_eq!(RequestPayload::Ping.port(), None);
    }
}
