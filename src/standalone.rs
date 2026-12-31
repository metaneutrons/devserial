// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Attached mode: a window or a terminal on a port the daemon holds.
//!
//! A serial port can be opened once. While a monitor held its own port, that
//! port could not also be a daemon port, so the CLI, the MCP server and
//! anything else reaching the daemon could not see it. Both monitors therefore
//! ask the daemon to open the line, then read the capture it writes and send
//! every action back to it.
//!
//! What that buys, beyond one kind of port: the capture survives the window.
//! Closing a monitor used to stop the reader that filled the buffer; now the
//! daemon keeps reading, and reopening the monitor continues the same log.
//!
//! The surfaces do not know any of this. They take a writer, three closures
//! and a watch on the link state, and this module produces all of them from an
//! IPC endpoint instead of from an owned file descriptor.

#[cfg(any(feature = "monitor", feature = "tui"))]
use std::path::Path;
#[cfg(any(feature = "monitor", feature = "tui"))]
use std::sync::{Arc, Mutex};

#[cfg(any(feature = "monitor", feature = "tui"))]
use crate::cli::CliError;
#[cfg(any(feature = "monitor", feature = "tui"))]
use crate::config::PortConfig;
#[cfg(any(feature = "monitor", feature = "tui"))]
use crate::ipc::IpcClient;
#[cfg(any(feature = "monitor", feature = "tui"))]
use crate::protocol::LeaseKind;
#[cfg(any(feature = "monitor", feature = "tui"))]
use crate::protocol::{RequestPayload, ResponsePayload};
#[cfg(any(feature = "monitor", feature = "tui"))]
use crate::reader::ConnectionState;
#[cfg(any(feature = "monitor", feature = "tui"))]
use crate::storage::SqliteStorage;

/// How often the link state is read back from the daemon.
///
/// The reader lives in the daemon now, so a surface cannot watch it directly.
/// Half a second is below what a person notices on an indicator and far above
/// what the request costs on a local socket.
#[cfg(any(feature = "monitor", feature = "tui"))]
const LINK_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(500);

/// How often the open line is read back from the daemon.
///
/// The open line is a prompt and the echo of what the user types into it, so
/// it has to keep up with typing. A tenth of a second does, and a local
/// socket request is cheap at that rate.
#[cfg(any(feature = "monitor", feature = "tui"))]
const OPEN_LINE_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

/// Polls skipped after the daemon refused the open-line request.
///
/// A daemon of an older build does not know the request. It goes on being
/// asked, now and then, because it may be replaced while the surface runs.
#[cfg(any(feature = "monitor", feature = "tui"))]
const OPEN_LINE_BACKOFF_TICKS: u32 = 50;

/// Which daemon a surface attaches to.
///
/// `devserial gui` once took none of this and always reached the default
/// daemon, whatever `--socket` and `--config` said; carrying it as one value
/// keeps the window, the terminal and the monitor from drifting apart again.
#[cfg(any(feature = "monitor", feature = "tui"))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaemonTarget {
    /// The local endpoint, or `None` for the default one.
    pub socket: Option<std::path::PathBuf>,
    /// The configuration file a started daemon is given.
    pub config_path: Option<std::path::PathBuf>,
    /// The daemon of another machine, reached over SSH.
    pub remote: Option<crate::remote::RemoteTarget>,
}

#[cfg(any(feature = "monitor", feature = "tui"))]
impl DaemonTarget {
    /// The local daemon at `socket`, started with `config_path` when needed.
    #[must_use]
    pub const fn local(
        socket: Option<std::path::PathBuf>,
        config_path: Option<std::path::PathBuf>,
    ) -> Self {
        Self {
            socket,
            config_path,
            remote: None,
        }
    }

    /// The same target, on another machine when `remote` is given.
    #[must_use]
    pub fn with_remote(mut self, remote: Option<crate::remote::RemoteTarget>) -> Self {
        self.remote = remote;
        self
    }

    /// `ssh host` for a remote daemon, `None` for the local one.
    #[must_use]
    pub fn remote_label(&self) -> Option<String> {
        self.remote
            .as_ref()
            .map(crate::remote::RemoteTarget::describe)
    }

    /// A client for this daemon.
    #[must_use]
    pub fn client(&self) -> IpcClient {
        IpcClient::new(
            self.socket
                .clone()
                .unwrap_or_else(crate::paths::default_socket_path),
        )
        .with_config_path(self.config_path.clone())
        .with_remote(self.remote.clone())
    }

    /// Where this surface keeps the capture database of `port`.
    ///
    /// The daemon's own file for a local daemon. For a remote one, a local
    /// copy in a directory of its own per machine, so a port of the same name
    /// on this machine or on a third one is never mixed up with it.
    #[must_use]
    pub fn capture_path(&self, data_dir: &Path, port: &str) -> std::path::PathBuf {
        self.remote.as_ref().map_or_else(
            || crate::paths::port_db_path(data_dir, port),
            |remote| {
                crate::paths::port_db_path(
                    &data_dir
                        .join("remote")
                        .join(crate::paths::sanitize_port_name(&remote.spec())),
                    port,
                )
            },
        )
    }
}

/// Resolve the data directory for an attached session.
///
/// Reads the same configuration the daemon reads, so both agree on where the
/// capture database for a port lives.
#[cfg(any(feature = "monitor", feature = "tui"))]
fn resolve_data_dir(config_path: Option<&Path>) -> std::path::PathBuf {
    match crate::config::load_config(config_path) {
        Ok(config) => config.global.data_dir,
        Err(e) => {
            tracing::warn!(error = %e, "could not read the configuration, using the default data directory");
            crate::paths::default_data_dir()
        }
    }
}

/// The data directory of the running window, resolved once.
#[cfg(feature = "monitor")]
static GUI_DATA_DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();

/// Resolve the window's data directory from `--config` before anything reads it.
///
/// Without this the window read the default configuration whatever `--config`
/// named, so its own state went to one directory while the daemon it started
/// wrote captures to another.
#[cfg(feature = "monitor")]
pub(crate) fn set_gui_config(config_path: Option<&Path>) {
    let _ = GUI_DATA_DIR.set(resolve_data_dir(config_path));
}

/// Data directory for windows opened from inside a running GUI.
#[cfg(feature = "monitor")]
pub(crate) fn gui_data_dir() -> std::path::PathBuf {
    GUI_DATA_DIR.get_or_init(|| resolve_data_dir(None)).clone()
}

/// Keeps the runtime and the link watch of an attached session alive.
#[cfg(any(feature = "monitor", feature = "tui"))]
pub struct SessionKeepalive {
    runtime: Mutex<Option<tokio::runtime::Runtime>>,
    link: tokio::sync::watch::Receiver<ConnectionState>,
    status_error: tokio::sync::watch::Receiver<Option<String>>,
    open_line: tokio::sync::watch::Receiver<Option<crate::reader::OpenLine>>,
    pollers: Mutex<Vec<tokio::task::JoinHandle<()>>>,
    /// The terminal view of the port, shared by whatever surface shows it.
    terminal: Arc<crate::term_link::TermLink>,
    /// The local copy of a remote capture and the task keeping it current,
    /// for a session on another machine's daemon.
    mirror: Option<(
        Arc<crate::mirror::CaptureMirror>,
        tokio::task::JoinHandle<()>,
    )>,
    /// Keeps the daemon from stopping through idleness while the session
    /// lives (#114). Released when the session ends.
    _lease: crate::ipc::LeaseKeeper,
}

#[cfg(any(feature = "monitor", feature = "tui"))]
impl SessionKeepalive {
    fn new(
        runtime: tokio::runtime::Runtime,
        (link, status_error, link_poller): (
            tokio::sync::watch::Receiver<ConnectionState>,
            tokio::sync::watch::Receiver<Option<String>>,
            tokio::task::JoinHandle<()>,
        ),
        (open_line, open_poller): (
            tokio::sync::watch::Receiver<Option<crate::reader::OpenLine>>,
            tokio::task::JoinHandle<()>,
        ),
        terminal: crate::term_link::TermLink,
        mirror: Option<(
            Arc<crate::mirror::CaptureMirror>,
            tokio::task::JoinHandle<()>,
        )>,
        lease: crate::ipc::LeaseKeeper,
    ) -> Arc<Self> {
        Arc::new(Self {
            runtime: Mutex::new(Some(runtime)),
            link,
            status_error,
            open_line,
            pollers: Mutex::new(vec![link_poller, open_poller]),
            terminal: Arc::new(terminal),
            mirror,
            _lease: lease,
        })
    }

    /// The terminal view of the port.
    pub fn terminal(&self) -> Arc<crate::term_link::TermLink> {
        Arc::clone(&self.terminal)
    }

    /// Watch on the text the port received since its last delimiter.
    pub fn open_line(&self) -> tokio::sync::watch::Receiver<Option<crate::reader::OpenLine>> {
        self.open_line.clone()
    }

    /// The local copy of the capture, when the daemon is on another machine.
    pub fn mirror(&self) -> Option<Arc<crate::mirror::CaptureMirror>> {
        self.mirror.as_ref().map(|(mirror, _)| Arc::clone(mirror))
    }

    /// What the daemon last reported about the hardware.
    ///
    /// The surfaces show whether the device is there, which is not the same
    /// question as whether the user pressed Disconnect. A device that is
    /// unplugged leaves that flag untouched.
    pub fn connection_state(&self) -> Option<ConnectionState> {
        Some(self.link.borrow().clone())
    }

