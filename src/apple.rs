// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! JSON bridge used by the macOS and iOS native applications.
//!
//! The wire format deliberately uses strings for every request value. Swift
//! can pass the same shape on both platforms, and the bridge validates and
//! converts each value before it reaches devserial's typed APIs.

use std::collections::BTreeMap;
use std::io::Write as _;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

use serde_json::{Value, json};

use crate::config::PortConfig;
use crate::monitor::PortMonitorState;
use crate::protocol::{RequestPayload, ResponsePayload};
use crate::reader::ConnectionState;
use crate::serial_params::{DataBits, FlowControl, LineEnding, Parity, StopBits};
use crate::standalone::DaemonTarget;

const POLL_LIMIT: u32 = 1000;
const EXPORT_PAGE: u32 = 500;

struct BridgeSession {
    monitor: PortMonitorState,
    target: DaemonTarget,
    disconnected_by_user: bool,
}

type SessionCell = std::sync::Arc<Mutex<BridgeSession>>;

fn sessions() -> &'static Mutex<BTreeMap<String, SessionCell>> {
    static SESSIONS: OnceLock<Mutex<BTreeMap<String, SessionCell>>> = OnceLock::new();
    SESSIONS.get_or_init(|| Mutex::new(BTreeMap::new()))
}

static NEXT_SESSION: AtomicU64 = AtomicU64::new(1);

/// Handle one JSON request from a native Apple surface.
///
/// Every result is a JSON object. Errors use `{"error":"..."}` so the
/// Swift boundary never has to interpret a Rust error or panic.
#[must_use]
pub fn request(input: &str) -> String {
    let response = request_inner(input).unwrap_or_else(|error| json!({"error": error}));
    serde_json::to_string(&response)
        .unwrap_or_else(|_| r#"{"error":"could not encode the response"}"#.to_string())
}

fn request_inner(input: &str) -> Result<Value, String> {
    let fields = parse_fields(input)?;
    let operation = required(&fields, "op")?;
    match operation {
        "ports" => list_ports(&fields),
        "discover" => discover(),
        "link" => parse_link(&fields),
        "pair" => pair(&fields),
        "open" => open(&fields),
        "poll" => poll(&fields),
        "search" => search(&fields),
        "history" => history(&fields),
        "historyDelete" => history_delete(&fields),
        "historyClear" => history_clear(&fields),
        "send" => send(&fields),
        "write" => write_data(&fields),
        "disconnect" => set_connected(&fields, false),
        "reconnect" => set_connected(&fields, true),
        "close" => close(&fields),
        "break" => send_break(&fields),
        "signal" => set_signal(&fields),
        "macro" => run_macro(&fields),
        "reset" => run_reset(&fields),
        "termScreen" => terminal_screen(&fields),
        "termKeys" => terminal_keys(&fields),
        "termRelease" => terminal_release(&fields),
        "readBytes" => read_bytes(&fields),
        "settingsGet" => settings_get(&fields),
        "settingsSet" => settings_set(&fields),
        "captureSummary" => capture_summary(&fields),
        "captureClear" => capture_clear(&fields),
        "captureDelete" => capture_delete(&fields),
        "transfer" => transfer(&fields),
        "daemonStatus" => daemon_control(&fields, "status"),
        "daemonSetIdle" => daemon_control(&fields, "setIdle"),
        "daemonStop" => daemon_control(&fields, "stop"),
        "diagnose" => diagnose(&fields),
        #[cfg(feature = "rest")]
        "restStatus" => rest_control(&fields, "status"),
        #[cfg(feature = "rest")]
        "restEnable" => rest_control(&fields, "enable"),
        #[cfg(feature = "rest")]
        "restDisable" => rest_control(&fields, "disable"),
        #[cfg(feature = "esp")]
        "espInfo" => esp_operation(&fields, "info"),
        #[cfg(feature = "esp")]
        "espFlash" => esp_operation(&fields, "flash"),
        #[cfg(feature = "esp")]
        "espErase" => esp_operation(&fields, "erase"),
        #[cfg(feature = "esp")]
        "espWriteBin" => esp_operation(&fields, "writeBin"),
        #[cfg(feature = "esp")]
        "espReadFlash" => esp_operation(&fields, "readFlash"),
        "export" => export(&fields),
        other => Err(format!("unknown operation '{other}'")),
    }
}

fn parse_fields(input: &str) -> Result<BTreeMap<String, String>, String> {
    let value: Value =
        serde_json::from_str(input).map_err(|error| format!("invalid JSON request: {error}"))?;
    let object = value
        .as_object()
        .ok_or_else(|| "the request must be a JSON object".to_string())?;
    object
        .iter()
        .map(|(key, value)| {
            value
                .as_str()
                .map(|text| (key.clone(), text.to_string()))
                .ok_or_else(|| format!("field '{key}' must be a string"))
        })
        .collect()
}

fn required<'a>(fields: &'a BTreeMap<String, String>, key: &str) -> Result<&'a str, String> {
    fields
        .get(key)
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
        .ok_or_else(|| format!("missing required field '{key}'"))
}

fn optional<'a>(fields: &'a BTreeMap<String, String>, key: &str) -> Option<&'a str> {
    fields
        .get(key)
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
}

fn optional_path(fields: &BTreeMap<String, String>, key: &str) -> Option<PathBuf> {
    optional(fields, key).map(PathBuf::from)
}

