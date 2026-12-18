// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Configuration model and file discovery.
//!
//! Every setting declared here has exactly one consumer path. A field that is
//! not read anywhere does not belong in this file, because the documented
//! configuration is a promise to the user.

use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::paths;
use crate::serial_params::{DEFAULT_BAUD, DataBits, FlowControl, Parity, StopBits};

/// Names of the macros devserial ships with.
pub const BUILTIN_MACRO_NAMES: [&str; 4] =
    ["reset", "enter_bootloader", "enter_usb_bootloader", "break"];

/// Top-level configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// Global settings.
    pub global: GlobalConfig,
    /// HTTP interface settings.
    pub rest: RestConfig,
    /// When the daemon stops by itself, and what quitting a monitor does.
    pub daemon: DaemonConfig,
    /// Whether the daemon announces itself on the local network.
    pub discovery: DiscoveryConfig,
    /// The daemon's own SSH server, for machines without one.
    pub ssh_server: SshServerConfig,
    /// Per-port configurations keyed by port path.
    pub ports: HashMap<String, PortConfig>,
    /// User-defined macros keyed by name.
    pub macros: HashMap<String, MacroConfig>,
}

impl Config {
    /// Port configuration for a port, falling back to the defaults.
    #[must_use]
    pub fn port(&self, name: &str) -> PortConfig {
        self.ports.get(name).cloned().unwrap_or_default()
    }

    /// Steps of a macro, whether user defined or built in.
    ///
    /// User definitions take precedence, so a configuration file can override a
    /// built-in macro for a specific setup.
    #[must_use]
    pub fn macro_steps(&self, name: &str) -> Option<Vec<MacroStep>> {
        self.macros
            .get(name)
            .map(|m| m.steps.clone())
            .or_else(|| builtin_macro(name))
    }

    /// All macro names that can be executed, user defined first.
    #[must_use]
    pub fn available_macros(&self) -> Vec<String> {
        let mut names: Vec<String> = self.macros.keys().cloned().collect();
        names.sort();
        for builtin in BUILTIN_MACRO_NAMES {
            if !self.macros.contains_key(builtin) {
                names.push(builtin.to_string());
            }
        }
        names
    }
}

/// Global server settings.
///
/// Read through [`RawGlobalConfig`], which resolves a missing `archive_dir`
/// against the configured `data_dir` and rejects an interval of zero.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(try_from = "RawGlobalConfig")]
pub struct GlobalConfig {
    /// Directory for database files.
    pub data_dir: PathBuf,
    /// Directory for archived databases.
    pub archive_dir: PathBuf,
    /// Interval after which a partial batch of captured lines is written.
    pub flush_interval_ms: u64,
    /// Number of captured lines that forces an immediate write.
    pub flush_batch_size: usize,
    /// Log level (trace, debug, info, warn, error).
    pub log_level: String,
}

impl GlobalConfig {
    /// Tracing filter directive derived from [`Self::log_level`].
    ///
    /// An unparseable level falls back to `info` with a warning, because a
    /// typo in the log level must not prevent the daemon from starting.
    #[must_use]
    pub fn log_directive(&self) -> String {
        let level = self.log_level.trim().to_ascii_lowercase();
        match level.as_str() {
            "trace" | "debug" | "info" | "warn" | "error" | "off" => level,
            other => {
                eprintln!("devserial: unknown log_level '{other}', using 'info'");
                "info".to_string()
            }
        }
    }

    /// Flush interval as a duration.
    #[must_use]
    pub const fn flush_interval(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.flush_interval_ms)
    }
}

/// [`GlobalConfig`] as written, before defaults that depend on other fields
/// are resolved.
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawGlobalConfig {
    data_dir: PathBuf,
    /// Absent means `<data_dir>/archive`, whatever `data_dir` is.
    archive_dir: Option<PathBuf>,
    flush_interval_ms: u64,
    flush_batch_size: usize,
    log_level: String,
}

impl Default for RawGlobalConfig {
    fn default() -> Self {
        let GlobalConfig {
            data_dir,
            flush_interval_ms,
            flush_batch_size,
            log_level,
            ..
        } = GlobalConfig::default();
        Self {
            data_dir,
            archive_dir: None,
            flush_interval_ms,
            flush_batch_size,
            log_level,
        }
    }
}

impl TryFrom<RawGlobalConfig> for GlobalConfig {
    type Error = String;