    /// Status requests fail independently of physical link loss.
    pub fn status_error(&self) -> Option<String> {
        self.status_error.borrow().clone()
    }

    /// Watch on the link state, for a surface that shows it.
    pub fn link(&self) -> Option<tokio::sync::watch::Receiver<ConnectionState>> {
        Some(self.link.clone())
    }

    /// Runtime handle for blocking calls from the interface thread.
    ///
    /// The monitor window also uses it to run espflash while the port is
    /// released, so it is visible outside this module.
    pub fn handle(&self) -> Option<tokio::runtime::Handle> {
        let guard = self
            .runtime
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let handle = guard.as_ref().map(|rt| rt.handle().clone());
        drop(guard);
        handle
    }
}

#[cfg(any(feature = "monitor", feature = "tui"))]
impl Drop for SessionKeepalive {
    fn drop(&mut self) {
        // The port stays open on the daemon on purpose. Only this process's
        // view of it ends here.
        let pollers = std::mem::take(
            &mut *self
                .pollers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        for poller in pollers {
            poller.abort();
        }
        if let Some((_, task)) = &self.mirror {
            task.abort();
        }
        let taken = {
            let mut guard = self
                .runtime
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.take()
        };
        if let Some(runtime) = taken {
            // Shutting down in the background keeps the interface responsive.
            runtime.shutdown_background();
        }
    }
}

/// Blocking writer that forwards input to the port the daemon holds.
#[cfg(any(feature = "monitor", feature = "tui"))]
#[derive(Clone)]
pub struct DaemonWriter {
    port: String,
    client: Arc<IpcClient>,
    runtime: tokio::runtime::Handle,
}

#[cfg(any(feature = "monitor", feature = "tui"))]
impl std::io::Write for DaemonWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        // The wire carries a string and a flag. Text goes as text so the
        // daemon's log of it stays readable; anything that is not UTF-8 goes as
        // hex rather than being replaced or refused.
        let (data, is_hex) = std::str::from_utf8(buf).map_or_else(
            |_| (crate::hex::encode(buf), true),
            |text| (text.to_string(), false),
        );
        // These are the bytes to send, decided by the window. Text that
        // starts with `0x` is typed text here, not a request to decode it.
        let payload = RequestPayload::WriteData {
            port: self.port.clone(),
            data,
            is_hex,
            literal: true,
        };
        let client = Arc::clone(&self.client);
        let written = buf.len();
        self.runtime.block_on(async move {
            match client.send(payload).await {
                Ok(ResponsePayload::WriteSuccess { .. }) => Ok(written),
                Ok(_) => Err(std::io::Error::other("unexpected answer from the daemon")),
                Err(e) => Err(std::io::Error::other(e.to_string())),
            }
        })
    }

    fn flush(&mut self) -> std::io::Result<()> {
        // The daemon writes through before it answers, so there is nothing
        // buffered on this side to push.
        Ok(())
    }
}

/// Everything one attached session owns.
#[cfg(any(feature = "monitor", feature = "tui"))]
struct SessionParts {
    /// The window hands this to its monitor state; the terminal reads through
    /// `shared_storage` instead and never needs it.
    #[cfg(feature = "monitor")]
    storage: SqliteStorage,
    #[cfg(feature = "tui")]
    shared_storage: Arc<Mutex<SqliteStorage>>,
    client: Arc<IpcClient>,
    keepalive: Arc<SessionKeepalive>,
    history: Vec<String>,
}

/// Changes the line settings of an open port.
///
/// Shared by both surfaces, so it lives here rather than with the window; the
/// terminal reconfigured its own port handle and had no such type.
#[cfg(any(feature = "monitor", feature = "tui"))]
pub type ReconfigureFn = Arc<dyn Fn(&PortConfig) -> Result<(), String> + Send + Sync>;

/// Acts on the port the daemon holds.
#[cfg(any(feature = "monitor", feature = "tui"))]
pub type DirectActionFn = Arc<dyn Fn(&PortAction) -> Result<(), String> + Send + Sync>;

/// Releases the port or takes it back, with the settings to reopen it under.
///
/// Defined here rather than with the window: the closure is built from the
/// session, and the terminal offers the same choice. Leaving it in `monitor.rs`
/// meant `--features tui` alone no longer compiled.
#[cfg(any(feature = "monitor", feature = "tui"))]
pub type ToggleConnectFn = Arc<dyn Fn(bool, &PortConfig) -> Result<(), String> + Send + Sync>;

/// Sends or receives a file over a modem protocol.
///
/// The daemon reads and writes the file itself, so a surface passes a path
/// rather than bytes. The terminal used to read the file, run the protocol on
/// its own port handle and write the result; with the port on the daemon there
/// is no handle to run a protocol on, and the daemon already has the code.
#[cfg(any(feature = "monitor", feature = "tui"))]
pub type TransferFn = Arc<
    dyn Fn(bool, &str, crate::modem::FileTransferProtocol) -> Result<String, String> + Send + Sync,
>;

/// What a surface asks of the HTTP interface.
#[cfg(all(feature = "rest", any(feature = "monitor", feature = "tui")))]
#[derive(Clone, PartialEq, Eq)]
pub enum RestRequest {
    /// Report the state without changing it.
    Status,
    /// Start listening, optionally somewhere other than configured.
    Enable {
        bind: Option<String>,
        port: Option<u16>,
        /// Bearer token for this run. `None` uses the configured one.
        token: Option<String>,
    },
    /// Stop listening.
    Disable,
}

/// Written by hand so a token typed into a window cannot reach a log line
/// through `{:?}`. Only whether one was given is shown.
#[cfg(all(feature = "rest", any(feature = "monitor", feature = "tui")))]
impl std::fmt::Debug for RestRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Status => f.write_str("Status"),
            Self::Enable { bind, port, token } => f
                .debug_struct("Enable")
                .field("bind", bind)
                .field("port", port)
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .finish(),
            Self::Disable => f.write_str("Disable"),
        }
    }
}

/// Interpret a REST port field. An empty field means use the daemon config.
///
/// Shared by the window and the terminal monitor, so both take the same input.
///
/// # Errors
/// Returns a sentence a person can act on when the text is not a port.
#[cfg(all(feature = "rest", any(feature = "monitor", feature = "tui")))]
pub fn parse_rest_port(text: &str) -> Result<Option<u16>, &'static str> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse::<u16>() {
        Ok(port) if port != 0 => Ok(Some(port)),
        _ => Err("Enter a port from 1 to 65535, or leave it blank for the configured port."),
    }
}

/// Interpret a REST address field. An empty field means use the daemon config.
///
/// An IP address and nothing else, because the daemon refuses a name: a name
/// is not loopback however much it looks like one, and resolving it would let
/// `localhost.attacker.example` decide whether a token is needed. Checked in
/// the surfaces as well so the reason shows before anything is sent.
///
/// # Errors
/// Returns a sentence a person can act on when the text is not an IP address.
#[cfg(all(feature = "rest", any(feature = "monitor", feature = "tui")))]
pub fn parse_rest_bind(text: &str) -> Result<Option<std::net::IpAddr>, &'static str> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    text.parse::<std::net::IpAddr>().map(Some).map_err(|_| {
        "Enter an IP address such as 127.0.0.1 or 0.0.0.0, or leave it blank for the configured one."
    })
}

/// Shows and changes the HTTP interface through the daemon.
#[cfg(all(feature = "rest", any(feature = "monitor", feature = "tui")))]
pub type RestControlFn =
    Arc<dyn Fn(&RestRequest) -> Result<crate::protocol::RestState, String> + Send + Sync>;

/// What a surface asks of the daemon itself (#114).
#[cfg(any(feature = "monitor", feature = "tui"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonRequest {
    /// Report the lifecycle and what stopping would end.
    Status,
    /// Change the idle period of the running daemon, in seconds.
    SetIdle(u64),
    /// Stop the daemon.
    Stop,
}

/// What a surface shows about the daemon, and what stopping it would end.
#[cfg(any(feature = "monitor", feature = "tui"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DaemonView {
    /// The idle period, its source, and what holds the daemon.
    pub lifecycle: crate::protocol::LifecycleState,
    /// The ports it holds, with their line counts.
    pub ports: Vec<crate::protocol::PortInfoResponse>,
    /// Where the HTTP interface listens, if it does.
    pub rest: Option<String>,
}

#[cfg(any(feature = "monitor", feature = "tui"))]
impl DaemonView {
    /// What stopping the daemon would end, as lines a question can show.
    ///
    /// `own` is the kind of lease the asking surface holds itself; one lease
    /// of that kind is the surface and not "another client".
    #[must_use]
    pub fn what_stopping_ends(&self, own: LeaseKind) -> Vec<String> {
        let mut lines = Vec::new();
        if self.ports.is_empty() {
            lines.push("No port is open.".to_string());
        }
        for port in &self.ports {
            lines.push(format!(
                "Port {} stops recording ({} lines captured).",
                port.name, port.total_lines
            ));
        }
        let mut others = self.lifecycle.leases.clone();
        if let Some(index) = others.iter().position(|kind| *kind == own) {
            others.remove(index);
        }
        if !others.is_empty() {
            let names: Vec<String> = others.iter().map(ToString::to_string).collect();
            lines.push(format!("Also attached: {}.", names.join(", ")));
        }
        if let Some(url) = &self.rest {
            lines.push(format!("The HTTP interface at {url} goes away."));
        }
        lines
    }
}

