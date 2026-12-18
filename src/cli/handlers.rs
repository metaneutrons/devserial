// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Command line handlers.
//!
//! Every handler builds a [`RequestPayload`], sends it through one shared
//! session and renders the response. The previous version repeated the runtime
//! setup, the daemon handshake and an `eprintln!` plus `process::exit` block in
//! each of sixteen functions.

use std::io::Read;
use std::path::PathBuf;
use std::time::Duration;

use crate::cli::output;
use crate::cli::{CliError, Command};
use crate::ipc::IpcClient;
use crate::paths;
use crate::protocol::{
    LinesPage, ReadWindow, RequestPayload, ResponsePayload, SearchMode, SearchOutcome,
};

/// Answer one request that arrived over `ssh` from `--remote` (the hidden
/// `ipc-bridge` command), using this machine's daemon.
///
/// # Errors
/// Returns an error if the runtime cannot be created or the request cannot
/// be read or answered.
pub fn ipc_bridge(socket: Option<PathBuf>, config: Option<PathBuf>) -> Result<(), CliError> {
    let endpoint = socket.unwrap_or_else(paths::default_socket_path);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let client = IpcClient::new(endpoint).with_config_path(config);
    runtime
        .block_on(crate::remote::run_bridge(client))
        .map_err(CliError::Message)
}

/// `devserial remote …`: the keys of the daemon's own SSH server on this
/// machine, and pairing this machine with another daemon.
///
/// # Errors
/// Returns a readable reason when the configuration, a key or a link cannot
/// be used, or the pairing fails.
#[cfg(feature = "ssh")]
pub fn remote_keys(
    action: crate::cli::RemoteAction,
    config_path: Option<&std::path::Path>,
) -> Result<(), CliError> {
    use crate::cli::RemoteAction;

    let config = crate::config::load_config(config_path)?;
    let dir = crate::ssh::keys::state_dir(&config.global.data_dir);
    match action {
        RemoteAction::Key { to_file } => remote_key(to_file),
        RemoteAction::Allow { key } => remote_allow(&dir, key, &config),
        RemoteAction::Revoke { key } => {
            let removed = crate::ssh::keys::revoke(&dir, &key).map_err(CliError::Message)?;
            if removed == 0 {
                return Err(CliError::msg("no allowed key matches"));
            }
            println!("{removed} key(s) removed. Connections already open stay until they end.");
            Ok(())
        }
        RemoteAction::List => remote_list(&dir, &config),
        RemoteAction::Invite { host, valid } => remote_invite(&dir, host, valid, &config),
        RemoteAction::Code { valid, withdraw } => remote_code(&dir, valid, withdraw, &config),
        RemoteAction::Pair { target, code } if target.contains('#') => {
            if code.is_some() {
                return Err(CliError::msg("a link pairs without a code"));
            }
            remote_pair(&target)
        }
        RemoteAction::Pair { target, code } => remote_pair_by_code(&target, code),
    }
}

/// `devserial remote key`.
#[cfg(feature = "ssh")]
fn remote_key(to_file: bool) -> Result<(), CliError> {
    let options = crate::ssh::client::ClientOptions::for_user();
    let store = &options.store;
    // The public half is printed without reading the keychain where it can.
    let key = if to_file {
        store
            .move_to_file()
            .map_err(CliError::Message)?
            .public_key()
            .clone()
    } else if let Some(key) = store.public_key().map_err(CliError::Message)? {
        key
    } else {
        store
            .load_or_create()
            .map_err(CliError::Message)?
            .public_key()
            .clone()
    };
    let line = key.to_openssh().map_err(|e| CliError::msg(e.to_string()))?;
    println!("{line}");
    eprintln!(
        "Kept in {}. On the other machine: devserial remote allow \"{line}\"",
        options.store.location()
    );
    Ok(())
}

/// `devserial remote allow`.
#[cfg(feature = "ssh")]
fn remote_allow(
    dir: &std::path::Path,
    key: String,
    config: &crate::config::Config,
) -> Result<(), CliError> {
    use crate::ssh::keys;
    let text = if key == "-" {
        let mut text = String::new();
        std::io::stdin().read_to_string(&mut text)?;
        text
    } else if std::path::Path::new(&key).is_file() {
        std::fs::read_to_string(&key)
            .map_err(|e| CliError::msg(format!("cannot read {key}: {e}")))?
    } else {
        key
    };
    let given = keys::parse_public_keys(&text).map_err(CliError::Message)?;
    let added = keys::allow(dir, &given).map_err(CliError::Message)?;
    for key in &given {
        println!("{}  {}", keys::fingerprint(key), key.comment());
    }
    println!(
        "{added} key(s) added, {} already allowed.",
        given.len() - added
    );
    if !config.ssh_server.enabled {
        println!("{}", ssh_server_off_hint());
    }
    Ok(())
}

/// The host name a link names: the one given, or this machine's `.local`
/// name.
#[cfg(feature = "ssh")]
fn link_host(host: Option<String>) -> Result<String, CliError> {
    host.map_or_else(
        || {
            crate::discovery::local_host_label()
                .map(|label| format!("{label}.local"))
                .ok_or_else(|| {
                    CliError::msg("this machine's name is unusable in a link; give --host")
                })
        },
        Ok,
    )
}

/// `devserial remote list`.
#[cfg(feature = "ssh")]
fn remote_list(dir: &std::path::Path, config: &crate::config::Config) -> Result<(), CliError> {
    use crate::ssh::keys;
    let host = keys::host_key(dir).map_err(CliError::Message)?;
    let fingerprint = keys::fingerprint(host.public_key());
    println!("Host key: {fingerprint}");
    // Without a token: for a machine whose key is allowed here already, to
    // learn this host key from.
    if let Ok(name) = link_host(None) {
        println!(
            "Link for a machine whose key is allowed: {}",
            crate::ssh::link::link(&name, config.ssh_server.port, &fingerprint, None)
        );
    }
    if config.ssh_server.enabled {
        println!(
            "SSH server: on, {}:{}",
            config.ssh_server.bind, config.ssh_server.port
        );
    } else {
        println!("SSH server: off. {}", ssh_server_off_hint());
    }
    let allowed = keys::allowed_keys(dir).map_err(CliError::Message)?;
    if allowed.is_empty() {
        println!("No key is allowed yet.");
    } else {
        println!("Allowed keys:");
        for key in &allowed {
            println!("  {}  {}", keys::fingerprint(key), key.comment());
        }
    }
    Ok(())
}