    fn try_from(raw: RawGlobalConfig) -> Result<Self, Self::Error> {
        if raw.flush_interval_ms == 0 {
            return Err("flush_interval_ms must be greater than zero".to_string());
        }
        Ok(Self {
            archive_dir: raw
                .archive_dir
                .unwrap_or_else(|| raw.data_dir.join("archive")),
            data_dir: raw.data_dir,
            flush_interval_ms: raw.flush_interval_ms,
            flush_batch_size: raw.flush_batch_size,
            log_level: raw.log_level,
        })
    }
}

impl Default for GlobalConfig {
    fn default() -> Self {
        let data_dir = paths::default_data_dir();
        Self {
            archive_dir: data_dir.join("archive"),
            data_dir,
            flush_interval_ms: 100,
            flush_batch_size: 1000,
            log_level: "info".into(),
        }
    }
}

/// What quitting the terminal monitor or the window does to the daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum OnQuit {
    /// Ask every time.
    #[default]
    Ask,
    /// Stop the daemon without asking.
    Stop,
    /// Leave it running without asking.
    Keep,
}

/// Settings of the daemon's lifecycle (#114).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DaemonConfig {
    /// How long the daemon waits, idle, before it stops by itself. `0` means
    /// never. Written as `90s`, `15m` or `2h`.
    pub idle_timeout: crate::lifecycle::IdleTimeout,
    /// What quitting a monitor does to the daemon.
    pub on_quit: OnQuit,
}

/// Whether and how the daemon announces itself on the local network.
///
/// Off unless asked for. An announcement tells every machine on the segment
/// that devserial runs here, so it is a choice and not a default. It carries
/// no port, device, serial number or path, and it opens no listener: a client
/// that finds it still connects over SSH, which is where trust comes from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiscoveryConfig {
    /// Announce `_devserial._tcp` over mDNS while the daemon runs.
    pub advertise: bool,
    /// Name shown to others. Empty means the host name.
    pub name: String,
    /// Port of this machine's SSH server, which is what a client connects to.
    pub ssh_port: u16,
}

impl Default for DiscoveryConfig {
    fn default() -> Self {
        Self {
            advertise: false,
            name: String::new(),
            ssh_port: 22,
        }
    }
}

/// The daemon's own SSH server.
///
/// For a machine that has no SSH server of its own, typically Windows: the
/// daemon then listens itself and answers only devserial requests, from keys
/// it was given (`devserial remote allow`) or paired with (`devserial remote
/// invite`). Off unless set, since it opens a port. A machine that runs an
/// SSH server already needs none of this; `--remote` uses that one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SshServerConfig {
    /// Listen while the daemon runs.
    pub enabled: bool,
    /// Address to bind.
    pub bind: String,
    /// Port to listen on.
    pub port: u16,
}

/// The port the daemon's SSH server listens on unless configured otherwise.
pub const DEFAULT_SSH_SERVER_PORT: u16 = 2222;

impl Default for SshServerConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: "0.0.0.0".to_string(),
            port: DEFAULT_SSH_SERVER_PORT,
        }
    }
}

/// Settings of the HTTP interface.
///
/// Absent means disabled, which is why every field has a default: a
/// configuration file without a `[rest]` section describes a daemon that
/// serves nothing over HTTP, and that is the shape almost every file has.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RestConfig {
    /// Whether the daemon listens on start.
    pub enabled: bool,
    /// Address to bind. Anything other than loopback needs a token.
    pub bind: String,
    /// Port to listen on.
    pub port: u16,
    /// Bearer token, required for a bind that is not loopback.
    ///
    /// Set here only to pin a token across machines; otherwise it is left
    /// unset and loopback needs none.
    pub token: Option<String>,
    /// PEM file with the server certificate, followed by any intermediates.
    ///
    /// Required, together with `tls_key`, for a bind that is not loopback: a
    /// bearer token sent over plain HTTP is a password anyone on the path can
    /// read and replay. Optional on loopback.
    pub tls_cert: Option<PathBuf>,
    /// PEM file with the private key belonging to `tls_cert`.
    pub tls_key: Option<PathBuf>,
}

impl Default for RestConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bind: DEFAULT_REST_BIND.to_string(),
            port: DEFAULT_REST_PORT,
            token: None,
            tls_cert: None,
            tls_key: None,
        }
    }
}