fn session_cell(session: &str) -> Result<SessionCell, String> {
    sessions()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(session)
        .cloned()
        .ok_or_else(|| format!("unknown session '{session}'"))
}

fn target(
    fields: &BTreeMap<String, String>,
    socket_override: Option<PathBuf>,
) -> Result<DaemonTarget, String> {
    let socket = socket_override.or_else(|| optional_path(fields, "socket"));
    let config_path = optional_path(fields, "config");
    let remote = optional(fields, "host")
        .map(|host| {
            #[cfg(target_os = "macos")]
            if let Some(remote) = crate::native::INITIAL_REMOTE
                .get()
                .filter(|remote| remote.spec() == host)
            {
                return Ok(remote.clone());
            }
            crate::remote::RemoteTarget::parse(host, None)
        })
        .transpose()?;
    Ok(DaemonTarget::local(socket, config_path).with_remote(remote))
}

fn with_client<T>(fields: &BTreeMap<String, String>, payload: RequestPayload) -> Result<T, String>
where
    T: FromResponse,
{
    let target = target(fields, None)?;
    with_target(&target, payload)
}

fn with_target<T>(target: &DaemonTarget, payload: RequestPayload) -> Result<T, String>
where
    T: FromResponse,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("could not create the async runtime: {error}"))?;
    let response = runtime
        .block_on(target.client().send_starting(payload))
        .map_err(|error| error.to_string())?;
    T::from_response(response)
}

fn with_existing_target<T>(target: &DaemonTarget, payload: RequestPayload) -> Result<T, String>
where
    T: FromResponse,
{
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("could not create the async runtime: {error}"))?;
    let response = runtime
        .block_on(target.client().send(payload))
        .map_err(|error| error.to_string())?;
    T::from_response(response)
}

trait FromResponse: Sized {
    fn from_response(response: ResponsePayload) -> Result<Self, String>;
}

impl FromResponse for Vec<String> {
    fn from_response(response: ResponsePayload) -> Result<Self, String> {
        match response {
            ResponsePayload::HardwarePorts(ports) => Ok(ports),
            other => Err(format!("unexpected answer from daemon: {other:?}")),
        }
    }
}

impl FromResponse for ResponsePayload {
    fn from_response(response: ResponsePayload) -> Result<Self, String> {
        Ok(response)
    }
}

fn list_ports(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    #[cfg(target_os = "ios")]
    if optional(fields, "host").is_none() {
        let ports = crate::usb_ipad::discover().map_err(|e| e.to_string())?;
        return Ok(json!({"ports":ports}));
    }
    let ports = with_client::<Vec<String>>(fields, RequestPayload::ListHardware)?;
    Ok(json!({"ports": ports}))
}

fn discover() -> Result<Value, String> {
    let hosts = crate::discovery::browse(crate::discovery::DEFAULT_BROWSE_WINDOW)?
        .into_iter()
        .filter(|found| found.own_server)
        .map(|found| found.destination())
        .collect::<Vec<_>>();
    Ok(json!({"hosts": hosts}))
}

fn parse_link(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let url = required(fields, "url")?;
    let target = crate::remote::RemoteTarget::parse(url, None)?;
    if !target.is_builtin() {
        return Err("a devserial invitation link must use devserial://".to_string());
    }
    let pairing = target.pairing();
    Ok(json!({
        "host": target.spec(),
        "fingerprint": pairing.map(|pairing| pairing.fingerprint.as_str()),
        "token": pairing.and_then(|pairing| pairing.token.as_deref()),
    }))
}

#[cfg(feature = "ssh")]
fn pair(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let host = required(fields, "host")?;
    let code = required(fields, "code")?;
    let spec = if host.starts_with(crate::ssh::link::SCHEME) {
        host.to_string()
    } else {
        format!("{}{host}", crate::ssh::link::SCHEME)
    };
    let target = crate::remote::RemoteTarget::parse(&spec, None)?;
    if !target.is_builtin() {
        return Err("pairing by code needs a devserial:// daemon".to_string());
    }
    let options = crate::ssh::client::ClientOptions::for_user();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("could not create the async runtime: {error}"))?;
    let fingerprint =
        runtime.block_on(crate::ssh::client::pair_by_code(&target, code, &options))?;
    Ok(json!({"paired": true, "fingerprint": fingerprint, "host": target.spec()}))
}

#[cfg(not(feature = "ssh"))]
fn pair(_fields: &BTreeMap<String, String>) -> Result<Value, String> {
    Err("pairing is unavailable in this build".to_string())
}

fn open(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let port = required(fields, "port")?;
    #[cfg(target_os = "ios")]
    if optional(fields, "host").is_none()
        && !crate::demo::is_demo(port)
        && !crate::usb_ipad::is_usb(port)
    {
        return Err("Select an attached USB adapter or a remote host.".into());
    }
    let config_path = optional_path(fields, "config");
    let loaded = crate::config::load_config(config_path.as_deref())
        .map_err(|error| format!("could not load configuration: {error}"))?;
    let mut config = loaded.port(port);
    apply_settings(fields, &mut config)?;

    // iOS uses a relative endpoint because the sandbox container's absolute
    // path can exceed the Unix socket address limit, especially in Simulator.
    #[cfg(target_os = "ios")]
    let socket_override = if (crate::demo::is_demo(port) || crate::usb_ipad::is_usb(port))
        && optional(fields, "host").is_none()
        && optional(fields, "socket").is_none()
    {
        Some(PathBuf::from("devserial.sock"))
    } else {
        None
    };
    #[cfg(not(target_os = "ios"))]
    let socket_override = None;

    let target = target(fields, socket_override)?;
    crate::standalone::set_gui_config(target.config_path.as_deref());
    let monitor = crate::standalone::open_standalone_session(port, &config, &target)?;
    let session = format!(
        "apple-{}-{}",
        std::process::id(),
        NEXT_SESSION.fetch_add(1, Ordering::Relaxed)
    );
    sessions()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(
            session.clone(),
            std::sync::Arc::new(Mutex::new(BridgeSession {
                monitor,
                target,
                disconnected_by_user: false,
            })),
        );
    Ok(json!({"session": session}))
}