/// `devserial remote invite`.
#[cfg(feature = "ssh")]
fn remote_invite(
    dir: &std::path::Path,
    host: Option<String>,
    valid: crate::lifecycle::IdleTimeout,
    config: &crate::config::Config,
) -> Result<(), CliError> {
    use crate::ssh::{invite, keys};
    // A link is as good as a key while it is valid, so it is meant to be
    // used soon, not kept.
    const LONGEST: std::time::Duration = std::time::Duration::from_hours(24);
    if valid.0.is_zero() || valid.0 > LONGEST {
        return Err(CliError::msg(
            "an invitation is valid for some time, at most 24h",
        ));
    }
    let host = link_host(host)?;
    let host_key = keys::host_key(dir).map_err(CliError::Message)?;
    let token = invite::create(dir, valid.0).map_err(CliError::Message)?;
    let fingerprint = keys::fingerprint(host_key.public_key());
    println!(
        "{}",
        crate::ssh::link::link(&host, config.ssh_server.port, &fingerprint, Some(&token))
    );
    eprintln!(
        "Works once, for {}. On the other machine: devserial remote pair '<link>'",
        crate::lifecycle::format_remaining(valid.0.as_secs())
    );
    if !config.ssh_server.enabled {
        eprintln!("{}", ssh_server_off_hint());
    }
    Ok(())
}

/// `devserial remote code`.
#[cfg(feature = "ssh")]
fn remote_code(
    dir: &std::path::Path,
    valid: crate::lifecycle::IdleTimeout,
    withdraw: bool,
    config: &crate::config::Config,
) -> Result<(), CliError> {
    use crate::ssh::pake;
    if withdraw {
        pake::withdraw(dir);
        println!("No pairing code is pending now.");
        return Ok(());
    }
    if valid.0.is_zero() || valid.0 > pake::MAX_VALIDITY {
        return Err(CliError::msg("a code is valid for some time, at most 1h"));
    }
    let code = pake::create(dir, valid.0).map_err(CliError::Message)?;
    println!("{}", pake::display(&code));
    let name = crate::discovery::local_host_label().unwrap_or_else(|| "this machine".to_string());
    eprintln!(
        "Works once, for {}, {} wrong tries end it. On the other machine: pick {name} and type \
         the code, or run devserial remote pair {name}",
        crate::lifecycle::format_remaining(valid.0.as_secs()),
        pake::MAX_TRIES
    );
    if !config.ssh_server.enabled {
        eprintln!("{}", ssh_server_off_hint());
    } else if !config.discovery.advertise {
        eprintln!(
            "This daemon does not announce itself; set `[discovery] advertise = true` so other \
             machines find it, or name it by host there."
        );
    }
    Ok(())
}

/// `devserial remote pair` with a name or host and a code.
#[cfg(feature = "ssh")]
fn remote_pair_by_code(name: &str, code: Option<String>) -> Result<(), CliError> {
    let target = pairing_target(name)?;
    let code = if let Some(code) = code {
        code
    } else {
        use std::io::Write as _;
        eprint!("Code shown on {}: ", target.describe());
        let _ = std::io::stderr().flush();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        line
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let options = crate::ssh::client::ClientOptions::for_user();
    let host = runtime
        .block_on(crate::ssh::client::pair_by_code(&target, &code, &options))
        .map_err(CliError::Message)?;
    println!(
        "Paired with {} (host key {host}). Reach that daemon with --remote {}",
        target.describe(),
        target.spec()
    );
    Ok(())
}

/// The daemon a pairing by code goes to: a `devserial://` target, a host
/// with an optional port, or the name of a daemon announced on the network.
#[cfg(feature = "ssh")]
fn pairing_target(name: &str) -> Result<crate::remote::RemoteTarget, CliError> {
    use crate::ssh::link::SCHEME;
    let spec = if name.starts_with(SCHEME) {
        name.to_string()
    } else if name.contains('.') || name.contains(':') {
        format!("{SCHEME}{name}")
    } else {
        let found = crate::discovery::browse(crate::discovery::DEFAULT_BROWSE_WINDOW)
            .map_err(CliError::Message)?;
        let daemon = found
            .into_iter()
            .find(|found| found.own_server && found.name.eq_ignore_ascii_case(name))
            .ok_or_else(|| {
                CliError::msg(format!(
                    "no daemon named {name} with its own SSH server answered on this network; \
                     name it by host (`{name}.local`) or check `devserial discover`"
                ))
            })?;
        daemon.destination()
    };
    let target = crate::remote::RemoteTarget::parse(&spec, None).map_err(CliError::Message)?;
    if !target.is_builtin() {
        return Err(CliError::msg("pairing by code needs a devserial:// daemon"));
    }
    Ok(target)
}

/// `devserial remote pair`.
#[cfg(feature = "ssh")]
fn remote_pair(link: &str) -> Result<(), CliError> {
    let target = crate::remote::RemoteTarget::parse(link, None).map_err(CliError::Message)?;
    if !target.is_builtin() || target.pairing().is_none() {
        return Err(CliError::msg(
            "that is not a link from `devserial remote invite` (devserial://…#fp=…)",
        ));
    }
    let spec = target.spec();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let ping = |target: crate::remote::RemoteTarget| {
        let client = IpcClient::new(paths::default_socket_path()).with_remote(Some(target));
        runtime.block_on(client.send(RequestPayload::Ping))
    };
    // A machine that already gets in leaves the invitation unused, so it can
    // still pair another one. The daemon would let it in without spending the
    // token anyway; asking first is what makes the answer true.
    let plain = crate::remote::RemoteTarget::parse(&spec, None).map_err(CliError::Message)?;
    if matches!(ping(plain), Ok(ResponsePayload::Pong)) {
        println!(
            "Already paired; the link was not used and still works for another machine. \
             Reach that daemon with --remote {spec}"
        );
        return Ok(());
    }
    match ping(target)? {
        ResponsePayload::Pong => {
            println!("Paired. Reach that daemon with --remote {spec}");
            Ok(())
        }
        other => Err(CliError::msg(format!("unexpected answer: {other:?}"))),
    }
}

#[cfg(feature = "ssh")]
const fn ssh_server_off_hint() -> &'static str {
    "This machine's SSH server is off; set `[ssh_server] enabled = true` and restart the daemon."
}

/// Polling interval while following a port.
const FOLLOW_INTERVAL: Duration = Duration::from_millis(50);
/// Lines requested per poll while following.
const FOLLOW_BATCH: u32 = 500;

/// A CLI session: one runtime, one client.
pub struct Session {
    client: IpcClient,
    runtime: tokio::runtime::Runtime,
}