impl RestConfig {
    /// Whether this address is a loopback address.
    ///
    /// The whole security boundary of the interface, since loopback needs no
    /// token. A name that is not an address is not loopback: resolving it
    /// could make `localhost.attacker.example` pass.
    #[must_use]
    pub fn binds_loopback(&self) -> bool {
        self.bind
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
    }

    /// The address the listener is asked for.
    ///
    /// # Errors
    /// Returns an error if the bind address is not an address.
    pub fn socket_addr(&self) -> Result<std::net::SocketAddr, String> {
        let ip: std::net::IpAddr = self
            .bind
            .parse()
            .map_err(|_| format!("'{}' is not an IP address", self.bind))?;
        Ok(std::net::SocketAddr::new(ip, self.port))
    }

    /// The certificate and key files, if TLS is configured.
    ///
    /// Both or neither. One without the other is a mistake rather than a
    /// choice, and serving plain HTTP because half the pair was missing would
    /// hide it.
    ///
    /// # Errors
    /// Returns an error naming the missing half when only one is set.
    pub fn tls_files(&self) -> Result<Option<(&Path, &Path)>, String> {
        match (self.tls_cert.as_deref(), self.tls_key.as_deref()) {
            (Some(cert), Some(key)) => Ok(Some((cert, key))),
            (None, None) => Ok(None),
            (Some(_), None) => Err(
                "tls_cert is set but tls_key is not. TLS needs both the certificate and its \
                 private key (--tls-cert and --tls-key, or tls_cert and tls_key under [rest])."
                    .to_string(),
            ),
            (None, Some(_)) => Err(
                "tls_key is set but tls_cert is not. TLS needs both the certificate and its \
                 private key (--tls-cert and --tls-key, or tls_cert and tls_key under [rest])."
                    .to_string(),
            ),
        }
    }
}

/// Where the HTTP interface listens unless told otherwise.
///
/// Loopback, because the interface can write bytes to a device and flash
/// firmware. 9600 because it is the number a serial developer recalls without
/// looking it up; `/etc/services` assigns it to `micromuse-ncpw`, and that
/// collision is accepted rather than unnoticed, which is why a bind failure is
/// a first-class case rather than a crash.
pub const DEFAULT_REST_BIND: &str = "127.0.0.1";
pub const DEFAULT_REST_PORT: u16 = 9600;

/// Per-port configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PortConfig {
    /// Baud rate. Zero is rejected.
    #[serde(deserialize_with = "non_zero")]
    pub baudrate: u32,
    /// Data bits (5, 6, 7, 8).
    pub data_bits: DataBits,
    /// Parity.
    pub parity: Parity,
    /// Stop bits (1, 2).
    pub stop_bits: StopBits,
    /// Flow control.
    pub flow_control: FlowControl,
    /// Line delimiter byte.
    pub delimiter: u8,
    /// Enable auto-reconnect on disconnect.
    pub auto_reconnect: bool,
    /// Reconnect interval in milliseconds. Zero is rejected: it would retry
    /// in a busy loop.
    #[serde(deserialize_with = "non_zero")]
    pub reconnect_interval_ms: u64,
    /// Maximum reconnect backoff in milliseconds. Zero is rejected.
    #[serde(deserialize_with = "non_zero")]
    pub reconnect_max_backoff_ms: u64,
    /// Maximum lines to keep in buffer (0 = unlimited).
    pub max_buffer_lines: u64,
    /// The terminal the daemon keeps for this port: its size, scrollback and
    /// the raw bytes kept to rebuild it.
    pub terminal: crate::terminal::TerminalConfig,
}

impl PortConfig {
    /// Compact framing summary, for example `115200 8N1 (RTS/CTS)`.
    #[must_use]
    pub fn framing_summary(&self) -> String {
        format!("{self}")
    }

    /// Maximum reconnect backoff as a duration.
    #[must_use]
    pub const fn reconnect_max_backoff(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.reconnect_max_backoff_ms)
    }
}

impl fmt::Display for PortConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {}{}{}{}",
            self.baudrate,
            self.data_bits,
            self.parity.letter(),
            self.stop_bits,
            self.flow_control.summary_suffix()
        )
    }
}

/// Deserialize a number that must not be zero.
fn non_zero<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de> + Default + PartialEq,
{
    let value = T::deserialize(deserializer)?;
    if value == T::default() {
        return Err(serde::de::Error::custom("must be greater than zero"));
    }
    Ok(value)
}

