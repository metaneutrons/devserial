// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! The one place where devserial operations are carried out.
//!
//! Transports (CLI, IPC daemon, MCP server) translate their input into a
//! [`RequestPayload`], hand it to [`CommandEngine::execute`] and render the
//! [`ResponsePayload`] they get back. No transport contains operation logic of
//! its own, which is what keeps their behaviour identical.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::io::AsyncWriteExt;

use crate::config::{Config, MacroStep, PortConfig};
use crate::export::{self, ExportFormat};
use crate::modem::FileTransferProtocol;
use crate::paths;
use crate::port_manager::{PortManagerError, PortManagerHandle};
use crate::protocol::{
    DEFAULT_READ_LIMIT, DEFAULT_SEARCH_LIMIT, LinesPage, MAX_READ_LIMIT, MAX_SEARCH_LIMIT,
    MAX_SEARCH_SCAN, PortInfoResponse, PortSettings, ReadWindow, RequestPayload, ResponsePayload,
    SearchMode, SearchOutcome,
};
use crate::serial_params::{self, DEFAULT_BREAK_MS};
use crate::state::StateDb;
use crate::storage::{SqliteStorage, StorageError, StoredLine, TimeRange};

/// How long the daemon waits before reopening a port after an ESP operation.
#[cfg(feature = "esp")]
const ESP_REOPEN_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