fn session_context(
    fields: &BTreeMap<String, String>,
) -> Result<(SessionCell, DaemonTarget, String), String> {
    let session = required(fields, "session")?;
    let active = session_cell(session)?;
    let active_guard = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let target = active_guard.target.clone();
    let port = active_guard.monitor.port_name.clone();
    drop(active_guard);
    Ok((active, target, port))
}

fn apply_settings(
    fields: &BTreeMap<String, String>,
    config: &mut PortConfig,
) -> Result<(), String> {
    if let Some(value) = optional(fields, "baud") {
        let baud = value
            .parse::<u32>()
            .map_err(|_| format!("invalid baud rate '{value}'"))?;
        config.baudrate =
            crate::serial_params::validate_baud(baud).map_err(|error| error.to_string())?;
    }
    if let Some(value) = optional(fields, "dataBits") {
        config.data_bits = DataBits::from_str(value).map_err(|error| error.to_string())?;
    }
    if let Some(value) = optional(fields, "stopBits") {
        config.stop_bits = StopBits::from_str(value).map_err(|error| error.to_string())?;
    }
    if let Some(value) = optional(fields, "parity") {
        config.parity = Parity::from_str(value).map_err(|error| error.to_string())?;
    }
    if let Some(value) = optional(fields, "flow") {
        config.flow_control = FlowControl::from_str(value).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn poll(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let session = required(fields, "session")?;
    let after = optional(fields, "after")
        .unwrap_or("0")
        .parse::<i64>()
        .map_err(|_| "field 'after' must be a non-negative line ID".to_string())?;
    if after < 0 {
        return Err("field 'after' must be a non-negative line ID".to_string());
    }
    let active = session_cell(session)?;
    let active = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let lines = active
        .monitor
        .storage
        .read_lines(after.saturating_add(1), POLL_LIMIT)
        .map_err(|error| error.to_string())?;
    let detail = active.monitor.status_error();
    let state = if detail.is_some() {
        "offline"
    } else {
        bridge_state(&active)
    };
    let lines = line_values(lines);
    let prompt = active
        .monitor
        .open_prompt()
        .map(|prompt| crate::send_history::strip_ansi(&prompt))
        .filter(|prompt| !prompt.is_empty());
    let secret = active.monitor.awaits_secret_prompt();
    drop(active);
    Ok(
        json!({"state": state, "detail": detail, "lines": lines, "prompt": prompt, "secret": secret}),
    )
}

fn search(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let session = required(fields, "session")?;
    let query = required(fields, "query")?;
    let active = session_cell(session)?;
    let active = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let lines = active
        .monitor
        .storage
        .search_substring(query, None, 5000)
        .map_err(|error| error.to_string())?;
    let lines = line_values(lines);
    drop(active);
    Ok(json!({"lines": lines}))
}

fn history(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let session = required(fields, "session")?;
    let active = session_cell(session)?;
    let active = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let history = active
        .monitor
        .storage
        .load_send_history(500)
        .map_err(|error| error.to_string())?;
    drop(active);
    Ok(json!({"history": history}))
}

fn terminal_screen(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let (_, target, port) = session_context(fields)?;
    let view = crate::terminal::TermView {
        styles: optional(fields, "styles")
            .map(parse_bool)
            .transpose()?
            .unwrap_or(false),
        history: parse_optional(fields, "history")?.unwrap_or(0),
        after_generation: parse_optional(fields, "afterGeneration")?,
        wait_ms: parse_optional(fields, "waitMs")?,
    };
    let response =
        with_target::<ResponsePayload>(&target, RequestPayload::TermScreen { port, view })?;
    match response {
        ResponsePayload::Terminal(screen) => Ok(json!({"screen": terminal_screen_value(screen)})),
        other => Err(format!("unexpected answer from daemon: {other:?}")),
    }
}

fn terminal_keys(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let (_, target, port) = session_context(fields)?;
    let input_text = required(fields, "input")?;
    let input: Vec<crate::terminal::TermInput> = serde_json::from_str(input_text)
        .map_err(|error| format!("field 'input' must be a terminal-input JSON array: {error}"))?;
    let take = optional(fields, "take")
        .map(parse_bool)
        .transpose()?
        .unwrap_or(false);
    let client = crate::terminal::TermClient::this_process(crate::terminal::TermClientKind::Gui);
    let response = with_target::<ResponsePayload>(
        &target,
        RequestPayload::TermKeys {
            port,
            client,
            input,
            take,
        },
    )?;
    match response {
        ResponsePayload::TermKeysSent {
            bytes_written,
            generation,
            keyboard,
        } => Ok(json!({
            "bytes": bytes_written,
            "generation": generation,
            "keyboard": terminal_keyboard_value(keyboard),
        })),
        other => Err(format!("unexpected answer from daemon: {other:?}")),
    }
}

fn terminal_keyboard_value(holder: Option<crate::terminal::KeyboardHolder>) -> Value {
    holder.map_or(Value::Null, |holder| {
        json!({
            "client": {"id": holder.client.id, "kind": holder.client.kind},
            "idleMs": holder.idle_ms,
            "expiresInMs": holder.expires_in_ms,
        })
    })
}

fn terminal_screen_value(screen: crate::terminal::TermScreen) -> Value {
    json!({
        "rows": screen.rows,
        "cols": screen.cols,
        "cursor": screen.cursor,
        "lines": screen.lines,
        "history": screen.history,
        "historyLen": screen.history_len,
        "styles": screen.styles,
        "generation": screen.generation,
        "quietMs": screen.quiet_ms,
        "alternateScreen": screen.alternate_screen,
        "applicationCursor": screen.application_cursor,
        "title": screen.title,
        "keyboard": terminal_keyboard_value(screen.keyboard),
    })
}

fn terminal_release(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let (_, target, port) = session_context(fields)?;
    let client = crate::terminal::TermClient::this_process(crate::terminal::TermClientKind::Gui);
    let response = with_target::<ResponsePayload>(
        &target,
        RequestPayload::TermRelease {
            port,
            client: client.id,
        },
    )?;
    match response {
        ResponsePayload::TermReleased { released } => Ok(json!({"released": released})),
        other => Err(format!("unexpected answer from daemon: {other:?}")),
    }
}

fn read_bytes(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let (_, target, port) = session_context(fields)?;
    let window = crate::protocol::BytesWindow {
        after_id: parse_optional(fields, "after")?,
        tail_bytes: parse_optional(fields, "tailBytes")?,
        since_ns: parse_optional(fields, "sinceNs")?,
        limit_bytes: parse_optional(fields, "limitBytes")?,
        wait_ms: parse_optional(fields, "waitMs")?,
    };
    let response =
        with_target::<ResponsePayload>(&target, RequestPayload::ReadBytes { port, window })?;
    match response {
        ResponsePayload::Bytes(page) => {
            let chunks = page
                .chunks
                .into_iter()
                .map(|chunk| {
                    json!({
                        "id": chunk.id,
                        "time": crate::export::format_timestamp(chunk.timestamp_ns),
                        "hex": crate::hex::encode(&chunk.data),
                    })
                })
                .collect::<Vec<_>>();
            Ok(json!({
                "chunks": chunks,
                "nextAfterId": page.next_after_id,
                "firstId": page.first_id,
                "lastId": page.last_id,
            }))
        }
        other => Err(format!("unexpected answer from daemon: {other:?}")),
    }
}

fn settings_value(config: &PortConfig) -> Value {
    json!({
        "baud": config.baudrate.to_string(),
        "dataBits": config.data_bits.to_string(),
        "parity": config.parity.to_string(),
        "stopBits": config.stop_bits.to_string(),
        "flow": config.flow_control.to_string(),
        "summary": config.framing_summary(),
    })
}

fn settings_get(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let session = required(fields, "session")?;
    let active = session_cell(session)?;
    let active = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    Ok(settings_value(&active.monitor.config))
}

fn settings_set(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let session = required(fields, "session")?;
    let active = session_cell(session)?;
    let (mut config, reconfigure) = {
        let active = active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            active.monitor.current_config(),
            active.monitor.reconfigure.clone(),
        )
    };
    apply_settings(fields, &mut config)?;
    let reconfigure =
        reconfigure.ok_or_else(|| "the session has no settings control".to_string())?;
    reconfigure(&config)?;
    let summary = config.framing_summary();
    {
        let mut active = active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        active.monitor.config = config.clone();
        active.monitor.port_info.clone_from(&summary);
    }
    Ok(settings_value(&config))
}

fn capture_summary(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let session = required(fields, "session")?;
    let active = session_cell(session)?;
    let control = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .monitor
        .capture
        .clone()
        .ok_or_else(|| "the session has no capture control".to_string())?;
    match control(crate::standalone::CaptureRequest::Summary)? {
        crate::standalone::CaptureAnswer::Summary { lines, bytes } => {
            Ok(json!({"lineCount": lines, "byteCount": bytes}))
        }
        other => Err(format!("unexpected capture answer: {other:?}")),
    }
}

fn capture_clear(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    require_confirmation(fields, "clearing the capture")?;
    let archive = optional(fields, "archive")
        .map(parse_bool)
        .transpose()?
        .unwrap_or(true);
    let session = required(fields, "session")?;
    let active = session_cell(session)?;
    let control = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .monitor
        .capture
        .clone()
        .ok_or_else(|| "the session has no capture control".to_string())?;
    match control(crate::standalone::CaptureRequest::Clear { archive })? {
        crate::standalone::CaptureAnswer::Cleared { lines, archive } => {
            Ok(json!({"lineCount": lines, "archive": archive}))
        }
        other => Err(format!("unexpected capture answer: {other:?}")),
    }
}

fn capture_delete(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let side = match required(fields, "side")? {
        "above" => "above",
        "below" => "below",
        other => return Err(format!("unknown capture deletion side '{other}'")),
    };
    let line_id = required(fields, "lineId")?
        .parse::<i64>()
        .map_err(|_| "field 'lineId' must be a positive line ID".to_string())?;
    if line_id < 1 {
        return Err("field 'lineId' must be a positive line ID".to_string());
    }
    let dry_run = optional(fields, "dryRun")
        .map(parse_bool)
        .transpose()?
        .unwrap_or(false);
    if !dry_run {
        require_confirmation(fields, "deleting capture lines")?;
    }
    let archive = optional(fields, "archive")
        .map(parse_bool)
        .transpose()?
        .unwrap_or(true);
    let through = parse_optional(fields, "through")?;
    if side == "above" && through.is_some() {
        return Err("field 'through' is only valid when side is 'below'".to_string());
    }
    let request = crate::standalone::CaptureRequest::Delete {
        side: if side == "above" {
            crate::standalone::LineSide::Above(line_id)
        } else {
            crate::standalone::LineSide::Below(line_id)
        },
        through,
        archive,
        dry_run,
    };
    let session = required(fields, "session")?;
    let active = session_cell(session)?;
    let control = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .monitor
        .capture
        .clone()
        .ok_or_else(|| "the session has no capture control".to_string())?;
    match control(request)? {
        crate::standalone::CaptureAnswer::Deleted {
            lines,
            archive,
            dry_run,
        } => Ok(json!({
            "lineCount": lines,
            "archive": archive,
            "dryRun": dry_run
        })),
        other => Err(format!("unexpected capture answer: {other:?}")),
    }
}

fn transfer(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let (_, target, port) = session_context(fields)?;
    let direction = required(fields, "direction")?;
    let path = required(fields, "path")?.to_string();
    let protocol = match required(fields, "protocol")?.to_ascii_lowercase().as_str() {
        "xmodem" => crate::modem::FileTransferProtocol::Xmodem,
        "xmodem-crc" | "xmodem_crc" => crate::modem::FileTransferProtocol::XmodemCrc,
        "xmodem-1k" | "xmodem1k" => crate::modem::FileTransferProtocol::Xmodem1k,
        "ymodem" => crate::modem::FileTransferProtocol::Ymodem,
        "zmodem" => crate::modem::FileTransferProtocol::Zmodem,
        other => return Err(format!("unknown file-transfer protocol '{other}'")),
    };
    let payload = match direction {
        "send" => RequestPayload::SendFile {
            port,
            file_path: path,
            protocol,
        },
        "receive" => RequestPayload::ReceiveFile {
            port,
            output_dir: path,
            protocol,
        },
        other => return Err(format!("unknown transfer direction '{other}'")),
    };
    match with_target::<ResponsePayload>(&target, payload)? {
        ResponsePayload::TransferSuccess {
            bytes_transferred,
            file_name,
            path,
            ..
        } => Ok(json!({
            "result": path.map_or_else(
                || format!("{bytes_transferred} bytes, {file_name}"),
                |path| format!("{bytes_transferred} bytes, {path}")
            )
        })),
        other => Err(format!("unexpected answer from daemon: {other:?}")),
    }
}

fn bridge_state(session: &BridgeSession) -> &'static str {
    if session.disconnected_by_user {
        return "offline";
    }
    match session.monitor.connection_state() {
        Some(ConnectionState::Connected) => "connected",
        Some(ConnectionState::Reconnecting) => "retrying",
        Some(ConnectionState::Disconnected { .. }) if session.monitor.config.auto_reconnect => {
            "retrying"
        }
        Some(ConnectionState::Disconnected { .. }) | None => "offline",
    }
}