/// Shows the daemon's lifecycle and changes or stops it.
#[cfg(any(feature = "monitor", feature = "tui"))]
pub type DaemonControlFn = Arc<dyn Fn(DaemonRequest) -> Result<DaemonView, String> + Send + Sync>;

/// A daemon control that answers from a fixed view and records what it was
/// asked, for tests of the surfaces.
///
/// # Panics
/// Only if a test poisoned the log's lock.
#[cfg(all(test, any(feature = "monitor", feature = "tui")))]
#[must_use]
pub fn fake_daemon_control(reachable: bool) -> (DaemonControlFn, Arc<Mutex<Vec<DaemonRequest>>>) {
    use crate::protocol::{IdleSource, LifecycleState, PortInfoResponse};
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&asked);
    let control: DaemonControlFn = Arc::new(move |request| {
        log.lock().unwrap().push(request);
        if !reachable {
            return Err("cannot reach the devserial daemon".to_string());
        }
        Ok(DaemonView {
            lifecycle: LifecycleState {
                idle_seconds: 900,
                source: IdleSource::Default,
                stops_in_seconds: None,
                leases: vec![LeaseKind::Gui, LeaseKind::Tui, LeaseKind::Mcp],
            },
            ports: vec![PortInfoResponse {
                name: "/dev/ttyTEST".to_string(),
                state: ConnectionState::Connected,
                total_lines: 42,
            }],
            rest: Some("http://127.0.0.1:9600/v1".to_string()),
        })
    });
    (control, asked)
}

/// Ask the daemon about itself, change its idle period, or stop it.
///
/// Nothing here starts a daemon: a status asked of a stopped one is an error,
/// not a reason to bring it back.
#[cfg(any(feature = "monitor", feature = "tui"))]
#[must_use]
pub fn daemon_control(
    client: &Arc<IpcClient>,
    runtime: &tokio::runtime::Handle,
) -> DaemonControlFn {
    let client = Arc::clone(client);
    let runtime = runtime.clone();
    Arc::new(move |request: DaemonRequest| {
        let view = runtime.block_on(async {
            let lifecycle = match request {
                DaemonRequest::SetIdle(seconds) => {
                    client
                        .send(RequestPayload::SetIdleTimeout { seconds })
                        .await
                }
                DaemonRequest::Status | DaemonRequest::Stop => {
                    client.send(RequestPayload::GetLifecycle).await
                }
            };
            let ResponsePayload::Lifecycle(lifecycle) = lifecycle.map_err(|e| e.to_string())?
            else {
                return Err("unexpected answer from the daemon".to_string());
            };
            let ports = match client.send(RequestPayload::ListPorts).await {
                Ok(ResponsePayload::PortList(ports)) => ports,
                _ => Vec::new(),
            };
            #[cfg(feature = "rest")]
            let rest = match client.send(RequestPayload::RestStatus).await {
                Ok(ResponsePayload::RestState(state)) if state.listening => Some(state.url()),
                _ => None,
            };
            #[cfg(not(feature = "rest"))]
            let rest = None;
            Ok(DaemonView {
                lifecycle,
                ports,
                rest,
            })
        })?;
        if request == DaemonRequest::Stop {
            runtime
                .block_on(client.send(RequestPayload::Shutdown))
                .map_err(|e| e.to_string())?;
        }
        Ok(view)
    })
}

/// What a surface knows about a control line (DTR or RTS).
///
/// Only its own writes are known. The level of an output line cannot be read
/// back, and a macro or a freshly opened port sets it without the surface's
/// say, so the state is unknown until the surface sets it.
#[cfg(any(feature = "monitor", feature = "tui"))]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SignalLine {
    /// Not set by this surface since the port was opened or a macro ran.
    #[default]
    Unknown,
    /// Last set low (released) by this surface.
    Low,
    /// Last set high (asserted) by this surface.
    High,
}

#[cfg(any(feature = "monitor", feature = "tui"))]
impl SignalLine {
    /// The state a press asks for: a line that is not known to be high is
    /// asserted, one that is high is released.
    #[must_use]
    pub const fn after_click(self) -> Self {
        match self {
            Self::High => Self::Low,
            Self::Low | Self::Unknown => Self::High,
        }
    }

    /// The state after this surface set the line to `high`.
    #[must_use]
    pub const fn set(high: bool) -> Self {
        if high { Self::High } else { Self::Low }
    }
}

/// What a surface asks of the capture of the port it shows.
#[cfg(any(feature = "monitor", feature = "tui"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureRequest {
    /// How much the capture holds.
    Summary,
    /// Empty it, after a copy in the archive directory when `archive` is set.
    Clear { archive: bool },
    /// Delete the lines on one side of a line, which stays. With `dry_run`
    /// only count them.
    ///
    /// `through` ends a deletion below the line at the last id the asker has
    /// seen, so lines that arrived since are not taken.
    Delete {
        side: LineSide,
        through: Option<i64>,
        archive: bool,
        dry_run: bool,
    },
}

/// Which side of a line a deletion takes, with the id of that line.
#[cfg(any(feature = "monitor", feature = "tui"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineSide {
    /// The lines with a smaller id.
    Above(i64),
    /// The lines with a larger id.
    Below(i64),
}

/// What the daemon answered about the capture.
#[cfg(any(feature = "monitor", feature = "tui"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureAnswer {
    /// The capture as it is.
    Summary { lines: u64, bytes: u64 },
    /// The capture is empty; this is what it held, and where the copy went.
    Cleared { lines: u64, archive: Option<String> },
    /// Lines deleted around a line, or counted for a dry run.
    Deleted {
        lines: u64,
        archive: Option<String>,
        dry_run: bool,
    },
}

/// Looks at the capture of a port, and empties it.
///
/// The daemon owns the database, so a window or a terminal asks it instead of
/// opening the file for writing: every other surface then sees the same.
#[cfg(any(feature = "monitor", feature = "tui"))]
pub type CaptureControlFn =
    Arc<dyn Fn(CaptureRequest) -> Result<CaptureAnswer, String> + Send + Sync>;

/// A capture control that answers from a fixed capture and records what it
/// was asked, for tests of the surfaces. It never deletes anything.
///
/// # Panics
/// Panics when the log of requests was poisoned by a failed test.
#[cfg(all(test, any(feature = "monitor", feature = "tui")))]
#[must_use]
pub fn fake_capture_control(
    lines: u64,
    fail: bool,
) -> (CaptureControlFn, Arc<Mutex<Vec<CaptureRequest>>>) {
    let asked = Arc::new(Mutex::new(Vec::new()));
    let log = Arc::clone(&asked);
    let control: CaptureControlFn = Arc::new(move |request| {
        log.lock().unwrap().push(request);
        if fail && request != CaptureRequest::Summary {
            return Err("the daemon refused".to_string());
        }
        Ok(match request {
            CaptureRequest::Summary => CaptureAnswer::Summary {
                lines,
                bytes: lines * 40,
            },
            CaptureRequest::Clear { archive } => CaptureAnswer::Cleared {
                lines,
                archive: archive.then(|| "/archive/port_2026.db".to_string()),
            },
            CaptureRequest::Delete {
                archive, dry_run, ..
            } => CaptureAnswer::Deleted {
                lines: lines / 2,
                archive: (archive && !dry_run).then(|| "/archive/port_2026.db".to_string()),
                dry_run,
            },
        })
    });
    (control, asked)
}

/// Ask the daemon about the capture of `port`, and empty it on request.
#[cfg(any(feature = "monitor", feature = "tui"))]
#[must_use]
pub fn capture_control(
    port: &str,
    client: &Arc<IpcClient>,
    runtime: &tokio::runtime::Handle,
    mirror: Option<Arc<crate::mirror::CaptureMirror>>,
) -> CaptureControlFn {
    let port = port.to_string();
    let client = Arc::clone(client);
    let runtime = runtime.clone();
    Arc::new(move |request| {
        let changes = matches!(
            request,
            CaptureRequest::Clear { .. } | CaptureRequest::Delete { dry_run: false, .. }
        );
        let answer = capture_request(&port, &client, &runtime, request);
        // The surface reads its capture back right after a change. From a
        // local copy that has to be the remote capture as it is now, not as it
        // was a moment ago.
        if changes
            && answer.is_ok()
            && let Some(mirror) = &mirror
            && let Err(error) = runtime.block_on(mirror.resync())
        {
            tracing::warn!(%error, "the local copy of the capture could not be refreshed");
        }
        answer
    })
}

/// Carry out one capture request against the daemon.
#[cfg(any(feature = "monitor", feature = "tui"))]
fn capture_request(
    port: &str,
    client: &Arc<IpcClient>,
    runtime: &tokio::runtime::Handle,
    request: CaptureRequest,
) -> Result<CaptureAnswer, String> {
    match request {
        CaptureRequest::Summary => {
            match ask(
                runtime,
                client,
                RequestPayload::GetStats {
                    port: port.to_string(),
                },
            )? {
                ResponsePayload::Stats(stats) => Ok(CaptureAnswer::Summary {
                    lines: stats.total_lines,
                    bytes: stats.total_bytes,
                }),
                _ => Err("unexpected answer from the daemon".to_string()),
            }
        }
        CaptureRequest::Clear { archive } => {
            match ask(
                runtime,
                client,
                RequestPayload::Clear {
                    port: port.to_string(),
                    archive_current: Some(archive),
                },
            )? {
                ResponsePayload::ClearSuccess {
                    lines_cleared,
                    archive_path,
                } => Ok(CaptureAnswer::Cleared {
                    lines: lines_cleared,
                    archive: archive_path,
                }),
                _ => Err("unexpected answer from the daemon".to_string()),
            }
        }
        CaptureRequest::Delete {
            side,
            through,
            archive,
            dry_run,
        } => {
            let (above, below) = match side {
                LineSide::Above(id) => (Some(id), None),
                LineSide::Below(id) => (None, Some(id)),
            };
            match ask(
                runtime,
                client,
                RequestPayload::DeleteLines {
                    port: port.to_string(),
                    above,
                    below,
                    through,
                    archive_current: Some(archive),
                    dry_run: Some(dry_run),
                },
            )? {
                ResponsePayload::LinesDeleted {
                    lines,
                    archive_path,
                    dry_run,
                } => Ok(CaptureAnswer::Deleted {
                    lines,
                    archive: archive_path,
                    dry_run,
                }),
                _ => Err("unexpected answer from the daemon".to_string()),
            }
        }
    }
}