impl Session {
    /// Create a session for the given endpoint.
    ///
    /// # Errors
    /// Returns an error if the Tokio runtime cannot be created.
    pub fn new(socket: Option<PathBuf>, config: Option<PathBuf>) -> Result<Self, CliError> {
        let endpoint = socket.unwrap_or_else(paths::default_socket_path);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Self {
            client: IpcClient::new(endpoint).with_config_path(config),
            runtime,
        })
    }

    /// Send this session's requests to the daemon of another machine.
    #[must_use]
    pub fn with_remote(mut self, remote: Option<crate::remote::RemoteTarget>) -> Self {
        self.client = self.client.with_remote(remote);
        self
    }

    /// Where this session's requests go, for messages.
    #[must_use]
    pub fn describe(&self) -> String {
        self.client.describe()
    }

    /// The endpoint this session talks to.
    #[must_use]
    pub fn endpoint(&self) -> &std::path::Path {
        self.client.endpoint()
    }

    /// Send a request, starting the daemon first if it is not running.
    ///
    /// # Errors
    /// Returns an error if the daemon cannot be reached or reports a failure.
    pub fn request(&self, payload: RequestPayload) -> Result<ResponsePayload, CliError> {
        let response = self.runtime.block_on(self.client.send_starting(payload));
        self.warn_once();
        Ok(response?)
    }

    /// Say on stderr, once per process, when the daemon is another build
    /// than this one (#115). Stdout, and with it `--json`, stays clean.
    pub fn warn_once(&self) {
        if !BUILD_CHECKED.swap(true, std::sync::atomic::Ordering::SeqCst)
            && let Some(warning) = self.runtime.block_on(self.client.build_warning())
        {
            eprintln!("{warning}");
        }
    }

    /// Send a request without starting a daemon.
    ///
    /// # Errors
    /// Returns an error if the daemon is not reachable.
    pub fn request_existing(&self, payload: RequestPayload) -> Result<ResponsePayload, CliError> {
        let response = self.runtime.block_on(self.client.send(payload));
        self.warn_once();
        Ok(response?)
    }
}

/// Whether this process has compared its build with the daemon's (#115).
static BUILD_CHECKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Response of an unexpected shape, which would be an engine bug.
fn unexpected(payload: &ResponsePayload) -> CliError {
    CliError::msg(format!("unexpected response from daemon: {payload:?}"))
}