fn line_values(lines: Vec<crate::storage::StoredLine>) -> Vec<Value> {
    lines
        .into_iter()
        .map(|line| {
            let raw_text = line.payload;
            json!({
                "id": line.id,
                "time": crate::export::format_timestamp(line.timestamp_ns),
                "localTime": crate::export::format_time_of_day(line.timestamp_ns),
                "text": crate::send_history::strip_ansi(&raw_text),
                "rawText": raw_text,
                "sent": false,
            })
        })
        .collect()
}

fn history_delete(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    require_confirmation(fields, "deleting a send-history entry")?;
    let session = required(fields, "session")?;
    let command = fields
        .get("command")
        .ok_or_else(|| "missing required field 'command'".to_string())?;
    let active = session_cell(session)?;
    let active = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    active
        .monitor
        .storage
        .delete_send_history_command(command)
        .map_err(|error| error.to_string())?;
    drop(active);
    Ok(json!({"deleted": true}))
}

fn history_clear(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    require_confirmation(fields, "clearing send history")?;
    let session = required(fields, "session")?;
    let active = session_cell(session)?;
    let active = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    active
        .monitor
        .storage
        .clear_send_history()
        .map_err(|error| error.to_string())?;
    drop(active);
    Ok(json!({"cleared": true}))
}