/// Something a surface asks the hardware to do.
///
/// Its own vocabulary rather than the window's wire type: `gui_ipc` exists to
/// talk to a parent process and is compiled only with the window, while this
/// path serves the terminal as well.
#[cfg(any(feature = "monitor", feature = "tui"))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortAction {
    /// Hold the line low for a while.
    Break { duration_ms: Option<u64> },
    /// Set one or both control lines.
    Signal {
        dtr: Option<bool>,
        rts: Option<bool>,
    },
    /// Run a configured macro by name.
    Macro { name: String },
}

#[cfg(any(feature = "monitor", feature = "tui"))]
impl PortAction {
    /// The request that carries out this action.
    fn payload(&self, port: &str) -> RequestPayload {
        match self {
            Self::Break { duration_ms } => RequestPayload::SendBreak {
                port: port.to_string(),
                duration_ms: *duration_ms,
            },
            Self::Signal { dtr, rts } => RequestPayload::SetSignal {
                port: port.to_string(),
                dtr: *dtr,
                rts: *rts,
            },
            Self::Macro { name } => RequestPayload::ExecuteMacro {
                port: port.to_string(),
                macro_name: name.clone(),
            },
        }
    }
}

/// Send one request and reduce the answer to success or a readable reason.
#[cfg(any(feature = "monitor", feature = "tui"))]
fn ask(
    runtime: &tokio::runtime::Handle,
    client: &Arc<IpcClient>,
    payload: RequestPayload,
) -> Result<ResponsePayload, String> {
    let client = Arc::clone(client);
    runtime.block_on(async move { client.send(payload).await.map_err(|e| e.to_string()) })
}

/// Build the closure that carries out hardware actions.
///
/// The macro table is not read here. The daemon resolves a macro name against
/// the configuration it loaded, which is what makes a macro behave the same
/// whether it was started from a window, a terminal or the command line.
#[cfg(any(feature = "monitor", feature = "tui"))]
fn daemon_action(
    port: &str,
    client: &Arc<IpcClient>,
    runtime: tokio::runtime::Handle,
) -> DirectActionFn {
    let port = port.to_string();
    let client = Arc::clone(client);
    Arc::new(move |action| ask(&runtime, &client, action.payload(&port)).map(|_| ()))
}

/// Release the port or take it back.
#[cfg(any(feature = "monitor", feature = "tui"))]
fn daemon_toggle(
    port: &str,
    client: &Arc<IpcClient>,
    runtime: tokio::runtime::Handle,
) -> ToggleConnectFn {
    let port = port.to_string();
    let client = Arc::clone(client);
    Arc::new(move |connect: bool, config: &PortConfig| {
        let payload = if connect {
            // A manual reconnect may follow a daemon restart. Attach to a
            // restored port without reconfiguring another window's session.
            runtime
                .block_on(client.ensure_daemon())
                .map_err(|e| e.to_string())?;
            match runtime.block_on(client.send(RequestPayload::GetStatus { port: port.clone() })) {
                Ok(ResponsePayload::Status { .. }) => return Ok(()),
                Err(crate::ipc::IpcError::Remote(message)) if message.contains("is not open") => {}
                Err(error) => return Err(error.to_string()),
                Ok(_) => return Err("Unexpected port status".to_owned()),
            }
            RequestPayload::OpenPort {
                name: port.clone(),
                settings: config_settings(config),
            }
        } else {
            RequestPayload::ClosePort { name: port.clone() }
        };
        ask(&runtime, &client, payload).map(|_| ())
    })
}

/// Show and change the HTTP interface through the daemon.
///
/// The state is the daemon's, read on every call rather than cached, because
/// another surface or the command line can change it while a window is open.
#[cfg(all(feature = "rest", any(feature = "monitor", feature = "tui")))]
fn daemon_rest(client: &Arc<IpcClient>, runtime: &tokio::runtime::Handle) -> RestControlFn {
    let client = Arc::clone(client);
    let runtime = runtime.clone();
    Arc::new(move |request: &RestRequest| {
        let payload = match request {
            RestRequest::Status => RequestPayload::RestStatus,
            // The window and the terminal set no TLS paths. The daemon then
            // uses the pair from its configuration file, which is where its
            // refusal of a network bind without TLS points.
            RestRequest::Enable { bind, port, token } => RequestPayload::RestEnable {
                bind: bind.clone(),
                port: *port,
                token: token.clone(),
                tls_cert: None,
                tls_key: None,
            },
            RestRequest::Disable => RequestPayload::RestDisable,
        };
        match ask(&runtime, &client, payload)? {
            ResponsePayload::RestState(state) => Ok(state),
            _ => Err("unexpected answer from the daemon".to_string()),
        }
    })
}

/// Send or receive a file through the daemon.
#[cfg(any(feature = "monitor", feature = "tui"))]
fn daemon_transfer(
    port: &str,
    client: &Arc<IpcClient>,
    runtime: tokio::runtime::Handle,
) -> TransferFn {
    let port = port.to_string();
    let client = Arc::clone(client);
    Arc::new(
        move |send: bool, path: &str, protocol: crate::modem::FileTransferProtocol| {
            let payload = if send {
                RequestPayload::SendFile {
                    port: port.clone(),
                    file_path: path.to_string(),
                    protocol,
                }
            } else {
                RequestPayload::ReceiveFile {
                    port: port.clone(),
                    output_dir: path.to_string(),
                    protocol,
                }
            };
            match ask(&runtime, &client, payload)? {
                ResponsePayload::TransferSuccess {
                    bytes_transferred,
                    file_name,
                    path,
                    ..
                } => Ok(path.map_or_else(
                    || format!("{bytes_transferred} bytes, {file_name}"),
                    |path| format!("{bytes_transferred} bytes, {path}"),
                )),
                _ => Err("unexpected answer from the daemon".to_string()),
            }
        },
    )
}

/// Change the line settings of the port the daemon holds.
#[cfg(any(feature = "monitor", feature = "tui"))]
fn daemon_reconfigure(
    port: &str,
    client: &Arc<IpcClient>,
    runtime: tokio::runtime::Handle,
) -> ReconfigureFn {
    let port = port.to_string();
    let client = Arc::clone(client);
    Arc::new(move |config: &PortConfig| {
        ask(
            &runtime,
            &client,
            RequestPayload::ReconfigurePort {
                name: port.clone(),
                settings: config_settings(config),
            },
        )
        .map(|_| ())
    })
}

/// Macro names the configuration offers, for a surface that lists them.
///
/// Only the terminal numbers them; the window shows Reset and Bootloader as
/// named buttons instead. For a daemon on another machine only the built-in
/// ones: that daemon resolves a name against its own file, which this machine
/// cannot read.
#[cfg(feature = "tui")]
fn macro_names(target: &DaemonTarget) -> Vec<String> {
    if target.remote.is_some() {
        return crate::config::Config::default().available_macros();
    }
    crate::config::load_config(target.config_path.as_deref())
        .unwrap_or_default()
        .available_macros()
}

/// Publish what the daemon reports about the link into a watch.
///
/// A surface that shows the link state watches a channel. With the reader in
/// the daemon there is nothing local to watch, so this task asks and publishes.
/// Keep the reason for a failed status request separate from the last hardware state.
#[cfg(any(feature = "monitor", feature = "tui"))]
#[allow(clippy::type_complexity)]
fn spawn_link_poller(
    port: &str,
    client: &Arc<IpcClient>,
    runtime: &tokio::runtime::Handle,
    initial: ConnectionState,
) -> (
    tokio::sync::watch::Receiver<ConnectionState>,
    tokio::sync::watch::Receiver<Option<String>>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = tokio::sync::watch::channel(initial);
    let (errors, status_error) = tokio::sync::watch::channel(None);
    let port = port.to_string();
    let client = Arc::clone(client);
    let poller = runtime.spawn(async move {
        let mut ticker = tokio::time::interval(LINK_POLL_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let payload = RequestPayload::GetStatus { port: port.clone() };
            let result =
                tokio::time::timeout(std::time::Duration::from_secs(5), client.send(payload)).await;
            let failure = match result {
                Ok(Ok(ResponsePayload::Status { state, .. })) => {
                    tx.send_if_modified(|current| {
                        if *current == state {
                            return false;
                        }
                        *current = state;
                        true
                    });
                    None
                }
                Ok(Ok(_)) => Some("Unexpected status response".to_owned()),
                Ok(Err(e)) => Some(e.to_string()),
                Err(_) => Some("No status response within 5 seconds".to_owned()),
            };
            errors.send_if_modified(|previous| {
                if *previous == failure {
                    return false;
                }
                *previous = failure;
                true
            });
            if tx.is_closed() {
                return;
            }
        }
    });
    (rx, status_error, poller)
}