/// Route a remote command to its handler.
///
/// # Errors
/// Returns the handler's error.
#[allow(clippy::too_many_lines)]
pub fn run_remote(session: &Session, command: Command, color: bool) -> Result<(), CliError> {
    match command {
        Command::List { json } => list(session, json),

        Command::Open { port, line } => {
            let response = session.request(RequestPayload::OpenPort {
                name: port,
                settings: line.to_settings()?,
            })?;
            match response {
                ResponsePayload::PortOpened {
                    name,
                    config_summary,
                } => {
                    println!("Opened {name} ({config_summary})");
                    Ok(())
                }
                ResponsePayload::PortReconfigured {
                    name,
                    config_summary,
                } => {
                    println!("Reconfigured {name} ({config_summary})");
                    Ok(())
                }
                other => Err(unexpected(&other)),
            }
        }

        Command::Close { port } => {
            let response = session.request(RequestPayload::ClosePort { name: port })?;
            let ResponsePayload::PortClosed { name } = response else {
                return Err(unexpected(&response));
            };
            println!("Closed {name}");
            Ok(())
        }

        Command::Read {
            port,
            tail,
            from,
            after,
            since,
            limit,
            wait_ms,
            follow,
            timestamps,
            json,
            raw,
            bytes,
        } => {
            if let Some(format) = bytes {
                let window = crate::protocol::BytesWindow {
                    after_id: after,
                    tail_bytes: tail.map(u64::from),
                    since_ns: parse_time(since.as_deref())?,
                    limit_bytes: limit.or(tail).map(u64::from),
                    wait_ms: Some(wait_ms),
                };
                let printer = output::BytesPrinter::new(format, json, timestamps);
                return read_bytes(session, &port, window, printer, follow);
            }
            let style = output::LineStyle {
                timestamps,
                json,
                color,
                raw,
            };
            let window = ReadWindow {
                start_id: from,
                after_id: after,
                tail,
                since_ns: parse_time(since.as_deref())?,
                // The last 500 lines are 500 lines: with the default limit
                // in force, `--tail 500` gave the oldest hundred of them.
                limit: Some(
                    limit
                        .or(tail)
                        .unwrap_or(crate::protocol::DEFAULT_READ_LIMIT),
                ),
                wait_ms: Some(wait_ms),
            };
            if follow {
                follow_port(session, &port, window, style)
            } else {
                let page = read_page(session, &port, window)?;
                for line in &page.lines {
                    output::print_line(line, style);
                }
                if let Some(open) = &page.open_line {
                    output::print_open_line(open, style);
                }
                Ok(())
            }
        }

        Command::Write {
            port,
            data,
            hex,
            text,
            newline,
        } => write(session, &port, data, hex, text, newline),

        Command::Break { port, duration_ms } => {
            let response = session.request(RequestPayload::SendBreak {
                port: port.clone(),
                duration_ms: Some(duration_ms),
            })?;
            let ResponsePayload::BreakSuccess { duration_ms } = response else {
                return Err(unexpected(&response));
            };
            println!("Sent serial BREAK pulse ({duration_ms}ms) on {port}");
            Ok(())
        }

        Command::Send {
            port,
            file,
            protocol,
        } => {
            println!("Sending '{file}' to {port} using {protocol:?}...");
            let response = session.request(RequestPayload::SendFile {
                port,
                file_path: daemon_path(session, file)?,
                protocol,
            })?;
            let ResponsePayload::TransferSuccess {
                bytes_transferred,
                file_name,
                protocol,
                ..
            } = response
            else {
                return Err(unexpected(&response));
            };
            println!("Sent {bytes_transferred} bytes ({file_name}) via {protocol:?}");
            Ok(())
        }

        Command::Recv {
            port,
            output: out_dir,
            protocol,
        } => {
            println!(
                "Waiting to receive a file from {port} into '{out_dir}' using {protocol:?}..."
            );
            let response = session.request(RequestPayload::ReceiveFile {
                port,
                output_dir: daemon_path(session, out_dir)?,
                protocol,
            })?;
            let ResponsePayload::TransferSuccess {
                bytes_transferred,
                file_name,
                path,
                ..
            } = response
            else {
                return Err(unexpected(&response));
            };
            let location = path.unwrap_or(file_name);
            println!("Received {bytes_transferred} bytes into '{location}'");
            Ok(())
        }

        Command::Signal { port, dtr, rts } => {
            let response = session.request(RequestPayload::SetSignal {
                port: port.clone(),
                dtr,
                rts,
            })?;
            let ResponsePayload::SignalSuccess { applied } = response else {
                return Err(unexpected(&response));
            };
            println!("Set {} on {port}", applied.join(", "));
            Ok(())
        }

        Command::Macro { port, name } => {
            let response = session.request(RequestPayload::ExecuteMacro {
                port: port.clone(),
                macro_name: name.clone(),
            })?;
            let ResponsePayload::MacroSuccess { executed_steps } = response else {
                return Err(unexpected(&response));
            };
            println!(
                "Executed macro '{name}' on {port} ({} steps: {})",
                executed_steps.len(),
                executed_steps.join(" → ")
            );
            Ok(())
        }

        Command::Search {
            port,
            query,
            mode,
            start,
            end,
            limit,
            json,
        } => search(
            session,
            &port,
            &query,
            mode,
            parse_time(start.as_deref())?,
            parse_time(end.as_deref())?,
            limit,
            json,
            color,
        ),

        Command::Export {
            port,
            output: out_path,
            format,
            start,
            end,
        } => {
            let response = session.request(RequestPayload::Export {
                port,
                output_path: daemon_path(session, out_path)?,
                file_format: Some(format),
                start_line: start,
                end_line: end,
            })?;
            let ResponsePayload::ExportSuccess {
                lines_exported,
                path,
                file_format,
            } = response
            else {
                return Err(unexpected(&response));
            };
            println!("Exported {lines_exported} lines to {path} (format: {file_format})");
            Ok(())
        }

        Command::Clear { port, archive } => {
            let response = session.request(RequestPayload::Clear {
                port: port.clone(),
                archive_current: Some(archive),
            })?;
            let ResponsePayload::ClearSuccess {
                lines_cleared,
                archive_path,
            } = response
            else {
                return Err(unexpected(&response));
            };
            match archive_path {
                Some(path) => {
                    println!("Cleared buffer on {port} ({lines_cleared} lines archived to {path})");
                }
                None => println!("Cleared buffer on {port} ({lines_cleared} lines removed)"),
            }
            Ok(())
        }

        Command::Delete {
            port,
            above,
            below,
            no_archive,
            dry_run,
        } => {
            let response = session.request(RequestPayload::DeleteLines {
                port: port.clone(),
                above,
                below,
                through: None,
                archive_current: Some(!no_archive),
                dry_run: Some(dry_run),
            })?;
            let ResponsePayload::LinesDeleted {
                lines,
                archive_path,
                dry_run,
            } = response
            else {
                return Err(unexpected(&response));
            };
            let place = match (above, below) {
                (Some(id), _) => format!("above line {id}"),
                (_, Some(id)) => format!("below line {id}"),
                _ => String::new(),
            };
            match (dry_run, archive_path) {
                (true, _) => println!("Would delete {lines} lines {place} on {port}"),
                (false, Some(path)) => {
                    println!(
                        "Deleted {lines} lines {place} on {port} (copy of the buffer in {path})"
                    );
                }
                (false, None) => println!("Deleted {lines} lines {place} on {port}"),
            }
            Ok(())
        }

        Command::Stats { port, json } => {
            let response = session.request(RequestPayload::GetStatus { port })?;
            let ResponsePayload::Status { name, state, stats } = response else {
                return Err(unexpected(&response));
            };
            output::print_status(&name, &state, &stats, json)
        }

        #[cfg(feature = "esp")]
        Command::Flash {
            port,
            firmware,
            baud,
            before,
            layout,
            monitor,
        } => {
            let firmware = daemon_path(session, firmware)?;
            let mut layout = layout;
            layout.partition_table = layout
                .partition_table
                .map(|file| daemon_path(session, file))
                .transpose()?;
            layout.bootloader = layout
                .bootloader
                .map(|file| daemon_path(session, file))
                .transpose()?;
            flash(
                session,
                &FlashJob {
                    port: &port,
                    firmware: &firmware,
                    baud,
                    reset: before,
                    layout,
                },
                monitor,
                color,
            )
        }

        #[cfg(feature = "esp")]
        Command::ReadFlash {
            port,
            file,
            address,
            length,
            baud,
            before,
        } => {
            let file_path = daemon_path(session, file)?;
            let response = session.request(RequestPayload::EspReadFlash {
                port,
                file_path,
                address,
                length,
                baud,
                reset: before,
            })?;
            let ResponsePayload::EspSuccess(output) = response else {
                return Err(unexpected(&response));
            };
            println!("{output}");
            Ok(())
        }

        // Handled before reaching this router.
        Command::Mcp
        | Command::Daemon { .. }
        | Command::About
        | Command::Discover { .. }
        | Command::Skill { .. }
        | Command::IpcBridge => Err(CliError::msg("command is not a remote operation")),

        #[cfg(feature = "ssh")]
        Command::Remote { .. } | Command::SshServer => {
            Err(CliError::msg("command is not a remote operation"))
        }

        // Handled before reaching this router: it decides for itself whether
        // to start a daemon, which this router always does.
        #[cfg(feature = "rest")]
        Command::Rest { .. } => Err(CliError::msg("command is not a remote operation")),

        #[cfg(feature = "monitor")]
        Command::Gui | Command::Monitor { .. } | Command::MonitorSubprocess { .. } => {
            Err(CliError::msg("command is not a remote operation"))
        }

        #[cfg(feature = "tui")]
        Command::Tui { .. } => Err(CliError::msg("command is not a remote operation")),
    }
}

/// What `devserial rest` was asked to do, as the command line said it.
#[cfg(feature = "rest")]
#[derive(Debug, Default)]
pub struct RestSwitch {
    pub enable: bool,
    pub disable: bool,
    pub bind: Option<String>,
    pub port: Option<u16>,
    pub token_file: Option<std::path::PathBuf>,
    pub tls_cert: Option<std::path::PathBuf>,
    pub tls_key: Option<std::path::PathBuf>,
}