fn require_confirmation(fields: &BTreeMap<String, String>, action: &str) -> Result<(), String> {
    match optional(fields, "confirmed") {
        Some("true") => Ok(()),
        Some("false") | None => Err(format!(
            "{action} requires an explicit confirmation from the interface"
        )),
        Some(other) => Err(format!("invalid confirmation '{other}'")),
    }
}

fn send(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let session = required(fields, "session")?;
    let text = fields
        .get("text")
        .ok_or_else(|| "missing required field 'text'".to_string())?;
    let ending = match optional(fields, "ending").unwrap_or("CR") {
        "CR" => LineEnding::Cr,
        "LF" => LineEnding::Lf,
        "CRLF" => LineEnding::CrLf,
        "None" => LineEnding::None,
        other => return Err(format!("unknown line ending '{other}'")),
    };
    let mut bytes = text.as_bytes().to_vec();
    bytes.extend_from_slice(ending.suffix());
    let active = session_cell(session)?;
    let (writer, secret) = {
        let active = active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if bridge_state(&active) != "connected" || active.monitor.status_error().is_some() {
            return Err(
                "The connection was interrupted. Check the device before sending again.".into(),
            );
        }
        let writer = active
            .monitor
            .writer
            .clone()
            .ok_or_else(|| "the session has no write path".to_string())?;
        (writer, active.monitor.awaits_secret_prompt())
    };
    writer
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .write_all(&bytes)
        .map_err(|error| error.to_string())?;
    if !secret && optional(fields, "secret") != Some("1") && !text.trim().is_empty() {
        let active = active
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let already_last = active
            .monitor
            .storage
            .load_send_history(1)
            .ok()
            .and_then(|history| history.into_iter().next())
            .is_some_and(|last| last == text.as_str());
        if !already_last {
            active
                .monitor
                .storage
                .append_send_history(text)
                .map_err(|error| error.to_string())?;
        }
    }
    Ok(json!({"sent": true, "bytes": bytes.len()}))
}