/// Keep a watch on the open line of a port the daemon holds.
#[cfg(any(feature = "monitor", feature = "tui"))]
fn spawn_open_line_poller(
    port: &str,
    client: &Arc<IpcClient>,
    runtime: &tokio::runtime::Handle,
) -> (
    tokio::sync::watch::Receiver<Option<crate::reader::OpenLine>>,
    tokio::task::JoinHandle<()>,
) {
    let (tx, rx) = tokio::sync::watch::channel(None);
    let port = port.to_string();
    let client = Arc::clone(client);
    let poller = runtime.spawn(async move {
        let mut ticker = tokio::time::interval(OPEN_LINE_POLL_INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut skip = 0u32;
        loop {
            ticker.tick().await;
            if tx.is_closed() {
                return;
            }
            if skip > 0 {
                skip -= 1;
                continue;
            }
            let payload = RequestPayload::GetOpenLine { port: port.clone() };
            if let Ok(ResponsePayload::OpenLine(open)) = client.send(payload).await {
                tx.send_if_modified(|current| {
                    if *current == open {
                        false
                    } else {
                        *current = open;
                        true
                    }
                });
            } else {
                // An older daemon, or a port that has gone: nothing in flight.
                tx.send_if_modified(|current| current.take().is_some());
                skip = OPEN_LINE_BACKOFF_TICKS;
            }
        }
    });
    (rx, poller)
}

/// Ask the daemon to hold the port, then assemble what a surface needs.
///
/// A port the daemon already holds is left as it is rather than reconfigured.
/// Opening a monitor is not a request to change the line settings of a session
/// somebody else is using; the settings dialog and `devserial open` are.
#[cfg(any(feature = "monitor", feature = "tui"))]
fn attach_session(
    port: &str,
    config: &PortConfig,
    data_dir: &Path,
    target: &DaemonTarget,
    kind: crate::protocol::LeaseKind,
) -> Result<SessionParts, String> {
    crate::paths::create_data_dir(data_dir)
        .map_err(|e| format!("failed to create data directory: {e}"))?;

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("failed to build the async runtime: {e}"))?;

    let client = Arc::new(target.client());
    let handle = runtime.handle().clone();

    let state = {
        let client = Arc::clone(&client);
        let port = port.to_string();
        let settings = config_settings(config);
        handle.block_on(async move {
            client
                .ensure_daemon()
                .await
                .map_err(|e| format!("could not reach the daemon: {e}"))?;

            let status = client
                .send(RequestPayload::GetStatus { port: port.clone() })
                .await;
            if let Ok(ResponsePayload::Status { state, .. }) = status {
                return Ok(state);
            }

            client
                .send(RequestPayload::OpenPort {
                    name: port.clone(),
                    settings,
                })
                .await
                .map_err(|e| format!("failed to open port '{port}': {e}"))?;

            // PortOpened carries a settings summary, not a link state, so the
            // state comes from asking rather than from the open.
            match client
                .send(RequestPayload::GetStatus { port: port.clone() })
                .await
            {
                Ok(ResponsePayload::Status { state, .. }) => Ok(state),
                Ok(_) => Err("unexpected answer from the daemon".to_string()),
                Err(e) => Err(format!("could not read the state of '{port}': {e}")),
            }
        })?
    };

    let db_path = target.capture_path(data_dir, port);
    // A remote capture is copied here before anything reads it, so a surface
    // opens on the newest lines rather than on an empty view.
    let mirror = if target.remote.is_some() {
        let mirror = crate::mirror::CaptureMirror::open(&db_path, port, Arc::clone(&client))?;
        handle
            .block_on(mirror.pull(std::time::Duration::ZERO))
            .map_err(|e| format!("could not read the capture of '{port}': {e}"))?;
        let task = crate::mirror::spawn(&mirror, &handle);
        Some((mirror, task))
    } else {
        None
    };
    let storage = SqliteStorage::open(&db_path)
        .map_err(|e| format!("failed to open capture database: {e}"))?;
    let history = storage.load_send_history(500).unwrap_or_default();
    #[cfg(feature = "tui")]
    let shared_storage = Arc::new(Mutex::new(
        SqliteStorage::open(&db_path)
            .map_err(|e| format!("failed to open capture database: {e}"))?,
    ));

    let link = spawn_link_poller(port, &client, &handle, state);
    let open_line = spawn_open_line_poller(port, &client, &handle);
    let term_kind = if kind == LeaseKind::Gui {
        crate::terminal::TermClientKind::Gui
    } else {
        crate::terminal::TermClientKind::Tui
    };
    let terminal = crate::term_link::TermLink::start(port, &client, &handle, term_kind);
    let lease = crate::ipc::LeaseKeeper::start((*client).clone(), kind);

    Ok(SessionParts {
        #[cfg(feature = "monitor")]
        storage,
        #[cfg(feature = "tui")]
        shared_storage,
        client,
        keepalive: SessionKeepalive::new(runtime, link, open_line, terminal, mirror, lease),
        history,
    })
}

/// Open a monitoring session for use inside a running GUI.
///
/// # Errors
/// Returns an error if the daemon cannot open the port or the database fails.
#[cfg(feature = "monitor")]
pub fn open_standalone_session(
    port: &str,
    config: &PortConfig,
    target: &DaemonTarget,
) -> Result<crate::monitor::PortMonitorState, String> {
    let parts = attach_session(
        port,
        config,
        &gui_data_dir(),
        target,
        crate::protocol::LeaseKind::Gui,
    )?;
    let runtime = parts
        .keepalive
        .handle()
        .ok_or_else(|| "session runtime is gone".to_string())?;
    let history = parts.history.clone();
    Ok(session_monitor(
        port,
        config,
        parts.storage,
        history,
        &parts.client,
        &parts.keepalive,
        &runtime,
        target,
    ))
}

/// A window's state for a port the daemon holds, with every route wired.
///
/// The one place a window gets its write path, line settings, actions,
/// connection switch and HTTP switch. Both ways of opening a window go through
/// it, so a button cannot work in one and be dead in the other.
#[cfg(feature = "monitor")]
// Each argument is a separate route the window gets; bundling them into a
// struct would only move the list.
#[allow(clippy::too_many_arguments)]
fn session_monitor(
    port: &str,
    config: &PortConfig,
    storage: SqliteStorage,
    history: Vec<String>,
    client: &Arc<IpcClient>,
    keepalive: &Arc<SessionKeepalive>,
    runtime: &tokio::runtime::Handle,
    target: &DaemonTarget,
) -> crate::monitor::PortMonitorState {
    let config_path = target.config_path.as_deref();
    let writer = DaemonWriter {
        port: port.to_string(),
        client: Arc::clone(client),
        runtime: runtime.clone(),
    };

    #[allow(unused_mut)]
    let mut monitor = crate::monitor::PortMonitorState::new_with_reconfigure(
        port.to_string(),
        config.framing_summary(),
        storage,
        history,
        Some(Arc::new(Mutex::new(
            Box::new(writer) as Box<dyn std::io::Write + Send>
        ))),
        Some(daemon_reconfigure(port, client, runtime.clone())),
        Some(daemon_action(port, client, runtime.clone())),
        Some(config.clone()),
        Some(daemon_toggle(port, client, runtime.clone())),
        Some(Arc::clone(keepalive)),
    );
    monitor.transfer = Some(daemon_transfer(port, client, runtime.clone()));
    #[cfg(feature = "rest")]
    {
        monitor.rest = Some(daemon_rest(client, runtime));
    }
    monitor.capture = Some(capture_control(port, client, runtime, keepalive.mirror()));
    monitor.daemon = Some(daemon_control(client, runtime));
    monitor.on_quit =
        crate::config::load_config(config_path).map_or_default(|loaded| loaded.daemon.on_quit);
    // A setting saved here lands in this machine's file, which a daemon on
    // another machine never reads.
    monitor.config_file = target
        .remote
        .is_none()
        .then(|| crate::config::writable_config_path(config_path))
        .flatten();
    monitor.remote = target.remote_label();
    monitor.build_warning = runtime.block_on(client.build_warning());
    monitor
}