/// Show or change the HTTP interface.
///
/// Reporting the state does not start a daemon: asking whether something
/// listens must not be the thing that makes it listen. Enabling and disabling
/// do start one, because they are instructions rather than questions.
///
/// # Errors
/// Returns an error if the daemon cannot be reached or refuses the change.
#[cfg(feature = "rest")]
pub fn rest_control(session: &Session, switch: RestSwitch) -> Result<(), CliError> {
    let RestSwitch {
        enable,
        disable,
        bind,
        port,
        token_file,
        tls_cert,
        tls_key,
    } = switch;
    let token = token_file
        .map(|path| {
            std::fs::read_to_string(path)
                .map(|text| text.trim().to_string())
                .map_err(|e| CliError::msg(format!("cannot read the token file: {e}")))
        })
        .transpose()?
        .filter(|token| !token.is_empty());

    // The daemon reads the certificate and key, and its working directory is
    // not this one, so the paths go over as absolute ones.
    let absolute = |path: Option<std::path::PathBuf>| {
        path.map(|path| {
            std::path::absolute(&path).map_err(|error| {
                CliError::msg(format!("invalid path '{}': {error}", path.display()))
            })
        })
        .transpose()
    };
    let tls_cert = absolute(tls_cert)?;
    let tls_key = absolute(tls_key)?;

    let payload = if enable {
        RequestPayload::RestEnable {
            bind,
            port,
            token,
            tls_cert,
            tls_key,
        }
    } else if disable {
        RequestPayload::RestDisable
    } else {
        RequestPayload::RestStatus
    };

    let response = if enable || disable {
        session.request(payload)?
    } else {
        match session.request_existing(payload) {
            Ok(response) => response,
            Err(CliError::Ipc(crate::ipc::IpcError::Connect { .. })) => {
                println!("Daemon is not running, so nothing is listening.");
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    };

    let crate::protocol::ResponsePayload::RestState(state) = response else {
        return Err(CliError::msg("unexpected answer from the daemon"));
    };

    if state.listening {
        println!("REST is listening on {}", state.url());
    } else {
        println!("REST is off (configured for {})", state.url());
    }
    if let Some(reason) = state.reason {
        println!("  last attempt failed: {reason}");
    }
    println!(
        "  token: {}",
        if state.token_required {
            "required"
        } else {
            "not required on loopback"
        }
    );
    println!(
        "  tls:   {}",
        if state.tls {
            "on"
        } else {
            "off (plain HTTP, loopback only)"
        }
    );
    Ok(())
}

/// What `devserial daemon` was asked to do of a running daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonAction {
    /// Whether it runs, which build it is, its idle period and what holds it.
    Status,
    /// Stop it.
    Stop,
    /// Stop it and start one from this devserial (#115).
    Restart,
    /// Change its idle period until it stops.
    SetIdle(crate::lifecycle::IdleTimeout),
}

/// `devserial daemon` with a flag: ask the running daemon, change it, stop it
/// or restart it.
///
/// # Errors
/// Returns an error when the daemon cannot be reached for a change, or a
/// restart does not bring a new daemon up.
pub fn daemon_control(session: &Session, action: DaemonAction) -> Result<(), CliError> {
    match action {
        DaemonAction::Status => {
            // Asked of a running daemon only: a status check that started one
            // would report on a daemon nobody had.
            match session.request_existing(RequestPayload::GetLifecycle) {
                Ok(ResponsePayload::Lifecycle(state)) => {
                    println!(
                        "Daemon is RUNNING (endpoint: {})",
                        session.endpoint().display()
                    );
                    if let Ok(ResponsePayload::Identity(identity)) =
                        session.request_existing(RequestPayload::Identify)
                    {
                        print_identity(&identity);
                    }
                    print_lifecycle(&state);
                }
                Ok(other) => return Err(unexpected(&other)),
                Err(CliError::Ipc(crate::ipc::IpcError::Connect { .. })) => println!(
                    "Daemon is STOPPED (endpoint: {})",
                    session.endpoint().display()
                ),
                Err(e) => return Err(e),
            }
        }
        DaemonAction::SetIdle(timeout) => {
            match session.request_existing(RequestPayload::SetIdleTimeout {
                seconds: timeout.0.as_secs(),
            }) {
                Ok(ResponsePayload::Lifecycle(state)) => print_lifecycle(&state),
                Ok(other) => return Err(unexpected(&other)),
                Err(CliError::Ipc(crate::ipc::IpcError::Connect { .. })) => {
                    return Err(CliError::msg(
                        "the daemon is not running; start it with `devserial daemon --idle-timeout`",
                    ));
                }
                Err(e) => return Err(e),
            }
        }
        DaemonAction::Stop => match session.request_existing(RequestPayload::Shutdown) {
            Ok(_) => println!("Daemon shutdown requested."),
            Err(CliError::Ipc(crate::ipc::IpcError::Connect { .. })) => {
                println!("Daemon is not running.");
            }
            Err(e) => return Err(e),
        },
        DaemonAction::Restart => restart_daemon(session)?,
    }
    Ok(())
}

/// Stop the daemon, wait until it is gone, and start one from this binary.
/// The new daemon reopens the ports that were open, as after any start.
fn restart_daemon(session: &Session) -> Result<(), CliError> {
    match session.request_existing(RequestPayload::Shutdown) {
        Ok(_) => {}
        Err(CliError::Ipc(crate::ipc::IpcError::Connect { .. })) => {
            println!("No daemon was running.");
        }
        Err(e) => return Err(e),
    }
    let gone = (0..200).any(|_| {
        let stopped = matches!(
            session.request_existing(RequestPayload::Ping),
            Err(CliError::Ipc(crate::ipc::IpcError::Connect { .. }))
        );
        if !stopped {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        stopped
    });
    if !gone {
        return Err(CliError::msg("the daemon did not stop within ten seconds"));
    }
    match session.request(RequestPayload::Identify)? {
        ResponsePayload::Identity(identity) => {
            println!("Daemon restarted.");
            print_identity(&identity);
            Ok(())
        }
        other => Err(unexpected(&other)),
    }
}

/// Which build the daemon is, and from where.
fn print_identity(identity: &crate::identity::BuildIdentity) {
    match &identity.executable {
        Some(path) => println!("Build: {} from {path}", identity.short()),
        None => println!("Build: {}", identity.short()),
    }
}

/// The idle period, where it came from, and what keeps the daemon running.
/// What `devserial skill` was asked to do (#124).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillRequest {
    /// Show where the skill is and what would happen.
    Status,
    /// Install where it is missing; `ask` unless `--yes` was given.
    Install {
        /// Whether to ask before installing.
        ask: bool,
    },
    /// Stop offering it where it is missing.
    Decline,
    /// Remove the copies devserial installed and nobody changed.
    Remove,
}

/// `devserial skill`: the agent skill's state, or install, decline or remove
/// it (#124).
///
/// # Errors
/// Returns an error when the machine cannot be assessed, or an install is
/// asked for without a terminal to ask on and without `--yes`.
pub fn skill_control(request: SkillRequest) -> Result<(), CliError> {
    let agent = crate::agent_skill::agent().map_err(CliError::msg)?;
    match request {
        SkillRequest::Status => skill_status(&agent),
        SkillRequest::Install { ask } => skill_install(&agent, ask),
        SkillRequest::Decline => {
            let places = match agent.offer()? {
                Some(offer) => {
                    let places = offer.steps().len();
                    offer.decline()?;
                    places
                }
                None => 0,
            };
            println!(
                "Not offered again for {places} place(s). `devserial skill --install` still installs there."
            );
            Ok(())
        }
        SkillRequest::Remove => {
            let outcomes = agent.remove()?;
            if outcomes.is_empty() {
                println!("No copy of the skill to remove.");
            }
            for done in &outcomes {
                println!("{}", crate::agent_skill::outcome(done));
            }
            Ok(())
        }
    }
}

impl From<agent_skill_installer::Error> for CliError {
    fn from(error: agent_skill_installer::Error) -> Self {
        Self::msg(error.to_string())
    }
}

fn skill_status(agent: &agent_skill_installer::AgentSkill) -> Result<(), CliError> {
    use crate::agent_skill::{NAME, describe, undecided};
    let assessment = agent.status()?;
    println!("Agent skill {NAME} {}", env!("CARGO_PKG_VERSION"));
    if assessment.steps.is_empty() {
        println!("No AI tool with a skills folder was found.");
    }
    for step in &assessment.steps {
        println!("{}", describe(step, agent.catalog()));
    }
    for unserved in &assessment.plan.unserved {
        println!(
            "{} is installed but cannot be reached: {}",
            unserved.tool, unserved.reason
        );
    }
    if !undecided(&assessment).is_empty() {
        println!("\n`devserial skill --install` installs it, `--decline` stops offering it.");
    }
    Ok(())
}

fn skill_install(agent: &agent_skill_installer::AgentSkill, ask: bool) -> Result<(), CliError> {
    use crate::agent_skill::{describe, installable, outcome};
    use std::io::IsTerminal as _;

    let assessment = agent.status()?;
    let steps = installable(&assessment);
    if !steps.is_empty() {
        println!("The devserial skill would be installed into:");
        for step in steps {
            println!("  {}", describe(step, agent.catalog()));
        }
        if ask {
            if !std::io::stdin().is_terminal() {
                return Err(CliError::msg(
                    "not installed: add --yes to install without being asked",
                ));
            }
            print!("Install it there? [y/N] ");
            let _ = std::io::Write::flush(&mut std::io::stdout());
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            if !matches!(answer.trim(), "y" | "Y" | "yes") {
                println!("Not installed.");
                return Ok(());
            }
        }
    }
    // Also brings copies devserial installed earlier up to date.
    let outcomes = agent.install_everywhere()?;
    if outcomes.is_empty() {
        println!("Nothing to install: it is everywhere it can go.");
    }
    for done in &outcomes {
        println!("{}", outcome(done));
    }
    Ok(())
}

fn print_lifecycle(state: &crate::protocol::LifecycleState) {
    let period = crate::lifecycle::IdleTimeout(std::time::Duration::from_secs(state.idle_seconds));
    if state.idle_seconds == 0 {
        println!("Idle stop: never ({})", state.source);
    } else {
        println!("Idle period: {period} ({})", state.source);
    }
    if state.leases.is_empty() {
        if let Some(seconds) = state.stops_in_seconds {
            println!(
                "Stops by itself in: {} unless something happens",
                crate::lifecycle::format_remaining(seconds)
            );
        }
    } else {
        let held: Vec<String> = state.leases.iter().map(ToString::to_string).collect();
        println!("Held by: {}", held.join(", "));
    }
}

fn list(session: &Session, json: bool) -> Result<(), CliError> {
    // Hardware enumeration must work even without a daemon. A remote daemon
    // is the only one that can see the other machine's hardware, though.
    let hardware = if session.client.remote().is_some() {
        match session.request(RequestPayload::ListHardware)? {
            ResponsePayload::HardwarePorts(ports) => ports,
            other => return Err(unexpected(&other)),
        }
    } else {
        crate::engine::hardware_ports()
    };
    let managed = match session.request_existing(RequestPayload::ListPorts) {
        Ok(ResponsePayload::PortList(ports)) => Some(ports),
        Ok(other) => return Err(unexpected(&other)),
        Err(_) => None,
    };
    output::print_port_list(managed.as_deref(), &hardware, json)
}

fn read_page(session: &Session, port: &str, window: ReadWindow) -> Result<LinesPage, CliError> {
    let response = session.request(RequestPayload::ReadLines {
        port: port.to_string(),
        window,
    })?;
    match response {
        ResponsePayload::Lines(page) => Ok(page),
        other => Err(unexpected(&other)),
    }
}

/// How long one request of a byte follow waits at the daemon. The daemon
/// answers as soon as bytes arrive, so this only sets how often an idle
/// follow asks again and how quickly Ctrl+C is noticed.
const BYTES_FOLLOW_WAIT_MS: u64 = 1_000;

/// Print the raw log of a port, and with `follow` what arrives after it.
fn read_bytes(
    session: &Session,
    port: &str,
    window: crate::protocol::BytesWindow,
    mut printer: output::BytesPrinter,
    follow: bool,
) -> Result<(), CliError> {
    let request = |window| RequestPayload::ReadBytes {
        port: port.to_string(),
        window,
    };
    let first = if follow && window.after_id.is_none() && window.tail_bytes.is_none() {
        // Following starts at what arrives from now on, unless a start was
        // asked for: a full log is megabytes nobody asked to see.
        crate::protocol::BytesWindow {
            tail_bytes: Some(0),
            ..window
        }
    } else {
        window
    };
    let response = session.request(request(first))?;
    let ResponsePayload::Bytes(page) = response else {
        return Err(unexpected(&response));
    };
    for chunk in &page.chunks {
        printer.print(chunk);
    }
    if !follow {
        return Ok(());
    }

    let mut after = page.next_after_id;
    let _lease =
        crate::ipc::LeaseKeeper::start(session.client.clone(), crate::protocol::LeaseKind::Follow);
    session.runtime.block_on(async {
        let stop = tokio::signal::ctrl_c();
        tokio::pin!(stop);
        loop {
            let next = session.client.send(request(crate::protocol::BytesWindow {
                after_id: Some(after),
                wait_ms: Some(BYTES_FOLLOW_WAIT_MS),
                ..crate::protocol::BytesWindow::default()
            }));
            tokio::select! {
                _ = &mut stop => return Ok(()),
                response = next => {
                    let response = response?;
                    let ResponsePayload::Bytes(page) = response else {
                        return Err(unexpected(&response));
                    };
                    for chunk in &page.chunks {
                        printer.print(chunk);
                    }
                    after = page.next_after_id;
                }
            }
        }
    })
}

/// Stream new lines until interrupted.
fn follow_port(
    session: &Session,
    port: &str,
    window: ReadWindow,
    style: output::LineStyle,
) -> Result<(), CliError> {
    follow_until(session, port, window, style, async {
        let _ = tokio::signal::ctrl_c().await;
    })
}

/// Follow until `stop` completes, which for a person is Ctrl+C.
fn follow_until(
    session: &Session,
    port: &str,
    window: ReadWindow,
    style: output::LineStyle,
    stop: impl std::future::Future<Output = ()>,
) -> Result<(), CliError> {
    // The open line is drawn in place and redrawn as it grows, which only a
    // terminal can show. A pipe or JSON gets each line once, when it ends.
    let live = !style.json && std::io::IsTerminal::is_terminal(&std::io::stdout());
    let mut shown_open: Option<String> = None;
    // Seed from the requested window, then continue by id. A start that
    // was asked for is where the following begins; without one it is the
    // last lines.
    let starts_somewhere =
        window.start_id.is_some() || window.after_id.is_some() || window.since_ns.is_some();
    let initial = if starts_somewhere {
        ReadWindow {
            tail: None,
            wait_ms: None,
            ..window
        }
    } else {
        ReadWindow {
            tail: window.tail.or(Some(20)),
            limit: window.limit,
            ..ReadWindow::default()
        }
    };
    let mut page = read_page(session, port, initial)?;
    for line in &page.lines {
        output::print_line(line, style);
    }
    if live {
        redraw_open(&mut shown_open, &[], page.open_line.as_ref(), style);
    }
    let mut last_id = page.next_after_id;

    // Someone is watching, which is use of the daemon in its own right (#114),
    // whatever the polling interval below happens to be.
    let _lease =
        crate::ipc::LeaseKeeper::start(session.client.clone(), crate::protocol::LeaseKind::Follow);

    session.runtime.block_on(async {
        tokio::pin!(stop);
        loop {
            tokio::select! {
                () = &mut stop => {
                    return Ok(());
                }
                () = tokio::time::sleep(FOLLOW_INTERVAL) => {
                    let response = session
                        .client
                        .send(RequestPayload::ReadLines {
                            port: port.to_string(),
                            window: ReadWindow {
                                after_id: Some(last_id),
                                limit: Some(FOLLOW_BATCH),
                                ..ReadWindow::default()
                            },
                        })
                        .await?;
                    let ResponsePayload::Lines(next) = response else {
                        return Err(unexpected(&response));
                    };
                    if live {
                        redraw_open(&mut shown_open, &next.lines, next.open_line.as_ref(), style);
                    } else {
                        for line in &next.lines {
                            output::print_line(line, style);
                        }
                    }
                    if !next.lines.is_empty() {
                        last_id = next.next_after_id;
                    }
                    page = next;
                }
            }
        }
    })?;
    let _ = page;
    Ok(())
}

/// Print new lines and the open line on a terminal.
///
/// The open line stands on the last row without a line ending. Before
/// anything else is printed it is erased, so a prompt that has become a
/// stored line, or has grown, is not shown twice.
fn redraw_open(
    shown: &mut Option<String>,
    lines: &[crate::storage::StoredLine],
    open: Option<&crate::reader::OpenLine>,
    style: output::LineStyle,
) {
    use std::io::Write as _;

    let next = open.map(|open| output::format_open_line(open, style));
    if lines.is_empty() && next == *shown {
        return;
    }
    let mut stdout = std::io::stdout().lock();
    if shown.take().is_some() {
        // Back to the start of the row and clear it.
        let _ = write!(stdout, "\r\x1b[2K");
    }
    for line in lines {
        let _ = stdout.flush();
        drop(stdout);
        output::print_line(line, style);
        stdout = std::io::stdout().lock();
    }
    if let Some(text) = &next {
        let _ = write!(stdout, "{text}");
    }
    let _ = stdout.flush();
    *shown = next;
}

fn write(
    session: &Session,
    port: &str,
    data: Option<String>,
    hex: bool,
    text: bool,
    newline: bool,
) -> Result<(), CliError> {
    let mut payload = match data {
        Some(value) if value == "-" => read_stdin()?,
        Some(value) => value,
        None => {
            if std::io::IsTerminal::is_terminal(&std::io::stdin()) {
                return Err(CliError::msg(
                    "no data to write: pass it as an argument or pipe it via stdin",
                ));
            }
            read_stdin()?
        }
    };

    if newline {
        if hex {
            return Err(CliError::msg(
                "--newline cannot be combined with --hex; include 0D0A in the hex data instead",
            ));
        }
        payload.push_str("\r\n");
    }

    let response = session.request(RequestPayload::WriteData {
        port: port.to_string(),
        data: payload,
        is_hex: hex,
        literal: text,
    })?;
    let ResponsePayload::WriteSuccess { bytes_written } = response else {
        return Err(unexpected(&response));
    };
    println!("Wrote {bytes_written} bytes to {port}");
    Ok(())
}

fn read_stdin() -> Result<String, CliError> {
    let mut buf = String::new();
    std::io::stdin().read_to_string(&mut buf)?;
    Ok(buf)
}

#[allow(clippy::too_many_arguments)]
fn search(
    session: &Session,
    port: &str,
    query: &str,
    mode: SearchMode,
    start_ns: Option<i64>,
    end_ns: Option<i64>,
    limit: u32,
    json: bool,
    color: bool,
) -> Result<(), CliError> {
    let response = session.request(RequestPayload::Search {
        port: port.to_string(),
        query: query.to_string(),
        mode,
        start_ns,
        end_ns,
        limit: Some(limit),
    })?;
    let ResponsePayload::SearchResults(outcome) = response else {
        return Err(unexpected(&response));
    };
    print_search(&outcome, json, color)
}

fn print_search(outcome: &SearchOutcome, json: bool, color: bool) -> Result<(), CliError> {
    if json {
        println!("{}", serde_json::to_string_pretty(outcome)?);
        return Ok(());
    }
    println!("Found {} matching lines:", outcome.results.len());
    for line in &outcome.results {
        println!(
            "  [{}] {}",
            line.id,
            crate::color::ansi(&line.payload, crate::color::classify(&line.payload), color)
        );
    }
    if outcome.truncated {
        println!("(scan limit reached; later lines were not examined)");
    }
    Ok(())
}

/// What `devserial flash` was asked to do.
#[cfg(feature = "esp")]
struct FlashJob<'a> {
    port: &'a str,
    firmware: &'a str,
    baud: Option<u32>,
    reset: crate::protocol::EspResetBefore,
    layout: crate::protocol::EspFlashLayout,
}