/// A user-defined macro: a sequence of steps.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MacroConfig {
    /// Human-readable description.
    #[serde(default)]
    pub description: String,
    /// Ordered steps to execute.
    pub steps: Vec<MacroStep>,
}

/// A single step in a macro sequence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "lowercase", deny_unknown_fields)]
pub enum MacroStep {
    /// Write bytes to the port (hex string or UTF-8).
    Write { value: String },
    /// Set DTR line.
    Dtr { value: bool },
    /// Set RTS line.
    Rts { value: bool },
    /// Delay in milliseconds.
    Delay { ms: u64 },
}

/// Steps of a built-in macro.
///
/// This is the only definition of the built-in sequences. Every transport and
/// the GUI resolve macros through [`Config::macro_steps`].
#[must_use]
pub fn builtin_macro(name: &str) -> Option<Vec<MacroStep>> {
    match name {
        "reset" => Some(vec![
            MacroStep::Dtr { value: false },
            MacroStep::Delay { ms: 100 },
            MacroStep::Dtr { value: true },
        ]),
        "enter_bootloader" => Some(vec![
            MacroStep::Rts { value: true },
            MacroStep::Dtr { value: false },
            MacroStep::Delay { ms: 50 },
            MacroStep::Dtr { value: true },
            MacroStep::Delay { ms: 50 },
            MacroStep::Rts { value: false },
        ]),
        // Espressif's USBJTAGSerialReset sequence. These booleans are serial
        // API assertion states: `true` asserts the active-low control line.
        // The repeated RTS write deliberately makes Windows usbser.sys
        // propagate the preceding DTR change.
        "enter_usb_bootloader" => Some(vec![
            MacroStep::Rts { value: false },
            MacroStep::Dtr { value: false },
            MacroStep::Delay { ms: 100 },
            MacroStep::Dtr { value: true },
            MacroStep::Rts { value: false },
            MacroStep::Delay { ms: 100 },
            MacroStep::Rts { value: true },
            MacroStep::Dtr { value: false },
            MacroStep::Rts { value: true },
            MacroStep::Delay { ms: 100 },
            MacroStep::Dtr { value: false },
            MacroStep::Rts { value: false },
        ]),
        "break" => Some(vec![MacroStep::Write {
            value: "0x00".into(),
        }]),
        _ => None,
    }
}

impl Default for PortConfig {
    fn default() -> Self {
        Self {
            baudrate: DEFAULT_BAUD,
            data_bits: DataBits::EIGHT,
            parity: Parity::None,
            stop_bits: StopBits::ONE,
            flow_control: FlowControl::None,
            delimiter: b'\n',
            auto_reconnect: true,
            reconnect_interval_ms: 1000,
            reconnect_max_backoff_ms: 30_000,
            max_buffer_lines: 0,
            terminal: crate::terminal::TerminalConfig::default(),
        }
    }
}

/// The configuration file `load_config` reads, if there is one.
#[must_use]
pub fn config_source(explicit_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit_path {
        return Some(path.to_path_buf());
    }
    if let Some(path) = paths::config_override() {
        return Some(path);
    }
    let mut candidates = vec![PathBuf::from("./devserial.toml")];
    if let Some(dir) = paths::config_dir() {
        candidates.push(dir.join("config.toml"));
    }
    candidates.into_iter().find(|path| path.exists())
}

/// Where a setting saved from a surface goes: the file that is read today,
/// or the user's configuration file when there is none yet.
#[must_use]
pub fn writable_config_path(explicit_path: Option<&Path>) -> Option<PathBuf> {
    config_source(explicit_path).or_else(|| paths::config_dir().map(|dir| dir.join("config.toml")))
}

/// The quit setting as the file says now, for a surface that should honour a
/// choice another window saved after it opened.
#[must_use]
pub fn saved_on_quit(path: &Path) -> Option<OnQuit> {
    let text = std::fs::read_to_string(path).ok()?;
    toml::from_str::<Config>(&text)
        .ok()
        .map(|config| config.daemon.on_quit)
}

/// The idle period as the file says now, as written there, for tests.
#[cfg(test)]
#[must_use]
pub fn saved_idle(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    toml::from_str::<Config>(&text)
        .ok()
        .map(|config| config.daemon.idle_timeout.to_string())
}