/// Open a serial port on the daemon and show it in a window.
///
/// # Errors
/// Returns an error if the port cannot be opened or the window fails.
#[cfg(feature = "monitor")]
pub fn run_monitor_standalone(
    port: &str,
    config: &PortConfig,
    target: &DaemonTarget,
) -> Result<(), CliError> {
    #[cfg(windows)]
    if crate::platform::in_service_session() {
        #[cfg(feature = "tui")]
        if std::io::IsTerminal::is_terminal(&std::io::stdin())
            && std::io::IsTerminal::is_terminal(&std::io::stdout())
        {
            return run_tui_standalone(port, config, target);
        }
        return Err(CliError::msg(
            "No interactive Windows desktop. Open devserial in a desktop session or use the CLI.",
        ));
    }
    #[cfg(target_os = "macos")]
    if std::env::var_os("DEVSERIAL_EGUI").is_none() {
        crate::native::monitor(target, Some((port, config)));
        return Ok(());
    }
    let config_path = target.config_path.as_deref();
    let data_dir = resolve_data_dir(config_path);

    // Hand over to an already running GUI before opening anything. The
    // receiving instance attaches to the port itself, so this process does not
    // have to stay alive to show a window it did not create. Only for the
    // daemon that instance would reach: the request names a port, not a
    // daemon, so a port on another machine or another socket stays here.
    let request = crate::gui_ipc::OpenPortRequest {
        port_name: port.to_string(),
        db_path: crate::paths::port_db_path(&data_dir, port),
        port_info: config.framing_summary(),
        settings: Some(config_settings(config)),
    };
    let default_daemon = target.remote.is_none() && target.socket.is_none();
    let handed_over = if default_daemon {
        crate::gui_ipc::try_open_in_existing_gui(&request)
    } else {
        Ok(false)
    };
    match handed_over {
        Ok(true) => {
            println!("Opened {port} in the running devserial window.");
            return Ok(());
        }
        Ok(false) => {}
        Err(e) => tracing::warn!(error = %e, "could not reach the running GUI instance"),
    }

    let parts =
        attach_session(port, config, &data_dir, target, LeaseKind::Gui).map_err(CliError::msg)?;
    let runtime = parts
        .keepalive
        .handle()
        .ok_or_else(|| CliError::msg("session runtime is gone"))?;
    // A storage handle of its own rather than the session's, because the
    // session stays whole for the terminal fallback below.
    let storage = SqliteStorage::open(&target.capture_path(&data_dir, port))
        .map_err(|e| CliError::msg(format!("failed to open capture database: {e}")))?;
    let result = crate::monitor::run_monitor_with_state(
        session_monitor(
            port,
            config,
            storage,
            parts.history.clone(),
            &parts.client,
            &parts.keepalive,
            &runtime,
            target,
        ),
        target.clone(),
    );

    match result {
        Ok(()) => Ok(()),
        Err(gui_error) => {
            #[cfg(feature = "tui")]
            {
                eprintln!("GUI unavailable ({gui_error}), falling back to the TUI");
                run_tui_attached(port, config, &parts, &runtime, target)
            }
            #[cfg(not(feature = "tui"))]
            Err(CliError::msg(gui_error))
        }
    }
}

/// Launch the GUI without opening a port up front.
///
/// # Errors
/// Returns an error if the GUI cannot start.
#[cfg(feature = "monitor")]
pub fn run_monitor_gui_app(target: DaemonTarget) -> Result<(), CliError> {
    #[cfg(windows)]
    if crate::platform::in_service_session() {
        return Err(CliError::msg(
            "No interactive Windows desktop. Open devserial in a desktop session or use the CLI.",
        ));
    }
    #[cfg(target_os = "macos")]
    if std::env::var_os("DEVSERIAL_EGUI").is_none() {
        crate::native::monitor(&target, None);
        return Ok(());
    }
    set_gui_config(target.config_path.as_deref());
    crate::monitor::run_monitor_gui(target).map_err(CliError::msg)
}

/// Open a serial port on the daemon and show it in the terminal.
///
/// # Errors
/// Returns an error if the port cannot be opened or the TUI fails.
#[cfg(feature = "tui")]
pub fn run_tui_standalone(
    port: &str,
    config: &PortConfig,
    target: &DaemonTarget,
) -> Result<(), CliError> {
    let data_dir = resolve_data_dir(target.config_path.as_deref());
    let parts =
        attach_session(port, config, &data_dir, target, LeaseKind::Tui).map_err(CliError::msg)?;
    let runtime = parts
        .keepalive
        .handle()
        .ok_or_else(|| CliError::msg("session runtime is gone"))?;

    run_tui_attached(port, config, &parts, &runtime, target)
}

/// Run the terminal interface against an attached session.
///
/// Shared by `devserial tui` and by the window's fallback, which previously
/// carried its own copy of this wiring.
#[cfg(feature = "tui")]
fn run_tui_attached(
    port: &str,
    config: &PortConfig,
    parts: &SessionParts,
    runtime: &tokio::runtime::Handle,
    target: &DaemonTarget,
) -> Result<(), CliError> {
    let config_path = target.config_path.as_deref();
    let writer = DaemonWriter {
        port: port.to_string(),
        client: Arc::clone(&parts.client),
        runtime: runtime.clone(),
    };

    let context = crate::tui::TuiContext {
        link: parts.keepalive.link(),
        open_line: Some(parts.keepalive.open_line()),
        action: Some(daemon_action(port, &parts.client, runtime.clone())),
        macros: macro_names(target),
        toggle: Some(daemon_toggle(port, &parts.client, runtime.clone())),
        history: parts.history.clone(),
        write: Some(Box::new(writer)),
        reconfigure: Some(daemon_reconfigure(port, &parts.client, runtime.clone())),
        transfer: Some(daemon_transfer(port, &parts.client, runtime.clone())),
        #[cfg(feature = "rest")]
        rest: Some(daemon_rest(&parts.client, runtime)),
        capture: Some(capture_control(
            port,
            &parts.client,
            runtime,
            parts.keepalive.mirror(),
        )),
        daemon: Some(daemon_control(&parts.client, runtime)),
        on_quit: crate::config::load_config(config_path)
            .map_or_default(|loaded| loaded.daemon.on_quit),
        // Saved settings would land in this machine's file, which a daemon on
        // another machine never reads.
        config_file: target
            .remote
            .is_none()
            .then(|| crate::config::writable_config_path(config_path))
            .flatten(),
        remote: target.remote_label(),
        skill_offer: crate::agent_skill::Offer::for_this_user(),
        build_warning: runtime.block_on(parts.client.build_warning()),
        terminal: Some(parts.keepalive.terminal()),
    };

    crate::tui::run_tui(port, config, &parts.shared_storage, runtime, context)
}

#[cfg(any(feature = "monitor", feature = "tui"))]
/// Why firmware cannot be written from here to a port on another machine.
///
/// The firmware dialog runs espflash in this process, against a device node of
/// this machine. A port on another machine is out of its reach, and the
/// daemon there can flash it itself.
#[must_use]
pub fn remote_flash_refusal(remote: &str) -> String {
    let destination = remote.strip_prefix("ssh ").unwrap_or(remote);
    format!(
        "Flashing from here runs espflash on this machine. For a port on {remote}, run \
         `devserial --remote {destination} flash <port> <image>` instead."
    )
}

/// Protocol settings for a port configuration.
#[cfg(any(feature = "monitor", feature = "tui"))]
const fn config_settings(config: &PortConfig) -> crate::protocol::PortSettings {
    crate::protocol::PortSettings {
        baudrate: Some(config.baudrate),
        data_bits: Some(config.data_bits),
        parity: Some(config.parity),
        stop_bits: Some(config.stop_bits),
        flow_control: Some(config.flow_control),
    }
}

#[cfg(all(test, any(feature = "monitor", feature = "tui")))]
mod tests {
    use super::*;

    /// A daemon on a temporary socket, holding one mock port.
    ///
    /// Needs `testutil` for the mock, which the `--all-features` job in CI
    /// enables and the release build never does.
    #[cfg(all(unix, feature = "testutil"))]
    struct FakeDaemon {
        _dir: tempfile::TempDir,
        socket: std::path::PathBuf,
        data_dir: std::path::PathBuf,
        ports: crate::port_manager::PortManagerHandle,
        runtime: tokio::runtime::Runtime,
        _shutdown: tokio::sync::broadcast::Sender<()>,
    }

    #[cfg(all(unix, feature = "testutil"))]
    impl FakeDaemon {
        const PORT: &'static str = "mock_attached_port";

        fn start() -> Self {
            let _ = std::fs::create_dir_all("./target/tmp");
            let dir = tempfile::Builder::new().tempdir_in("./target/tmp").unwrap();
            let socket = dir.path().join("attached.sock");
            let pid = dir.path().join("attached.pid");
            let data_dir = dir.path().to_path_buf();

            // Its own runtime, because the session under test builds one of its
            // own and blocks on it; a server sharing that runtime would be
            // driven only while the session happened to be waiting.
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .unwrap();

            // The handle spawns its actor task on construction, so it needs the
            // runtime entered rather than merely available.
            let ports = {
                let _guard = runtime.enter();
                crate::port_manager::PortManagerHandle::new()
            };
            let mut config = crate::config::Config::default();
            config.global.data_dir.clone_from(&data_dir);
            config.global.archive_dir = dir.path().join("archive");
            let engine = crate::engine::CommandEngine::new(
                ports.clone(),
                Arc::new(Mutex::new(crate::state::StateDb::open_memory().unwrap())),
                Arc::new(config),
            );

            let (mock, _control) = crate::testutil::mock_serial::mock_serial(1024);
            let storage = Arc::new(Mutex::new(
                SqliteStorage::open(&crate::paths::port_db_path(&data_dir, Self::PORT)).unwrap(),
            ));
            runtime
                .block_on(ports.open(
                    Self::PORT.to_string(),
                    Box::new(mock),
                    PortConfig::default(),
                    storage,
                ))
                .unwrap();

            let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel::<()>(1);
            let server = crate::ipc::IpcServer::new(engine, socket.clone(), pid);
            let listener = runtime
                .block_on(crate::transport::Listener::bind(&socket))
                .unwrap();
            runtime.spawn(async move {
                let _ = server.run_on(listener, shutdown_rx).await;
            });

            Self {
                _dir: dir,
                socket,
                data_dir,
                ports,
                runtime,
                _shutdown: shutdown,
            }
        }

        fn managed_ports(&self) -> Vec<String> {
            self.runtime
                .block_on(self.ports.list())
                .into_iter()
                .map(|p| p.name)
                .collect()
        }
    }