/// Everything that can go wrong while executing an operation.
#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    Port(#[from] PortManagerError),
    #[error(transparent)]
    Storage(#[from] StorageError),
    #[error(transparent)]
    Export(#[from] export::ExportError),
    #[error(transparent)]
    Hex(#[from] crate::hex::HexError),
    #[error(transparent)]
    Param(#[from] serial_params::ParamError),
    #[error("invalid regex: {0}")]
    Regex(#[from] regex::Error),
    /// The HTTP interface could not be started, with the reason a person
    /// can act on rather than an io error kind.
    #[cfg(feature = "rest")]
    #[error("{0}")]
    Rest(String),
    /// The port is in the middle of something that needs it alone.
    #[error("{port} is busy with {with}; try again when it has finished")]
    Busy { port: String, with: &'static str },
    /// A request reached a handler that does not serve it.
    ///
    /// Only reachable by grouping arms in the dispatcher, so it describes a
    /// mistake in this file rather than anything a caller did.
    #[error("internal dispatch error: {0}")]
    Internal(String),
    #[error("io error on '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid argument: {0}")]
    Invalid(String),
    #[error("unknown macro '{name}'. Available: {available}")]
    UnknownMacro { name: String, available: String },
    #[error("file transfer failed: {0}")]
    Transfer(String),
    #[error(transparent)]
    Ipc(#[from] crate::ipc::IpcError),
    #[error("{0}")]
    Tool(String),
    #[error(transparent)]
    Keyboard(#[from] crate::terminal::KeyboardBusy),
    #[error("internal task failed: {0}")]
    Task(String),
}

impl EngineError {
    fn io(path: impl AsRef<Path>, source: std::io::Error) -> Self {
        Self::Io {
            path: path.as_ref().display().to_string(),
            source,
        }
    }

    fn invalid(msg: impl Into<String>) -> Self {
        Self::Invalid(msg.into())
    }
}

impl From<tokio::task::JoinError> for EngineError {
    fn from(value: tokio::task::JoinError) -> Self {
        Self::Task(value.to_string())
    }
}

/// IPC time budget for an MCP operation forwarded to the daemon.
///
/// Captures and configuration are quick, while a modem transfer or ESP flash
/// can legitimately take minutes. A forwarded MCP call must not gain the
/// default 30-second CLI timeout merely because it uses IPC.
pub(crate) fn remote_timeout(payload: &RequestPayload) -> std::time::Duration {
    const LONG: std::time::Duration = std::time::Duration::from_hours(1);
    match payload {
        RequestPayload::ReadLines { window, .. } => {
            std::time::Duration::from_millis(window.wait_ms.unwrap_or(0).min(60 * 60 * 1000))
                .saturating_add(crate::ipc::DEFAULT_REQUEST_TIMEOUT)
        }
        RequestPayload::ReadBytes { window, .. } => {
            std::time::Duration::from_millis(window.wait_ms.unwrap_or(0).min(60 * 60 * 1000))
                .saturating_add(crate::ipc::DEFAULT_REQUEST_TIMEOUT)
        }
        RequestPayload::SendBreak { duration_ms, .. } => std::time::Duration::from_millis(
            duration_ms.unwrap_or(DEFAULT_BREAK_MS).min(60 * 60 * 1000),
        )
        .saturating_add(crate::ipc::DEFAULT_REQUEST_TIMEOUT),
        RequestPayload::TermScreen { view, .. } => std::time::Duration::from_millis(
            view.wait_ms.unwrap_or(0).min(crate::terminal::MAX_WAIT_MS),
        )
        .saturating_add(crate::ipc::DEFAULT_REQUEST_TIMEOUT),
        RequestPayload::TermWait { until, .. } => {
            std::time::Duration::from_millis(until.timeout_ms.min(crate::terminal::MAX_WAIT_MS))
                .saturating_add(crate::ipc::DEFAULT_REQUEST_TIMEOUT)
        }
        RequestPayload::SendFile { .. }
        | RequestPayload::ReceiveFile { .. }
        | RequestPayload::ExecuteMacro { .. } => LONG,
        #[cfg(feature = "esp")]
        RequestPayload::EspFlash { .. }
        | RequestPayload::EspInfo { .. }
        | RequestPayload::EspErase { .. }
        | RequestPayload::EspWriteBin { .. }
        | RequestPayload::EspReadFlash { .. } => LONG,
        _ => crate::ipc::DEFAULT_REQUEST_TIMEOUT,
    }
}

/// Lines read from storage per step of an export.
const EXPORT_PAGE_LINES: u32 = 10_000;

/// Longest break the daemon holds. The port is kept from every other writer
/// for that time, and no device needs a longer one.
const MAX_BREAK_MS: u64 = 60_000;

/// Longest a read waits for new lines, whatever the request asks for.
const MAX_READ_WAIT_MS: u64 = 60 * 60 * 1000;

/// Largest file sent to a device. It is read into memory whole, and a path
/// that never ends, such as a device node, must not take the daemon with it.
const MAX_SEND_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Shared storage handle for one port.
type SharedStorage = Arc<Mutex<SqliteStorage>>;

/// Core command dispatcher for devserial operations.
#[derive(Clone)]
pub struct CommandEngine {
    port_manager: PortManagerHandle,
    state_db: Arc<Mutex<StateDb>>,
    config: Arc<Config>,
    /// MCP can use the daemon as its sole port owner through this IPC client.
    remote: Option<crate::ipc::IpcClient>,
    /// The HTTP interface, shared with every clone of this engine.
    ///
    /// One listener per daemon, not one per clone: the engine is cloned into
    /// each connection handler, and a listener per clone would answer the same
    /// question differently depending on which port a caller reached.
    #[cfg(feature = "rest")]
    rest: Arc<Mutex<crate::rest::RestServer>>,
    /// The idle timer and the leases, shared with every clone (#114).
    lifecycle: Arc<crate::lifecycle::Lifecycle>,
    /// What each port is busy with, when it is something that needs the
    /// port alone: a file transfer, a macro, a chip operation.
    busy: Arc<std::sync::Mutex<std::collections::HashMap<String, &'static str>>>,
}

/// A port held for one operation. Dropping it gives the port back.
struct Claim {
    port: String,
    busy: Arc<std::sync::Mutex<std::collections::HashMap<String, &'static str>>>,
}

impl Drop for Claim {
    fn drop(&mut self) {
        self.busy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.port);
    }
}

impl CommandEngine {
    /// Create a new command engine.
    ///
    /// The data and archive directories come from the configuration, so there
    /// is no second place where they could disagree.
    // Not const: with the `rest` feature the constructor builds the shared
    // listener state. Without it there is nothing to build, and clippy is
    // right that the function could be const there; making the attribute
    // conditional would put the feature split in two places.
    #[must_use]
    #[allow(clippy::missing_const_for_fn)]
    pub fn new(
        port_manager: PortManagerHandle,
        state_db: Arc<Mutex<StateDb>>,
        config: Arc<Config>,
    ) -> Self {
        #[cfg(feature = "rest")]
        let rest = Arc::new(Mutex::new(crate::rest::RestServer::new(&config.rest)));
        let lifecycle = Arc::new(crate::lifecycle::Lifecycle::new(
            config.daemon.idle_timeout.0,
            if config.daemon.idle_timeout == crate::lifecycle::IdleTimeout::default() {
                crate::protocol::IdleSource::Default
            } else {
                crate::protocol::IdleSource::Config
            },
            Arc::new(crate::lifecycle::SystemClock),
        ));
        Self {
            port_manager,
            state_db,
            config,
            remote: None,
            #[cfg(feature = "rest")]
            rest,
            lifecycle,
            busy: Arc::default(),
        }
    }

    /// Take `port` for an operation that needs it alone.
    ///
    /// A chip operation closes the port and hands it to another tool. One
    /// that started during a file transfer took the port away under the
    /// transfer, and a macro toggling the control lines during a flash
    /// resets the chip in the middle of it. Each of them now waits its
    /// turn, by being refused while another runs.
    fn claim(&self, port: &str, with: &'static str) -> Result<Claim, EngineError> {
        let mut busy = self
            .busy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(with) = busy.get(port) {
            return Err(EngineError::Busy {
                port: port.to_string(),
                with,
            });
        }
        busy.insert(port.to_string(), with);
        drop(busy);
        Ok(Claim {
            port: port.to_string(),
            busy: Arc::clone(&self.busy),
        })
    }

    /// The idle timer and leases of this daemon.
    #[must_use]
    pub const fn lifecycle(&self) -> &Arc<crate::lifecycle::Lifecycle> {
        &self.lifecycle
    }

    /// Replace the idle timer, for a test that drives its own clock.
    #[cfg(test)]
    #[must_use]
    pub fn with_lifecycle(mut self, lifecycle: crate::lifecycle::Lifecycle) -> Self {
        self.lifecycle = Arc::new(lifecycle);
        self
    }

    /// Route operations to the daemon instead of opening hardware in this
    /// process. The remaining fields still supply configuration and database
    /// paths to MCP's presentation layer.
    #[must_use]
    pub fn with_remote(mut self, client: crate::ipc::IpcClient) -> Self {
        self.remote = Some(client);
        self
    }

    /// Whether requests go to a daemon on another machine.
    ///
    /// A path in a request then names a file on that machine, and making it
    /// absolute here would name one on this machine instead.
    #[must_use]
    pub fn on_another_machine(&self) -> bool {
        self.remote
            .as_ref()
            .is_some_and(|client| client.remote().is_some())
    }

    /// Access the underlying port manager handle.
    #[must_use]
    pub const fn port_manager(&self) -> &PortManagerHandle {
        &self.port_manager
    }

    /// Access the underlying configuration.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.config
    }

    /// Directory holding capture databases.
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.config.global.data_dir
    }

    /// Directory holding archived databases.
    #[must_use]
    pub fn archive_dir(&self) -> &Path {
        &self.config.global.archive_dir
    }

    /// Execute a request, but never start a daemon for it.
    ///
    /// For background work that follows a daemon rather than needing one: a
    /// poll that started the daemon each time it found it gone brought back
    /// a daemon the user had just stopped, every few milliseconds.
    ///
    /// # Errors
    /// Returns the operation's error, or the IPC error when no daemon runs.
    pub async fn execute_if_running(
        &self,
        payload: RequestPayload,
    ) -> Result<ResponsePayload, EngineError> {
        match &self.remote {
            Some(client) => {
                let timeout = remote_timeout(&payload);
                client
                    .clone()
                    .with_timeout(timeout)
                    .send(payload)
                    .await
                    .map_err(Into::into)
            }
            None => self.execute(payload).await,
        }
    }

    /// Execute a request payload and return a response payload.
    ///
    /// # Errors
    /// Returns the operation's error.
    #[allow(clippy::too_many_lines)] // one arm per request, each of them short
    pub async fn execute(&self, payload: RequestPayload) -> Result<ResponsePayload, EngineError> {
        if let Some(client) = &self.remote {
            let timeout = remote_timeout(&payload);
            return client
                .clone()
                .with_timeout(timeout)
                .send_starting(payload)
                .await
                .map_err(Into::into);
        }
        // Every request is something happening, whichever transport carried
        // it: IPC from the CLI, a monitor or MCP, and HTTP alike (#114). It
        // holds the daemon for as long as it is being served.
        let _serving = self.lifecycle.serving();
        match payload {
            RequestPayload::Ping => Ok(ResponsePayload::Pong),
            RequestPayload::ListPorts => self.list_ports().await,
            RequestPayload::ListHardware => Ok(ResponsePayload::HardwarePorts(hardware_ports())),
            RequestPayload::OpenPort { name, settings } => self.open_port(&name, settings).await,
            RequestPayload::ReconfigurePort { name, settings } => {
                self.reconfigure_port(&name, settings).await
            }
            RequestPayload::ClosePort { name } => self.close_port(&name).await,
            RequestPayload::ReadLines { port, window } => self.read_lines(&port, window).await,
            RequestPayload::ReadBytes { port, window } => self.read_bytes(&port, window).await,
            RequestPayload::GetStatus { port } => self.status(&port).await,
            RequestPayload::GetOpenLine { port } => Ok(ResponsePayload::OpenLine(
                self.port_manager.get_open_line(&port).await?,
            )),
            RequestPayload::WriteData {
                port,
                data,
                is_hex,
                literal,
            } => self.write_data(&port, &data, is_hex, literal).await,
            RequestPayload::SendBreak { port, duration_ms } => {
                self.send_break(&port, duration_ms).await
            }
            RequestPayload::SendFile {
                port,
                file_path,
                protocol,
            } => self.send_file(&port, &file_path, protocol).await,
            RequestPayload::ReceiveFile {
                port,
                output_dir,
                protocol,
            } => self.receive_file(&port, &output_dir, protocol).await,
            RequestPayload::SetSignal { port, dtr, rts } => self.set_signal(&port, dtr, rts).await,
            RequestPayload::ExecuteMacro { port, macro_name } => {
                self.execute_macro(&port, &macro_name).await
            }
            RequestPayload::Search {
                port,
                query,
                mode,
                start_ns,
                end_ns,
                limit,
            } => {
                self.search(&port, &query, mode, start_ns, end_ns, limit)
                    .await
            }
            RequestPayload::Export {
                port,
                output_path,
                file_format,
                start_line,
                end_line,
            } => {
                self.export(&port, &output_path, file_format, start_line, end_line)
                    .await
            }
            RequestPayload::Clear {
                port,
                archive_current,
            } => self.clear(&port, archive_current.unwrap_or(false)).await,
            payload @ RequestPayload::DeleteLines { .. } => self.execute_delete(payload).await,
            RequestPayload::GetStats { port } => self.stats(&port).await,
            RequestPayload::TermScreen { port, view } => self.term_screen(&port, view).await,
            RequestPayload::TermKeys {
                port,
                client,
                input,
                take,
            } => self.term_keys(&port, &client, &input, take).await,
            RequestPayload::TermWait { port, until } => self.term_wait(&port, &until).await,
            RequestPayload::TermRelease { port, client } => {
                let terminal = self.port_manager.get_terminal(&port).await?;
                Ok(ResponsePayload::TermReleased {
                    released: terminal.release(&client),
                })
            }
            RequestPayload::TermResize { port, rows, cols } => {
                let terminal = self.port_manager.get_terminal(&port).await?;
                terminal.resize(rows, cols).map_err(EngineError::Invalid)?;
                Ok(ResponsePayload::Terminal(
                    terminal.snapshot(&crate::terminal::TermView::default()),
                ))
            }
            #[cfg(feature = "esp")]
            payload @ (RequestPayload::EspFlash { .. }
            | RequestPayload::EspInfo { .. }
            | RequestPayload::EspErase { .. }
            | RequestPayload::EspWriteBin { .. }
            | RequestPayload::EspReadFlash { .. }) => self.execute_esp(payload).await,
            #[cfg(feature = "rest")]
            payload @ (RequestPayload::RestStatus
            | RequestPayload::RestEnable { .. }
            | RequestPayload::RestDisable) => self.execute_rest(payload),
            RequestPayload::RenewLease { client, kind } => {
                self.lifecycle.renew(&client, kind);
                Ok(ResponsePayload::Lifecycle(self.lifecycle.state()))
            }
            RequestPayload::ReleaseLease { client } => {
                self.lifecycle.release(&client);
                Ok(ResponsePayload::Lifecycle(self.lifecycle.state()))
            }
            RequestPayload::SetIdleTimeout { seconds } => {
                self.lifecycle.set_period(
                    std::time::Duration::from_secs(seconds),
                    crate::protocol::IdleSource::Runtime,
                );
                Ok(ResponsePayload::Lifecycle(self.lifecycle.state()))
            }
            RequestPayload::GetLifecycle => Ok(ResponsePayload::Lifecycle(self.lifecycle.state())),
            RequestPayload::Identify => Ok(ResponsePayload::Identity(
                crate::identity::BuildIdentity::current(),
            )),
            RequestPayload::Shutdown => Ok(ResponsePayload::ShutdownAck),
        }
    }

    /// Feed the idle timer with the line counts and say whether the daemon
    /// should stop. Called by the daemon's watcher.
    pub async fn idle_expired(&self) -> bool {
        let total: u64 = self
            .port_manager
            .list()
            .await
            .iter()
            .map(|port| port.total_lines)
            .sum();
        self.lifecycle.observe_lines(total);
        self.lifecycle.idle_expired()
    }

    // ------------------------------------------------------------ ports

    async fn list_ports(&self) -> Result<ResponsePayload, EngineError> {
        let ports = self
            .port_manager
            .list()
            .await
            .into_iter()
            .map(|p| PortInfoResponse {
                name: p.name,
                state: p.state,
                total_lines: p.total_lines,
            })
            .collect();
        Ok(ResponsePayload::PortList(ports))
    }

    /// Merge requested settings onto the configured base for a port.
    fn merge_settings(
        &self,
        name: &str,
        settings: PortSettings,
    ) -> Result<PortConfig, EngineError> {
        let base = self.config.port(name);
        if let Some(baud) = settings.baudrate {
            serial_params::validate_baud(baud)?;
        }
        Ok(PortConfig {
            baudrate: settings.baudrate.unwrap_or(base.baudrate),
            data_bits: settings.data_bits.unwrap_or(base.data_bits),
            parity: settings.parity.unwrap_or(base.parity),
            stop_bits: settings.stop_bits.unwrap_or(base.stop_bits),
            flow_control: settings.flow_control.unwrap_or(base.flow_control),
            ..base
        })
    }

    /// Open a port, or reconfigure it when it is already open.
    async fn open_port(
        &self,
        name: &str,
        settings: PortSettings,
    ) -> Result<ResponsePayload, EngineError> {
        if self.port_manager.get_state(name).await.is_ok() {
            return self.reconfigure_port(name, settings).await;
        }

        let config = self.merge_settings(name, settings)?;
        self.port_manager
            .open_serial(
                name.to_string(),
                config.clone(),
                self.data_dir().to_path_buf(),
            )
            .await?;
        self.remember_open_port(name, &config);

        Ok(ResponsePayload::PortOpened {
            name: name.to_string(),
            config_summary: config.framing_summary(),
        })
    }

    async fn reconfigure_port(
        &self,
        name: &str,
        settings: PortSettings,
    ) -> Result<ResponsePayload, EngineError> {
        let current = self.port_manager.get_config(name).await?;
        if let Some(baud) = settings.baudrate {
            serial_params::validate_baud(baud)?;
        }
        let config = PortConfig {
            baudrate: settings.baudrate.unwrap_or(current.baudrate),
            data_bits: settings.data_bits.unwrap_or(current.data_bits),
            parity: settings.parity.unwrap_or(current.parity),
            stop_bits: settings.stop_bits.unwrap_or(current.stop_bits),
            flow_control: settings.flow_control.unwrap_or(current.flow_control),
            ..current
        };

        self.port_manager.reconfigure(name, config.clone()).await?;
        self.remember_open_port(name, &config);
        let summary = config.framing_summary();
        self.log_to_buffer(name, &format!("━━━ RECONFIGURED: {summary} ━━━"))
            .await;

        Ok(ResponsePayload::PortReconfigured {
            name: name.to_string(),
            config_summary: summary,
        })
    }

    async fn close_port(&self, name: &str) -> Result<ResponsePayload, EngineError> {
        match self.port_manager.close(name).await {
            Ok(()) => {}
            // A port recorded from an earlier run whose device has not come
            // back is not open, but it is waited for. Closing it removes the
            // record, which ends the wait.
            Err(PortManagerError::NotOpen(_))
                if self
                    .state_db
                    .lock()
                    .is_ok_and(|db| db.has_port(name).unwrap_or(false)) => {}
            Err(e) => return Err(e.into()),
        }
        if let Ok(db) = self.state_db.lock()
            && let Err(e) = db.port_closed(name)
        {
            tracing::warn!(port = %name, error = %e, "could not update persisted state");
        }
        Ok(ResponsePayload::PortClosed {
            name: name.to_string(),
        })
    }

    fn remember_open_port(&self, name: &str, config: &PortConfig) {
        if let Ok(db) = self.state_db.lock()
            && let Err(e) = db.port_opened(name, config)
        {
            tracing::warn!(port = %name, error = %e, "could not persist port state");
        }
    }

    // ------------------------------------------------------------ reading

    async fn storage(&self, port: &str) -> Result<SharedStorage, EngineError> {
        Ok(self.port_manager.get_storage(port).await?)
    }

    /// Run a blocking storage operation off the async runtime.
    async fn with_storage<T, F>(&self, port: &str, op: F) -> Result<T, EngineError>
    where
        T: Send + 'static,
        F: FnOnce(&SqliteStorage) -> Result<T, StorageError> + Send + 'static,
    {
        let storage = self.storage(port).await?;
        let result = tokio::task::spawn_blocking(move || {
            let guard = storage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            op(&guard)
        })
        .await??;
        Ok(result)
    }

    async fn read_lines(
        &self,
        port: &str,
        window: ReadWindow,
    ) -> Result<ResponsePayload, EngineError> {
        let limit = window
            .limit
            .unwrap_or(DEFAULT_READ_LIMIT)
            .clamp(1, MAX_READ_LIMIT);
        let deadline = window.wait_ms.filter(|ms| *ms > 0).map(|ms| {
            tokio::time::Instant::now() + std::time::Duration::from_millis(ms.min(MAX_READ_WAIT_MS))
        });

        // The open line at the start of the wait: a prompt that was already
        // there is not an answer, a change to it is.
        let mut first_open = None;
        loop {
            let page = self.read_once(port, window, limit).await?;
            let open = first_open.get_or_insert_with(|| page.open_line.clone());
            if !page.lines.is_empty() || page.open_line != *open {
                return Ok(ResponsePayload::Lines(page));
            }
            match deadline {
                Some(deadline) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                _ => return Ok(ResponsePayload::Lines(page)),
            }
        }
    }

    /// A page of the raw log, waiting for bytes when the caller asked to.
    async fn read_bytes(
        &self,
        port: &str,
        window: crate::protocol::BytesWindow,
    ) -> Result<ResponsePayload, EngineError> {
        use crate::protocol::{BytesPage, DEFAULT_READ_BYTES, MAX_READ_BYTES};

        let limit = window
            .limit_bytes
            .unwrap_or(DEFAULT_READ_BYTES)
            .clamp(1, MAX_READ_BYTES);
        let deadline = window.wait_ms.filter(|ms| *ms > 0).map(|ms| {
            tokio::time::Instant::now() + std::time::Duration::from_millis(ms.min(MAX_READ_WAIT_MS))
        });
        // Resolved once: a tail is where the read starts, and while waiting
        // for bytes it must not move along with them.
        let mut after = window.after_id;
        loop {
            let page = self
                .with_storage(port, move |storage| {
                    let (first_id, last_id) = storage.chunk_id_range()?;
                    let start = match (after, window.tail_bytes) {
                        (Some(after), _) => after,
                        (None, Some(tail)) => storage.chunk_tail_start(tail)?,
                        (None, None) => 0,
                    };
                    let chunks = storage.read_chunks(start, window.since_ns, limit)?;
                    let next_after_id = chunks.last().map_or(start, |chunk| chunk.id);
                    Ok(BytesPage {
                        chunks,
                        next_after_id,
                        first_id,
                        last_id,
                    })
                })
                .await?;
            after = Some(page.next_after_id);
            if !page.chunks.is_empty() {
                return Ok(ResponsePayload::Bytes(page));
            }
            match deadline {
                Some(deadline) if tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
                _ => return Ok(ResponsePayload::Bytes(page)),
            }
        }
    }

    async fn read_once(
        &self,
        port: &str,
        window: ReadWindow,
        limit: u32,
    ) -> Result<LinesPage, EngineError> {
        let mut page = self
            .with_storage(port, move |storage| {
                let total_lines = storage.line_count()?;
                let start = resolve_start(&window, storage)?;
                let lines = if let Some(since) = window.since_ns {
                    storage.read_lines_since(start, since, limit)?
                } else {
                    storage.read_lines(start, limit)?
                };
                let next_after_id = if let Some(line) = lines.last() {
                    line.id
                } else if let Some(after) = window.after_id {
                    after
                } else {
                    storage.last_id()?
                };
                let at_end = next_after_id >= storage.last_id()?;
                Ok((
                    LinesPage {
                        lines,
                        total_lines,
                        next_after_id,
                        open_line: None,
                    },
                    at_end,
                ))
            })
            .await?;
        // Read after the lines, so text that has just become a line is not
        // shown twice. A port that is not open has nothing in flight.
        if page.1 {
            page.0.open_line = self.port_manager.get_open_line(port).await.ok().flatten();
        }
        Ok(page.0)
    }

    async fn status(&self, port: &str) -> Result<ResponsePayload, EngineError> {
        let connection = self.port_manager.get_state(port).await?;
        let buffer = self.with_storage(port, SqliteStorage::get_stats).await?;
        Ok(ResponsePayload::Status {
            name: port.to_string(),
            state: connection,
            stats: buffer,
        })
    }

    async fn stats(&self, port: &str) -> Result<ResponsePayload, EngineError> {
        let stats = self.with_storage(port, SqliteStorage::get_stats).await?;
        Ok(ResponsePayload::Stats(stats))
    }

    async fn search(
        &self,
        port: &str,
        query: &str,
        mode: SearchMode,
        start_ns: Option<i64>,
        end_ns: Option<i64>,
        limit: Option<u32>,
    ) -> Result<ResponsePayload, EngineError> {
        let limit = limit
            .unwrap_or(DEFAULT_SEARCH_LIMIT)
            .clamp(1, MAX_SEARCH_LIMIT);
        let time_range = time_range(start_ns, end_ns);
        let query = query.to_string();

        // Compiling the regex before touching storage keeps the error message
        // about the pattern rather than about a background task.
        let regex = match mode {
            SearchMode::Regex => Some(regex::Regex::new(&query)?),
            SearchMode::Substring | SearchMode::Exact => None,
        };

        let outcome = self
            .with_storage(port, move |storage| match mode {
                SearchMode::Substring => {
                    storage
                        .search_substring(&query, time_range, limit)
                        .map(|results| SearchOutcome {
                            results,
                            truncated: false,
                        })
                }
                SearchMode::Exact => storage
                    .scan_filtered(1, time_range, limit, MAX_SEARCH_SCAN, &|line| {
                        line.payload == query
                    })
                    .map(|(results, truncated)| SearchOutcome { results, truncated }),
                SearchMode::Regex => {
                    let re = regex.expect("regex compiled for regex mode");
                    storage
                        .scan_filtered(1, time_range, limit, MAX_SEARCH_SCAN, &|line| {
                            re.is_match(&line.payload)
                        })
                        .map(|(results, truncated)| SearchOutcome { results, truncated })
                }
            })
            .await?;

        Ok(ResponsePayload::SearchResults(outcome))
    }

    async fn export(
        &self,
        port: &str,
        output_path: &str,
        file_format: Option<ExportFormat>,
        start_line: Option<i64>,
        end_line: Option<i64>,
    ) -> Result<ResponsePayload, EngineError> {
        let path = PathBuf::from(output_path);
        validate_output_path(&path)?;

        let format = file_format.unwrap_or_default();
        let start = start_line.unwrap_or(1);
        let end = end_line.unwrap_or(i64::MAX);
        if end < start {
            return Err(EngineError::invalid(format!(
                "end line {end} is before start line {start}"
            )));
        }

        // Page by page, with the storage free between pages and while the
        // file is written: a capture of any size neither has to fit into
        // memory nor keeps the port's reader from storing what arrives.
        let target = path.clone();
        let storage = self.storage(port).await?;
        let lines_exported = tokio::task::spawn_blocking(move || {
            let as_storage = |e: export::ExportError| match e {
                export::ExportError::Io(io) => StorageError::Io(io),
                other @ export::ExportError::UnknownFormat(_) => {
                    StorageError::Io(std::io::Error::other(other.to_string()))
                }
            };
            let file = std::fs::File::create(&target)?;
            let mut writer = std::io::BufWriter::new(file);
            export::write_header(&mut writer, format).map_err(as_storage)?;
            let mut next = start;
            let mut written: u64 = 0;
            while next <= end {
                let page = storage
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .read_lines(next, EXPORT_PAGE_LINES)?;
                let Some(last) = page.last() else { break };
                next = last.id.saturating_add(1);
                for line in page.iter().take_while(|line| line.id <= end) {
                    export::write_line(&mut writer, line, format).map_err(as_storage)?;
                    written += 1;
                }
            }
            std::io::Write::flush(&mut writer)?;
            Ok::<u64, StorageError>(written)
        })
        .await??;

        let absolute = std::fs::canonicalize(&path).unwrap_or(path);
        Ok(ResponsePayload::ExportSuccess {
            lines_exported,
            path: absolute.display().to_string(),
            file_format: format,
        })
    }

    async fn clear(&self, port: &str, archive: bool) -> Result<ResponsePayload, EngineError> {
        let archive_path = archive
            .then(|| paths::archive_path(self.archive_dir(), port, &paths::archive_timestamp()));
        let target = archive_path.clone();

        let lines_cleared = self
            .with_storage(port, move |storage| {
                let count = storage.line_count()?;
                storage.clear(target.as_deref())?;
                Ok(count)
            })
            .await?;
        // The raw log went with the capture, and the screen is drawn from
        // the same bytes: what the person deleted should not stay on it.
        if let Ok(terminal) = self.port_manager.get_terminal(port).await {
            terminal.reset();
        }

        Ok(ResponsePayload::ClearSuccess {
            lines_cleared,
            archive_path: archive_path.map(|p| p.display().to_string()),
        })
    }

    /// Carry out a deletion around a line. Split out of `execute` so the
    /// dispatcher stays inside the line budget.
    async fn execute_delete(
        &self,
        payload: RequestPayload,
    ) -> Result<ResponsePayload, EngineError> {
        let RequestPayload::DeleteLines {
            port,
            above,
            below,
            through,
            archive_current,
            dry_run,
        } = payload
        else {
            return Err(EngineError::Internal(format!(
                "{payload:?} is not a deletion"
            )));
        };
        let bound = line_bound(above, below)?;
        self.delete_lines(
            &port,
            bound,
            through,
            archive_current.unwrap_or(true),
            dry_run.unwrap_or(false),
        )
        .await
    }

    /// Delete the lines on one side of a line, with a copy of the buffer
    /// first unless `archive` is off, or only count them.
    ///
    /// A marker line records what was deleted, as the other changes to a
    /// capture are recorded, so that a reader of the capture finds the place.
    async fn delete_lines(
        &self,
        port: &str,
        bound: crate::storage::LineBound,
        through: Option<i64>,
        archive: bool,
        dry_run: bool,
    ) -> Result<ResponsePayload, EngineError> {
        if dry_run {
            let lines = self
                .with_storage(port, move |storage| storage.count_around(bound, through))
                .await?;
            return Ok(ResponsePayload::LinesDeleted {
                lines,
                archive_path: None,
                dry_run: true,
            });
        }
        let archive_path = archive
            .then(|| paths::archive_path(self.archive_dir(), port, &paths::archive_timestamp()));
        let target = archive_path.clone();
        let lines = self
            .with_storage(port, move |storage| {
                storage.delete_around(bound, through, target.as_deref())
            })
            .await?;
        // The screen is drawn from the raw log, and the deletion took its
        // share of that log: built anew, the screen and its scrollback no
        // longer show what was deleted. Without this a password deleted from
        // the capture stayed readable on the screen until the port closed.
        if let Ok(terminal) = self.port_manager.get_terminal(port).await {
            let chunks = self
                .with_storage(port, |storage| {
                    storage.raw_tail(crate::terminal::REPLAY_BYTES)
                })
                .await
                .unwrap_or_default();
            terminal.reset();
            terminal.replay(chunks.iter().map(Vec::as_slice));
        }
        if lines > 0 {
            let side = match bound {
                crate::storage::LineBound::Above(id) => format!("above line {id}"),
                crate::storage::LineBound::Below(id) => format!("below line {id}"),
            };
            self.log_to_buffer(port, &format!("━━━ {lines} LINES DELETED {side} ━━━"))
                .await;
        }
        Ok(ResponsePayload::LinesDeleted {
            lines,
            archive_path: archive_path.map(|p| p.display().to_string()),
            dry_run: false,
        })
    }

    // ------------------------------------------------------------ writing

    async fn write_data(
        &self,
        port: &str,
        data: &str,
        is_hex: bool,
        literal: bool,
    ) -> Result<ResponsePayload, EngineError> {
        let bytes = if is_hex || (!literal && crate::hex::has_prefix(data)) {
            crate::hex::decode(data)?
        } else {
            data.as_bytes().to_vec()
        };

        // A prompt without a line ending, such as `Password: `, is still the
        // open line and not yet in the capture. It is read before the write,
        // because the answer may close it.
        let secret = self
            .port_manager
            .get_open_line(port)
            .await
            .ok()
            .flatten()
            .is_some_and(|open| crate::send_history::asks_for_secret(&open.payload));

        let bytes_written = bytes.len();
        self.port_manager.write(port, bytes).await?;

        // Recorded for every transport, so the GUI history is complete no
        // matter which client sent the command.
        // It is kept without its line ending, as the windows keep what they
        // send, so that the same command is one entry however it was sent.
        let command = data.trim_end_matches(['\r', '\n']).to_string();
        if !command.is_empty()
            && !secret
            && let Ok(storage) = self.storage(port).await
        {
            tokio::task::spawn_blocking(move || {
                let guard = storage
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Err(e) = guard.append_send_history(&command) {
                    tracing::debug!(error = %e, "could not append send history");
                }
            })
            .await?;
        }

        Ok(ResponsePayload::WriteSuccess { bytes_written })
    }

    /// The screen of a port's terminal, once it differs from the generation
    /// the caller has, if it named one.
    async fn term_screen(
        &self,
        port: &str,
        view: crate::terminal::TermView,
    ) -> Result<ResponsePayload, EngineError> {
        let terminal = self.port_manager.get_terminal(port).await?;
        if let Some(seen) = view.after_generation {
            let wait = std::time::Duration::from_millis(
                view.wait_ms.unwrap_or(0).min(crate::terminal::MAX_WAIT_MS),
            );
            let mut changes = terminal.subscribe();
            // A generation the caller has not seen is new, whether it is
            // larger or, after a daemon restart, smaller.
            let _ = tokio::time::timeout(wait, changes.wait_for(|now| *now != seen)).await;
        }
        Ok(ResponsePayload::Terminal(terminal.snapshot(&view)))
    }

    async fn term_keys(
        &self,
        port: &str,
        client: &crate::terminal::TermClient,
        input: &[crate::terminal::TermInput],
        take: bool,
    ) -> Result<ResponsePayload, EngineError> {
        let terminal = self.port_manager.get_terminal(port).await?;
        let bytes = crate::terminal::encode_input(input, terminal.application_cursor())
            .map_err(EngineError::Invalid)?;
        terminal.claim(client, take)?;
        // Taken before the bytes leave, so a wait for "changed after this"
        // includes the echo.
        let generation = terminal.generation();
        let bytes_written = bytes.len();
        if !bytes.is_empty() {
            self.port_manager.write(port, bytes).await?;
        }
        Ok(ResponsePayload::TermKeysSent {
            bytes_written,
            generation,
            keyboard: terminal.keyboard(),
        })
    }

    async fn term_wait(
        &self,
        port: &str,
        until: &crate::terminal::TermWaitFor,
    ) -> Result<ResponsePayload, EngineError> {
        let terminal = self.port_manager.get_terminal(port).await?;
        let pattern = until
            .pattern
            .as_deref()
            .map(regex::Regex::new)
            .transpose()?;
        let deadline = tokio::time::Instant::now()
            + std::time::Duration::from_millis(until.timeout_ms.min(crate::terminal::MAX_WAIT_MS));
        let mut changes = terminal.subscribe();
        loop {
            changes.borrow_and_update();
            let screen = terminal.snapshot(&crate::terminal::TermView::default());
            if let Some(matched_text) = crate::terminal::matches(&screen, pattern.as_ref(), until) {
                return Ok(ResponsePayload::TermWaited {
                    matched: true,
                    matched_text,
                    screen,
                });
            }
            // Quiet is reached by time passing, not by a change, so the
            // wait also wakes when it would be reached.
            let quiet_in = until.quiet_ms.zip(screen.quiet_ms).map(|(want, have)| {
                std::time::Duration::from_millis(want.saturating_sub(have).max(1))
            });
            let wake = quiet_in.map_or(deadline, |d| deadline.min(tokio::time::Instant::now() + d));
            tokio::select! {
                alive = changes.changed() => {
                    if alive.is_err() {
                        return Err(PortManagerError::NotOpen(port.to_string()).into());
                    }
                }
                () = tokio::time::sleep_until(wake) => {}
            }
            if tokio::time::Instant::now() >= deadline {
                let screen = terminal.snapshot(&crate::terminal::TermView::default());
                let matched_text = crate::terminal::matches(&screen, pattern.as_ref(), until);
                return Ok(ResponsePayload::TermWaited {
                    matched: matched_text.is_some(),
                    matched_text: matched_text.flatten(),
                    screen,
                });
            }
        }
    }

    async fn send_break(
        &self,
        port: &str,
        duration_ms: Option<u64>,
    ) -> Result<ResponsePayload, EngineError> {
        let duration_ms = duration_ms.unwrap_or(DEFAULT_BREAK_MS).min(MAX_BREAK_MS);
        let handle = self.port_manager.get_serial_port(port).await?;

        // The break implementation is synchronous on the iPad USB transport.
        // Move the owned lock into the blocking task so cancellation cannot
        // release the port while the break is still asserted.
        let guard = Arc::clone(&handle).lock_owned().await;
        tokio::task::spawn_blocking(move || {
            #[cfg(target_os = "ios")]
            {
                guard.send_break(duration_ms)
            }
            #[cfg(not(target_os = "ios"))]
            {
                guard.set_break(true)?;
                std::thread::sleep(std::time::Duration::from_millis(duration_ms));
                guard.set_break(false)
            }
        })
        .await
        .map_err(|e| EngineError::Tool(format!("break task failed: {e}")))?
        .map_err(|e| EngineError::Tool(format!("failed to send serial break: {e}")))?;

        self.log_to_buffer(
            port,
            &format!("━━━ SERIAL BREAK ({duration_ms}ms) SENT ━━━"),
        )
        .await;

        Ok(ResponsePayload::BreakSuccess { duration_ms })
    }

    async fn set_signal(
        &self,
        port: &str,
        dtr: Option<bool>,
        rts: Option<bool>,
    ) -> Result<ResponsePayload, EngineError> {
        if dtr.is_none() && rts.is_none() {
            return Err(EngineError::invalid(
                "at least one of dtr or rts must be specified",
            ));
        }

        let handle = self.port_manager.get_serial_port(port).await?;
        let mut applied = Vec::new();

        let guard = handle.lock().await;
        if let Some(value) = dtr {
            guard
                .set_dtr(value)
                .map_err(|e| EngineError::Tool(format!("failed to set DTR: {e}")))?;
            applied.push(format!("DTR={}", level(value)));
        }
        if let Some(value) = rts {
            guard
                .set_rts(value)
                .map_err(|e| EngineError::Tool(format!("failed to set RTS: {e}")))?;
            applied.push(format!("RTS={}", level(value)));
        }
        drop(guard);

        Ok(ResponsePayload::SignalSuccess { applied })
    }

    async fn execute_macro(
        &self,
        port: &str,
        macro_name: &str,
    ) -> Result<ResponsePayload, EngineError> {
        let steps =
            self.config
                .macro_steps(macro_name)
                .ok_or_else(|| EngineError::UnknownMacro {
                    name: macro_name.to_string(),
                    available: self.config.available_macros().join(", "),
                })?;

        let handle = self.port_manager.get_serial_port(port).await?;
        let _claim = self.claim(port, "a macro")?;
        let mut executed = Vec::new();

        for step in steps {
            match step {
                MacroStep::Dtr { value } => {
                    let guard = handle.lock().await;
                    guard
                        .set_dtr(value)
                        .map_err(|e| EngineError::Tool(format!("DTR error: {e}")))?;
                    drop(guard);
                    executed.push(format!("DTR={}", level(value)));
                }
                MacroStep::Rts { value } => {
                    let guard = handle.lock().await;
                    guard
                        .set_rts(value)
                        .map_err(|e| EngineError::Tool(format!("RTS error: {e}")))?;
                    drop(guard);
                    executed.push(format!("RTS={}", level(value)));
                }
                MacroStep::Delay { ms } => {
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                    executed.push(format!("delay {ms}ms"));
                }
                MacroStep::Write { value } => {
                    // An unparseable step aborts the macro instead of silently
                    // sending nothing.
                    let bytes = if crate::hex::has_prefix(&value) {
                        crate::hex::decode(&value)?
                    } else {
                        value.as_bytes().to_vec()
                    };
                    let mut guard = handle.lock().await;
                    AsyncWriteExt::write_all(&mut *guard, &bytes)
                        .await
                        .map_err(|e| EngineError::Tool(format!("write error: {e}")))?;
                    drop(guard);
                    executed.push(format!("write {} bytes", bytes.len()));
                }
            }
        }

        self.log_to_buffer(
            port,
            &format!(
                "━━━ MACRO '{macro_name}' executed ({}) ━━━",
                executed.join(" → ")
            ),
        )
        .await;

        Ok(ResponsePayload::MacroSuccess {
            executed_steps: executed,
        })
    }

    // ------------------------------------------------------------ transfers

    async fn send_file(
        &self,
        port: &str,
        file_path: &str,
        protocol: FileTransferProtocol,
    ) -> Result<ResponsePayload, EngineError> {
        let path = Path::new(file_path);
        let file_name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("file.bin")
            .to_string();

        // The port first: a request for a port that is not open should not
        // read a file at all.
        let handle = self.port_manager.get_serial_port(port).await?;
        let _claim = self.claim(port, "a file transfer")?;

        let size = tokio::fs::metadata(file_path)
            .await
            .map_err(|e| EngineError::io(file_path, e))?;
        if !size.is_file() {
            return Err(EngineError::invalid(format!(
                "'{file_path}' is not a regular file"
            )));
        }
        if size.len() > MAX_SEND_FILE_BYTES {
            return Err(EngineError::invalid(format!(
                "'{file_path}' is {} bytes; the largest file that can be sent is {} bytes",
                size.len(),
                MAX_SEND_FILE_BYTES
            )));
        }
        let data = tokio::fs::read(file_path)
            .await
            .map_err(|e| EngineError::io(file_path, e))?;

        let mut guard = handle.lock().await;
        let bytes = crate::modem::send(&mut *guard, protocol, &file_name, &data)
            .await
            .map_err(EngineError::Transfer);
        drop(guard);
        let bytes_transferred = u64::try_from(bytes?).unwrap_or(u64::MAX);

        self.log_to_buffer(
            port,
            &format!(
                "━━━ TRANSFER SEND {protocol:?} '{file_name}' ({bytes_transferred} bytes) → OK ━━━"
            ),
        )
        .await;

        Ok(ResponsePayload::TransferSuccess {
            bytes_transferred,
            file_name,
            protocol,
            path: Some(path.display().to_string()),
        })
    }

    async fn receive_file(
        &self,
        port: &str,
        output_dir: &str,
        protocol: FileTransferProtocol,
    ) -> Result<ResponsePayload, EngineError> {
        let handle = self.port_manager.get_serial_port(port).await?;
        let _claim = self.claim(port, "a file transfer")?;
        let mut guard = handle.lock().await;
        let received = crate::modem::receive(&mut *guard, protocol)
            .await
            .map_err(EngineError::Transfer);
        drop(guard);
        let (file_name, data) = received?;

        let out_path = write_received_file(Path::new(output_dir), &file_name, &data).await?;

        let bytes_transferred = u64::try_from(data.len()).unwrap_or(u64::MAX);
        self.log_to_buffer(
            port,
            &format!(
                "━━━ TRANSFER RECV {protocol:?} '{file_name}' ({bytes_transferred} bytes) → OK ━━━"
            ),
        )
        .await;

        Ok(ResponsePayload::TransferSuccess {
            bytes_transferred,
            file_name,
            protocol,
            path: Some(out_path.display().to_string()),
        })
    }

    // ------------------------------------------------------------- rest

    /// Carry out one of the three switch requests.
    ///
    /// Grouped into one arm so `execute` stays inside the line budget rather
    /// than growing a third of its length for a transport that is one listener.
    #[cfg(feature = "rest")]
    fn execute_rest(&self, payload: RequestPayload) -> Result<ResponsePayload, EngineError> {
        match payload {
            RequestPayload::RestStatus => Ok(ResponsePayload::RestState(self.rest_state())),
            RequestPayload::RestEnable {
                bind,
                port,
                token,
                tls_cert,
                tls_key,
            } => self.rest_enable(bind, port, token, tls_cert, tls_key),
            RequestPayload::RestDisable => Ok(ResponsePayload::RestState(self.rest_disable())),
            other => Err(EngineError::Internal(format!(
                "{other:?} is not a switch request"
            ))),
        }
    }

    /// How many engines share this daemon's listener state.
    ///
    /// Test-only, and the only honest way to see whether a stream that lost
    /// its client let go: every clone of the engine, including the one a
    /// streaming response holds, counts here.
    #[cfg(all(test, feature = "rest"))]
    pub(crate) fn shared_handles(&self) -> usize {
        Arc::strong_count(&self.rest)
    }

    /// What the daemon reports about its HTTP interface.
    #[cfg(feature = "rest")]
    fn rest_state(&self) -> crate::protocol::RestState {
        self.rest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .state()
    }

    /// Start the HTTP interface, binding before this returns.
    ///
    /// The bind is part of answering the request, so a caller learns in the
    /// same reply whether the port was there. A failure is an error rather
    /// than a state with a reason, because the caller asked for something and
    /// did not get it; the reason is also kept, so a surface polling the state
    /// afterwards still shows why.
    ///
    /// TLS paths in the request replace the configured pair as a pair: a
    /// request naming one of them is checked as it stands rather than
    /// completed from the file, so the refusal names what the caller sent. A
    /// request naming neither, which is what the window and the terminal
    /// send, falls back to the configuration file.
    #[cfg(feature = "rest")]
    fn rest_enable(
        &self,
        bind: Option<String>,
        port: Option<u16>,
        token: Option<String>,
        tls_cert: Option<std::path::PathBuf>,
        tls_key: Option<std::path::PathBuf>,
    ) -> Result<ResponsePayload, EngineError> {
        let mut config = self.config.rest.clone();
        if let Some(bind) = bind {
            config.bind = bind;
        }
        if let Some(port) = port {
            config.port = port;
        }
        if token.is_some() {
            config.token = token;
        }
        if tls_cert.is_some() || tls_key.is_some() {
            config.tls_cert = tls_cert;
            config.tls_key = tls_key;
        }

        let mut server = self
            .rest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        server
            .enable(&config, self)
            .map(ResponsePayload::RestState)
            .map_err(EngineError::Rest)
    }

    /// Stop the HTTP interface.
    #[cfg(feature = "rest")]
    fn rest_disable(&self) -> crate::protocol::RestState {
        self.rest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .disable()
    }

    /// Start the interface if the configuration asks for it.
    ///
    /// A failed bind here does not take the daemon with it. The daemon exists
    /// to hold serial ports, and refusing to start because an HTTP port was
    /// taken would lose that for a feature the user may not even be using. The
    /// reason is logged and kept in the state, so the surfaces show it.
    #[cfg(feature = "rest")]
    pub fn rest_autostart(&self) {
        if !self.config.rest.enabled {
            return;
        }
        let config = self.config.rest.clone();
        let mut server = self
            .rest
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match server.enable(&config, self) {
            Ok(state) => tracing::info!(url = %state.url(), "the HTTP interface is listening"),
            Err(reason) => {
                tracing::warn!(%reason, "the HTTP interface did not start; the daemon continues");
            }
        }
    }

    // ------------------------------------------------------------ esp

    /// Carry out one of the four ESP operations.
    ///
    /// Split out of `execute` so the dispatcher stays inside the line budget.
    /// The four share the release-and-reopen dance in `esp_operation`; what
    /// differs is the command and the marker written into the buffer.
    #[cfg(feature = "esp")]
    async fn execute_esp(&self, payload: RequestPayload) -> Result<ResponsePayload, EngineError> {
        match payload {
            RequestPayload::EspFlash {
                port,
                firmware_path,
                baud,
                reset,
                layout,
            } => {
                let log = format!("FLASH {firmware_path}");
                self.esp_operation(&port, Some(log), |port| async move {
                    crate::esp::flash(&port, &firmware_path, baud, reset, &layout).await
                })
                .await
            }
            RequestPayload::EspInfo { port, reset } => {
                self.esp_operation(&port, None, |port| async move {
                    crate::esp::board_info(&port, reset).await
                })
                .await
            }
            RequestPayload::EspErase { port, reset } => {
                self.esp_operation(&port, Some("ERASE FLASH".to_string()), |port| async move {
                    crate::esp::erase_flash(&port, reset).await
                })
                .await
            }
            RequestPayload::EspWriteBin {
                port,
                file_path,
                address,
                reset,
            } => {
                let log = format!("WRITE-BIN {file_path} @ {address}");
                self.esp_operation(&port, Some(log), |port| async move {
                    crate::esp::write_bin(&port, &file_path, &address, reset).await
                })
                .await
            }
            RequestPayload::EspReadFlash {
                port,
                file_path,
                address,
                length,
                baud,
                reset,
            } => {
                let log = format!("READ-FLASH {file_path}");
                self.esp_operation(&port, Some(log), |port| async move {
                    crate::esp::read_flash(
                        &port,
                        &file_path,
                        address.as_deref(),
                        length.as_deref(),
                        baud,
                        reset,
                    )
                    .await
                })
                .await
            }
            other => Err(EngineError::Internal(format!(
                "{other:?} is not an ESP operation"
            ))),
        }
    }

    /// Flash firmware while reporting the tool's output line by line.
    ///
    /// The same operation as [`RequestPayload::EspFlash`], down to releasing
    /// the port and reopening it afterwards; the difference is that the tool's
    /// lines go to `progress` while it runs. The HTTP interface needs that: a
    /// flash takes tens of seconds, and a caller that hears nothing until the
    /// end cannot tell a working flash from a hung one.
    ///
    /// The sender is taken by value and dropped when this returns, so a reader
    /// of the other end sees the channel close exactly when the tool is done.
    ///
    /// # Errors
    /// Returns an error when espflash is missing or the tool fails.
    #[cfg(all(feature = "esp", feature = "rest"))]
    pub async fn esp_flash_reporting(
        &self,
        port: String,
        firmware_path: String,
        baud: Option<u32>,
        reset: crate::protocol::EspResetBefore,
        layout: crate::protocol::EspFlashLayout,
        progress: crate::esp::Progress,
    ) -> Result<ResponsePayload, EngineError> {
        let log = format!("FLASH {firmware_path}");
        self.esp_operation(&port, Some(log), |port| async move {
            crate::esp::flash_with_progress(
                &port,
                &firmware_path,
                baud,
                reset,
                &layout,
                Some(&progress),
            )
            .await
        })
        .await
    }

    /// Run an espflash operation with the port temporarily released.
    ///
    /// The availability check, the release, the reopen and the buffer note used
    /// to be repeated for every ESP command.
    #[cfg(feature = "esp")]
    async fn esp_operation<F, Fut>(
        &self,
        port: &str,
        log: Option<String>,
        op: F,
    ) -> Result<ResponsePayload, EngineError>
    where
        F: FnOnce(String) -> Fut,
        Fut: std::future::Future<Output = Result<String, String>>,
    {
        let _claim = self.claim(port, "a chip operation")?;
        // Read the identity while the port is still there: a chip that
        // restarts can come back on another path.
        let watch = crate::esp::watch(port).await;
        let reopen = self.release_port(port).await;
        let mut result = op(port.to_string()).await;
        if let Some(config) = reopen {
            result = self.reopen_after_esp(port, &watch, config, result).await;
        }

        if let Some(log) = log {
            let status = if result.is_ok() { "OK" } else { "FAILED" };
            self.log_to_buffer(port, &format!("━━━ {log} → {status} ━━━"))
                .await;
        }

        result
            .map(ResponsePayload::EspSuccess)
            .map_err(EngineError::Tool)
    }

    /// Reopen the port an ESP operation released, where the device is now.
    ///
    /// The tool's own answer stays; the caller learns in addition what became
    /// of the port, which nothing else would tell it.
    #[cfg(feature = "esp")]
    async fn reopen_after_esp(
        &self,
        port: &str,
        watch: &crate::esp::Watch,
        config: PortConfig,
        result: Result<String, String>,
    ) -> Result<String, String> {
        let (target, moved) = match crate::esp::wait_for_port(port, watch).await {
            crate::esp::Located::MovedTo(path) => (path.clone(), Some(path)),
            crate::esp::Located::Ambiguous => {
                let note = format!(
                    "{port} is gone and more than one device carries its USB identity, so \
                     devserial did not guess which one to open. Connect it again to continue."
                );
                return with_note(result, &note);
            }
            crate::esp::Located::Here | crate::esp::Located::Missing => (port.to_string(), None),
        };
        let recorded = config.clone();
        match self.reopen_port(&target, config).await {
            Err(reason) => {
                let note = format!(
                    "devserial could not open {target} again: {reason}. Connect it again to continue."
                );
                with_note(result, &note)
            }
            Ok(()) => match moved {
                Some(path) => {
                    // The record follows the device. It kept the old path, so
                    // the next start waited for a device that is gone, and
                    // the port it now is was not reopened.
                    if let Ok(db) = self.state_db.lock()
                        && let Err(e) = db
                            .port_closed(port)
                            .and_then(|()| db.port_opened(&path, &recorded))
                    {
                        tracing::warn!(port = %path, error = %e, "could not persist the new path");
                    }
                    with_note(
                        result,
                        &format!(
                            "{port} is gone; the device now appears as {path}, and devserial opened it there."
                        ),
                    )
                }
                None => result,
            },
        }
    }

    /// Close a managed port so an external tool can use it.
    #[cfg(feature = "esp")]
    async fn release_port(&self, port: &str) -> Option<PortConfig> {
        if self.port_manager.get_state(port).await.is_err() {
            return None;
        }
        match self.port_manager.close_with_config(port).await {
            Ok(config) => {
                tracing::info!(port = %port, "released port for external tool");
                Some(config)
            }
            Err(e) => {
                tracing::warn!(port = %port, error = %e, "could not release port");
                None
            }
        }
    }

    /// Reopen a port previously released by [`Self::release_port`].
    #[cfg(feature = "esp")]
    async fn reopen_port(&self, port: &str, config: PortConfig) -> Result<(), String> {
        tokio::time::sleep(ESP_REOPEN_DELAY).await;
        self.port_manager
            .open_serial(port.to_string(), config, self.data_dir().to_path_buf())
            .await
            .inspect(|()| tracing::info!(port = %port, "reopened port"))
            .map_err(|e| {
                tracing::warn!(port = %port, error = %e, "failed to reopen port");
                e.to_string()
            })
    }

    /// Insert an informational message or event marker into a port's buffer.
    pub async fn log_to_buffer(&self, port: &str, message: &str) {
        let Ok(storage) = self.storage(port).await else {
            return;
        };
        let message = message.to_string();
        let task = tokio::task::spawn_blocking(move || {
            let guard = storage
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let now = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
            guard.insert_lines(&[(now, &message)])
        });
        if let Ok(Err(e)) = task.await {
            tracing::debug!(error = %e, "could not write buffer marker");
        }
    }
}

/// Serial ports the operating system reports, one entry per physical device.
#[must_use]
pub fn hardware_ports() -> Vec<String> {
    crate::demo::with_demo(crate::port_manager::available_ports())
}

const fn level(value: bool) -> &'static str {
    if value { "ASSERTED" } else { "RELEASED" }
}

fn time_range(start_ns: Option<i64>, end_ns: Option<i64>) -> Option<TimeRange> {
    match (start_ns, end_ns) {
        (None, None) => None,
        (start, end) => Some(TimeRange {
            start_ns: start.unwrap_or(0),
            end_ns: end.unwrap_or(i64::MAX),
        }),
    }
}

/// Translate a read window into a first line id.
fn resolve_start(window: &ReadWindow, storage: &SqliteStorage) -> Result<i64, StorageError> {
    if let Some(tail) = window.tail {
        return storage.start_id_from_end(u64::from(tail));
    }
    if let Some(after) = window.after_id {
        return Ok(after.saturating_add(1).max(1));
    }
    match window.start_id {
        Some(start) if start < 0 => storage.start_id_from_end(start.unsigned_abs()),
        Some(start) => Ok(start.max(1)),
        None => Ok(1),
    }
}

/// Reject output paths that escape upwards or point at a missing directory.
fn validate_output_path(path: &Path) -> Result<(), EngineError> {
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(EngineError::invalid(
            "output path must not contain '..' components",
        ));
    }
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
        && !parent.exists()
    {
        return Err(EngineError::invalid(format!(
            "parent directory does not exist: {}",
            parent.display()
        )));
    }
    Ok(())
}

/// The side of a line a deletion takes: exactly one of the two is given.
fn line_bound(
    above: Option<i64>,
    below: Option<i64>,
) -> Result<crate::storage::LineBound, EngineError> {
    match (above, below) {
        (Some(id), None) => Ok(crate::storage::LineBound::Above(id)),
        (None, Some(id)) => Ok(crate::storage::LineBound::Below(id)),
        _ => Err(EngineError::Invalid(
            "give exactly one of `above` and `below`".to_string(),
        )),
    }
}

/// Write a received file only under the caller's chosen directory.
///
/// The sender controls the protocol filename. `create_new` also prevents an
/// existing file or symlink with that name from being overwritten.
async fn write_received_file(
    dir: &Path,
    file_name: &str,
    data: &[u8],
) -> Result<PathBuf, EngineError> {
    use tokio::io::AsyncWriteExt as _;

    let name = Path::new(file_name);
    let mut components = name.components();
    if !matches!(components.next(), Some(std::path::Component::Normal(_)))
        || components.next().is_some()
    {
        return Err(EngineError::invalid(
            "received filename must be a single file name without directories",
        ));
    }

    tokio::fs::create_dir_all(dir)
        .await
        .map_err(|e| EngineError::io(dir, e))?;
    // A name that is taken gets a number, ` (1)` before the extension, as
    // the Finder and Explorer do. Refusing it threw away a transfer that had
    // already finished, which the sender cannot always repeat.
    let stem = name
        .file_stem()
        .map_or_else(String::new, |s| s.to_string_lossy().into_owned());
    let extension = name
        .extension()
        .map(|e| format!(".{}", e.to_string_lossy()));
    let mut attempt = 0_u32;
    let (out_path, mut file) = loop {
        let candidate = if attempt == 0 {
            dir.join(name)
        } else {
            dir.join(format!(
                "{stem} ({attempt}){}",
                extension.as_deref().unwrap_or_default()
            ))
        };
        match tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&candidate)
            .await
        {
            Ok(file) => break (candidate, file),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && attempt < 999 => {
                attempt += 1;
            }
            Err(e) => return Err(EngineError::io(&candidate, e)),
        }
    };
    file.write_all(data)
        .await
        .map_err(|e| EngineError::io(&out_path, e))?;
    file.flush()
        .await
        .map_err(|e| EngineError::io(&out_path, e))?;
    Ok(out_path)
}

/// Convenience alias used by transports that need a plain string error.
impl From<EngineError> for String {
    fn from(value: EngineError) -> Self {
        value.to_string()
    }
}

/// Read a `StoredLine` list as plain payload strings.
#[must_use]
pub fn payloads(lines: &[StoredLine]) -> Vec<&str> {
    lines.iter().map(|l| l.payload.as_str()).collect()
}

/// Add a note to what a tool answered, on success and on failure alike.
#[cfg(feature = "esp")]
fn with_note(result: Result<String, String>, note: &str) -> Result<String, String> {
    match result {
        Ok(output) => Ok(format!("{output}\n\n{note}")),
        Err(message) => Err(format!("{message}\n\n{note}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::PortSettings;
    use crate::serial_params::Parity;
    use crate::testutil::mock_serial::mock_serial;

    /// An engine whose HTTP interface is configured but not started.
    #[cfg(feature = "rest")]
    fn engine_with_rest(rest: crate::config::RestConfig) -> (CommandEngine, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.global.data_dir = dir.path().to_path_buf();
        config.global.archive_dir = dir.path().join("archive");
        config.rest = rest;
        let pm = PortManagerHandle::new();
        let state_db = Arc::new(Mutex::new(StateDb::open_memory().unwrap()));
        let engine = CommandEngine::new(pm, state_db, Arc::new(config));
        (engine, dir)
    }

    #[cfg(feature = "rest")]
    fn rest_config(bind: &str, port: u16, enabled: bool) -> crate::config::RestConfig {
        crate::config::RestConfig {
            enabled,
            bind: bind.to_string(),
            port,
            token: None,
            tls_cert: None,
            tls_key: None,
        }
    }

    fn make_test_engine() -> (CommandEngine, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.global.data_dir = dir.path().to_path_buf();
        config.global.archive_dir = dir.path().join("archive");
        let pm = PortManagerHandle::new();
        let state_db = Arc::new(Mutex::new(StateDb::open_memory().unwrap()));
        let engine = CommandEngine::new(pm, state_db, Arc::new(config));
        (engine, dir)
    }

    async fn open_mock(
        engine: &CommandEngine,
        name: &str,
    ) -> crate::testutil::mock_serial::MockSerialControl {
        let (mock, ctrl) = mock_serial(4096);
        let storage = Arc::new(Mutex::new(SqliteStorage::open_memory().unwrap()));
        engine
            .port_manager()
            .open(name.into(), mock, PortConfig::default(), storage)
            .await
            .unwrap();
        ctrl
    }

    /// The answer to an open `Password: ` prompt is written to the device
    /// but kept out of the send history; the next command is recorded.
    #[tokio::test]
    async fn the_answer_to_an_open_password_prompt_is_not_recorded() {
        let (engine, _dir) = make_test_engine();
        let (mock, ctrl) = mock_serial(4096);
        let storage = Arc::new(Mutex::new(SqliteStorage::open_memory().unwrap()));
        engine
            .port_manager()
            .open_with_writer(
                "mock_secret".into(),
                mock,
                ctrl.writer(),
                PortConfig::default(),
                storage,
            )
            .await
            .unwrap();
        let write = |data: &str| {
            engine.execute(RequestPayload::WriteData {
                port: "mock_secret".into(),
                data: format!("{data}\r\n"),
                is_hex: false,
                literal: false,
            })
        };
        ctrl.feed_data(b"board login: ").await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        write("root").await.unwrap();
        ctrl.feed_data(b"root\r\nPassword: ").await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        write("hunter2").await.unwrap();
        ctrl.feed_data(b"\r\nroot@board:~# ").await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        write("uptime").await.unwrap();

        let storage = engine.storage("mock_secret").await.unwrap();
        let history = storage.lock().unwrap().load_send_history(10).unwrap();
        assert_eq!(history, ["root", "uptime"]);
    }

    #[tokio::test]
    async fn a_read_at_the_end_carries_the_open_line() {
        let (engine, _dir) = make_test_engine();
        let ctrl = open_mock(&engine, "mock_open").await;
        ctrl.feed_data(b"MikroTik\nPassword: ").await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let read = |window: ReadWindow| {
            engine.execute(RequestPayload::ReadLines {
                port: "mock_open".into(),
                window,
            })
        };
        let ResponsePayload::Lines(page) = read(ReadWindow::default()).await.unwrap() else {
            panic!("expected Lines");
        };
        assert_eq!(payloads(&page.lines), ["MikroTik"]);
        assert_eq!(page.open_line.expect("open").payload, "Password: ");

        // A page that stops before the end has nothing to say about it.
        ctrl.feed_data(b"\nsecond\nthird\nmore").await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let ResponsePayload::Lines(page) = read(ReadWindow {
            start_id: Some(1),
            limit: Some(2),
            ..ReadWindow::default()
        })
        .await
        .unwrap() else {
            panic!("expected Lines");
        };
        assert_eq!(page.open_line, None);

        let ResponsePayload::OpenLine(Some(open)) = engine
            .execute(RequestPayload::GetOpenLine {
                port: "mock_open".into(),
            })
            .await
            .unwrap()
        else {
            panic!("expected an open line");
        };
        assert_eq!(open.payload, "more");
    }

    #[tokio::test]
    async fn waiting_ends_when_the_open_line_changes() {
        let (engine, _dir) = make_test_engine();
        let ctrl = open_mock(&engine, "mock_wait").await;
        ctrl.feed_data(b"Login: ").await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        let typing = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            ctrl.feed_data(b"ad").await;
            ctrl
        });
        let started = std::time::Instant::now();
        let ResponsePayload::Lines(page) = engine
            .execute(RequestPayload::ReadLines {
                port: "mock_wait".into(),
                window: ReadWindow {
                    after_id: Some(0),
                    wait_ms: Some(5000),
                    ..ReadWindow::default()
                },
            })
            .await
            .unwrap()
        else {
            panic!("expected Lines");
        };
        assert!(
            started.elapsed() < std::time::Duration::from_secs(2),
            "the echo ended the wait"
        );
        assert_eq!(page.lines, []);
        assert_eq!(page.open_line.expect("open").payload, "Login: ad");
        drop(typing.await);
    }

    #[tokio::test]
    async fn test_engine_ping_and_list() {
        let (engine, _dir) = make_test_engine();
        let resp = engine.execute(RequestPayload::Ping).await.unwrap();
        assert_eq!(resp, ResponsePayload::Pong);
        // #115: the daemon says which build it is.
        assert_eq!(
            engine.execute(RequestPayload::Identify).await.unwrap(),
            ResponsePayload::Identity(crate::identity::BuildIdentity::current())
        );

        let list_resp = engine.execute(RequestPayload::ListPorts).await.unwrap();
        assert_eq!(list_resp, ResponsePayload::PortList(vec![]));
    }

    #[tokio::test]
    async fn test_engine_mock_port_lifecycle() {
        let (engine, _dir) = make_test_engine();
        let ctrl = open_mock(&engine, "mock1").await;

        let list = engine.execute(RequestPayload::ListPorts).await.unwrap();
        let ResponsePayload::PortList(ports) = list else {
            panic!("expected PortList");
        };
        assert_eq!(ports.len(), 1);
        assert_eq!(ports[0].name, "mock1");

        ctrl.feed_lines(&["line 1", "line 2", "line 3"]).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let read = engine
            .execute(RequestPayload::ReadLines {
                port: "mock1".into(),
                window: ReadWindow {
                    start_id: Some(1),
                    limit: Some(10),
                    ..ReadWindow::default()
                },
            })
            .await
            .unwrap();
        let ResponsePayload::Lines(page) = read else {
            panic!("expected Lines");
        };
        assert_eq!(page.lines.len(), 3);
        assert_eq!(page.total_lines, 3);
        assert_eq!(page.next_after_id, 3);
        assert_eq!(page.lines[0].payload, "line 1");

        let search = engine
            .execute(RequestPayload::Search {
                port: "mock1".into(),
                query: "line 2".into(),
                mode: SearchMode::Substring,
                start_ns: None,
                end_ns: None,
                limit: Some(10),
            })
            .await
            .unwrap();
        let ResponsePayload::SearchResults(outcome) = search else {
            panic!("expected SearchResults");
        };
        assert_eq!(outcome.results.len(), 1);
        assert!(!outcome.truncated);

        let stats = engine
            .execute(RequestPayload::GetStats {
                port: "mock1".into(),
            })
            .await
            .unwrap();
        let ResponsePayload::Stats(stats) = stats else {
            panic!("expected Stats");
        };
        assert_eq!(stats.total_lines, 3);

        let closed = engine
            .execute(RequestPayload::ClosePort {
                name: "mock1".into(),
            })
            .await
            .unwrap();
        assert_eq!(
            closed,
            ResponsePayload::PortClosed {
                name: "mock1".into()
            }
        );
    }

    #[tokio::test]
    async fn tail_and_after_id_agree_on_the_same_lines() {
        let (engine, _dir) = make_test_engine();
        let ctrl = open_mock(&engine, "p").await;
        ctrl.feed_lines(&["a", "b", "c", "d", "e"]).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let tail = engine
            .execute(RequestPayload::ReadLines {
                port: "p".into(),
                window: ReadWindow {
                    tail: Some(2),
                    ..ReadWindow::default()
                },
            })
            .await
            .unwrap();
        let ResponsePayload::Lines(page) = tail else {
            panic!()
        };
        assert_eq!(
            page.lines
                .iter()
                .map(|l| l.payload.as_str())
                .collect::<Vec<_>>(),
            vec!["d", "e"]
        );

        let after = engine
            .execute(RequestPayload::ReadLines {
                port: "p".into(),
                window: ReadWindow {
                    after_id: Some(3),
                    ..ReadWindow::default()
                },
            })
            .await
            .unwrap();
        let ResponsePayload::Lines(page) = after else {
            panic!()
        };
        assert_eq!(
            page.lines
                .iter()
                .map(|l| l.payload.as_str())
                .collect::<Vec<_>>(),
            vec!["d", "e"]
        );
    }

    #[tokio::test]
    async fn negative_start_counts_from_the_end() {
        let (engine, _dir) = make_test_engine();
        let ctrl = open_mock(&engine, "p").await;
        ctrl.feed_lines(&["a", "b", "c"]).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let resp = engine
            .execute(RequestPayload::ReadLines {
                port: "p".into(),
                window: ReadWindow {
                    start_id: Some(-1),
                    ..ReadWindow::default()
                },
            })
            .await
            .unwrap();
        let ResponsePayload::Lines(page) = resp else {
            panic!()
        };
        assert_eq!(page.lines.len(), 1);
        assert_eq!(page.lines[0].payload, "c");
    }

    #[tokio::test]
    async fn retained_buffer_tail_and_negative_start_use_retained_positions() {
        let (engine, _dir) = make_test_engine();
        let ctrl = open_mock(&engine, "p").await;
        ctrl.feed_lines(&["a", "b", "c", "d", "e"]).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        engine
            .with_storage("p", |storage| storage.trim_lines(2))
            .await
            .unwrap();

        for window in [
            ReadWindow {
                tail: Some(1),
                ..ReadWindow::default()
            },
            ReadWindow {
                start_id: Some(-1),
                ..ReadWindow::default()
            },
        ] {
            let ResponsePayload::Lines(page) = engine
                .execute(RequestPayload::ReadLines {
                    port: "p".into(),
                    window,
                })
                .await
                .unwrap()
            else {
                panic!("expected lines");
            };
            assert_eq!(page.lines.len(), 1);
            assert_eq!(page.lines[0].payload, "e");
        }
    }

    #[tokio::test]
    async fn timestamp_and_id_cursor_advance_together() {
        let (engine, _dir) = make_test_engine();
        let ctrl = open_mock(&engine, "p").await;
        ctrl.feed_lines(&["a", "b", "c"]).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let ResponsePayload::Lines(first) = engine
            .execute(RequestPayload::ReadLines {
                port: "p".into(),
                window: ReadWindow {
                    since_ns: Some(i64::MIN),
                    limit: Some(1),
                    ..ReadWindow::default()
                },
            })
            .await
            .unwrap()
        else {
            panic!("expected lines");
        };
        assert_eq!(first.lines.len(), 1);

        let ResponsePayload::Lines(second) = engine
            .execute(RequestPayload::ReadLines {
                port: "p".into(),
                window: ReadWindow {
                    since_ns: Some(i64::MIN),
                    after_id: Some(first.next_after_id),
                    limit: Some(1),
                    ..ReadWindow::default()
                },
            })
            .await
            .unwrap()
        else {
            panic!("expected lines");
        };
        assert_eq!(second.lines.len(), 1);
        assert_eq!(second.lines[0].payload, "b");
    }

    #[tokio::test]
    async fn regex_search_finds_matches_beyond_the_first_page() {
        let (engine, _dir) = make_test_engine();
        let ctrl = open_mock(&engine, "p").await;
        let mut lines: Vec<String> = (0..2000).map(|i| format!("noise {i}")).collect();
        lines.push("NEEDLE 4711".into());
        let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
        ctrl.feed_lines(&refs).await;
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;

        let resp = engine
            .execute(RequestPayload::Search {
                port: "p".into(),
                query: "^NEEDLE".into(),
                mode: SearchMode::Regex,
                start_ns: None,
                end_ns: None,
                limit: Some(10),
            })
            .await
            .unwrap();
        let ResponsePayload::SearchResults(outcome) = resp else {
            panic!()
        };
        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].payload, "NEEDLE 4711");
    }

    #[tokio::test]
    async fn exact_search_does_not_match_substrings() {
        let (engine, _dir) = make_test_engine();
        let ctrl = open_mock(&engine, "p").await;
        ctrl.feed_lines(&["ok", "ok and more"]).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let resp = engine
            .execute(RequestPayload::Search {
                port: "p".into(),
                query: "ok".into(),
                mode: SearchMode::Exact,
                start_ns: None,
                end_ns: None,
                limit: None,
            })
            .await
            .unwrap();
        let ResponsePayload::SearchResults(outcome) = resp else {
            panic!()
        };
        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].payload, "ok");
    }

    #[tokio::test]
    async fn invalid_regex_is_reported_as_such() {
        let (engine, _dir) = make_test_engine();
        let _ctrl = open_mock(&engine, "p").await;
        let err = engine
            .execute(RequestPayload::Search {
                port: "p".into(),
                query: "[unclosed".into(),
                mode: SearchMode::Regex,
                start_ns: None,
                end_ns: None,
                limit: None,
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid regex"));
    }

    #[tokio::test]
    async fn export_writes_the_shared_format() {
        let (engine, dir) = make_test_engine();
        let ctrl = open_mock(&engine, "p").await;
        ctrl.feed_lines(&["hello"]).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let out = dir.path().join("out.csv");
        let resp = engine
            .execute(RequestPayload::Export {
                port: "p".into(),
                output_path: out.display().to_string(),
                file_format: Some(ExportFormat::Csv),
                start_line: None,
                end_line: None,
            })
            .await
            .unwrap();
        let ResponsePayload::ExportSuccess { lines_exported, .. } = resp else {
            panic!()
        };
        assert_eq!(lines_exported, 1);

        let content = std::fs::read_to_string(&out).unwrap();
        assert!(content.starts_with("id,timestamp,timestamp_ns,payload\n"));
        assert!(content.contains("\"hello\""));
    }

    #[tokio::test]
    async fn export_rejects_parent_traversal() {
        let (engine, _dir) = make_test_engine();
        let _ctrl = open_mock(&engine, "p").await;
        let err = engine
            .execute(RequestPayload::Export {
                port: "p".into(),
                output_path: "../escape.txt".into(),
                file_format: None,
                start_line: None,
                end_line: None,
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains(".."));
    }

    #[tokio::test]
    async fn clear_archives_into_the_configured_directory() {
        let (engine, dir) = make_test_engine();
        let ctrl = open_mock(&engine, "p").await;
        ctrl.feed_lines(&["one"]).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        let resp = engine
            .execute(RequestPayload::Clear {
                port: "p".into(),
                archive_current: Some(true),
            })
            .await
            .unwrap();
        let ResponsePayload::ClearSuccess {
            lines_cleared,
            archive_path,
        } = resp
        else {
            panic!()
        };
        assert_eq!(lines_cleared, 1);
        let archive = archive_path.expect("archive path");
        assert!(
            archive.starts_with(dir.path().join("archive").to_str().unwrap()),
            "archive {archive} must sit in the configured archive dir"
        );
    }

    /// Deleting around a line: a dry run only counts, a real run keeps a copy
    /// unless told not to, leaves the line and the other side, and records
    /// itself with one marker line.
    #[tokio::test]
    async fn lines_can_be_deleted_around_one_line() {
        let (engine, dir) = make_test_engine();
        let ctrl = open_mock(&engine, "p").await;
        ctrl.feed_lines(&["one", "two", "three", "four", "five"])
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let delete = |above, below, archive, dry_run| RequestPayload::DeleteLines {
            port: "p".into(),
            above,
            below,
            through: None,
            archive_current: archive,
            dry_run,
        };

        // A dry run counts and changes nothing.
        let ResponsePayload::LinesDeleted { lines, dry_run, .. } = engine
            .execute(delete(Some(3), None, None, Some(true)))
            .await
            .unwrap()
        else {
            panic!("not a deletion")
        };
        assert_eq!((lines, dry_run), (2, true));
        assert_eq!(
            engine
                .storage("p")
                .await
                .unwrap()
                .lock()
                .unwrap()
                .line_count()
                .unwrap(),
            5
        );

        // The default makes a copy, in the archive folder.
        let ResponsePayload::LinesDeleted {
            lines,
            archive_path,
            dry_run,
        } = engine
            .execute(delete(Some(3), None, None, None))
            .await
            .unwrap()
        else {
            panic!("not a deletion")
        };
        assert_eq!((lines, dry_run), (2, false));
        let archive = archive_path.expect("a copy is the default");
        assert!(archive.starts_with(dir.path().join("archive").to_str().unwrap()));
        assert!(std::path::Path::new(&archive).exists());

        // `archive_current: false` makes none, and the line itself stays.
        let ResponsePayload::LinesDeleted {
            lines,
            archive_path,
            ..
        } = engine
            .execute(delete(None, Some(3), Some(false), None))
            .await
            .unwrap()
        else {
            panic!("not a deletion")
        };
        assert!(lines >= 2);
        assert!(archive_path.is_none());

        let storage = engine.storage("p").await.unwrap();
        let payloads: Vec<String> = storage
            .lock()
            .unwrap()
            .read_lines(1, 100)
            .unwrap()
            .into_iter()
            .map(|l| l.payload)
            .collect();
        assert!(payloads.contains(&"three".to_string()), "{payloads:?}");
        assert!(!payloads.contains(&"one".to_string()), "{payloads:?}");
        assert!(!payloads.contains(&"five".to_string()), "{payloads:?}");
        assert!(
            payloads.iter().any(|p| p.contains("LINES DELETED")),
            "no marker: {payloads:?}"
        );
    }

    /// A deletion below a line stops at `through`, so lines that arrived after
    /// the caller looked are not taken.
    #[tokio::test]
    async fn a_deletion_below_a_line_stops_at_the_last_line_seen() {
        let (engine, _dir) = make_test_engine();
        let ctrl = open_mock(&engine, "p").await;
        ctrl.feed_lines(&["a", "b", "c", "d", "e", "f"]).await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        let ResponsePayload::LinesDeleted { lines, .. } = engine
            .execute(RequestPayload::DeleteLines {
                port: "p".into(),
                above: None,
                below: Some(2),
                through: Some(4),
                archive_current: Some(false),
                dry_run: Some(false),
            })
            .await
            .unwrap()
        else {
            panic!("not a deletion")
        };
        assert_eq!(lines, 2, "ids 3 and 4 only");
        let storage = engine.storage("p").await.unwrap();
        let ids: Vec<i64> = storage
            .lock()
            .unwrap()
            .read_lines(1, 100)
            .unwrap()
            .into_iter()
            .map(|l| l.id)
            .filter(|id| *id <= 6)
            .collect();
        assert_eq!(ids, vec![1, 2, 5, 6], "5 and 6 arrived after the look");
    }

    #[tokio::test]
    async fn deleting_needs_exactly_one_side() {
        let (engine, _dir) = make_test_engine();
        let _ctrl = open_mock(&engine, "p").await;
        for (above, below) in [(None, None), (Some(1), Some(2))] {
            let refused = engine
                .execute(RequestPayload::DeleteLines {
                    port: "p".into(),
                    above,
                    below,
                    through: None,
                    archive_current: None,
                    dry_run: Some(true),
                })
                .await;
            assert!(
                matches!(refused, Err(EngineError::Invalid(_))),
                "{above:?} {below:?}"
            );
        }
    }

    #[tokio::test]
    async fn received_filenames_cannot_escape_or_replace_existing_files() {
        let dir = tempfile::tempdir().unwrap();
        let destination = dir.path().join("received");
        let valid = write_received_file(&destination, "firmware.bin", b"first")
            .await
            .unwrap();
        assert_eq!(tokio::fs::read(&valid).await.unwrap(), b"first");

        for name in ["../outside.bin", "subdir/file.bin", "", ".", ".."] {
            assert!(
                write_received_file(&destination, name, b"unsafe")
                    .await
                    .is_err(),
                "{name:?} must be rejected"
            );
        }
        let absolute = dir.path().join("absolute.bin");
        assert!(
            write_received_file(&destination, absolute.to_str().unwrap(), b"unsafe")
                .await
                .is_err()
        );
        assert!(!absolute.exists());
        assert!(!dir.path().join("outside.bin").exists());

        // A taken name is numbered: the existing file stays, the new one is kept.
        let second = write_received_file(&destination, "firmware.bin", b"replacement")
            .await
            .unwrap();
        assert_eq!(second, destination.join("firmware (1).bin"));
        assert_eq!(tokio::fs::read(&valid).await.unwrap(), b"first");
        assert_eq!(tokio::fs::read(&second).await.unwrap(), b"replacement");
        let third = write_received_file(&destination, "firmware.bin", b"again")
            .await
            .unwrap();
        assert_eq!(third, destination.join("firmware (2).bin"));
    }

    #[tokio::test]
    async fn unknown_macro_lists_available_ones() {
        let (engine, _dir) = make_test_engine();
        let _ctrl = open_mock(&engine, "p").await;
        let err = engine
            .execute(RequestPayload::ExecuteMacro {
                port: "p".into(),
                macro_name: "nope".into(),
            })
            .await
            .unwrap_err();
        let text = err.to_string();
        assert!(text.contains("reset"));
        assert!(text.contains("enter_bootloader"));
    }

    #[tokio::test]
    async fn invalid_baud_is_rejected() {
        let (engine, _dir) = make_test_engine();
        let err = engine
            .execute(RequestPayload::OpenPort {
                name: "/dev/definitely-not-a-port".into(),
                settings: PortSettings {
                    baudrate: Some(0),
                    ..PortSettings::default()
                },
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("baud"));
    }

    #[tokio::test]
    async fn open_port_uses_configured_defaults_for_known_ports() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.global.data_dir = dir.path().to_path_buf();
        config.ports.insert(
            "/dev/configured".into(),
            PortConfig {
                baudrate: 9600,
                parity: Parity::Even,
                ..PortConfig::default()
            },
        );
        let engine = CommandEngine::new(
            PortManagerHandle::new(),
            Arc::new(Mutex::new(StateDb::open_memory().unwrap())),
            Arc::new(config),
        );

        let merged = engine
            .merge_settings("/dev/configured", PortSettings::default())
            .unwrap();
        assert_eq!(merged.baudrate, 9600);
        assert_eq!(merged.parity, Parity::Even);

        let overridden = engine
            .merge_settings(
                "/dev/configured",
                PortSettings {
                    baudrate: Some(19200),
                    ..PortSettings::default()
                },
            )
            .unwrap();
        assert_eq!(overridden.baudrate, 19200);
        assert_eq!(overridden.parity, Parity::Even);
    }

    #[test]
    fn resolve_start_handles_every_window_shape() {
        let storage = SqliteStorage::open_memory().unwrap();
        let lines: Vec<(i64, &str)> = (0..10).map(|id| (id, "line")).collect();
        storage.insert_lines(&lines).unwrap();
        let w = |f: fn(&mut ReadWindow)| {
            let mut w = ReadWindow::default();
            f(&mut w);
            w
        };
        assert_eq!(resolve_start(&ReadWindow::default(), &storage).unwrap(), 1);
        assert_eq!(
            resolve_start(&w(|w| w.tail = Some(3)), &storage).unwrap(),
            8
        );
        assert_eq!(
            resolve_start(&w(|w| w.tail = Some(30)), &storage).unwrap(),
            1
        );
        assert_eq!(
            resolve_start(&w(|w| w.after_id = Some(5)), &storage).unwrap(),
            6
        );
        assert_eq!(
            resolve_start(&w(|w| w.start_id = Some(-2)), &storage).unwrap(),
            9
        );
        assert_eq!(
            resolve_start(&w(|w| w.start_id = Some(0)), &storage).unwrap(),
            1
        );
        assert_eq!(
            resolve_start(&w(|w| w.start_id = Some(7)), &storage).unwrap(),
            7
        );
    }

    #[test]
    fn time_range_fills_open_ends() {
        assert!(time_range(None, None).is_none());
        let tr = time_range(Some(5), None).unwrap();
        assert_eq!((tr.start_ns, tr.end_ns), (5, i64::MAX));
        let tr = time_range(None, Some(5)).unwrap();
        assert_eq!((tr.start_ns, tr.end_ns), (0, 5));
    }
    /// A port another program holds is reported as taken, by number.
    ///
    /// Bound for real rather than with a synthetic error, because the point is
    /// that the engine's answer comes from the operating system refusing the
    /// bind, not from a message we chose to render.
    #[cfg(feature = "rest")]
    #[tokio::test]
    async fn a_taken_port_is_reported_with_its_number() {
        let squatter = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = squatter.local_addr().unwrap().port();

        let (engine, _dir) = engine_with_rest(rest_config("127.0.0.1", port, false));
        let refused = engine
            .execute(RequestPayload::RestEnable {
                bind: None,
                port: None,
                token: None,
                tls_cert: None,
                tls_key: None,
            })
            .await
            .expect_err("a port another listener holds cannot be bound");

        let reason = refused.to_string();
        assert!(reason.contains(&port.to_string()), "{reason}");
        assert!(reason.contains("in use"), "{reason}");

        // The reason survives in the state, because a surface polls that
        // rather than the error it did not receive.
        let ResponsePayload::RestState(state) =
            engine.execute(RequestPayload::RestStatus).await.unwrap()
        else {
            panic!("expected a state");
        };
        assert!(!state.listening);
        assert_eq!(state.reason.as_deref().map(str::to_owned), Some(reason));
    }

    /// A privileged port says so, and says what to do instead.
    ///
    /// Skipped when the bind succeeds, which means the test is running as root
    /// and has nothing to prove. Asking the operating system is better than
    /// guessing at a user id.
    #[cfg(all(feature = "rest", unix))]
    #[tokio::test]
    async fn a_privileged_port_names_the_limit() {
        if std::net::TcpListener::bind("127.0.0.1:443").is_ok() {
            return;
        }

        let (engine, _dir) = engine_with_rest(rest_config("127.0.0.1", 443, false));
        let refused = engine
            .execute(RequestPayload::RestEnable {
                bind: None,
                port: None,
                token: None,
                tls_cert: None,
                tls_key: None,
            })
            .await
            .expect_err("443 needs privileges");
        let reason = refused.to_string();
        assert!(reason.contains("443"), "{reason}");
        assert!(reason.contains("1024"), "{reason}");
    }

    /// An address no interface holds is reported as such, with the address.
    ///
    /// 192.0.2.1 is TEST-NET-1 from RFC 5737, reserved for documentation and
    /// therefore not configured on any machine that is behaving.
    #[cfg(feature = "rest")]
    #[tokio::test]
    async fn an_address_this_machine_does_not_have_is_reported() {
        let (engine, _dir) = engine_with_rest(rest_config("192.0.2.1", 0, false));
        let refused = engine
            .execute(RequestPayload::RestEnable {
                bind: None,
                port: None,
                token: None,
                tls_cert: None,
                tls_key: None,
            })
            .await
            .expect_err("TEST-NET-1 is not an address of this machine");
        let reason = refused.to_string();
        assert!(reason.contains("192.0.2.1"), "{reason}");
    }

    /// The switch starts and stops a real listener, and says which port.
    #[cfg(feature = "rest")]
    #[tokio::test]
    async fn the_switch_starts_and_stops_a_listener() {
        let (engine, _dir) = engine_with_rest(rest_config("127.0.0.1", 0, false));

        let ResponsePayload::RestState(started) = engine
            .execute(RequestPayload::RestEnable {
                bind: None,
                port: None,
                token: None,
                tls_cert: None,
                tls_key: None,
            })
            .await
            .expect("binding an ephemeral port on loopback")
        else {
            panic!("expected a state");
        };
        assert!(started.listening);
        assert!(started.reason.is_none());
        assert!(!started.token_required, "loopback needs no token");

        let ResponsePayload::RestState(stopped) =
            engine.execute(RequestPayload::RestDisable).await.unwrap()
        else {
            panic!("expected a state");
        };
        assert!(!stopped.listening);
    }

    /// A failed autostart leaves the daemon running.
    ///
    /// The daemon exists to hold serial ports. Refusing to start because an
    /// HTTP port was taken would lose that for a feature the user may not be
    /// using at all, so the reason is kept and everything else carries on.
    #[cfg(feature = "rest")]
    #[tokio::test]
    async fn a_failed_autostart_does_not_take_the_daemon_with_it() {
        let squatter = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = squatter.local_addr().unwrap().port();

        let (engine, _dir) = engine_with_rest(rest_config("127.0.0.1", port, true));
        engine.rest_autostart();

        let ResponsePayload::RestState(state) =
            engine.execute(RequestPayload::RestStatus).await.unwrap()
        else {
            panic!("expected a state");
        };
        assert!(!state.listening, "the port was taken, so nothing listens");
        assert!(
            state.reason.is_some_and(|r| r.contains("in use")),
            "the reason has to survive for the surfaces to show"
        );

        // The engine still answers, which is the half that matters.
        assert_eq!(
            engine.execute(RequestPayload::Ping).await.unwrap(),
            ResponsePayload::Pong
        );
    }

    /// An override on the request wins over the configuration.
    #[cfg(feature = "rest")]
    #[tokio::test]
    async fn a_request_can_override_the_configured_port() {
        let (engine, _dir) = engine_with_rest(rest_config("127.0.0.1", 9600, false));
        let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = free.local_addr().unwrap().port();
        drop(free);

        let ResponsePayload::RestState(state) = engine
            .execute(RequestPayload::RestEnable {
                bind: None,
                port: Some(port),
                token: None,
                tls_cert: None,
                tls_key: None,
            })
            .await
            .expect("the override binds")
        else {
            panic!("expected a state");
        };
        assert_eq!(state.port, port, "the override was ignored");
    }

    /// A request without TLS paths, which is what the window and the terminal
    /// send, uses the pair from the configuration file; a request with half a
    /// pair is refused rather than completed from the file.
    #[cfg(feature = "rest")]
    #[tokio::test]
    async fn tls_paths_come_from_the_request_or_else_the_configuration() {
        let certs = tempfile::tempdir().unwrap();
        let pair = crate::rest::testing::pair(certs.path(), "server");
        let mut rest = rest_config("0.0.0.0", 0, false);
        rest.tls_cert = Some(pair.cert.clone());
        rest.tls_key = Some(pair.key.clone());
        let (engine, _dir) = engine_with_rest(rest);

        let half = engine
            .execute(RequestPayload::RestEnable {
                bind: None,
                port: None,
                token: Some("lan-secret-of-sixteen".to_string()),
                tls_cert: Some(pair.cert.clone()),
                tls_key: None,
            })
            .await
            .expect_err("half a pair is refused");
        assert!(half.to_string().contains("tls_key"), "{half}");

        let ResponsePayload::RestState(state) = engine
            .execute(RequestPayload::RestEnable {
                bind: None,
                port: None,
                token: Some("lan-secret-of-sixteen".to_string()),
                tls_cert: None,
                tls_key: None,
            })
            .await
            .expect("the configured pair serves the network bind")
        else {
            panic!("expected a state");
        };
        assert!(state.listening && state.tls, "{state:?}");
        assert!(state.url().starts_with("https://"), "{}", state.url());
    }

    #[cfg(feature = "esp")]
    #[test]
    fn a_note_is_added_to_a_success_and_to_a_failure() {
        assert_eq!(
            with_note(Ok("flashed".into()), "port closed"),
            Ok("flashed\n\nport closed".to_string())
        );
        assert_eq!(
            with_note(Err("failed".into()), "port closed"),
            Err("failed\n\nport closed".to_string())
        );
    }

    /// A mock port whose transmit line the test can read.
    async fn open_writable(
        engine: &CommandEngine,
        name: &str,
        storage: Arc<Mutex<SqliteStorage>>,
    ) -> crate::testutil::mock_serial::MockSerialControl {
        let (mock, ctrl) = mock_serial(4096);
        engine
            .port_manager()
            .open_with_writer(
                name.into(),
                mock,
                ctrl.writer(),
                PortConfig::default(),
                storage,
            )
            .await
            .unwrap();
        ctrl
    }

    fn memory_storage() -> Arc<Mutex<SqliteStorage>> {
        Arc::new(Mutex::new(SqliteStorage::open_memory().unwrap()))
    }

    fn client(id: &str, kind: crate::terminal::TermClientKind) -> crate::terminal::TermClient {
        crate::terminal::TermClient {
            id: id.into(),
            kind,
        }
    }

    #[tokio::test]
    async fn keys_reach_the_device_and_the_keyboard_has_one_holder() {
        use crate::terminal::{TermClientKind, TermInput};
        let (engine, _dir) = make_test_engine();
        let ctrl = open_writable(&engine, "term_keys", memory_storage()).await;
        let agent = client("mcp-1", TermClientKind::Mcp);
        let person = client("tui-1", TermClientKind::Tui);
        let keys = |who: &crate::terminal::TermClient, input: Vec<TermInput>, take: bool| {
            engine.execute(RequestPayload::TermKeys {
                port: "term_keys".into(),
                client: who.clone(),
                input,
                take,
            })
        };

        let ResponsePayload::TermKeysSent {
            bytes_written,
            keyboard,
            ..
        } = keys(
            &agent,
            serde_json::from_str(r#"["admin", {"key": "Enter"}, {"key": "Ctrl+C"}]"#).unwrap(),
            false,
        )
        .await
        .unwrap()
        else {
            panic!("expected TermKeysSent");
        };
        assert_eq!(bytes_written, 7);
        assert_eq!(keyboard.unwrap().client, agent);
        assert_eq!(ctrl.drain_written().await, b"admin\r\x03");

        // The person is refused while the agent holds it, and nothing is sent.
        let refused = keys(&person, vec![TermInput::Text("x".into())], false)
            .await
            .unwrap_err();
        assert!(
            refused.to_string().contains("held by the MCP agent"),
            "{refused}"
        );
        assert_eq!(ctrl.drain_written().await, b"");

        // Taking over is explicit, and the agent is then the one refused.
        keys(&person, vec![TermInput::Text("y".into())], true)
            .await
            .unwrap();
        assert!(keys(&agent, vec![], false).await.is_err());
        let ResponsePayload::TermReleased { released } = engine
            .execute(RequestPayload::TermRelease {
                port: "term_keys".into(),
                client: "tui-1".into(),
            })
            .await
            .unwrap()
        else {
            panic!("expected TermReleased");
        };
        assert!(released);
        keys(&agent, vec![TermInput::Text("z".into())], false)
            .await
            .unwrap();
        assert_eq!(ctrl.drain_written().await, b"yz");
    }

    #[tokio::test]
    async fn the_daemon_answers_a_cursor_position_query_on_the_port() {
        let (engine, _dir) = make_test_engine();
        let ctrl = open_writable(&engine, "term_cpr", memory_storage()).await;
        ctrl.feed_data(b"\x1b[999;999H\x1b[6n").await;
        let mut written = Vec::new();
        for _ in 0..50 {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            written.extend(ctrl.drain_written().await);
            if !written.is_empty() {
                break;
            }
        }
        assert_eq!(written, b"\x1b[24;80R");
    }

    #[tokio::test]
    async fn a_wait_ends_when_the_prompt_appears_on_the_cursor_line() {
        use crate::terminal::{TermView, TermWaitFor};
        let (engine, _dir) = make_test_engine();
        let ctrl = open_writable(&engine, "term_wait", memory_storage()).await;
        ctrl.feed_data(b"[admin@router] > ").await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let ResponsePayload::Terminal(before) = engine
            .execute(RequestPayload::TermScreen {
                port: "term_wait".into(),
                view: TermView::default(),
            })
            .await
            .unwrap()
        else {
            panic!("expected Terminal");
        };

        let device = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            ctrl.feed_data(b"/system resource print\r\n").await;
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            ctrl.feed_data(b"uptime: 3d\r\n[admin@router] > ").await;
            ctrl
        });
        let started = std::time::Instant::now();
        let ResponsePayload::TermWaited {
            matched,
            matched_text,
            screen,
        } = engine
            .execute(RequestPayload::TermWait {
                port: "term_wait".into(),
                until: TermWaitFor {
                    pattern: Some(r"\] > ?$".into()),
                    cursor_line: true,
                    after_generation: Some(before.generation),
                    timeout_ms: 5000,
                    ..TermWaitFor::default()
                },
            })
            .await
            .unwrap()
        else {
            panic!("expected TermWaited");
        };
        assert!(matched);
        assert_eq!(matched_text.as_deref(), Some("] >"));
        assert!(screen.text().contains("uptime: 3d"));
        assert!(started.elapsed() < std::time::Duration::from_secs(3));

        // Quiet is reached by time alone.
        let ResponsePayload::TermWaited { matched, .. } = engine
            .execute(RequestPayload::TermWait {
                port: "term_wait".into(),
                until: TermWaitFor {
                    quiet_ms: Some(200),
                    timeout_ms: 3000,
                    ..TermWaitFor::default()
                },
            })
            .await
            .unwrap()
        else {
            panic!("expected TermWaited");
        };
        assert!(matched);
        // And a pattern that never shows runs into the timeout.
        let ResponsePayload::TermWaited { matched, .. } = engine
            .execute(RequestPayload::TermWait {
                port: "term_wait".into(),
                until: TermWaitFor {
                    pattern: Some("never".into()),
                    timeout_ms: 100,
                    ..TermWaitFor::default()
                },
            })
            .await
            .unwrap()
        else {
            panic!("expected TermWaited");
        };
        assert!(!matched);
        drop(device.await);
    }

    #[tokio::test]
    async fn a_snapshot_can_wait_for_the_next_change() {
        use crate::terminal::TermView;
        let (engine, _dir) = make_test_engine();
        let ctrl = open_writable(&engine, "term_poll", memory_storage()).await;
        let screen = |view: TermView| {
            engine.execute(RequestPayload::TermScreen {
                port: "term_poll".into(),
                view,
            })
        };
        let ResponsePayload::Terminal(first) = screen(TermView::default()).await.unwrap() else {
            panic!("expected Terminal");
        };
        let device = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            ctrl.feed_data(b"\x1b[32mgreen").await;
            ctrl
        });
        let ResponsePayload::Terminal(next) = screen(TermView {
            styles: true,
            after_generation: Some(first.generation),
            wait_ms: Some(5000),
            ..TermView::default()
        })
        .await
        .unwrap() else {
            panic!("expected Terminal");
        };
        assert_ne!(next.generation, first.generation);
        assert_eq!(next.lines[0], "green");
        assert_eq!(
            next.styles.unwrap()[0][0].style.fg,
            Some(crate::terminal::TermColor::Index(2))
        );
        drop(device.await);
    }

    #[tokio::test]
    async fn the_bytes_of_a_port_are_read_as_they_arrived() {
        use crate::protocol::BytesWindow;
        let (engine, dir) = make_test_engine();
        let path = dir.path().join("bytes.db");
        let storage = Arc::new(Mutex::new(SqliteStorage::open(&path).unwrap()));
        let ctrl = open_writable(&engine, "raw_bytes", storage).await;
        let read = |window: BytesWindow| {
            let engine = engine.clone();
            async move {
                match engine
                    .execute(RequestPayload::ReadBytes {
                        port: "raw_bytes".into(),
                        window,
                    })
                    .await
                    .unwrap()
                {
                    ResponsePayload::Bytes(page) => page,
                    other => panic!("expected Bytes, got {other:?}"),
                }
            }
        };

        // Nothing yet, and a read that does not wait says so at once.
        let empty = read(BytesWindow::default()).await;
        assert_eq!(empty.chunks.len(), 0);
        assert_eq!(
            (empty.first_id, empty.last_id, empty.next_after_id),
            (0, 0, 0)
        );

        // A frame that is not text, with a line ending and a NUL in it.
        let frame = [0x7e, 0x00, 0xff, b'\r', b'\n', 0x80, 0x7e];
        ctrl.feed_data(&frame).await;
        let page = read(BytesWindow {
            wait_ms: Some(2_000),
            ..BytesWindow::default()
        })
        .await;
        let got: Vec<u8> = page.chunks.iter().flat_map(|c| c.data.clone()).collect();
        assert_eq!(got, frame, "every byte, in order, none replaced");
        assert_eq!(page.next_after_id, page.last_id);

        // Continuing from there waits for what comes next and returns only it.
        let after = page.next_after_id;
        let waiting = tokio::spawn(read(BytesWindow {
            after_id: Some(after),
            wait_ms: Some(2_000),
            ..BytesWindow::default()
        }));
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        ctrl.feed_data(b"\x01\x02").await;
        let next = waiting.await.unwrap();
        let got: Vec<u8> = next.chunks.iter().flat_map(|c| c.data.clone()).collect();
        assert_eq!(got, [0x01, 0x02]);
        assert!(next.chunks.iter().all(|c| c.id > after));

        // A tail of nothing is the end of the log, where a follow starts.
        let end = read(BytesWindow {
            tail_bytes: Some(0),
            ..BytesWindow::default()
        })
        .await;
        assert_eq!(end.chunks.len(), 0);
        assert_eq!(end.next_after_id, next.next_after_id);
    }

    #[tokio::test]
    async fn a_port_is_taken_by_one_exclusive_operation_at_a_time() {
        let (engine, _dir) = make_test_engine();
        let transfer = engine.claim("COM3", "a file transfer").unwrap();
        // Every clone of the engine sees the same claims.
        let shared = engine.clone();
        let refused = shared.claim("COM3", "a chip operation").err().unwrap();
        assert_eq!(
            refused.to_string(),
            "COM3 is busy with a file transfer; try again when it has finished"
        );
        // Another port is not affected, and the claim ends with its holder.
        let _other = engine.claim("COM4", "a macro").unwrap();
        drop(transfer);
        let _again = engine.claim("COM3", "a chip operation").unwrap();
    }

    #[tokio::test]
    async fn text_that_starts_with_0x_can_be_sent_as_text() {
        let (engine, dir) = make_test_engine();
        let storage = Arc::new(Mutex::new(
            SqliteStorage::open(&dir.path().join("literal.db")).unwrap(),
        ));
        let ctrl = open_writable(&engine, "literal", storage).await;
        let write = |literal: bool| {
            engine.execute(RequestPayload::WriteData {
                port: "literal".into(),
                data: "0x41".into(),
                is_hex: false,
                literal,
            })
        };
        write(false).await.unwrap();
        assert_eq!(
            ctrl.drain_written().await,
            b"A",
            "decoded, as it always was"
        );
        write(true).await.unwrap();
        assert_eq!(ctrl.drain_written().await, b"0x41", "the four characters");
    }

    #[tokio::test]
    async fn the_screen_is_rebuilt_from_the_raw_log_when_the_port_opens_again() {
        use crate::terminal::TermView;
        let (engine, dir) = make_test_engine();
        let path = dir.path().join("rebuild.db");
        let storage = Arc::new(Mutex::new(SqliteStorage::open(&path).unwrap()));
        let ctrl = open_writable(&engine, "term_rebuild", storage).await;
        ctrl.feed_data(b"noise\r\n\x1b[2J\x1b[3;5HMENU\x1b[6n")
            .await;
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        assert_eq!(ctrl.drain_written().await, b"\x1b[3;9R");
        engine
            .execute(RequestPayload::ClosePort {
                name: "term_rebuild".into(),
            })
            .await
            .unwrap();

        // As after a daemon restart: a new terminal, the same database.
        let storage = Arc::new(Mutex::new(SqliteStorage::open(&path).unwrap()));
        let ctrl = open_writable(&engine, "term_rebuild", storage).await;
        let ResponsePayload::Terminal(screen) = engine
            .execute(RequestPayload::TermScreen {
                port: "term_rebuild".into(),
                view: TermView::default(),
            })
            .await
            .unwrap()
        else {
            panic!("expected Terminal");
        };
        assert_eq!(screen.lines[2], "    MENU");
        assert_eq!((screen.cursor.row, screen.cursor.col), (2, 8));
        // The old question is not answered a second time.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(ctrl.drain_written().await, b"");
    }
}