/// A file path as the daemon has to be given it.
///
/// The daemon opens the file, and its working directory is that of whichever
/// command started it first, not this one. A relative path would there name
/// another file, or a stale one of the same name in another project, so it
/// goes over as an absolute one. A daemon on another machine gets the path as
/// typed: it names a file there, and its own SSH server takes a plain name in
/// its file directory.
fn daemon_path(session: &Session, path: String) -> Result<String, CliError> {
    if session.client.remote().is_some() {
        return Ok(path);
    }
    Ok(crate::paths::absolute_keeping_parents(&path)
        .ok_or_else(|| CliError::msg(format!("invalid path '{path}'")))?
        .to_string_lossy()
        .into_owned())
}

#[cfg(feature = "esp")]
fn flash(
    session: &Session,
    job: &FlashJob<'_>,
    monitor: bool,
    color: bool,
) -> Result<(), CliError> {
    let (port, firmware) = (job.port, job.firmware);
    println!("Flashing firmware {firmware} to {port}...");
    let response = session.request(RequestPayload::EspFlash {
        port: port.to_string(),
        firmware_path: firmware.to_string(),
        baud: job.baud,
        reset: job.reset,
        layout: job.layout.clone(),
    })?;
    let ResponsePayload::EspSuccess(output) = response else {
        return Err(unexpected(&response));
    };
    print!("{output}");

    if monitor {
        println!("\n━━━ Following serial output (Ctrl+C to exit) ━━━\n");
        return follow_port(
            session,
            port,
            ReadWindow::default(),
            output::LineStyle {
                color,
                ..output::LineStyle::default()
            },
        );
    }
    Ok(())
}