fn write_data(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let (_, target, port) = session_context(fields)?;
    let data = fields
        .get("data")
        .ok_or_else(|| "missing required field 'data'".to_string())?;
    let is_hex = optional(fields, "isHex")
        .map(parse_bool)
        .transpose()?
        .unwrap_or(false);
    let literal = optional(fields, "literal")
        .map(parse_bool)
        .transpose()?
        .unwrap_or(false);
    let response = with_target::<ResponsePayload>(
        &target,
        RequestPayload::WriteData {
            port,
            data: data.clone(),
            is_hex,
            literal,
        },
    )?;
    match response {
        ResponsePayload::WriteSuccess { bytes_written } => Ok(json!({"bytes": bytes_written})),
        other => Err(format!("unexpected answer from daemon: {other:?}")),
    }
}

fn set_connected(fields: &BTreeMap<String, String>, connect: bool) -> Result<Value, String> {
    let session = required(fields, "session")?;
    let active = session_cell(session)?;
    let mut active = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let toggle = active
        .monitor
        .toggle_connect
        .as_ref()
        .ok_or_else(|| "the session has no connection control".to_string())?;
    toggle(connect, &active.monitor.config)?;
    active.disconnected_by_user = !connect;
    drop(active);
    Ok(json!({"connected": connect}))
}

fn close(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let session = required(fields, "session")?;
    let (active, target, port) = session_context(fields)?;
    let client = crate::terminal::TermClient::this_process(crate::terminal::TermClientKind::Gui);
    #[cfg(target_os = "ios")]
    if target.remote_label().is_none() && crate::usb_ipad::is_usb(&port) {
        // A local iPad monitor owns the device. Release it when navigating back.
        let _ = with_existing_target::<ResponsePayload>(
            &target,
            RequestPayload::ClosePort { name: port.clone() },
        );
    }
    let _ = with_existing_target::<ResponsePayload>(
        &target,
        RequestPayload::TermRelease {
            port,
            client: client.id,
        },
    );
    drop(active);
    let removed = sessions()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .remove(session)
        .is_some();
    if !removed {
        return Err(format!("unknown session '{session}'"));
    }
    Ok(json!({"closed": true}))
}

fn send_break(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let duration_ms = optional(fields, "durationMs")
        .map(str::parse::<u64>)
        .transpose()
        .map_err(|_| "field 'durationMs' must be a non-negative integer".to_string())?;
    run_action(
        fields,
        &crate::standalone::PortAction::Break { duration_ms },
    )?;
    Ok(json!({"ok": true}))
}

fn set_signal(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let dtr = optional(fields, "dtr").map(parse_bool).transpose()?;
    let rts = optional(fields, "rts").map(parse_bool).transpose()?;
    if dtr.is_none() && rts.is_none() {
        return Err("signal needs at least one of 'dtr' or 'rts'".to_string());
    }
    run_action(fields, &crate::standalone::PortAction::Signal { dtr, rts })?;
    Ok(json!({"ok": true}))
}

fn parse_bool(value: &str) -> Result<bool, String> {
    match value.to_ascii_lowercase().as_str() {
        "true" | "1" | "on" => Ok(true),
        "false" | "0" | "off" => Ok(false),
        other => Err(format!("invalid boolean '{other}'")),
    }
}

fn parse_optional<T>(fields: &BTreeMap<String, String>, key: &str) -> Result<Option<T>, String>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    optional(fields, key)
        .map(|value| {
            value
                .parse::<T>()
                .map_err(|error| format!("field '{key}' has an invalid value: {error}"))
        })
        .transpose()
}

fn run_macro(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let name = required(fields, "name")?.to_string();
    run_action(fields, &crate::standalone::PortAction::Macro { name })?;
    Ok(json!({"ok": true}))
}

fn run_reset(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    run_action(
        fields,
        &crate::standalone::PortAction::Macro {
            name: "reset".to_string(),
        },
    )?;
    Ok(json!({"ok": true, "macro": "reset"}))
}

fn run_action(
    fields: &BTreeMap<String, String>,
    action: &crate::standalone::PortAction,
) -> Result<(), String> {
    let session = required(fields, "session")?;
    let active = session_cell(session)?;
    let active = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let apply = active
        .monitor
        .action
        .clone()
        .ok_or_else(|| "the session has no hardware action path".to_string())?;
    drop(active);
    apply(action)
}