    #[cfg(all(unix, feature = "testutil"))]
    #[test]
    fn a_missing_socket_is_reported_and_recovers_without_reopening_hardware() {
        let daemon = FakeDaemon::start();
        let parts = attach_session(
            FakeDaemon::PORT,
            &PortConfig::default(),
            &daemon.data_dir,
            &DaemonTarget::local(Some(daemon.socket.clone()), None),
            LeaseKind::Gui,
        )
        .unwrap();
        let wait = |missing: bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
            while parts.keepalive.status_error().is_some() != missing {
                assert!(
                    std::time::Instant::now() < deadline,
                    "status error did not change"
                );
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
        };
        let hidden = daemon.socket.with_extension("hidden");
        std::fs::rename(&daemon.socket, &hidden).unwrap();
        wait(true);
        std::fs::rename(hidden, &daemon.socket).unwrap();
        wait(false);
        assert_eq!(daemon.managed_ports(), vec![FakeDaemon::PORT.to_owned()]);
    }

    /// The session attaches to the port the daemon holds, its writes reach the
    /// engine, and ending it leaves the port open.
    ///
    /// The last of those is the behaviour this change exists to produce: a
    /// monitor that closed the port on exit took the capture down with it.
    ///
    /// What this cannot prove is the byte arriving at the device. A mock port
    /// is registered as a reader, and the engine answers a write to one with
    /// "no hardware handle", so the assertion below checks that the request
    /// reached the engine and was carried out there rather than checking the
    /// wire. Write-through is covered by the CLI against real hardware.
    #[cfg(all(unix, feature = "testutil"))]
    #[test]
    fn the_session_attaches_and_leaves_the_port_open() {
        use std::io::Write as _;

        let daemon = FakeDaemon::start();
        assert!(
            daemon
                .managed_ports()
                .contains(&FakeDaemon::PORT.to_string()),
            "the daemon should be holding the mock port before the session starts"
        );

        let parts = attach_session(
            FakeDaemon::PORT,
            &PortConfig::default(),
            &daemon.data_dir,
            &DaemonTarget::local(Some(daemon.socket.clone()), None),
            LeaseKind::Gui,
        )
        .expect("attaching to a port the daemon already holds");

        // Attaching neither opened a second port nor disturbed the first.
        assert_eq!(
            daemon.managed_ports(),
            vec![FakeDaemon::PORT.to_string()],
            "attaching changed what the daemon holds"
        );

        let runtime = parts.keepalive.handle().unwrap();
        let mut writer = DaemonWriter {
            port: FakeDaemon::PORT.to_string(),
            client: Arc::clone(&parts.client),
            runtime,
        };
        let outcome = writer.write_all(b"ping");
        let reason = outcome
            .expect_err("a mock port has no write side")
            .to_string();
        assert!(
            reason.contains("mock port"),
            "the write should have been refused by the engine, for the mock's \
             own reason; instead: {reason}"
        );

        drop(parts);
        assert!(
            daemon
                .managed_ports()
                .contains(&FakeDaemon::PORT.to_string()),
            "ending the session closed the port; the capture would stop with it"
        );
    }

    /// A window opened with `devserial monitor` can let go of its port.
    ///
    /// Through `session_monitor`, the function both ways of opening a window
    /// now share. Before, `devserial monitor` built its own state without the
    /// connection switch, so Disconnect did nothing and said so only inside
    /// the settings dialog. The daemon's own list is the evidence: the window
    /// saying it disconnected would prove nothing.
    #[cfg(all(unix, feature = "testutil", feature = "monitor"))]
    #[test]
    fn a_window_from_the_command_line_can_disconnect() {
        let daemon = FakeDaemon::start();
        let parts = attach_session(
            FakeDaemon::PORT,
            &PortConfig::default(),
            &daemon.data_dir,
            &DaemonTarget::local(Some(daemon.socket.clone()), None),
            LeaseKind::Gui,
        )
        .expect("attaching");
        let runtime = parts.keepalive.handle().expect("runtime");
        let storage = SqliteStorage::open(&crate::paths::port_db_path(
            &daemon.data_dir,
            FakeDaemon::PORT,
        ))
        .expect("storage");
        let mut window = session_monitor(
            FakeDaemon::PORT,
            &PortConfig::default(),
            storage,
            Vec::new(),
            &parts.client,
            &parts.keepalive,
            &runtime,
            &DaemonTarget::default(),
        );

        window.toggle_connection();
        window.wait_for_jobs();

        assert_eq!(
            window.settings_status, None,
            "the switch reported a failure instead of acting"
        );
        assert!(
            !daemon
                .managed_ports()
                .contains(&FakeDaemon::PORT.to_string()),
            "Disconnect left the port on the daemon"
        );
    }

    /// The capture control reaches the real daemon: it reports what the
    /// capture holds, and clearing it leaves a copy in the archive folder
    /// and an empty capture, without anything else of the daemon changing.
    #[cfg(all(unix, feature = "testutil", feature = "monitor"))]
    #[test]
    fn a_window_can_clear_the_capture_through_the_daemon() {
        let daemon = FakeDaemon::start();
        let parts = attach_session(
            FakeDaemon::PORT,
            &PortConfig::default(),
            &daemon.data_dir,
            &DaemonTarget::local(Some(daemon.socket.clone()), None),
            LeaseKind::Gui,
        )
        .expect("attaching");
        let runtime = parts.keepalive.handle().expect("runtime");
        let storage = SqliteStorage::open(&crate::paths::port_db_path(
            &daemon.data_dir,
            FakeDaemon::PORT,
        ))
        .expect("storage");
        storage
            .insert_lines(&[(1, "one"), (2, "two"), (3, "three")])
            .expect("lines");
        let control = capture_control(FakeDaemon::PORT, &parts.client, &runtime, None);

        let CaptureAnswer::Summary { lines, .. } =
            control(CaptureRequest::Summary).expect("a summary")
        else {
            panic!("not a summary");
        };
        assert_eq!(lines, 3);

        let CaptureAnswer::Cleared { lines, archive } =
            control(CaptureRequest::Clear { archive: true }).expect("cleared")
        else {
            panic!("not a clear");
        };
        assert_eq!(lines, 3);
        let archive = archive.expect("a copy was asked for");
        assert!(
            std::path::Path::new(&archive).exists(),
            "the copy is not at {archive}"
        );
        let CaptureAnswer::Summary { lines, .. } =
            control(CaptureRequest::Summary).expect("a summary")
        else {
            panic!("not a summary");
        };
        assert_eq!(lines, 0, "the capture was not emptied");

        // Counter-probe: without a copy there is no archive file.
        storage.insert_lines(&[(4, "four")]).expect("lines");
        let CaptureAnswer::Cleared { archive, .. } =
            control(CaptureRequest::Clear { archive: false }).expect("cleared")
        else {
            panic!("not a clear");
        };
        assert!(archive.is_none());
    }

    /// The capture control deletes around a line through the real daemon: it
    /// counts first, deletes with a copy, stops at `through`, and leaves the
    /// line itself.
    #[cfg(all(unix, feature = "testutil", feature = "monitor"))]
    #[test]
    fn a_window_can_delete_around_a_line_through_the_daemon() {
        let daemon = FakeDaemon::start();
        let parts = attach_session(
            FakeDaemon::PORT,
            &PortConfig::default(),
            &daemon.data_dir,
            &DaemonTarget::local(Some(daemon.socket.clone()), None),
            LeaseKind::Gui,
        )
        .expect("attaching");
        let runtime = parts.keepalive.handle().expect("runtime");
        let storage = SqliteStorage::open(&crate::paths::port_db_path(
            &daemon.data_dir,
            FakeDaemon::PORT,
        ))
        .expect("storage");
        storage
            .insert_lines(&[(1, "a"), (2, "b"), (3, "c"), (4, "d"), (5, "e")])
            .expect("lines");
        let control = capture_control(FakeDaemon::PORT, &parts.client, &runtime, None);
        let delete = |side, through, archive, dry_run| {
            control(CaptureRequest::Delete {
                side,
                through,
                archive,
                dry_run,
            })
            .expect("an answer")
        };

        // Counting changes nothing.
        let CaptureAnswer::Deleted { lines, dry_run, .. } =
            delete(LineSide::Above(3), None, false, true)
        else {
            panic!("not a deletion");
        };
        assert_eq!((lines, dry_run), (2, true));
        assert_eq!(storage.line_count().unwrap(), 5);

        // Below line 2, but only through line 4: 3 and 4 go, 5 arrived later.
        let CaptureAnswer::Deleted { lines, archive, .. } =
            delete(LineSide::Below(2), Some(4), true, false)
        else {
            panic!("not a deletion");
        };
        assert_eq!(lines, 2);
        let archive = archive.expect("a copy was asked for");
        assert!(std::path::Path::new(&archive).exists());
        let kept: Vec<i64> = storage
            .read_lines(1, 100)
            .unwrap()
            .iter()
            .map(|line| line.id)
            .filter(|id| *id <= 5)
            .collect();
        assert_eq!(kept, vec![1, 2, 5]);
    }