fn parse_time(value: Option<&str>) -> Result<Option<i64>, CliError> {
    value
        .map(|text| {
            let datetime = chrono::DateTime::parse_from_rfc3339(text)
                .map_err(|e| CliError::msg(format!("invalid timestamp '{text}': {e}")))?;
            datetime.timestamp_nanos_opt().ok_or_else(|| {
                CliError::msg(format!(
                    "timestamp '{text}' is outside the supported nanosecond range"
                ))
            })
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timestamps_must_be_rfc3339() {
        assert!(parse_time(Some("2026-01-15T10:00:00Z")).unwrap().is_some());
        assert!(parse_time(None).unwrap().is_none());
        assert!(parse_time(Some("yesterday")).is_err());
        assert!(parse_time(Some("9999-12-31T23:59:59Z")).is_err());
    }

    #[test]
    fn newline_and_hex_are_mutually_exclusive() {
        let session = Session::new(
            Some(std::path::PathBuf::from("/nonexistent/devserial.sock")),
            None,
        )
        .unwrap();
        let err = write(&session, "/dev/x", Some("41".into()), true, false, true).unwrap_err();
        assert!(err.to_string().contains("cannot be combined"));
    }

    /// #114: `read --follow` holds the daemon while it follows and lets go
    /// when it stops. Against a real endpoint with a mock port.
    #[cfg(feature = "testutil")]
    #[test]
    fn following_a_port_holds_the_daemon_until_it_stops() {
        use crate::protocol::LeaseKind;
        use std::sync::{Arc, Mutex};

        let dir = tempfile::tempdir().expect("dir");
        let socket = dir.path().join("follow.sock");
        let server_runtime = tokio::runtime::Runtime::new().expect("runtime");
        let _context = server_runtime.enter();
        let mut settings = crate::config::Config::default();
        settings.global.data_dir = dir.path().to_path_buf();
        let engine = crate::engine::CommandEngine::new(
            crate::port_manager::PortManagerHandle::new(),
            Arc::new(Mutex::new(
                crate::state::StateDb::open_memory().expect("state"),
            )),
            Arc::new(settings),
        );
        let (mock, _feed) = crate::testutil::mock_serial::mock_serial(64);
        let storage = Arc::new(Mutex::new(
            crate::storage::SqliteStorage::open_memory().expect("storage"),
        ));
        let (shutdown, shutdown_rx) = tokio::sync::broadcast::channel::<()>(1);
        server_runtime.block_on(async {
            engine
                .port_manager()
                .open(
                    "mock_follow".into(),
                    mock,
                    crate::config::PortConfig::default(),
                    storage,
                )
                .await
                .expect("open");
            let server =
                crate::ipc::IpcServer::new(engine, socket.clone(), dir.path().join("follow.pid"));
            tokio::spawn(async move {
                let _ = server.run(shutdown_rx).await;
            });
        });

        let probe = IpcClient::new(socket.clone());
        let leases = || match server_runtime.block_on(probe.send(RequestPayload::GetLifecycle)) {
            Ok(ResponsePayload::Lifecycle(state)) => state.leases,
            other => panic!("unexpected {other:?}"),
        };
        for _ in 0..100 {
            if socket.exists() && server_runtime.block_on(probe.is_alive()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert!(leases().is_empty(), "a lease before anyone followed");

        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let follower = std::thread::spawn(move || {
            let session = Session::new(Some(socket), None).expect("session");
            follow_until(
                &session,
                "mock_follow",
                ReadWindow::default(),
                output::LineStyle::default(),
                async {
                    let _ = stopped.await;
                },
            )
        });

        let held = (0..100).any(|_| {
            std::thread::sleep(std::time::Duration::from_millis(20));
            leases() == vec![LeaseKind::Follow]
        });
        let _ = stop.send(());
        follower.join().expect("follower").expect("follow");
        assert!(held, "following did not hold the daemon");
        assert!(leases().is_empty(), "the lease outlived the follow");
        let _ = shutdown.send(());
    }

    #[test]
    fn session_reports_its_endpoint() {
        let session = Session::new(Some(std::path::PathBuf::from("/tmp/x.sock")), None).unwrap();
        assert_eq!(session.endpoint(), std::path::Path::new("/tmp/x.sock"));
    }
}