fn daemon_view_value(view: crate::standalone::DaemonView) -> Value {
    json!({
        "lifecycle": {
            "idleSeconds": view.lifecycle.idle_seconds,
            "source": view.lifecycle.source.to_string(),
            "stopsInSeconds": view.lifecycle.stops_in_seconds,
            "leases": view.lifecycle.leases.iter().map(ToString::to_string).collect::<Vec<_>>(),
        },
        "daemonPorts": view.ports.into_iter().map(|port| {
            let state = match port.state {
                ConnectionState::Connected => "connected",
                ConnectionState::Reconnecting => "retrying",
                ConnectionState::Disconnected { .. } => "offline",
            };
            json!({"name": port.name, "state": state, "totalLines": port.total_lines})
        }).collect::<Vec<_>>(),
        "rest": view.rest,
    })
}

fn daemon_control(fields: &BTreeMap<String, String>, operation: &str) -> Result<Value, String> {
    if operation == "stop" {
        require_confirmation(fields, "stopping the daemon")?;
    }
    let session = required(fields, "session")?;
    let active = session_cell(session)?;
    let control = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .monitor
        .daemon
        .clone()
        .ok_or_else(|| "the session has no daemon control".to_string())?;
    let request = match operation {
        "status" => crate::standalone::DaemonRequest::Status,
        "setIdle" => {
            let seconds = required(fields, "seconds")?
                .parse::<u64>()
                .map_err(|_| "field 'seconds' must be a non-negative integer".to_string())?;
            crate::standalone::DaemonRequest::SetIdle(seconds)
        }
        "stop" => crate::standalone::DaemonRequest::Stop,
        _ => return Err(format!("unknown daemon operation '{operation}'")),
    };
    let view = control(request)?;
    Ok(daemon_view_value(view))
}

#[cfg(feature = "rest")]
fn rest_control(fields: &BTreeMap<String, String>, operation: &str) -> Result<Value, String> {
    let session = required(fields, "session")?;
    let active = session_cell(session)?;
    let rest = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .monitor
        .rest
        .clone()
        .ok_or_else(|| "the session has no REST control".to_string())?;
    let request = match operation {
        "status" => crate::standalone::RestRequest::Status,
        "disable" => crate::standalone::RestRequest::Disable,
        "enable" => {
            let bind = optional(fields, "bind")
                .map(crate::standalone::parse_rest_bind)
                .transpose()?
                .flatten()
                .map(|bind| bind.to_string());
            let port = optional(fields, "port")
                .map(crate::standalone::parse_rest_port)
                .transpose()?
                .flatten();
            crate::standalone::RestRequest::Enable {
                bind,
                port,
                token: optional(fields, "token").map(ToOwned::to_owned),
            }
        }
        _ => return Err(format!("unknown REST operation '{operation}'")),
    };
    let state = rest(&request)?;
    Ok(json!({"restState": rest_state_value(&state)}))
}

#[cfg(feature = "rest")]
fn rest_state_value(state: &crate::protocol::RestState) -> Value {
    json!({
        "listening": state.listening,
        "bind": state.bind,
        "port": state.port,
        "reason": state.reason,
        "tokenRequired": state.token_required,
        "tls": state.tls,
    })
}

fn diagnose(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let detail = required(fields, "error")?;
    #[cfg(feature = "esp")]
    let summary = crate::monitor::failure_summary(detail);
    #[cfg(not(feature = "esp"))]
    let summary = detail.to_string();
    let advice = crate::monitor::connection_advice(detail);
    Ok(json!({
        "result": format!("{summary}\n\n{advice}"),
        "detail": detail,
    }))
}

#[cfg(feature = "esp")]
fn esp_operation(fields: &BTreeMap<String, String>, operation: &str) -> Result<Value, String> {
    require_confirmation(fields, "running an ESP operation")?;
    let (_, target, port) = session_context(fields)?;
    if let Some(remote) = target.remote_label() {
        return Err(crate::standalone::remote_flash_refusal(&remote));
    }
    let reset = match optional(fields, "reset")
        .unwrap_or("auto")
        .to_ascii_lowercase()
        .as_str()
    {
        "auto" => crate::protocol::EspResetBefore::Auto,
        "usb-reset" | "usb_reset" => crate::protocol::EspResetBefore::UsbReset,
        "no-reset" | "no_reset" => crate::protocol::EspResetBefore::NoReset,
        "no-reset-no-sync" | "no_reset_no_sync" => crate::protocol::EspResetBefore::NoResetNoSync,
        other => return Err(format!("unknown ESP reset strategy '{other}'")),
    };
    let payload = match operation {
        "info" => RequestPayload::EspInfo { port, reset },
        "flash" => {
            let baud = parse_optional(fields, "baud")?;
            let layout = crate::protocol::EspFlashLayout {
                partition_table: optional(fields, "partitionTable").map(ToOwned::to_owned),
                bootloader: optional(fields, "bootloader").map(ToOwned::to_owned),
                partition_table_offset: optional(fields, "partitionTableOffset")
                    .map(ToOwned::to_owned),
                target_app_partition: optional(fields, "targetAppPartition").map(ToOwned::to_owned),
                flash_size: optional(fields, "flashSize").map(ToOwned::to_owned),
                flash_mode: optional(fields, "flashMode").map(ToOwned::to_owned),
                flash_frequency: optional(fields, "flashFrequency").map(ToOwned::to_owned),
            };
            RequestPayload::EspFlash {
                port,
                firmware_path: required(fields, "path")?.to_string(),
                baud,
                reset,
                layout,
            }
        }
        "erase" => RequestPayload::EspErase { port, reset },
        "writeBin" => RequestPayload::EspWriteBin {
            port,
            file_path: required(fields, "path")?.to_string(),
            address: required(fields, "address")?.to_string(),
            reset,
        },
        "readFlash" => RequestPayload::EspReadFlash {
            port,
            file_path: required(fields, "path")?.to_string(),
            address: optional(fields, "address").map(ToOwned::to_owned),
            length: optional(fields, "length").map(ToOwned::to_owned),
            baud: parse_optional(fields, "baud")?,
            reset,
        },
        _ => return Err(format!("unknown ESP operation '{operation}'")),
    };
    match with_target::<ResponsePayload>(&target, payload)? {
        ResponsePayload::EspSuccess(output) => Ok(json!({"result": output})),
        other => Err(format!("unexpected answer from daemon: {other:?}")),
    }
}