    /// A surface on another machine's daemon reads a local copy of the
    /// capture. The copy keeps the daemon's line ids, and a deletion or a
    /// clear made through the surface shows in the copy as soon as the call
    /// returns. The copy does not care how it reaches the daemon, so a local
    /// one stands in for SSH here.
    #[cfg(all(unix, feature = "testutil"))]
    #[test]
    fn a_local_copy_follows_what_the_surface_changes() {
        let daemon = FakeDaemon::start();
        let parts = attach_session(
            FakeDaemon::PORT,
            &PortConfig::default(),
            &daemon.data_dir,
            &DaemonTarget::local(Some(daemon.socket.clone()), None),
            LeaseKind::Gui,
        )
        .expect("attaching");
        let runtime = parts.keepalive.handle().expect("runtime");
        let storage = SqliteStorage::open(&crate::paths::port_db_path(
            &daemon.data_dir,
            FakeDaemon::PORT,
        ))
        .expect("storage");
        storage
            .insert_lines(&[(1, "a"), (2, "b"), (3, "c"), (4, "d"), (5, "e")])
            .expect("lines");

        let copy_path = daemon.data_dir.join("copy").join("port.db");
        let mirror = crate::mirror::CaptureMirror::open(
            &copy_path,
            FakeDaemon::PORT,
            Arc::clone(&parts.client),
        )
        .expect("copy");
        runtime
            .block_on(mirror.pull(std::time::Duration::ZERO))
            .expect("first pull");
        let copy = SqliteStorage::open(&copy_path).expect("copy storage");
        let ids = |s: &SqliteStorage| -> Vec<i64> {
            s.read_lines(1, 100).unwrap().iter().map(|l| l.id).collect()
        };
        assert_eq!(ids(&copy), ids(&storage), "the copy renumbered the lines");

        let control = capture_control(FakeDaemon::PORT, &parts.client, &runtime, Some(mirror));
        control(CaptureRequest::Delete {
            side: LineSide::Below(2),
            through: Some(4),
            archive: false,
            dry_run: false,
        })
        .expect("deleted");
        // The daemon notes the deletion in the capture, so the copy is
        // compared with what it holds rather than with a fixed list.
        assert_eq!(ids(&copy), ids(&storage), "the copy missed the deletion");
        assert!(!ids(&copy).contains(&3), "the copy kept a deleted line");

        control(CaptureRequest::Clear { archive: false }).expect("cleared");
        assert_eq!(ids(&copy), ids(&storage), "the copy missed the clear");
        assert!(!ids(&copy).contains(&1), "the copy kept cleared lines");
    }

    /// #114: an attached window holds a lease on the daemon for as long as
    /// its session lives, and gives it up when the session ends.
    #[cfg(all(unix, feature = "testutil"))]
    #[test]
    fn an_attached_session_holds_a_lease_until_it_ends() {
        let daemon = FakeDaemon::start();
        let leases = || {
            let client = IpcClient::new(daemon.socket.clone());
            match daemon
                .runtime
                .block_on(client.send(RequestPayload::GetLifecycle))
            {
                Ok(ResponsePayload::Lifecycle(state)) => state.leases,
                other => panic!("unexpected {other:?}"),
            }
        };
        let before = leases();
        assert!(before.is_empty(), "{before:?}");

        let parts = attach_session(
            FakeDaemon::PORT,
            &PortConfig::default(),
            &daemon.data_dir,
            &DaemonTarget::local(Some(daemon.socket.clone()), None),
            LeaseKind::Tui,
        )
        .expect("attaching");
        let mut held = Vec::new();
        for _ in 0..100 {
            held = leases();
            if !held.is_empty() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(held, vec![LeaseKind::Tui]);

        drop(parts);
        assert!(leases().is_empty(), "the lease outlived the session");
    }

    /// #114: the question on quit names what stopping would end, and does not
    /// count the asking surface as another client.
    #[test]
    fn the_question_names_what_stopping_ends() {
        let (control, _) = fake_daemon_control(true);
        let view = control(DaemonRequest::Status).expect("view");
        let lines = view.what_stopping_ends(LeaseKind::Tui);
        assert_eq!(
            lines,
            vec![
                "Port /dev/ttyTEST stops recording (42 lines captured).".to_string(),
                "Also attached: GUI, MCP.".to_string(),
                "The HTTP interface at http://127.0.0.1:9600/v1 goes away.".to_string(),
            ]
        );
    }

    /// #114: the surfaces' control reports the daemon, changes its idle
    /// period, and stops it, against a real daemon.
    #[cfg(all(unix, feature = "testutil"))]
    #[test]
    fn the_daemon_control_reports_changes_and_stops() {
        let daemon = FakeDaemon::start();
        let client = Arc::new(IpcClient::new(daemon.socket.clone()));
        let control = daemon_control(&client, daemon.runtime.handle());

        let view = control(DaemonRequest::Status).expect("status");
        assert_eq!(view.lifecycle.idle_seconds, 900);
        assert!(
            view.ports.iter().any(|port| port.name == FakeDaemon::PORT),
            "{view:?}"
        );

        let view = control(DaemonRequest::SetIdle(60)).expect("set");
        assert_eq!(view.lifecycle.idle_seconds, 60);
        assert_eq!(view.lifecycle.source, crate::protocol::IdleSource::Runtime);

        control(DaemonRequest::Stop).expect("stop");
        for _ in 0..100 {
            if !daemon.socket.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(!daemon.socket.exists(), "the daemon did not stop");
        assert!(
            control(DaemonRequest::Status).is_err(),
            "a status started a daemon"
        );
    }

    /// A token typed into a surface reaches the daemon's listener.
    ///
    /// Through the same closure the window and the terminal monitor use, to a
    /// real daemon on a temporary socket. Loopback rather than `0.0.0.0`, so
    /// the test opens nothing beyond this machine: loopback needs no token, so
    /// a listener that demands one can only have got it from this request.
    #[cfg(all(unix, feature = "testutil", feature = "rest"))]
    #[test]
    fn a_token_from_a_surface_reaches_the_listener() {
        use std::io::{Read as _, Write as _};

        let daemon = FakeDaemon::start();
        let client = Arc::new(IpcClient::new(daemon.socket.clone()));
        let rest = daemon_rest(&client, daemon.runtime.handle());

        let state = rest(&RestRequest::Enable {
            bind: Some("127.0.0.1".to_string()),
            port: Some(0),
            token: Some("typed-in-the-window".to_string()),
        })
        .expect("starting the listener");
        assert!(state.listening, "{state:?}");
        assert!(state.token_required, "the token did not arrive: {state:?}");

        let ask = |token: Option<&str>| {
            let mut stream = std::net::TcpStream::connect(("127.0.0.1", state.port)).unwrap();
            let auth = token.map_or_else(String::new, |t| format!("Authorization: Bearer {t}\r\n"));
            write!(
                stream,
                "GET /v1/version HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{auth}Connection: close\r\n\r\n",
                state.port
            )
            .unwrap();
            stream
                .set_read_timeout(Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let mut answer = String::new();
            drop(stream.read_to_string(&mut answer));
            answer.lines().next().unwrap_or_default().to_string()
        };
        assert!(ask(None).contains("401"), "{}", ask(None));
        assert!(
            ask(Some("typed-in-the-window")).contains("200"),
            "{}",
            ask(Some("typed-in-the-window"))
        );

        rest(&RestRequest::Disable).expect("stopping the listener");
    }

    #[test]
    fn settings_round_trip_through_the_protocol() {
        let config = PortConfig {
            baudrate: 9600,
            parity: crate::serial_params::Parity::Even,
            ..PortConfig::default()
        };
        let settings = config_settings(&config);
        assert_eq!(settings.baudrate, Some(9600));
        assert_eq!(settings.parity, Some(crate::serial_params::Parity::Even));
    }

    #[test]
    fn data_dir_follows_the_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let config_file = dir.path().join("devserial.toml");
        let data_dir = dir.path().join("captures");
        // The value is serialised rather than interpolated. A Windows path
        // carries backslashes, and \U or \T is not a valid TOML escape, so
        // interpolation produced a file that failed to parse; resolve_data_dir
        // then fell back to the platform default and the assertion compared
        // two unrelated paths.
        let value = toml::Value::String(data_dir.to_string_lossy().into_owned());
        std::fs::write(&config_file, format!("[global]\ndata_dir = {value}\n")).unwrap();

        assert_eq!(resolve_data_dir(Some(&config_file)), data_dir);
    }

    #[test]
    fn every_action_maps_to_the_request_that_performs_it() {
        // A surface control that produced no request, or the wrong one, would
        // look like it worked and change nothing on the device.
        let port = "/dev/ttyUSB0";

        assert!(matches!(
            PortAction::Break {
                duration_ms: Some(7)
            }
            .payload(port),
            RequestPayload::SendBreak {
                duration_ms: Some(7),
                ..
            }
        ));
        assert!(matches!(
            PortAction::Signal {
                dtr: Some(true),
                rts: None
            }
            .payload(port),
            RequestPayload::SetSignal {
                dtr: Some(true),
                rts: None,
                ..
            }
        ));
        assert!(matches!(
            PortAction::Macro {
                name: "reset".to_string()
            }
            .payload(port),
            RequestPayload::ExecuteMacro { .. }
        ));

        for action in [
            PortAction::Break { duration_ms: None },
            PortAction::Signal {
                dtr: None,
                rts: Some(false),
            },
            PortAction::Macro {
                name: "enter_bootloader".to_string(),
            },
        ] {
            let named = match action.payload(port) {
                RequestPayload::SendBreak { port, .. }
                | RequestPayload::SetSignal { port, .. }
                | RequestPayload::ExecuteMacro { port, .. } => port,
                other => panic!("{action:?} produced {other:?}"),
            };
            assert_eq!(named, port, "the request names another port");
        }
    }
}