/// Save the daemon settings a surface changed, keeping everything else in the
/// file as it was: other sections, comments and formatting (#114).
///
/// # Errors
/// Returns an error when the file cannot be read, is not valid TOML, or cannot
/// be written.
pub fn save_daemon_settings(
    path: &Path,
    idle_timeout: Option<crate::lifecycle::IdleTimeout>,
    on_quit: Option<OnQuit>,
) -> Result<(), ConfigError> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(ConfigError::Io(path.to_path_buf(), e)),
    };
    let mut document: toml_edit::DocumentMut = text
        .parse()
        .map_err(|e: toml_edit::TomlError| ConfigError::Edit(path.to_path_buf(), e.to_string()))?;
    let daemon = document
        .entry("daemon")
        .or_insert_with(|| toml_edit::Item::Table(toml_edit::Table::new()))
        .as_table_mut()
        .ok_or_else(|| ConfigError::Edit(path.to_path_buf(), "[daemon] is not a table".into()))?;
    if let Some(timeout) = idle_timeout {
        daemon["idle_timeout"] = toml_edit::value(timeout.to_string());
    }
    if let Some(on_quit) = on_quit {
        let word = match on_quit {
            OnQuit::Ask => "ask",
            OnQuit::Stop => "stop",
            OnQuit::Keep => "keep",
        };
        daemon["on_quit"] = toml_edit::value(word);
    }
    let rendered = document.to_string();
    // What is written has to load again; a file the next start rejects would
    // be worse than the setting not being saved.
    toml::from_str::<Config>(&rendered)
        .map_err(|e| ConfigError::Edit(path.to_path_buf(), e.to_string()))?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| ConfigError::Io(path.to_path_buf(), e))?;
    }
    // Write to the file the path leads to: renaming over a symlink would
    // replace the link with a regular file and leave its target stale.
    let target = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    write_replacing(&target, &rendered).map_err(|e| ConfigError::Io(path.to_path_buf(), e))
}

/// Replace a file through a staging file next to it, keeping its permissions.
fn write_replacing(target: &Path, content: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);
    // Process id and a counter keep two writers, in this or another process,
    // from sharing a staging file.
    let name = target.file_name().map_or_else(
        || "config".to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let staging = target.with_file_name(format!(
        ".{name}.{}.{}.saving",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    // A new file may end up holding a token, so it starts owner-only.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let result = (|| {
        let mut file = options.open(&staging)?;
        file.write_all(content.as_bytes())?;
        // An existing file keeps the mode its owner gave it.
        if let Ok(meta) = std::fs::metadata(target) {
            file.set_permissions(meta.permissions())?;
        }
        file.sync_all()?;
        drop(file);
        std::fs::rename(&staging, target)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&staging);
    }
    result
}

/// Load configuration from an explicit path, the environment, or discovery.
///
/// Discovery order:
/// 1. `explicit_path` (from `--config`)
/// 2. `DEVSERIAL_CONFIG`
/// 3. `./devserial.toml`
/// 4. `~/.config/devserial/config.toml` (`%APPDATA%\devserial\config.toml`)
///
/// If no file is found, returns the default configuration.
///
/// # Errors
/// Returns an error if a file exists but cannot be read or parsed, and if an
/// explicitly requested file does not exist.
pub fn load_config(explicit_path: Option<&Path>) -> Result<Config, ConfigError> {
    if let Some(path) = explicit_path {
        return load_required(path);
    }
    if let Some(path) = paths::config_override() {
        return load_required(&path);
    }

    let mut candidates = vec![PathBuf::from("./devserial.toml")];
    if let Some(dir) = paths::config_dir() {
        candidates.push(dir.join("config.toml"));
    }

    for path in &candidates {
        if path.exists() {
            let config = load_required(path)?;
            tracing::info!(path = %path.display(), "loaded configuration");
            return Ok(config);
        }
    }

    tracing::info!("no configuration file found, using defaults");
    Ok(Config::default())
}

fn load_required(path: &Path) -> Result<Config, ConfigError> {
    if !path.exists() {
        return Err(ConfigError::Missing(path.to_path_buf()));
    }
    let content =
        std::fs::read_to_string(path).map_err(|e| ConfigError::Io(path.to_path_buf(), e))?;
    toml::from_str(&content).map_err(|e| ConfigError::Parse(path.to_path_buf(), Box::new(e)))
}