fn export(fields: &BTreeMap<String, String>) -> Result<Value, String> {
    let session = required(fields, "session")?;
    let path = PathBuf::from(required(fields, "path")?);
    let format = optional(fields, "format")
        .unwrap_or("txt")
        .parse::<crate::export::ExportFormat>()
        .map_err(|error| error.to_string())?;
    let start = optional(fields, "start")
        .unwrap_or("1")
        .parse::<i64>()
        .map_err(|_| "field 'start' must be a positive line ID".to_string())?;
    let end = optional(fields, "end")
        .unwrap_or("9223372036854775807")
        .parse::<i64>()
        .map_err(|_| "field 'end' must be a positive line ID".to_string())?;
    if start < 1 || end < start {
        return Err("export line bounds must be positive and ordered".to_string());
    }

    let active = session_cell(session)?;
    let active = active
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let file = std::fs::File::create(&path).map_err(|error| error.to_string())?;
    let mut writer = std::io::BufWriter::new(file);
    crate::export::write_header(&mut writer, format).map_err(|error| error.to_string())?;
    let mut next = start;
    let mut written = 0_u64;
    loop {
        let page = active
            .monitor
            .storage
            .read_lines(next, EXPORT_PAGE)
            .map_err(|error| error.to_string())?;
        let Some(last) = page.last() else { break };
        for line in page.iter().take_while(|line| line.id <= end) {
            crate::export::write_line(&mut writer, line, format)
                .map_err(|error| error.to_string())?;
            written += 1;
        }
        if last.id >= end {
            break;
        }
        next = last.id.saturating_add(1);
    }
    writer.flush().map_err(|error| error.to_string())?;
    drop(active);
    Ok(json!({"lineCount": written, "path": path.to_string_lossy()}))
}

#[cfg(test)]
mod tests {
    use super::{
        line_values, parse_fields, parse_link, request, require_confirmation, settings_value,
    };
    use std::collections::BTreeMap;

    #[test]
    fn native_requests_require_string_values() {
        let error = parse_fields(r#"{"op":"poll","after":4}"#)
            .expect_err("numeric fields are not accepted");
        assert!(error.contains("field 'after' must be a string"));
    }

    #[test]
    fn malformed_requests_return_json_error_objects() {
        let response = request("[]");
        let value: serde_json::Value = serde_json::from_str(&response).expect("JSON response");
        assert!(value["error"].is_string());
    }

    #[test]
    fn unknown_operations_return_json_error_objects() {
        let response = request(r#"{"op":"missing"}"#);
        let value: serde_json::Value = serde_json::from_str(&response).expect("JSON response");
        assert_eq!(value["error"], "unknown operation 'missing'");
    }

    #[test]
    fn link_parsing_returns_address_and_pairing_details_without_connecting() {
        let fields = BTreeMap::from([
            (
                "url".to_string(),
                "devserial://bench.local:2222#fp=SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU&pair=5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a".to_string(),
            ),
        ]);
        let result = parse_link(&fields).expect("valid invitation link");
        assert_eq!(result["host"], "devserial://bench.local:2222");
        assert_eq!(result["token"], "5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a");
        assert_eq!(
            result["fingerprint"],
            "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU"
        );
    }

    #[test]
    fn destructive_bridge_actions_need_a_literal_confirmation() {
        assert!(require_confirmation(&BTreeMap::new(), "clearing capture").is_err());
        let fields = BTreeMap::from([("confirmed".to_string(), "true".to_string())]);
        assert!(require_confirmation(&fields, "clearing capture").is_ok());
    }

    #[test]
    fn line_responses_keep_raw_payload_alongside_stripped_text() {
        let values = line_values(vec![crate::storage::StoredLine {
            id: 8,
            timestamp_ns: 1_000_000,
            payload: "\u{1b}[31mred\u{1b}[0m".to_string(),
        }]);
        assert_eq!(values[0]["text"], "red");
        assert_eq!(values[0]["rawText"], "\u{1b}[31mred\u{1b}[0m");
    }

    #[test]
    fn settings_response_is_flat_and_uses_string_values() {
        let value = settings_value(&crate::config::PortConfig::default());
        assert!(value["baud"].is_string());
        assert!(value["dataBits"].is_string());
        assert_eq!(value["stopBits"], "1");
    }
}
