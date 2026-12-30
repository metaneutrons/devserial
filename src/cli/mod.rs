// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Command line surface: definitions, parser and router.
//!
//! Handlers return errors instead of terminating the process, so the library
//! stays usable from tests and other front ends. The exit code is set once, in
//! `main`.

pub mod bootstrap;
pub mod daemon;
pub mod handlers;
pub mod mcp;
pub mod output;

use std::path::PathBuf;

use clap::{Parser, Subcommand};

use crate::color::ColorMode;
use crate::export::ExportFormat;
use crate::modem::FileTransferProtocol;
use crate::protocol::SearchMode;
use crate::serial_params::{DEFAULT_BAUD, DEFAULT_BREAK_MS, FlowControl, Parity};

/// Errors reported by the command line front end.
#[derive(Debug, thiserror::Error)]
pub enum CliError {
    #[error(transparent)]
    Config(#[from] crate::config::ConfigError),
    #[error(transparent)]
    Ipc(#[from] crate::ipc::IpcError),
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error(transparent)]
    Params(#[from] crate::serial_params::ParamError),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Message(String),
}

impl CliError {
    /// Build an error from any message.
    pub fn msg(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
}

/// Serial line options shared by the commands that open a port.
#[derive(Parser, Debug, Clone, Copy)]
pub struct LineOptions {
    /// Baud rate
    #[arg(short, long, default_value_t = DEFAULT_BAUD)]
    pub baud: u32,
    /// Data bits (5, 6, 7, 8)
    #[arg(long, default_value_t = 8, value_parser = clap::value_parser!(u8).range(5..=8))]
    pub data_bits: u8,
    /// Parity
    #[arg(long, value_enum, default_value_t = Parity::None)]
    pub parity: Parity,
    /// Stop bits (1, 2)
    #[arg(long, default_value_t = 1, value_parser = clap::value_parser!(u8).range(1..=2))]
    pub stop_bits: u8,
    /// Flow control
    #[arg(long, value_enum, default_value_t = FlowControl::None)]
    pub flow_control: FlowControl,
}

impl LineOptions {
    /// Convert into a port configuration, validating the numeric fields.
    ///
    /// # Errors
    /// Returns an error if a value is out of range.
    pub fn to_port_config(
        self,
    ) -> Result<crate::config::PortConfig, crate::serial_params::ParamError> {
        Ok(crate::config::PortConfig {
            baudrate: crate::serial_params::validate_baud(self.baud)?,
            data_bits: self.data_bits.try_into()?,
            parity: self.parity,
            stop_bits: self.stop_bits.try_into()?,
            flow_control: self.flow_control,
            ..crate::config::PortConfig::default()
        })
    }

    /// Convert into protocol settings.
    ///
    /// # Errors
    /// Returns an error if a value is out of range.
    pub fn to_settings(
        self,
    ) -> Result<crate::protocol::PortSettings, crate::serial_params::ParamError> {
        Ok(crate::protocol::PortSettings {
            baudrate: Some(crate::serial_params::validate_baud(self.baud)?),
            data_bits: Some(self.data_bits.try_into()?),
            parity: Some(self.parity),
            stop_bits: Some(self.stop_bits.try_into()?),
            flow_control: Some(self.flow_control),
        })
    }
}

/// `DevSerial`, a serial hardware bridge for LLMs, daemons and developers.
#[derive(Parser)]
#[command(name = "devserial", version, about)]
pub struct Cli {
    /// Colour human-readable output (auto enables it on a terminal).
    #[arg(long, global = true, value_enum, conflicts_with = "no_color")]
    pub color: Option<ColorMode>,

    /// Disable colour in terminal monitors and GUI capture text.
    #[arg(long, global = true)]
    pub no_color: bool,

    /// Path to a configuration file (default: ./devserial.toml, then the user config directory)
    #[arg(long, global = true, value_name = "FILE")]
    pub config: Option<PathBuf>,

    /// Custom IPC endpoint (Unix socket path or Windows named pipe)
    #[arg(long, global = true)]
    pub socket: Option<PathBuf>,

    /// Use the daemon of another machine over SSH: `host`, `user@host` or
    /// `ssh://[user@]host[:port]`. Also read from `DEVSERIAL_REMOTE`
    #[arg(long, global = true, value_name = "DEST", conflicts_with = "socket")]
    pub remote: Option<String>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Subcommand)]
pub enum Command {
    /// Run as MCP server (stdio transport), the default when stdin is piped
    Mcp,

    /// Start or manage the background daemon service
    ///
    /// The daemon stops by itself once it has been idle for its idle period,
    /// 15 minutes unless configured otherwise: no request, no data on any port,
    /// and no window, terminal monitor, MCP session or `read --follow`
    /// attached.
    Daemon {
        /// Check if the daemon is running, its idle period and what holds it
        #[arg(long, conflicts_with_all = ["stop", "set_idle_timeout"])]
        status: bool,

        /// Stop a running daemon
        #[arg(long, conflicts_with_all = ["set_idle_timeout", "restart"])]
        stop: bool,

        /// Stop the running daemon and start one from this devserial, which
        /// reopens the ports that were open
        #[arg(long, conflicts_with_all = ["status", "set_idle_timeout", "idle_timeout"])]
        restart: bool,

        /// Run with this idle period instead of the configured one (90s, 15m,
        /// 2h; 0 = never stop by itself)
        #[arg(long, value_name = "DURATION", conflicts_with_all = ["status", "stop", "set_idle_timeout"])]
        idle_timeout: Option<crate::lifecycle::IdleTimeout>,

        /// Change the idle period of the running daemon until it stops
        #[arg(long, value_name = "DURATION")]
        set_idle_timeout: Option<crate::lifecycle::IdleTimeout>,
    },

    /// List managed ports and detected serial hardware
    List {
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Open a serial port on the daemon
    Open {
        /// Serial port path (e.g. /dev/ttyUSB0, COM3)
        port: String,
        #[command(flatten)]
        line: LineOptions,
    },

    /// Close a managed serial port
    Close {
        /// Serial port path
        port: String,
    },

    /// Read lines from a serial port's buffer
    Read {
        /// Serial port path
        port: String,
        /// Number of recent lines to read (from the end)
        #[arg(short, long, conflicts_with_all = ["from", "after"])]
        tail: Option<u32>,
        /// Starting line ID (1-based, negative counts from the end)
        #[arg(long, allow_hyphen_values = true, conflicts_with = "after")]
        from: Option<i64>,
        /// Read lines after this ID (exclusive)
        #[arg(long)]
        after: Option<i64>,
        /// Only lines newer than this RFC 3339 timestamp
        #[arg(long, value_name = "RFC3339")]
        since: Option<String>,
        /// Maximum number of lines to read [default: 100, or the --tail
        /// value when that is given]
        #[arg(short, long)]
        limit: Option<u32>,
        /// Wait up to this many milliseconds for new data
        #[arg(long, default_value_t = 0)]
        wait_ms: u64,
        /// Continuously follow and stream new lines
        #[arg(short, long)]
        follow: bool,
        /// Include timestamps in the output
        #[arg(long)]
        timestamps: bool,
        /// Output as JSON (the payload exactly as captured)
        #[arg(long)]
        json: bool,
        /// Show terminal control codes as received instead of interpreting them
        #[arg(long)]
        raw: bool,
        /// Read the bytes as they arrived instead of lines, as a dump, as hex
        /// or as the bytes themselves. --tail and --limit then count bytes,
        /// and --after takes the id of a chunk (shown by --json)
        #[arg(
            long,
            value_enum,
            value_name = "FORMAT",
            num_args = 0..=1,
            default_missing_value = "dump",
            conflicts_with_all = ["from", "raw"]
        )]
        bytes: Option<output::BytesFormat>,
    },

    /// Write data to a serial port (reads from stdin if data is omitted or '-')
    Write {
        /// Serial port path
        port: String,
        /// Data string to send (reads from stdin if omitted or '-')
        data: Option<String>,
        /// Treat data as hex-encoded bytes (e.g. "0x0D0A" or "414243")
        #[arg(long)]
        hex: bool,
        /// Send data as the text it is, even when it starts with "0x"
        /// (without this, such data is decoded as hex)
        #[arg(long, conflicts_with = "hex")]
        text: bool,
        /// Append a newline (\r\n) to the data
        #[arg(short, long)]
        newline: bool,
    },

    /// Send an RS-232 serial BREAK signal (TX low pulse)
    Break {
        /// Serial port path
        port: String,
        /// Duration of the BREAK pulse in milliseconds
        #[arg(short, long, default_value_t = DEFAULT_BREAK_MS)]
        duration_ms: u64,
    },

    /// Send a file via modem protocol (XMODEM, YMODEM, ZMODEM)
    Send {
        /// Serial port path
        port: String,
        /// Path to the file to send
        file: String,
        /// Protocol to use
        #[arg(short, long, value_enum, default_value_t = FileTransferProtocol::Zmodem)]
        protocol: FileTransferProtocol,
    },

    /// Receive a file via modem protocol (XMODEM, YMODEM, ZMODEM)
    Recv {
        /// Serial port path
        port: String,
        /// Output directory to save the received file in
        #[arg(short, long, default_value = ".")]
        output: String,
        /// Protocol to use
        #[arg(short, long, value_enum, default_value_t = FileTransferProtocol::Zmodem)]
        protocol: FileTransferProtocol,
    },

    /// Set DTR and/or RTS control lines
    Signal {
        /// Serial port path
        port: String,
        /// Set DTR state (true = asserted, false = released; modem lines are active-low)
        #[arg(long)]
        dtr: Option<bool>,
        /// Set RTS state (true = asserted, false = released; modem lines are active-low)
        #[arg(long)]
        rts: Option<bool>,
    },

    /// Execute a macro sequence on a port (e.g. `reset`, `enter_bootloader`)
    Macro {
        /// Serial port path
        port: String,
        /// Macro name
        name: String,
    },

    /// Search buffered serial data
    Search {
        /// Serial port path
        port: String,
        /// Search pattern
        query: String,
        /// How the query is interpreted
        #[arg(short, long, value_enum, default_value_t = SearchMode::Substring)]
        mode: SearchMode,
        /// Only lines at or after this RFC 3339 timestamp
        #[arg(long, value_name = "RFC3339")]
        start: Option<String>,
        /// Only lines at or before this RFC 3339 timestamp
        #[arg(long, value_name = "RFC3339")]
        end: Option<String>,
        /// Maximum results to return
        #[arg(short, long, default_value_t = crate::protocol::DEFAULT_SEARCH_LIMIT)]
        limit: u32,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Export buffered lines to a file
    Export {
        /// Serial port path
        port: String,
        /// Output file path
        output: String,
        /// File format
        #[arg(short, long, value_enum, default_value_t = ExportFormat::Txt)]
        format: ExportFormat,
        /// Starting line ID
        #[arg(long)]
        start: Option<i64>,
        /// Ending line ID
        #[arg(long)]
        end: Option<i64>,
    },

    /// Clear buffered serial data
    Clear {
        /// Serial port path
        port: String,
        /// Archive the database into the configured archive directory first
        #[arg(long)]
        archive: bool,
    },

    /// Delete the lines before or after one line, which stays
    ///
    /// A copy of the buffer is made first, in the archive directory, unless
    /// `--no-archive` is given. `--dry-run` only counts.
    #[command(group(clap::ArgGroup::new("side").required(true).args(["above", "below"])))]
    Delete {
        /// Serial port path
        port: String,
        /// Delete the lines with a smaller id than this
        #[arg(long)]
        above: Option<i64>,
        /// Delete the lines with a larger id than this
        #[arg(long)]
        below: Option<i64>,
        /// Do not copy the buffer to the archive directory first
        #[arg(long)]
        no_archive: bool,
        /// Only say how many lines would be deleted
        #[arg(long)]
        dry_run: bool,
    },

    /// Show connection state and buffer statistics
    Stats {
        /// Serial port path
        port: String,
        /// Output as JSON
        #[arg(long)]
        json: bool,
    },

    /// Flash firmware to an ESP device
    #[cfg(feature = "esp")]
    Flash {
        /// Serial port path
        port: String,
        /// Path to the firmware file (ELF)
        firmware: String,
        /// Baud rate for flashing
        #[arg(short, long)]
        baud: Option<u32>,
        /// Reset strategy before connecting to the ROM loader
        #[arg(long, value_enum, default_value_t = crate::protocol::EspResetBefore::Auto)]
        before: crate::protocol::EspResetBefore,
        #[command(flatten)]
        layout: crate::protocol::EspFlashLayout,
        /// Follow the serial output after flashing
        #[arg(short, long)]
        monitor: bool,
    },

    /// Read the flash of an ESP device into a new file
    ///
    /// Reads all of the flash, or the range given, and checks every block
    /// against the chip's checksum. An existing file is never overwritten.
    /// The chip restarts afterwards.
    #[cfg(feature = "esp")]
    ReadFlash {
        /// Serial port path
        port: String,
        /// File to create
        file: String,
        /// Flash address to start at, in hex or decimal (default: 0)
        #[arg(short, long)]
        address: Option<String>,
        /// Number of bytes to read, in hex or decimal (default: to the end)
        #[arg(short, long)]
        length: Option<String>,
        /// Baud rate for the transfer
        #[arg(short, long)]
        baud: Option<u32>,
        /// Reset strategy before connecting to the ROM loader
        #[arg(long, value_enum, default_value_t = crate::protocol::EspResetBefore::Auto)]
        before: crate::protocol::EspResetBefore,
    },

    /// Open the GUI port connection manager
    ///
    /// Starting `devserial` without arguments does the same, but only from a
    /// terminal. A desktop launcher has no terminal on stdin, so it needs this
    /// explicit form.
    #[cfg(feature = "monitor")]
    Gui,

    /// Open a standalone GUI serial monitor
    #[cfg(feature = "monitor")]
    Monitor {
        /// Serial port path (e.g. /dev/ttyUSB0)
        port: String,
        #[command(flatten)]
        line: LineOptions,
    },

    /// Open a TUI serial monitor in the terminal
    #[cfg(feature = "tui")]
    Tui {
        /// Serial port path (e.g. /dev/ttyUSB0)
        port: String,
        #[command(flatten)]
        line: LineOptions,
    },

    /// Show or change the HTTP interface of the daemon
    ///
    /// Without a flag it reports the state. The interface is off unless asked
    /// for, listens on 127.0.0.1:9600 by default, and needs a token and TLS
    /// only for a bind that is not loopback.
    #[cfg(feature = "rest")]
    Rest {
        /// Start listening
        #[arg(long, conflicts_with = "disable")]
        enable: bool,

        /// Stop listening
        #[arg(long)]
        disable: bool,

        /// Port to listen on, overriding the configuration
        #[arg(long)]
        port: Option<u16>,

        /// Address to bind, overriding the configuration
        ///
        /// Anything other than a loopback address needs a token and TLS.
        #[arg(long)]
        bind: Option<String>,

        /// File holding the bearer token, read for this run
        ///
        /// A file rather than an argument, so the token does not land in the
        /// shell history or in the process list of every other user.
        #[arg(long, value_name = "FILE")]
        token_file: Option<std::path::PathBuf>,

        /// PEM file with the certificate chain, served over TLS for this run
        ///
        /// Required with --tls-key for a bind that is not loopback. The daemon
        /// reads it, so the path is made absolute here.
        #[arg(long, value_name = "FILE", requires = "tls_key")]
        tls_cert: Option<std::path::PathBuf>,

        /// PEM file with the private key belonging to --tls-cert
        #[arg(long, value_name = "FILE", requires = "tls_cert")]
        tls_key: Option<std::path::PathBuf>,
    },

    /// Show or change the agent skill that teaches AI tools to use devserial
    ///
    /// Without a flag it shows, for every skills folder of an AI tool found on
    /// this machine, whether the skill is there and what devserial would do.
    /// Nothing is installed without your consent. A copy devserial installed
    /// and nobody changed is kept up to date without asking.
    Skill {
        /// Install where it is missing, after asking (at once with --yes)
        #[arg(long, conflicts_with_all = ["remove", "decline"])]
        install: bool,

        /// Remove the copies devserial installed and nobody changed
        #[arg(long, conflicts_with = "decline")]
        remove: bool,

        /// Stop offering it where it is missing
        #[arg(long)]
        decline: bool,

        /// Install without asking
        #[arg(long, requires = "install")]
        yes: bool,
    },

    /// List the daemons other machines announce on this network
    ///
    /// Only daemons whose configuration says `[discovery] advertise = true`
    /// answer, and only on this network segment: mDNS does not cross a router
    /// or a VLAN without a reflector. Connect to one with `--remote`; a daemon
    /// that is not listed can be reached the same way by name.
    Discover {
        /// Seconds to listen for answers
        #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u64).range(1..=60))]
        wait: u64,
        /// Print JSON instead of a table
        #[arg(long)]
        json: bool,
    },

    /// Keys of the daemon's own SSH server, for machines without one
    ///
    /// On the machine with the devices, set `[ssh_server] enabled = true` and
    /// run `devserial remote invite`. On the other machine, `devserial remote
    /// pair <link>` makes the two know each other; from then on
    /// `--remote devserial://host` reaches that daemon. A key that is already
    /// set up can be allowed with `devserial remote allow` instead.
    #[cfg(feature = "ssh")]
    Remote {
        #[command(subcommand)]
        action: RemoteAction,
    },

    /// Display version, author, license and repository info
    About,

    /// Internal: answer one request from `--remote` on another machine
    #[command(hide = true)]
    IpcBridge,

    /// Internal: the daemon's own SSH server, started by the daemon
    #[cfg(feature = "ssh")]
    #[command(hide = true)]
    SshServer,

    /// Internal: monitor subprocess (used by the MCP tool `serial_monitor_open`)
    #[command(hide = true)]
    #[cfg(feature = "monitor")]
    MonitorSubprocess {
        #[arg(long)]
        port: String,
        #[arg(long)]
        db: String,
        #[arg(long, default_value = "")]
        info: String,
    },
}

/// What `devserial remote` does.
#[cfg(feature = "ssh")]
#[derive(Subcommand, Debug, Clone)]
pub enum RemoteAction {
    /// Print this machine's devserial key, to allow it on another machine
    Key {
        /// Move a key kept in the login keychain into the key file, where
        /// every surface reads it without the keychain (needs
        /// `DEVSERIAL_SSH_KEYCHAIN=1`)
        #[arg(long)]
        to_file: bool,
    },

    /// Allow a key on this machine's SSH server
    Allow {
        /// The public key, a file with one per line (a `.pub` file), or `-`
        /// to read them from standard input
        key: String,
    },

    /// Remove an allowed key
    Revoke {
        /// The key's fingerprint (`SHA256:…`) or the key itself
        key: String,
    },

    /// Show this machine's host key, its SSH server and the allowed keys
    List,

    /// Print a link that pairs one other machine with this daemon
    Invite {
        /// Host name or address the other machine reaches this one by
        /// (default: this machine's name with `.local`)
        #[arg(long)]
        host: Option<String>,
        /// How long the link works (90s, 15m, 2h)
        #[arg(long, value_name = "DURATION", default_value = "10m")]
        valid: crate::lifecycle::IdleTimeout,
    },

    /// Show a code that pairs one other machine with this daemon
    ///
    /// The other machine picks this daemon from the ones it finds on the
    /// network, or names it, and the person types the code there. The code
    /// is never sent: both sides prove they know it (SPAKE2), which also
    /// proves this daemon's host key to the other machine. A new code
    /// replaces the pending one; three wrong tries end it.
    Code {
        /// How long the code works (90s, 5m, at most 1h)
        #[arg(long, value_name = "DURATION", default_value = "5m")]
        valid: crate::lifecycle::IdleTimeout,
        /// Withdraw the pending code instead
        #[arg(long, conflicts_with = "valid")]
        withdraw: bool,
    },

    /// Pair with another daemon: by its code, or with a link once
    ///
    /// `devserial remote pair bench` finds the daemon named `bench` on the
    /// network and asks for the code that `devserial remote code` shows
    /// there; a host name or `devserial://host:port` works too. A link from
    /// `devserial remote invite` needs no code.
    Pair {
        /// A daemon's name on the network, its host (`host[:port]` or
        /// `devserial://host:port`), or a link from `devserial remote invite`
        target: String,
        /// The code shown on the daemon's machine (asked for when missing)
        #[arg(long)]
        code: Option<String>,
    },
}

/// Parse the command line and run the requested command.
///
/// # Errors
/// Returns the command's error; `main` turns it into an exit code.
pub fn run() -> Result<(), CliError> {
    let cli = Cli::parse();
    crate::color::set_cli_mode(if cli.no_color {
        ColorMode::Never
    } else {
        cli.color.unwrap_or_default()
    });
    dispatch(cli)
}

/// Whether the command starts something that runs for a while: a window, the
/// terminal monitor, the daemon or the MCP server. Those keep the agent skill
/// up to date (#124); a one-shot command does not.
/// The commands that need the local machine itself, named for the refusal
/// under `--remote`: running or restarting a daemon starts this binary here.
/// The window and the terminal monitor are not among them any more: they keep
/// a local copy of a remote capture (see `mirror`).
/// The daemon of another machine this command goes to, if any.
///
/// An explicit socket names a local daemon, so it outranks the variable. A
/// command that only works on this machine is refused rather than run here.
fn remote_target(cli: &Cli) -> Result<Option<crate::remote::RemoteTarget>, CliError> {
    if cli.socket.is_some() {
        return Ok(None);
    }
    let remote = crate::remote::RemoteTarget::from_flag_or_env(cli.remote.as_deref())
        .map_err(CliError::Message)?;
    if let Some(target) = &remote
        && let Some(what) = local_only(cli.command.as_ref())
    {
        return Err(CliError::Message(format!(
            "{what} works only on this machine, not with --remote ({}). \
             Run it on that machine, or unset DEVSERIAL_REMOTE.",
            target.describe()
        )));
    }
    Ok(remote)
}

const fn local_only(command: Option<&Command>) -> Option<&'static str> {
    match command {
        Some(Command::Daemon {
            status,
            stop,
            set_idle_timeout,
            restart,
            ..
        }) if *restart || (!*status && !*stop && set_idle_timeout.is_none()) => Some(if *restart {
            "`daemon --restart`"
        } else {
            "running a daemon"
        }),
        #[cfg(feature = "ssh")]
        Some(Command::Remote { .. }) => Some("`remote`"),
        _ => None,
    }
}

const fn runs_for_a_while(command: Option<&Command>) -> bool {
    match command {
        None | Some(Command::Mcp) => true,
        Some(Command::Daemon {
            status,
            stop,
            restart,
            set_idle_timeout,
            ..
        }) => !*status && !*stop && !*restart && set_idle_timeout.is_none(),
        #[cfg(feature = "monitor")]
        Some(Command::Gui | Command::Monitor { .. }) => true,
        #[cfg(feature = "tui")]
        Some(Command::Tui { .. }) => true,
        _ => false,
    }
}

#[allow(clippy::too_many_lines)] // one arm per command, each of them short
fn dispatch(cli: Cli) -> Result<(), CliError> {
    let config_path = cli.config.clone();
    if runs_for_a_while(cli.command.as_ref()) {
        crate::agent_skill::update_in_background();
    }

    // An explicitly named configuration file is validated here, so a typo is
    // reported by the command the user ran rather than by a background daemon.
    if let Some(path) = config_path.as_deref() {
        crate::config::load_config(Some(path))?;
    }

    // The far end of `--remote` always uses the daemon of its own machine.
    if matches!(cli.command, Some(Command::IpcBridge)) {
        return handlers::ipc_bridge(cli.socket, config_path);
    }
    #[cfg(feature = "ssh")]
    if matches!(cli.command, Some(Command::SshServer)) {
        return daemon::run_ssh_server(cli.socket, config_path.as_deref());
    }
    // `remote` manages this machine's keys and pairs it, whatever daemon
    // DEVSERIAL_REMOTE points at; an explicit --remote is still refused below.
    #[cfg(feature = "ssh")]
    if cli.remote.is_none()
        && let Some(Command::Remote { action }) = cli.command
    {
        return handlers::remote_keys(action, config_path.as_deref());
    }
    let remote = remote_target(&cli)?;
    #[cfg(any(feature = "monitor", feature = "tui"))]
    let target = surface_target(&cli, remote.clone());

    match cli.command {
        None | Some(Command::Mcp) => {
            // Without a command the transport decides: a pipe means an MCP
            // client, a terminal means a person. A macOS bundle launched from
            // the Finder is a third case that looks like the first one, since
            // it has no terminal on stdin, so it is recognised by its own path.
            let windowed =
                std::io::IsTerminal::is_terminal(&std::io::stdin()) || launched_from_app_bundle();
            if windowed && !matches!(cli.command, Some(Command::Mcp)) {
                #[cfg(feature = "monitor")]
                return crate::standalone::run_monitor_gui_app(target);
                #[cfg(not(feature = "monitor"))]
                return print_help();
            }
            mcp::run_mcp(cli.socket, remote, config_path.as_deref())
        }

        Some(Command::Daemon {
            status,
            stop,
            restart,
            idle_timeout,
            set_idle_timeout,
        }) => {
            let action = if status {
                Some(handlers::DaemonAction::Status)
            } else if restart {
                Some(handlers::DaemonAction::Restart)
            } else if stop {
                Some(handlers::DaemonAction::Stop)
            } else {
                set_idle_timeout.map(handlers::DaemonAction::SetIdle)
            };
            if let Some(action) = action {
                let session = handlers::Session::new(cli.socket, config_path)?.with_remote(remote);
                handlers::daemon_control(&session, action)
            } else {
                daemon::run_daemon(
                    cli.socket,
                    config_path.as_deref(),
                    idle_timeout.map(|timeout| timeout.0),
                )
            }
        }

        #[cfg(feature = "rest")]
        Some(Command::Rest {
            enable,
            disable,
            port,
            bind,
            token_file,
            tls_cert,
            tls_key,
        }) => {
            let session = handlers::Session::new(cli.socket, config_path)?.with_remote(remote);
            handlers::rest_control(
                &session,
                handlers::RestSwitch {
                    enable,
                    disable,
                    bind,
                    port,
                    token_file,
                    tls_cert,
                    tls_key,
                },
            )
        }

        Some(Command::Skill {
            install,
            remove,
            decline,
            yes,
        }) => handlers::skill_control(if remove {
            handlers::SkillRequest::Remove
        } else if decline {
            handlers::SkillRequest::Decline
        } else if install {
            handlers::SkillRequest::Install { ask: !yes }
        } else {
            handlers::SkillRequest::Status
        }),

        Some(Command::About) => {
            output::print_about();
            Ok(())
        }

        #[cfg(feature = "ssh")]
        Some(Command::Remote { action }) => handlers::remote_keys(action, config_path.as_deref()),

        Some(Command::Discover { wait, json }) => {
            let found = crate::discovery::browse(std::time::Duration::from_secs(wait))
                .map_err(CliError::Message)?;
            output::print_discovered(&found, json)
        }

        #[cfg(feature = "monitor")]
        Some(Command::Gui) => crate::standalone::run_monitor_gui_app(target),

        #[cfg(feature = "monitor")]
        Some(Command::Monitor { port, line }) => {
            crate::standalone::run_monitor_standalone(&port, &line.to_port_config()?, &target)
        }

        #[cfg(feature = "tui")]
        Some(Command::Tui { port, line }) => {
            crate::standalone::run_tui_standalone(&port, &line.to_port_config()?, &target)
        }

        #[cfg(feature = "monitor")]
        Some(Command::MonitorSubprocess { port, db, info }) => {
            crate::monitor::run_monitor(&port, std::path::Path::new(&db), &info)
                .map_err(CliError::Message)
        }

        Some(command) => {
            let session = handlers::Session::new(cli.socket, config_path)?.with_remote(remote);
            handlers::run_remote(&session, command, crate::color::terminal_enabled())
        }
    }
}

/// The daemon a window or the terminal monitor attaches to.
///
/// One function for all three commands, so `gui` cannot again be the one that
/// forgets `--socket` and `--config` while `monitor` and `tui` pass them on.
#[cfg(any(feature = "monitor", feature = "tui"))]
fn surface_target(
    cli: &Cli,
    remote: Option<crate::remote::RemoteTarget>,
) -> crate::standalone::DaemonTarget {
    crate::standalone::DaemonTarget::local(cli.socket.clone(), cli.config.clone())
        .with_remote(remote)
}

/// True when `path` is the executable of a macOS application bundle, so when it
/// sits directly in `<name>.app/Contents/MacOS/`.
///
/// The bundle ships the same binary as the archives. Double-clicked in the
/// Finder it gets no command and no terminal on stdin, which is exactly the
/// shape of an MCP client, and it would start a server nobody can see. The
/// three enclosing directory names are what tells the two apart.
fn is_app_bundle_executable(path: &std::path::Path) -> bool {
    fn name(dir: Option<&std::path::Path>) -> Option<&std::ffi::OsStr> {
        dir.and_then(std::path::Path::file_name)
    }

    let mut ancestors = path.ancestors().skip(1);
    let macos = ancestors.next();
    let contents = ancestors.next();
    let bundle = ancestors.next();

    name(macos) == Some(std::ffi::OsStr::new("MacOS"))
        && name(contents) == Some(std::ffi::OsStr::new("Contents"))
        // The bundle directory is named by the user's filesystem, which on
        // macOS is case-insensitive by default, so .APP is the same bundle.
        && bundle
            .and_then(std::path::Path::extension)
            .is_some_and(|ext| ext.eq_ignore_ascii_case("app"))
}

/// Whether this process was started as the executable of an application bundle.
///
/// Only macOS has bundles, and only there does the question arise.
fn launched_from_app_bundle() -> bool {
    cfg!(target_os = "macos")
        && std::env::current_exe().is_ok_and(|exe| is_app_bundle_executable(&exe))
}

/// What happens when the binary is started without arguments in a terminal
/// and the window is not built in.
#[cfg(not(feature = "monitor"))]
fn print_help() -> Result<(), CliError> {
    use clap::CommandFactory;
    Cli::command()
        .print_help()
        .map_err(|e| CliError::msg(e.to_string()))?;
    println!();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    /// `devserial gui` used to start the window on the default daemon however
    /// it was called, while `monitor` and `tui` passed `--socket` and
    /// `--config` on. All three now take the same target.
    #[cfg(any(feature = "monitor", feature = "tui"))]
    #[test]
    fn the_surfaces_attach_to_the_daemon_the_options_name() {
        let mut commands: Vec<&[&str]> = Vec::new();
        #[cfg(feature = "monitor")]
        {
            commands.push(&["gui"]);
            commands.push(&["monitor", "/dev/x"]);
        }
        #[cfg(feature = "tui")]
        commands.push(&["tui", "/dev/x"]);
        for command in commands {
            let mut args = vec![
                "devserial",
                "--socket",
                "/run/d.sock",
                "--config",
                "/etc/d.toml",
            ];
            args.extend_from_slice(command);
            let cli = Cli::try_parse_from(&args).expect("parse");
            let target = surface_target(&cli, None);
            assert_eq!(
                target,
                crate::standalone::DaemonTarget::local(
                    Some(PathBuf::from("/run/d.sock")),
                    Some(PathBuf::from("/etc/d.toml"))
                ),
                "{command:?}"
            );
        }
    }

    /// The window and the terminal monitor work with `--remote` now, through a
    /// local copy of the capture; running a daemon still does not.
    #[test]
    fn only_running_a_daemon_is_refused_under_remote() {
        let parse = |args: &[&str]| Cli::try_parse_from(args).expect("parse");
        #[cfg(feature = "monitor")]
        assert!(local_only(parse(&["devserial", "gui"]).command.as_ref()).is_none());
        #[cfg(feature = "tui")]
        assert!(local_only(parse(&["devserial", "tui", "/dev/x"]).command.as_ref()).is_none());
        assert!(local_only(parse(&["devserial", "daemon"]).command.as_ref()).is_some());
    }

    /// The commands the README shows, as the words a shell would pass: one
    /// per `devserial ...` line in a fenced block, a trailing `\` joined with
    /// the next line, quotes taken off, and everything from a pipe, a
    /// redirection, a `;`, `&&` or a comment on cut away.
    fn readme_commands(readme: &str) -> Vec<Vec<String>> {
        let mut commands = Vec::new();
        let mut in_block = false;
        let mut pending = String::new();
        for line in readme.lines() {
            if line.trim_start().starts_with("```") {
                in_block = !in_block;
                pending.clear();
                continue;
            }
            if !in_block {
                continue;
            }
            let text = line.trim_start().trim_start_matches("$ ");
            if pending.is_empty() && !text.starts_with("devserial") {
                continue;
            }
            if let Some(head) = text.strip_suffix('\\') {
                pending.push_str(head);
                pending.push(' ');
                continue;
            }
            pending.push_str(text);
            commands.push(shell_words(&std::mem::take(&mut pending)));
        }
        commands
    }

    /// Split a command line the way the examples need: whitespace, single and
    /// double quotes, and a stop at the first unquoted control token.
    fn shell_words(line: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut word = String::new();
        let mut quote: Option<char> = None;
        let mut started = false;
        for ch in line.chars() {
            match (quote, ch) {
                (Some(q), c) if c == q => quote = None,
                (None, '\'' | '"') => {
                    quote = Some(ch);
                    started = true;
                }
                (None, c) if c.is_whitespace() => {
                    if started || !word.is_empty() {
                        words.push(std::mem::take(&mut word));
                        started = false;
                    }
                }
                // Inside a quote anything goes; outside one, anything else.
                (Some(_) | None, c) => word.push(c),
            }
        }
        if started || !word.is_empty() {
            words.push(word);
        }
        let end = words
            .iter()
            .position(|w| {
                w.starts_with('#') || matches!(w.as_str(), "|" | ">" | "<" | ">>" | ";" | "&&")
            })
            .unwrap_or(words.len());
        words.truncate(end);
        words
    }

    /// Every command the README shows is accepted by the real parser. A flag
    /// that was renamed or removed, or an example that never matched the
    /// program, fails here and not in front of a reader. This runs nothing: it
    /// proves the words parse, not that the command does what the text says.
    ///
    /// The README describes a full build. A build without the window, the
    /// terminal, the HTTP interface or the firmware tool has no `gui`, `tui`,
    /// `rest` or `flash` command to parse, so the check runs where they exist.
    #[cfg(all(
        feature = "monitor",
        feature = "tui",
        feature = "rest",
        feature = "esp"
    ))]
    #[test]
    fn every_command_in_the_readme_parses() {
        let commands = readme_commands(include_str!("../../README.md"));
        assert!(
            commands.len() >= 25,
            "only {} commands found; the extraction has probably broken",
            commands.len()
        );
        let mut refused = Vec::new();
        for words in &commands {
            if let Err(error) = Cli::try_parse_from(words) {
                refused.push(format!("{}\n    {}", words.join(" "), error.render()));
            }
        }
        assert!(
            refused.is_empty(),
            "the README shows:\n{}",
            refused.join("\n")
        );
    }

    /// The extraction sees what it is meant to: it follows a continued line
    /// and cuts at a comment, and a command that does not parse is refused, so
    /// the test above can fail.
    #[test]
    fn the_readme_extraction_reads_continuations_comments_and_a_bad_flag() {
        let text = "```bash\ndevserial list --json   # all ports\ndevserial read /dev/x \\\n  --tail 5\ndevserial search /dev/x \"two words\" | jq .\n```\nprose\n";
        let commands = readme_commands(text);
        assert_eq!(
            commands,
            vec![
                vec!["devserial", "list", "--json"],
                vec!["devserial", "read", "/dev/x", "--tail", "5"],
                vec!["devserial", "search", "/dev/x", "two words"],
            ]
        );
        assert!(Cli::try_parse_from(["devserial", "list", "--no-such-flag"]).is_err());
    }

    /// #124: the agent skill is kept current by what runs for a while, and
    /// not by a one-shot command.
    #[test]
    fn long_running_commands_update_the_skill() {
        let runs = |args: &[&str]| {
            let cli = Cli::try_parse_from(args).expect("parse");
            runs_for_a_while(cli.command.as_ref())
        };
        assert!(runs(&["devserial"]));
        assert!(runs(&["devserial", "mcp"]));
        assert!(runs(&["devserial", "daemon"]));
        assert!(runs(&["devserial", "daemon", "--idle-timeout", "2h"]));
        assert!(!runs(&["devserial", "daemon", "--status"]));
        assert!(!runs(&["devserial", "daemon", "--stop"]));
        assert!(!runs(&["devserial", "daemon", "--set-idle-timeout", "2h"]));
        assert!(!runs(&["devserial", "list"]));
        assert!(!runs(&["devserial", "skill"]));
        assert!(!runs(&["devserial", "read", "/dev/x"]));
        #[cfg(feature = "monitor")]
        {
            assert!(runs(&["devserial", "gui"]));
            assert!(runs(&["devserial", "monitor", "/dev/x"]));
        }
        #[cfg(feature = "tui")]
        assert!(runs(&["devserial", "tui", "/dev/x"]));
    }

    #[test]
    fn cli_definition_is_valid() {
        Cli::command().debug_assert();
    }

    #[test]
    fn global_color_options_parse_and_conflict() {
        let cli = Cli::try_parse_from(["devserial", "read", "COM1", "--no-color"]).unwrap();
        assert!(cli.no_color);
        let cli = Cli::try_parse_from(["devserial", "--color", "always", "read", "COM1"]).unwrap();
        assert_eq!(cli.color, Some(ColorMode::Always));
        assert!(
            Cli::try_parse_from(["devserial", "--color", "never", "--no-color", "about"]).is_err()
        );
    }

    #[test]
    fn a_bundle_executable_is_recognised_by_its_path() {
        for path in [
            "/Applications/devserial.app/Contents/MacOS/devserial",
            "/Users/x/Downloads/My App.app/Contents/MacOS/devserial",
        ] {
            assert!(
                is_app_bundle_executable(std::path::Path::new(path)),
                "{path} should be a bundle executable"
            );
        }
    }

    #[test]
    fn everything_outside_a_bundle_is_not_one() {
        for path in [
            // The plain CLI, which must keep starting the MCP server.
            "/opt/homebrew/bin/devserial",
            "/usr/local/bin/devserial",
            "./target/release/devserial",
            "devserial",
            // A bundle-shaped path that is not one: right names, wrong order,
            // wrong depth, or no .app at all.
            "/Applications/devserial.app/Contents/devserial",
            "/Applications/devserial.app/Contents/MacOS/helpers/devserial",
            "/Applications/devserial/Contents/MacOS/devserial",
            "/Applications/devserial.app/MacOS/Contents/devserial",
            "/Contents/MacOS/devserial",
        ] {
            assert!(
                !is_app_bundle_executable(std::path::Path::new(path)),
                "{path} should not be a bundle executable"
            );
        }
    }

    #[test]
    fn line_options_reject_out_of_range_values() {
        let err = Cli::try_parse_from(["devserial", "open", "/dev/x", "--data-bits", "9"]);
        assert!(err.is_err());
        let err = Cli::try_parse_from(["devserial", "open", "/dev/x", "--stop-bits", "3"]);
        assert!(err.is_err());
    }

    #[test]
    fn parity_is_validated_by_the_parser() {
        assert!(
            Cli::try_parse_from(["devserial", "open", "/dev/x", "--parity", "sideways"]).is_err()
        );
        assert!(Cli::try_parse_from(["devserial", "open", "/dev/x", "--parity", "even"]).is_ok());
    }

    #[test]
    fn export_format_is_validated_by_the_parser() {
        assert!(
            Cli::try_parse_from(["devserial", "export", "/dev/x", "out", "--format", "xml"])
                .is_err()
        );
        assert!(
            Cli::try_parse_from(["devserial", "export", "/dev/x", "out", "--format", "jsonl"])
                .is_ok()
        );
    }

    #[test]
    fn line_options_convert_into_a_port_config() {
        let cli = Cli::try_parse_from([
            "devserial",
            "open",
            "/dev/x",
            "--baud",
            "9600",
            "--parity",
            "odd",
            "--data-bits",
            "7",
            "--stop-bits",
            "2",
            "--flow-control",
            "hardware",
        ])
        .unwrap();
        let Some(Command::Open { line, .. }) = cli.command else {
            panic!("expected open");
        };
        let config = line.to_port_config().unwrap();
        assert_eq!(config.baudrate, 9600);
        assert_eq!(config.parity, Parity::Odd);
        assert_eq!(config.data_bits.get(), 7);
        assert_eq!(config.stop_bits.get(), 2);
        assert_eq!(config.flow_control, FlowControl::Hardware);
        assert_eq!(config.framing_summary(), "9600 7O2 (RTS/CTS)");
    }

    #[test]
    fn a_negative_start_line_is_accepted() {
        // The engine counts back from the end for negative IDs, so the parser
        // has to let the value through instead of reading it as a flag.
        let cli = Cli::try_parse_from(["devserial", "read", "/dev/x", "--from", "-20"]).unwrap();
        let Some(Command::Read { from, .. }) = cli.command else {
            panic!("expected read");
        };
        assert_eq!(from, Some(-20));
    }

    #[test]
    fn zero_baud_is_rejected_on_conversion() {
        let options = LineOptions {
            baud: 0,
            data_bits: 8,
            parity: Parity::None,
            stop_bits: 1,
            flow_control: FlowControl::None,
        };
        assert!(options.to_port_config().is_err());
    }
}

#[cfg(test)]
mod error_size {
    use super::CliError;

    /// Guards against a large `Err` variant creeping back in.
    ///
    /// clippy's `result_large_err` fires above 128 bytes, and the size of an
    /// error type is platform dependent: `CliError` sat at 120 bytes on macOS
    /// and over the threshold on Windows, so the lint failed only in the
    /// Windows cell of the matrix. This asserts real margin rather than a
    /// value that happens to pass on the machine the test runs on.
    #[test]
    fn cli_error_stays_small() {
        let size = size_of::<CliError>();
        assert!(
            size <= 64,
            "CliError grew to {size} bytes; box the largest variant's payload \
             before clippy::result_large_err starts failing on some platform"
        );
    }
}