/// Configuration loading errors.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("configuration file not found: {}", .0.display())]
    Missing(PathBuf),
    #[error("failed to read config file {}: {}", .0.display(), .1)]
    Io(PathBuf, std::io::Error),
    #[error("failed to parse config file {}: {}", .0.display(), .1)]
    // The toml error is boxed: it is 96 bytes on its own, which put
    // ConfigError at 120 and CliError with it. That sits one byte under
    // clippy's result_large_err threshold on macOS and over it on Windows, so
    // the lint fired only there. Boxing leaves margin on every platform.
    Parse(PathBuf, Box<toml::de::Error>),
    #[error("could not save to config file {}: {}", .0.display(), .1)]
    Edit(PathBuf, String),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_default_config() {
        let config = Config::default();
        assert_eq!(config.global.flush_interval_ms, 100);
        assert_eq!(config.global.flush_batch_size, 1000);
        assert!(config.ports.is_empty());
        assert!(config.macros.is_empty());
    }

    #[test]
    fn test_deserialize_empty_toml() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.global.flush_interval_ms, 100);
        assert_eq!(config.global.flush_batch_size, 1000);
    }

    #[test]
    fn test_deserialize_partial_toml() {
        let toml_str = r"
[global]
flush_interval_ms = 50
";
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.global.flush_interval_ms, 50);
        assert_eq!(config.global.flush_batch_size, 1000); // default
    }

    #[test]
    fn test_deserialize_full_config() {
        let toml_str = r#"
[global]
data_dir = "/tmp/serial"
archive_dir = "/tmp/serial/archive"
flush_interval_ms = 200
flush_batch_size = 500
log_level = "debug"

[ports."/dev/ttyUSB0"]
baudrate = 9600
data_bits = 8
parity = "none"
stop_bits = 1
flow_control = "none"
auto_reconnect = true

[ports."/dev/ttyUSB1"]
baudrate = 115200

[macros.reset_esp32]
description = "Reset ESP32 via DTR toggle"
steps = [
    { action = "dtr", value = false },
    { action = "delay", ms = 100 },
    { action = "dtr", value = true },
]
"#;
        let config: Config = toml::from_str(toml_str).unwrap();
        assert_eq!(config.global.flush_interval_ms, 200);
        assert_eq!(config.ports.len(), 2);
        assert_eq!(config.ports["/dev/ttyUSB0"].baudrate, 9600);
        assert_eq!(config.ports["/dev/ttyUSB1"].baudrate, 115_200);
        assert_eq!(config.macros.len(), 1);
        assert_eq!(config.macros["reset_esp32"].steps.len(), 3);
    }

    #[test]
    fn discovery_is_off_unless_asked_for() {
        let config: Config = toml::from_str("").unwrap();
        assert!(!config.discovery.advertise);
        assert_eq!(config.discovery.ssh_port, 22);

        let config: Config =
            toml::from_str("[discovery]\nadvertise = true\nname = \"bench\"\nssh_port = 2222\n")
                .unwrap();
        assert!(config.discovery.advertise);
        assert_eq!(config.discovery.name, "bench");
        assert_eq!(config.discovery.ssh_port, 2222);

        assert!(toml::from_str::<Config>("[discovery]\nadvertize = true\n").is_err());
    }

    #[test]
    fn the_ssh_server_is_off_unless_asked_for() {
        let config: Config = toml::from_str("").unwrap();
        assert_eq!(config.ssh_server, SshServerConfig::default());
        assert!(!config.ssh_server.enabled);

        let config: Config =
            toml::from_str("[ssh_server]\nenabled = true\nbind = \"192.0.2.7\"\nport = 2200\n")
                .unwrap();
        assert!(config.ssh_server.enabled);
        assert_eq!(config.ssh_server.bind, "192.0.2.7");
        assert_eq!(config.ssh_server.port, 2200);

        assert!(toml::from_str::<Config>("[ssh_server]\nenable = true\n").is_err());
    }

    #[test]
    fn test_invalid_toml() {
        let result: Result<Config, _> = toml::from_str("invalid = [[[");
        assert!(result.is_err());
    }

    #[test]
    fn test_unknown_key_is_rejected() {
        let result: Result<Config, _> = toml::from_str("[global]\nflush_intervall_ms = 5\n");
        assert!(
            result.is_err(),
            "a misspelled key must not be silently ignored"
        );
    }

    #[test]
    fn test_invalid_parity_is_rejected() {
        let result: Result<Config, _> =
            toml::from_str("[ports.\"/dev/x\"]\nparity = \"sideways\"\n");
        assert!(result.is_err());
    }

    #[test]
    fn test_invalid_data_bits_is_rejected() {
        let result: Result<Config, _> = toml::from_str("[ports.\"/dev/x\"]\ndata_bits = 9\n");
        assert!(result.is_err());
    }

    #[test]
    fn test_missing_explicit_config_is_an_error() {
        let err = load_config(Some(Path::new("/nonexistent/path.toml"))).unwrap_err();
        assert!(err.to_string().contains("not found"));
    }

    #[test]
    fn test_load_config_with_tempfile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.toml");
        std::fs::write(&path, "[global]\nflush_interval_ms = 42\n").unwrap();

        let config = load_config(Some(&path)).unwrap();
        assert_eq!(config.global.flush_interval_ms, 42);
    }

    #[test]
    fn test_load_config_invalid_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.toml");
        std::fs::write(&path, "not valid toml [[[").unwrap();

        let result = load_config(Some(&path));
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(err.to_string().contains("failed to parse"));
    }

    #[test]
    fn test_port_config_defaults() {
        let port = PortConfig::default();
        assert_eq!(port.baudrate, 115_200);
        assert_eq!(port.data_bits, DataBits::EIGHT);
        assert_eq!(port.parity, Parity::None);
        assert_eq!(port.stop_bits, StopBits::ONE);
        assert!(port.auto_reconnect);
    }

    #[test]
    fn test_framing_summary() {
        let mut port = PortConfig::default();
        assert_eq!(port.framing_summary(), "115200 8N1");
        port.parity = Parity::Even;
        port.data_bits = DataBits::SEVEN;
        port.flow_control = FlowControl::Hardware;
        assert_eq!(port.framing_summary(), "115200 7E1 (RTS/CTS)");
    }

    #[test]
    fn test_macro_step_serialization() {
        let toml_str = r#"
description = "test"
steps = [
    { action = "write", value = "AT+RST\r\n" },
    { action = "delay", ms = 500 },
    { action = "dtr", value = true },
    { action = "rts", value = false },
]
"#;
        let m: MacroConfig = toml::from_str(toml_str).unwrap();
        assert_eq!(m.steps.len(), 4);
        assert!(matches!(&m.steps[0], MacroStep::Write { value } if value == "AT+RST\r\n"));
        assert!(matches!(&m.steps[1], MacroStep::Delay { ms: 500 }));
        assert!(matches!(&m.steps[2], MacroStep::Dtr { value: true }));
        assert!(matches!(&m.steps[3], MacroStep::Rts { value: false }));
    }

    #[test]
    fn builtin_macros_resolve() {
        let config = Config::default();
        assert_eq!(config.macro_steps("reset").unwrap().len(), 3);
        assert_eq!(config.macro_steps("enter_bootloader").unwrap().len(), 6);
        assert_eq!(
            config.macro_steps("enter_usb_bootloader").unwrap().len(),
            12
        );
        assert_eq!(config.macro_steps("break").unwrap().len(), 1);
        assert!(config.macro_steps("nope").is_none());
    }

    #[test]
    fn usb_bootloader_macro_matches_espressif_control_line_sequence() {
        use MacroStep::{Delay, Dtr, Rts};

        assert_eq!(
            builtin_macro("enter_usb_bootloader").unwrap(),
            vec![
                Rts { value: false },
                Dtr { value: false },
                Delay { ms: 100 },
                Dtr { value: true },
                Rts { value: false },
                Delay { ms: 100 },
                Rts { value: true },
                Dtr { value: false },
                Rts { value: true },
                Delay { ms: 100 },
                Dtr { value: false },
                Rts { value: false },
            ]
        );
    }

    #[test]
    fn user_macro_overrides_builtin() {
        let mut config = Config::default();
        config.macros.insert(
            "reset".into(),
            MacroConfig {
                description: String::new(),
                steps: vec![MacroStep::Delay { ms: 1 }],
            },
        );
        assert_eq!(config.macro_steps("reset").unwrap().len(), 1);
        let names = config.available_macros();
        assert_eq!(names.iter().filter(|n| *n == "reset").count(), 1);
        assert!(names.contains(&"enter_bootloader".to_string()));
    }

    #[test]
    fn log_directive_falls_back_for_unknown_level() {
        let mut global = GlobalConfig::default();
        assert_eq!(global.log_directive(), "info");
        global.log_level = "DEBUG".into();
        assert_eq!(global.log_directive(), "debug");
        global.log_level = "loud".into();
        assert_eq!(global.log_directive(), "info");
    }

    /// #114: saving a daemon setting keeps the rest of the file as it was,
    /// comments included, and the result loads again.
    #[test]
    fn saving_daemon_settings_keeps_the_rest_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devserial.toml");
        let original =
            "# my settings\n[global]\nlog_level = \"debug\"   # loud\n\n[rest]\nport = 9700\n";
        std::fs::write(&path, original).unwrap();

        save_daemon_settings(&path, Some("30m".parse().unwrap()), Some(OnQuit::Keep)).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(saved.starts_with(original), "{saved}");
        assert!(saved.contains("idle_timeout = \"30m\""), "{saved}");
        assert!(saved.contains("on_quit = \"keep\""), "{saved}");

        let loaded = load_required(&path).unwrap();
        assert_eq!(loaded.daemon.idle_timeout.to_string(), "30m");
        assert_eq!(loaded.daemon.on_quit, OnQuit::Keep);
        assert_eq!(loaded.rest.port, 9700);

        // Changing one setting leaves the other alone.
        save_daemon_settings(&path, Some("0".parse().unwrap()), None).unwrap();
        let loaded = load_required(&path).unwrap();
        assert_eq!(loaded.daemon.idle_timeout.to_string(), "0");
        assert_eq!(loaded.daemon.on_quit, OnQuit::Keep);
    }

    /// A file that does not exist yet is created with just the setting.
    #[test]
    fn saving_creates_a_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/config.toml");
        save_daemon_settings(&path, None, Some(OnQuit::Stop)).unwrap();
        assert_eq!(load_required(&path).unwrap().daemon.on_quit, OnQuit::Stop);
    }

    /// A file that is not valid TOML is refused rather than overwritten.
    #[test]
    fn saving_into_a_broken_file_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("devserial.toml");
        std::fs::write(&path, "[global\n").unwrap();
        assert!(save_daemon_settings(&path, None, Some(OnQuit::Stop)).is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "[global\n");
    }

    #[test]
    fn a_missing_archive_dir_follows_a_configured_data_dir() {
        let config: Config = toml::from_str("[global]\ndata_dir = \"/srv/ds\"\n").unwrap();
        assert_eq!(config.global.archive_dir, PathBuf::from("/srv/ds/archive"));
        let pinned: Config =
            toml::from_str("[global]\ndata_dir = \"/srv/ds\"\narchive_dir = \"/elsewhere\"\n")
                .unwrap();
        assert_eq!(pinned.global.archive_dir, PathBuf::from("/elsewhere"));
        let default: Config = toml::from_str("").unwrap();
        assert_eq!(
            default.global.archive_dir,
            default.global.data_dir.join("archive")
        );
    }

    #[test]
    fn zero_intervals_and_baud_rates_are_rejected() {
        for text in [
            "[global]\nflush_interval_ms = 0\n",
            "[ports.\"/dev/x\"]\nreconnect_interval_ms = 0\n",
            "[ports.\"/dev/x\"]\nreconnect_max_backoff_ms = 0\n",
            "[ports.\"/dev/x\"]\nbaudrate = 0\n",
        ] {
            let error = toml::from_str::<Config>(text).unwrap_err().to_string();
            assert!(error.contains("greater than zero"), "{text}: {error}");
        }
        assert!(toml::from_str::<Config>("[ports.\"/dev/x\"]\nbaudrate = 9600\n").is_ok());
    }

    #[test]
    fn macros_reject_unknown_keys() {
        assert!(
            toml::from_str::<MacroConfig>("stepz = []\nsteps = []\n").is_err(),
            "unknown macro key"
        );
        assert!(
            toml::from_str::<MacroConfig>("steps = [{ action = \"delay\", ms = 5, mss = 1 }]\n")
                .is_err(),
            "unknown step key"
        );
    }

    #[cfg(unix)]
    #[test]
    fn saving_keeps_permissions_and_follows_a_symlink() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.toml");
        std::fs::write(&real, "[daemon]\non_quit = \"ask\"\n").unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o640)).unwrap();
        let link = dir.path().join("link.toml");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        save_daemon_settings(&link, None, Some(OnQuit::Keep)).unwrap();

        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the link was replaced by a file"
        );
        assert_eq!(saved_on_quit(&real), Some(OnQuit::Keep));
        let mode = std::fs::metadata(&real).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o640);
        let leftovers = std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .ends_with(".saving")
            })
            .count();
        assert_eq!(leftovers, 0);
    }
}
