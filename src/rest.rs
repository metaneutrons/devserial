// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! The HTTP interface, and the switch that turns it on.
//!
//! A fourth transport over [`crate::engine::CommandEngine`], beside the CLI,
//! the IPC daemon and the MCP server, and like them it carries no operation
//! logic of its own. Every request variant the daemon knows either has a route
//! here or a recorded reason for not having one, and a test at the bottom of
//! this file fails when neither is true.
//!
//! Three things here are decisions rather than mechanics, and each is written
//! down where it is made: the bind happens inside the request that asked for
//! it, so the answer says what happened; a request to loopback needs no token
//! while a bind to anything else refuses to start without one and without TLS
//! (both, since a token sent over plain HTTP can be read and replayed by
//! every host on the path; the `tls` module says more); and flashing, the one
//! operation too slow to answer inside a request, is handed to a job whose
//! output is a stream.

// A handler's error is an `axum::Response`, which is 128 bytes, and clippy
// calls that a large `Err`. Boxing it would mean every handler wrapping and
// unwrapping to satisfy a size lint, and the type is the one axum's own
// `IntoResponse` is built around. Allowed here rather than worked around.
#![allow(clippy::result_large_err)]

use std::sync::Arc;

use crate::config::RestConfig;
use crate::protocol::RestState;

mod tls;
#[cfg(test)]
pub(crate) use tls::testing;

/// Every route the interface serves, as method and path.
///
/// The list is the interface's own account of itself: `/v1/version` hands it
/// out, and the ratchet at the bottom of this file checks it against the
/// request vocabulary, so a request variant with no route and no recorded
/// reason fails the build rather than going unnoticed.
pub const ROUTES: &[&str] = &[
    "GET /v1/health",
    "GET /v1/version",
    "GET /v1/ports",
    "PUT /v1/ports/{port}",
    "DELETE /v1/ports/{port}",
    "GET /v1/ports/{port}",
    "GET /v1/ports/{port}/stats",
    "GET /v1/ports/{port}/lines",
    "GET /v1/ports/{port}/lines/stream",
    "DELETE /v1/ports/{port}/lines",
    "GET /v1/ports/{port}/bytes",
    "GET /v1/ports/{port}/bytes/stream",
    "GET /v1/ports/{port}/search",
    "POST /v1/ports/{port}/export",
    "POST /v1/ports/{port}/write",
    "POST /v1/ports/{port}/break",
    "POST /v1/ports/{port}/signals",
    "POST /v1/ports/{port}/macros/{name}",
    "POST /v1/ports/{port}/transfers",
    "GET /v1/ports/{port}/terminal",
    "POST /v1/ports/{port}/terminal/keys",
    "POST /v1/ports/{port}/terminal/wait",
    "DELETE /v1/ports/{port}/terminal/keyboard",
    "PUT /v1/ports/{port}/terminal/size",
    #[cfg(feature = "esp")]
    "GET /v1/ports/{port}/esp",
    #[cfg(feature = "esp")]
    "POST /v1/ports/{port}/esp/flash",
    #[cfg(feature = "esp")]
    "POST /v1/ports/{port}/esp/erase",
    #[cfg(feature = "esp")]
    "POST /v1/ports/{port}/esp/write-bin",
    #[cfg(feature = "esp")]
    "POST /v1/ports/{port}/esp/read-flash",
    #[cfg(feature = "esp")]
    "GET /v1/jobs/{job}/stream",
    "GET /v1/openapi.json",
];

/// How long a stream parks on the engine when nothing is arriving.
///
/// The engine answers as soon as a line lands, so this is the cost of an idle
/// port rather than a delay on a busy one.
const STREAM_WAIT_MS: u64 = 5_000;

/// Shortest wait of one step of a line stream.
const MIN_STREAM_WAIT_MS: u64 = 250;

/// Why a listener could not be bound, in words a person can act on.
///
/// The three kinds are separated because the reader does something different
/// about each. Everything else is reported as it came, rather than being
/// flattened into one message that says nothing.
#[must_use]
pub fn bind_failure(addr: std::net::SocketAddr, error: &std::io::Error) -> String {
    match error.kind() {
        std::io::ErrorKind::AddrInUse => format!(
            "port {} is in use. Another program is listening there.",
            addr.port()
        ),
        std::io::ErrorKind::PermissionDenied => format!(
            "port {} needs privileges this process does not have. Use a port above 1024.",
            addr.port()
        ),
        std::io::ErrorKind::AddrNotAvailable => format!(
            "no interface on this machine has the address {}.",
            addr.ip()
        ),
        _ => format!("could not bind {addr}: {error}"),
    }
}

/// A listener that is accepting connections, and the way to end it.
struct Running {
    shutdown: tokio::sync::oneshot::Sender<()>,
    /// Tells the streams to end. The listener ending does not reach them:
    /// a stream is a response already under way, and a plain-HTTP connection
    /// carrying one went on for as long as its client stayed.
    closing: tokio::sync::watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

/// The HTTP interface of one daemon.
///
/// Holds at most one listener. Asking for a second while one runs replaces it,
/// because the alternative is two answers to the same question depending on
/// which port a caller reached.
pub struct RestServer {
    state: RestState,
    token: Option<String>,
    /// Certificate and key of the running listener, for telling a repeated
    /// enable from a changed one.
    tls_files: Option<(std::path::PathBuf, std::path::PathBuf)>,
    running: Option<Running>,
}

/// Whether a caller has to present a bearer token.
///
/// A non-loopback bind always needs one, and a token configured for loopback
/// is honoured rather than ignored: the middleware enforces whatever token the
/// router was built with, so a state that said otherwise would be a lie about
/// the running listener.
fn token_required(config: &RestConfig) -> bool {
    config.token.is_some() || !config.binds_loopback()
}

/// Whether the configuration asks for TLS, for the state a surface shows.
fn tls_configured(config: &RestConfig) -> bool {
    matches!(config.tls_files(), Ok(Some(_)))
}

/// Shortest token accepted for a bind that leaves the machine.
const MIN_NETWORK_TOKEN_CHARS: usize = 16;

/// Why a bind that leaves the machine is refused, if it is.
///
/// One sentence for whatever is missing, so a person who has neither a token
/// nor a certificate learns both at once rather than one per attempt. The
/// configuration file is named beside the flags because the window and the
/// terminal have no field for a certificate: the daemon takes it from there.
fn network_bind_refusal(config: &RestConfig, tls: bool) -> Option<String> {
    if config.binds_loopback() {
        return None;
    }
    let tls_hint = "--tls-cert and --tls-key, or tls_cert and tls_key under [rest] in the \
                    configuration file";
    match (config.token.is_some(), tls) {
        (true, true) => config
            .token
            .as_ref()
            .filter(|token| token.len() < MIN_NETWORK_TOKEN_CHARS)
            .map(|_| {
                format!(
                    "binding {} exposes the device to the network, and the token is shorter \
                     than {MIN_NETWORK_TOKEN_CHARS} characters, which can be guessed. Set a \
                     longer one with --token-file, or bind 127.0.0.1.",
                    config.bind
                )
            }),
        (false, true) => Some(format!(
            "binding {} exposes the device to the network, so it needs a token. \
             Set one with --token-file, or bind 127.0.0.1.",
            config.bind
        )),
        (true, false) => Some(format!(
            "binding {} exposes the device to the network, so it needs TLS: over plain HTTP the \
             token and the serial data cross the network readable. Set {tls_hint}, or bind \
             127.0.0.1.",
            config.bind
        )),
        (false, false) => Some(format!(
            "binding {} exposes the device to the network, so it needs a token and TLS. Set the \
             token with --token-file and the certificate with {tls_hint}, or bind 127.0.0.1.",
            config.bind
        )),
    }
}

impl RestServer {
    /// A server that is not listening, described by the configuration.
    #[must_use]
    pub fn new(config: &RestConfig) -> Self {
        Self {
            state: RestState {
                listening: false,
                bind: config.bind.clone(),
                port: config.port,
                reason: None,
                token_required: token_required(config),
                tls: tls_configured(config),
            },
            token: config.token.clone(),
            tls_files: None,
            running: None,
        }
    }

    /// What the daemon reports about the interface.
    #[must_use]
    pub fn state(&self) -> RestState {
        self.state.clone()
    }

    /// Start listening, reporting the outcome of the bind.
    ///
    /// The bind is synchronous and happens here rather than inside a spawned
    /// task, which is the whole point: a caller that asked for a port learns
    /// in the same answer whether it got it. Starting in the background and
    /// hoping would report success for a listener that never came up.
    ///
    /// # Errors
    /// Returns a readable reason if the address is not an address, if the
    /// certificate or key cannot be used, if a non-loopback bind lacks a token
    /// or TLS, or if the bind itself fails.
    pub fn enable(
        &mut self,
        config: &RestConfig,
        engine: &crate::engine::CommandEngine,
    ) -> Result<RestState, String> {
        let addr = config.socket_addr()?;

        // Loaded before anything binds, so a bad certificate is the answer to
        // this request rather than the first client's problem.
        let tls_files = config
            .tls_files()?
            .map(|(cert, key)| (cert.to_path_buf(), key.to_path_buf()));
        let tls = tls_files
            .as_ref()
            .map(|(cert, key)| tls::load(cert, key))
            .transpose()?;

        // The bind address is the whole security boundary once loopback needs
        // no token, so a bind that leaves the machine has to be deliberate,
        // and has to carry its token somewhere nobody else can read it.
        if let Some(refusal) = network_bind_refusal(config, tls.is_some()) {
            return Err(refusal);
        }

        // A repeated enable with the same listener and credentials is already
        // successful. Binding first would report an address-in-use error for
        // the listener this server itself owns.
        let same_listener = self.state.listening
            && self.state.port == config.port
            && self.state.bind.parse::<std::net::IpAddr>().ok() == Some(addr.ip())
            && self.token == config.token
            && self.tls_files == tls_files
            && self
                .running
                .as_ref()
                .is_some_and(|running| !running.task.is_finished());
        if same_listener {
            self.state.reason = None;
            return Ok(self.state.clone());
        }

        let listener = match std::net::TcpListener::bind(addr) {
            Ok(listener) => listener,
            Err(error) => {
                let reason = bind_failure(addr, &error);
                // A failed replacement does not stop the listener already
                // answering requests. Keep its state aligned with reality.
                let listener_is_running = self
                    .running
                    .as_ref()
                    .is_some_and(|running| !running.task.is_finished());
                if listener_is_running {
                    self.state.reason = Some(reason.clone());
                } else {
                    self.stop_running();
                    self.state = RestState {
                        listening: false,
                        bind: config.bind.clone(),
                        port: config.port,
                        reason: Some(reason.clone()),
                        token_required: token_required(config),
                        tls: tls.is_some(),
                    };
                }
                return Err(reason);
            }
        };
        listener
            .set_nonblocking(true)
            .map_err(|e| format!("could not prepare the listener: {e}"))?;

        // The port the operating system actually gave out, not the one that was
        // asked for. They differ whenever 0 was asked for, and a state that
        // reported 0 would send every caller to a port nothing listens on.
        let bound = listener
            .local_addr()
            .map_err(|e| format!("could not read the bound address: {e}"))?;

        // A listener already running is replaced rather than left beside the
        // new one.
        self.stop_running();

        let listener = tokio::net::TcpListener::from_std(listener)
            .map_err(|e| format!("could not hand the listener to the runtime: {e}"))?;

        let (shutdown, shutdown_rx) = tokio::sync::oneshot::channel();
        let (closing, closing_rx) = tokio::sync::watch::channel(false);
        let token = config.token.clone();
        // The router holds a clone of the engine, and the engine holds this
        // server, so a listening daemon carries a reference cycle. It is
        // deliberate and bounded: stopping the listener aborts the task and
        // drops the router with it, and a daemon that never stops ends with
        // the process.
        let router = router(&Guards {
            token: token.clone(),
            bind_ip: addr.ip(),
            port: bound.port(),
            engine: engine.clone(),
            bound_addr: bound,
            tls_leaf: tls.as_ref().map(|tls| Arc::clone(&tls.leaf)),
            closing: closing_rx,
        });
        let serves_tls = tls.is_some();
        let shutdown_signal = async move {
            drop(shutdown_rx.await);
        };
        // Plain HTTP stays on axum's own server, which is what loopback has
        // always used; TLS needs the handshake in front of every connection.
        let task = match tls {
            Some(tls) => tokio::spawn(tls::serve(listener, tls.acceptor, router, shutdown_signal)),
            None => tokio::spawn(async move {
                let served = axum::serve(Limited::new(listener), router)
                    .with_graceful_shutdown(shutdown_signal)
                    .await;
                if let Err(e) = served {
                    tracing::warn!(error = %e, "the HTTP interface stopped");
                }
            }),
        };

        self.token = token;
        self.tls_files = tls_files;
        self.running = Some(Running {
            shutdown,
            closing,
            task,
        });
        self.state = RestState {
            listening: true,
            bind: config.bind.clone(),
            port: bound.port(),
            reason: None,
            token_required: token_required(config),
            tls: serves_tls,
        };
        Ok(self.state.clone())
    }

    /// Stop listening. A server that is not listening is left as it is.
    pub fn disable(&mut self) -> RestState {
        self.stop_running();
        self.state.listening = false;
        self.state.reason = None;
        self.state.clone()
    }

    fn stop_running(&mut self) {
        if let Some(running) = self.running.take() {
            // The receiver ending is what the graceful shutdown waits for, so
            // dropping the sender is enough; the send is the polite form and
            // its result says only whether anyone was still listening.
            let _ = running.shutdown.send(());
            let _ = running.closing.send(true);
            running.task.abort();
        }
    }
}

impl Drop for RestServer {
    fn drop(&mut self) {
        self.stop_running();
    }
}

/// What every request is checked against, and what carries it out.
#[derive(Clone)]
struct Guards {
    token: Option<String>,
    bind_ip: std::net::IpAddr,
    port: u16,
    engine: crate::engine::CommandEngine,
    bound_addr: std::net::SocketAddr,
    /// The certificate served, when the listener speaks TLS.
    tls_leaf: Option<Arc<rustls::pki_types::CertificateDer<'static>>>,
    /// Turns true when the interface is stopped.
    closing: tokio::sync::watch::Receiver<bool>,
}

/// What a handler reaches: the engine, and the jobs running on it.
///
/// Two things rather than one because the flash route hands its work to a job
/// and the job stream reads it back. Everything else takes the engine alone,
/// which is why this is a substate rather than a new extractor everywhere.
#[derive(Clone)]
struct Api {
    engine: crate::engine::CommandEngine,
    bound_addr: std::net::SocketAddr,
    bind_ip: std::net::IpAddr,
    token_configured: bool,
    tls_leaf: Option<Arc<rustls::pki_types::CertificateDer<'static>>>,
    closing: Closing,
    files: FileScope,
    #[cfg(feature = "esp")]
    jobs: Jobs,
}

/// Resolves when the interface is stopped, for a stream to end on.
#[derive(Clone)]
struct Closing(tokio::sync::watch::Receiver<bool>);

impl Closing {
    async fn closed(&mut self) {
        // A sender that is gone means the same as one that said so.
        let _ = self.0.wait_for(|closing| *closing).await;
    }
}

/// Where a request may name a file.
///
/// On loopback the caller is on the daemon's machine and a path means what
/// it says. On any other address the token is all a caller needs, so files
/// are held to one directory, as for a key on the SSH server.
#[derive(Clone)]
struct FileScope(Option<std::path::PathBuf>);

impl FileScope {
    fn of(bind_ip: std::net::IpAddr, data_dir: &std::path::Path) -> Self {
        Self((!bind_ip.is_loopback()).then(|| data_dir.join(crate::confine::FILES_DIR)))
    }

    /// Hold `payload` to the directory, when there is one.
    fn hold(
        &self,
        payload: &mut crate::protocol::RequestPayload,
    ) -> Result<(), axum::response::Response> {
        let Some(files) = &self.0 else {
            return Ok(());
        };
        let refuse = |detail: &str| {
            problem(
                axum::http::StatusCode::FORBIDDEN,
                "path-not-allowed",
                detail,
            )
        };
        crate::confine::files(
            payload,
            files,
            "an HTTP interface that listens beyond this machine",
        )
        .map_err(|reason| refuse(&reason))?;
        crate::paths::create_private_dir(files)
            .map_err(|e| refuse(&format!("could not create {}: {e}", files.display())))
    }
}

impl Api {
    fn new(guards: &Guards) -> Self {
        Self {
            engine: guards.engine.clone(),
            bound_addr: guards.bound_addr,
            bind_ip: guards.bind_ip,
            token_configured: guards.token.is_some(),
            tls_leaf: guards.tls_leaf.clone(),
            closing: Closing(guards.closing.clone()),
            files: FileScope::of(guards.bind_ip, guards.engine.data_dir()),
            #[cfg(feature = "esp")]
            jobs: Jobs::default(),
        }
    }
}

impl axum::extract::FromRef<Api> for Closing {
    fn from_ref(api: &Api) -> Self {
        api.closing.clone()
    }
}

impl axum::extract::FromRef<Api> for FileScope {
    fn from_ref(api: &Api) -> Self {
        api.files.clone()
    }
}

impl axum::extract::FromRef<Api> for crate::engine::CommandEngine {
    fn from_ref(api: &Api) -> Self {
        api.engine.clone()
    }
}

#[cfg(feature = "esp")]
impl axum::extract::FromRef<Api> for Jobs {
    fn from_ref(api: &Api) -> Self {
        Self::clone(&api.jobs)
    }
}

/// The router the interface serves.
///
/// `/v1/health` sits outside the guards: a caller has to be able to ask
/// whether anything is there before being told it is not allowed in.
/// Everything else passes the host check and, when one is configured, the
/// token check.
fn router(guards: &Guards) -> axum::Router {
    use axum::routing::{get, post};

    let open = axum::Router::new().route("/v1/health", get(health));

    let guarded = axum::Router::new()
        .route("/v1/version", get(version))
        .route("/v1/ports", get(list_ports))
        .route(
            "/v1/ports/{port}",
            get(port_status).put(open_port).delete(close_port),
        )
        .route("/v1/ports/{port}/stats", get(port_stats))
        .route(
            "/v1/ports/{port}/lines",
            get(read_lines).delete(clear_lines),
        )
        .route("/v1/ports/{port}/lines/stream", get(stream_lines))
        .route("/v1/ports/{port}/bytes", get(read_bytes))
        .route("/v1/ports/{port}/bytes/stream", get(stream_bytes))
        .route("/v1/ports/{port}/search", get(search))
        .route("/v1/ports/{port}/export", post(export))
        .route("/v1/ports/{port}/write", post(write_data))
        .route("/v1/ports/{port}/break", post(send_break))
        .route("/v1/ports/{port}/signals", post(set_signals))
        .route("/v1/ports/{port}/macros/{name}", post(run_macro))
        .route("/v1/ports/{port}/transfers", post(transfer))
        .route("/v1/ports/{port}/terminal", get(terminal_screen))
        .route("/v1/ports/{port}/terminal/keys", post(terminal_keys))
        .route("/v1/ports/{port}/terminal/wait", post(terminal_wait))
        .route(
            "/v1/ports/{port}/terminal/keyboard",
            axum::routing::delete(terminal_release),
        )
        .route(
            "/v1/ports/{port}/terminal/size",
            axum::routing::put(terminal_resize),
        )
        .route("/v1/openapi.json", get(openapi));

    #[cfg(feature = "esp")]
    let guarded = guarded
        .route("/v1/ports/{port}/esp", get(esp_info))
        .route("/v1/ports/{port}/esp/flash", post(esp_flash))
        .route("/v1/ports/{port}/esp/erase", post(esp_erase))
        .route("/v1/ports/{port}/esp/write-bin", post(esp_write_bin))
        .route("/v1/ports/{port}/esp/read-flash", post(esp_read_flash))
        .route("/v1/jobs/{job}/stream", get(job_stream));

    let guarded = guarded
        .with_state(Api::new(guards))
        .layer(axum::middleware::from_fn_with_state(
            Arc::new(guards.clone()),
            require_token,
        ));

    open.merge(guarded)
        .layer(axum::middleware::from_fn_with_state(
            Arc::new(guards.clone()),
            require_local_host,
        ))
        .layer(axum::middleware::from_fn(require_json_body))
        .layer(axum::middleware::from_fn(refuse_cross_site))
        .layer(axum::middleware::from_fn(normalize_problem_response))
}

/// Liveness, and the one route that never needs a token.
///
/// A caller has to be able to ask whether anything is there before it can be
/// told that it is not allowed in.
async fn health() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({ "status": "ok" }))
}

/// What this build is and what it can do.
async fn version() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({
        "name": "devserial",
        "version": env!("CARGO_PKG_VERSION"),
        "api": "v1",
        "features": features(),
        "routes": ROUTES,
    }))
}

/// Features compiled into this build, so a caller need not guess.
fn features() -> Vec<&'static str> {
    let mut features = vec!["rest"];
    if cfg!(feature = "esp") {
        features.push("esp");
    }
    if cfg!(feature = "monitor") {
        features.push("monitor");
    }
    if cfg!(feature = "tui") {
        features.push("tui");
    }
    features
}

// ------------------------------------------------------------------ routes
//
// Every handler does the same three things: turn the request into a
// `RequestPayload`, hand it to the engine, and turn the answer into JSON. None
// of them carries operation logic, which is what keeps the four transports
// behaving identically.

type Engine = axum::extract::State<crate::engine::CommandEngine>;
type Reply = Result<axum::Json<serde_json::Value>, axum::response::Response>;

/// Run one request through the engine, or turn its failure into a problem.
async fn run(
    engine: &crate::engine::CommandEngine,
    payload: crate::protocol::RequestPayload,
) -> Result<crate::protocol::ResponsePayload, axum::response::Response> {
    // On a task of its own: a client that disconnects drops this handler,
    // and an operation dropped half way leaves the device as it is at that
    // moment, a line held in break or a port released for a chip operation
    // and never opened again. The task runs the operation to its end.
    let engine = engine.clone();
    let outcome = tokio::spawn(async move { engine.execute(payload).await })
        .await
        .map_err(|e| {
            problem(
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "operation-failed",
                &format!("the operation ended unexpectedly: {e}"),
            )
        })?;
    outcome.map_err(|e| {
        // The engine's own error text is what the CLI prints, so a caller here
        // reads the same sentence rather than a second wording of it.
        let (status, kind) = if matches!(e, crate::engine::EngineError::Busy { .. }) {
            // Nothing is wrong with the request; the same one works later.
            (axum::http::StatusCode::CONFLICT, "port-busy")
        } else {
            (axum::http::StatusCode::BAD_REQUEST, "operation-failed")
        };
        problem(status, kind, &e.to_string())
    })
}

/// The answer shape a handler did not expect, which is a fault in this file.
fn unexpected() -> axum::response::Response {
    problem(
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "unexpected-answer",
        "the engine answered with something this route does not serve",
    )
}

/// Managed ports, and optionally what the operating system reports.
async fn list_ports(
    axum::extract::State(engine): Engine,
    axum::extract::Query(query): axum::extract::Query<PortsQuery>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let ResponsePayload::PortList(managed) = run(&engine, RequestPayload::ListPorts).await? else {
        return Err(unexpected());
    };

    let mut body = serde_json::json!({ "ports": managed });
    if query.hardware.unwrap_or(false) {
        let ResponsePayload::HardwarePorts(hardware) =
            run(&engine, RequestPayload::ListHardware).await?
        else {
            return Err(unexpected());
        };
        body["hardware"] = serde_json::json!(hardware);
    }
    Ok(axum::Json(body))
}

/// Open a port, or reconfigure one that is already open.
///
/// `PUT` because it is idempotent in the way the CLI's `open` already is: the
/// same body twice leaves the same port in the same state.
async fn open_port(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::Json(settings): axum::Json<crate::protocol::PortSettings>,
) -> Reply {
    use crate::protocol::RequestPayload;

    let answer = run(
        &engine,
        RequestPayload::OpenPort {
            name: port,
            settings,
        },
    )
    .await?;
    port_open_response(answer)
}

fn port_open_response(answer: crate::protocol::ResponsePayload) -> Reply {
    use crate::protocol::ResponsePayload;

    let (ResponsePayload::PortOpened {
        name,
        config_summary,
    }
    | ResponsePayload::PortReconfigured {
        name,
        config_summary,
    }) = answer
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(
        serde_json::json!({ "port": name, "settings": config_summary }),
    ))
}

/// Close a managed port.
async fn close_port(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let ResponsePayload::PortClosed { name } =
        run(&engine, RequestPayload::ClosePort { name: port }).await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::json!({ "port": name })))
}

/// Link state and buffer statistics of one port.
async fn port_status(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let ResponsePayload::Status { name, state, stats } =
        run(&engine, RequestPayload::GetStatus { port }).await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::json!({
        "port": name,
        "state": state,
        "stats": stats,
    })))
}

/// Buffer statistics of one port.
async fn port_stats(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let ResponsePayload::Stats(stats) = run(&engine, RequestPayload::GetStats { port }).await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::to_value(stats).unwrap_or_default()))
}

/// A page of captured lines.
async fn read_lines(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<LinesQuery>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let window = query
        .window()
        .map_err(|e| problem(axum::http::StatusCode::BAD_REQUEST, "invalid-parameter", &e))?;

    let ResponsePayload::Lines(page) =
        run(&engine, RequestPayload::ReadLines { port, window }).await?
    else {
        return Err(unexpected());
    };

    Ok(axum::Json(serde_json::json!({
        "total_lines": page.total_lines,
        "next_after_id": page.next_after_id,
        "lines": page
            .lines
            .iter()
            .map(crate::export::line_object)
            .collect::<Vec<_>>(),
        "open_line": page.open_line,
    })))
}

/// Discard the buffer, optionally archiving it first.
async fn clear_lines(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<ClearQuery>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let ResponsePayload::ClearSuccess {
        lines_cleared,
        archive_path,
    } = run(
        &engine,
        RequestPayload::Clear {
            port,
            archive_current: query.archive,
        },
    )
    .await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::json!({
        "lines_cleared": lines_cleared,
        "archive": archive_path,
    })))
}

/// Search the capture.
async fn search(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<SearchQuery>,
) -> Reply {
    use crate::protocol::ResponsePayload;

    let payload = query
        .payload(port)
        .map_err(|e| problem(axum::http::StatusCode::BAD_REQUEST, "invalid-parameter", &e))?;

    let ResponsePayload::SearchResults(outcome) = run(&engine, payload).await? else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::json!({
        "truncated": outcome.truncated,
        "results": outcome
            .results
            .iter()
            .map(crate::export::line_object)
            .collect::<Vec<_>>(),
    })))
}

/// Write the capture to a file the daemon can reach.
async fn export(
    axum::extract::State(engine): Engine,
    axum::extract::State(files): axum::extract::State<FileScope>,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::Json(body): axum::Json<ExportBody>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let mut payload = RequestPayload::Export {
        port,
        output_path: body.path,
        file_format: body.format,
        start_line: body.start_line,
        end_line: body.end_line,
    };
    files.hold(&mut payload)?;
    let ResponsePayload::ExportSuccess {
        lines_exported,
        path,
        file_format,
    } = run(&engine, payload).await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::json!({
        "lines_exported": lines_exported,
        "path": path,
        "format": file_format,
    })))
}

/// The capture as it grows, one event per line.
///
/// Server-sent events rather than a WebSocket: the channel only ever runs one
/// way, a plain `GET` reconnects on its own, and `Last-Event-ID` resumes from
/// the line the client last saw. Writing is its own request, so the return
/// channel a WebSocket would add has nothing to carry.
///
/// The loop asks the engine with `wait_ms`, so an idle port costs one parked
/// request rather than a spin. When the client goes away the response future is
/// dropped, the loop ends with it, and the engine is left holding nothing.
async fn stream_lines(
    axum::extract::State(engine): Engine,
    axum::extract::State(mut closing): axum::extract::State<Closing>,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<StreamQuery>,
    headers: axum::http::HeaderMap,
) -> Result<
    axum::response::Sse<
        impl futures_core::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
    >,
    axum::response::Response,
> {
    // `Last-Event-ID` is the resumption point a reconnecting browser sends by
    // itself. An explicit `after` wins, so a caller that is not a browser can
    // say where to start.
    let resume = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<i64>().ok());

    let mut after = query.after.or(resume).unwrap_or(0);
    // Never less than a short wait: with none, the loop below would read
    // storage again and again without a pause for as long as the client
    // stays connected.
    let wait_ms = Some(
        query
            .wait_ms
            .map_or(STREAM_WAIT_MS, |ms| ms.max(MIN_STREAM_WAIT_MS)),
    );

    let stream = async_stream::stream! {
        let mut last_open = None;
        loop {
            let payload = crate::protocol::RequestPayload::ReadLines {
                port: port.clone(),
                window: crate::protocol::ReadWindow {
                    after_id: Some(after),
                    wait_ms,
                    ..crate::protocol::ReadWindow::default()
                },
            };
            let answer = tokio::select! {
                () = closing.closed() => break,
                answer = engine.execute(payload) => answer,
            };
            match answer {
                Ok(crate::protocol::ResponsePayload::Lines(page)) => {
                    for line in &page.lines {
                        after = line.id;
                        yield Ok(axum::response::sse::Event::default()
                            .id(line.id.to_string())
                            .event("line")
                            .data(crate::export::line_object(line).to_string()));
                    }
                    // Text without a line ending yet, such as a prompt. It
                    // replaces the previous `open` event and is replaced by
                    // the next `line` event. It carries no id: resuming
                    // continues from the last stored line.
                    if page.open_line != last_open && let Some(open) = &page.open_line {
                        yield Ok(axum::response::sse::Event::default()
                            .event("open")
                            .data(serde_json::to_string(open).unwrap_or_default()));
                    }
                    last_open = page.open_line;
                }
                // A port that went away ends the stream rather than looping on
                // an error the client cannot act on.
                Ok(_) | Err(_) => break,
            }
        }
    };

    Ok(axum::response::Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default()))
}

/// A page of the raw log: the bytes as they arrived.
async fn read_bytes(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<BytesQuery>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let window = query
        .window()
        .map_err(|e| problem(axum::http::StatusCode::BAD_REQUEST, "invalid-parameter", &e))?;

    let ResponsePayload::Bytes(page) =
        run(&engine, RequestPayload::ReadBytes { port, window }).await?
    else {
        return Err(unexpected());
    };

    Ok(axum::Json(serde_json::json!({
        "next_after_id": page.next_after_id,
        "first_id": page.first_id,
        "last_id": page.last_id,
        "chunks": page
            .chunks
            .iter()
            .map(crate::export::chunk_object)
            .collect::<Vec<_>>(),
    })))
}

/// The raw log as it grows, one event per chunk.
///
/// The same shape as the line stream: `Last-Event-ID` or `after` says where
/// to continue, and without either the stream starts at what arrives next,
/// because the log behind it can be megabytes.
async fn stream_bytes(
    axum::extract::State(engine): Engine,
    axum::extract::State(mut closing): axum::extract::State<Closing>,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<StreamQuery>,
    headers: axum::http::HeaderMap,
) -> Result<
    axum::response::Sse<
        impl futures_core::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
    >,
    axum::response::Response,
> {
    let resume = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<i64>().ok());
    let mut after = query.after.or(resume);
    let wait_ms = Some(
        query
            .wait_ms
            .map_or(STREAM_WAIT_MS, |ms| ms.max(MIN_STREAM_WAIT_MS)),
    );

    let stream = async_stream::stream! {
        loop {
            let payload = crate::protocol::RequestPayload::ReadBytes {
                port: port.clone(),
                window: crate::protocol::BytesWindow {
                    after_id: after,
                    // Only until the first answer says where the log ends.
                    tail_bytes: after.is_none().then_some(0),
                    wait_ms,
                    ..crate::protocol::BytesWindow::default()
                },
            };
            let answer = tokio::select! {
                () = closing.closed() => break,
                answer = engine.execute(payload) => answer,
            };
            match answer {
                Ok(crate::protocol::ResponsePayload::Bytes(page)) => {
                    after = Some(page.next_after_id);
                    for chunk in &page.chunks {
                        yield Ok(axum::response::sse::Event::default()
                            .id(chunk.id.to_string())
                            .event("chunk")
                            .data(crate::export::chunk_object(chunk).to_string()));
                    }
                }
                Ok(_) | Err(_) => break,
            }
        }
    };

    Ok(axum::response::Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default()))
}

// -------------------------------------------------------- driving the device
//
// The five routes that change what the device sees. Each is the operation the
// CLI already carries out, reached through the engine rather than repeated
// here, so the two transports cannot drift apart.

/// Write bytes to the port.
async fn write_data(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::Json(body): axum::Json<WriteBody>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let ResponsePayload::WriteSuccess { bytes_written } = run(
        &engine,
        RequestPayload::WriteData {
            port,
            data: body.data,
            is_hex: body.hex,
            literal: body.text,
        },
    )
    .await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(
        serde_json::json!({ "bytes_written": bytes_written }),
    ))
}

// The terminal of a port: its screen, keys typed into it, and waiting for
// what it shows. The screen is the one the monitors draw.

/// The client an HTTP caller types as: the name it gives, or `http`.
fn http_client(name: Option<String>) -> crate::terminal::TermClient {
    crate::terminal::TermClient {
        id: name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| "http".to_string()),
        kind: crate::terminal::TermClientKind::Http,
    }
}

/// The screen as it is, or once it changed after a generation.
async fn terminal_screen(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::extract::Query(view): axum::extract::Query<crate::terminal::TermView>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let ResponsePayload::Terminal(screen) =
        run(&engine, RequestPayload::TermScreen { port, view }).await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::to_value(screen).unwrap_or_default()))
}

/// Type text and keys into the terminal.
///
/// A keyboard someone else holds is a conflict rather than a bad request:
/// the request was fine, the moment was not.
async fn terminal_keys(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::Json(body): axum::Json<KeysBody>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let answer = engine
        .execute(RequestPayload::TermKeys {
            port,
            client: http_client(body.client),
            input: body.input,
            take: body.take,
        })
        .await;
    let response = match answer {
        Ok(response) => response,
        Err(crate::engine::EngineError::Keyboard(busy)) => {
            return Err(problem(
                axum::http::StatusCode::CONFLICT,
                "keyboard-held",
                &busy.to_string(),
            ));
        }
        Err(e) => {
            return Err(problem(
                axum::http::StatusCode::BAD_REQUEST,
                "operation-failed",
                &e.to_string(),
            ));
        }
    };
    let ResponsePayload::TermKeysSent {
        bytes_written,
        generation,
        keyboard,
    } = response
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::json!({
        "bytes_written": bytes_written,
        "generation": generation,
        "keyboard": keyboard,
    })))
}

/// Wait for a pattern on the screen, for quiet, or both.
async fn terminal_wait(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::Json(until): axum::Json<crate::terminal::TermWaitFor>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let ResponsePayload::TermWaited {
        matched,
        matched_text,
        screen,
    } = run(&engine, RequestPayload::TermWait { port, until }).await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::json!({
        "matched": matched,
        "matched_text": matched_text,
        "screen": screen,
    })))
}

/// Give the keyboard up.
async fn terminal_release(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<KeyboardQuery>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let ResponsePayload::TermReleased { released } = run(
        &engine,
        RequestPayload::TermRelease {
            port,
            client: http_client(query.client).id,
        },
    )
    .await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::json!({ "released": released })))
}

/// Change the size of the terminal.
async fn terminal_resize(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::Json(body): axum::Json<SizeBody>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let ResponsePayload::Terminal(screen) = run(
        &engine,
        RequestPayload::TermResize {
            port,
            rows: body.rows,
            cols: body.cols,
        },
    )
    .await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::to_value(screen).unwrap_or_default()))
}

/// Hold the line in the break condition.
async fn send_break(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::Json(body): axum::Json<BreakBody>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let ResponsePayload::BreakSuccess { duration_ms } = run(
        &engine,
        RequestPayload::SendBreak {
            port,
            duration_ms: body.duration_ms,
        },
    )
    .await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(
        serde_json::json!({ "duration_ms": duration_ms }),
    ))
}

/// Set DTR, RTS or both.
async fn set_signals(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::Json(body): axum::Json<SignalsBody>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let ResponsePayload::SignalSuccess { applied } = run(
        &engine,
        RequestPayload::SetSignal {
            port,
            dtr: body.dtr,
            rts: body.rts,
        },
    )
    .await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::json!({ "applied": applied })))
}

/// Run a macro from the configuration.
///
/// The macro is named in the path rather than in a body, because it is the
/// thing being run and not a parameter of it.
async fn run_macro(
    axum::extract::State(engine): Engine,
    axum::extract::Path((port, name)): axum::extract::Path<(String, String)>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let ResponsePayload::MacroSuccess { executed_steps } = run(
        &engine,
        RequestPayload::ExecuteMacro {
            port,
            macro_name: name,
        },
    )
    .await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(
        serde_json::json!({ "executed": executed_steps }),
    ))
}

/// Send or receive a file with a modem protocol.
///
/// One route for both directions: the transfer is the same operation with the
/// file going the other way, and a caller that has to pick a direction anyway
/// is better served by one name than by two.
async fn transfer(
    axum::extract::State(engine): Engine,
    axum::extract::State(files): axum::extract::State<FileScope>,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::Json(body): axum::Json<TransferBody>,
) -> Reply {
    use crate::protocol::{RequestPayload, ResponsePayload};

    let mut payload = match body {
        TransferBody::Send { path, protocol } => RequestPayload::SendFile {
            port,
            file_path: path,
            protocol,
        },
        TransferBody::Receive {
            directory,
            protocol,
        } => RequestPayload::ReceiveFile {
            port,
            output_dir: directory,
            protocol,
        },
    };
    files.hold(&mut payload)?;

    let ResponsePayload::TransferSuccess {
        bytes_transferred,
        file_name,
        protocol,
        path,
    } = run(&engine, payload).await?
    else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::json!({
        "bytes_transferred": bytes_transferred,
        "file_name": file_name,
        "protocol": protocol,
        "path": path,
    })))
}

// ------------------------------------------------------------------ the esp
//
// Present only with the `esp` feature, and absent from the route list without
// it, so a caller reading `/v1/version` learns what this build can do rather
// than discovering it at a 404.

/// What the attached board says about itself.
#[cfg(feature = "esp")]
async fn esp_info(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<EspResetQuery>,
) -> Reply {
    esp_answer(
        run(
            &engine,
            crate::protocol::RequestPayload::EspInfo {
                port,
                reset: query.reset,
            },
        )
        .await?,
    )
}

/// Erase the flash.
#[cfg(feature = "esp")]
async fn esp_erase(
    axum::extract::State(engine): Engine,
    axum::extract::Path(port): axum::extract::Path<String>,
    body: Option<axum::Json<EspResetBody>>,
) -> Reply {
    let reset = body.map_or_else(Default::default, |body| body.0.reset);
    esp_answer(
        run(
            &engine,
            crate::protocol::RequestPayload::EspErase { port, reset },
        )
        .await?,
    )
}

/// Write a raw binary to an address in flash.
#[cfg(feature = "esp")]
async fn esp_write_bin(
    axum::extract::State(engine): Engine,
    axum::extract::State(files): axum::extract::State<FileScope>,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::Json(body): axum::Json<EspWriteBinBody>,
) -> Reply {
    let mut payload = crate::protocol::RequestPayload::EspWriteBin {
        port,
        file_path: body.path,
        address: body.address,
        reset: body.reset,
    };
    files.hold(&mut payload)?;
    esp_answer(run(&engine, payload).await?)
}

/// Read the flash into a new file.
#[cfg(feature = "esp")]
async fn esp_read_flash(
    axum::extract::State(engine): Engine,
    axum::extract::State(files): axum::extract::State<FileScope>,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::Json(body): axum::Json<EspReadFlashBody>,
) -> Reply {
    let mut payload = crate::protocol::RequestPayload::EspReadFlash {
        port,
        file_path: body.path,
        address: body.address,
        length: body.length,
        baud: body.baud,
        reset: body.reset,
    };
    files.hold(&mut payload)?;
    esp_answer(run(&engine, payload).await?)
}

/// The tool's output, which is the same answer for all four of these.
#[cfg(feature = "esp")]
fn esp_answer(answer: crate::protocol::ResponsePayload) -> Reply {
    let crate::protocol::ResponsePayload::EspSuccess(output) = answer else {
        return Err(unexpected());
    };
    Ok(axum::Json(serde_json::json!({ "output": output })))
}

/// Start a flash, and answer with the job that is carrying it out.
///
/// `202` rather than `200`: flashing takes tens of seconds, and a request that
/// waited for it would be indistinguishable from one that hung. The answer
/// names the stream where the tool's output arrives line by line and where the
/// outcome is reported, so nothing has to be polled for.
#[cfg(feature = "esp")]
async fn esp_flash(
    axum::extract::State(engine): Engine,
    axum::extract::State(jobs): axum::extract::State<Jobs>,
    axum::extract::State(files): axum::extract::State<FileScope>,
    axum::extract::Path(port): axum::extract::Path<String>,
    axum::Json(body): axum::Json<EspFlashBody>,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;

    // As the request the other transports send, so that the one rule about
    // files covers this route too.
    let mut payload = crate::protocol::RequestPayload::EspFlash {
        port,
        firmware_path: body.firmware,
        baud: body.baud,
        reset: body.reset,
        layout: body.layout,
    };
    if let Err(refusal) = files.hold(&mut payload) {
        return refusal;
    }
    let crate::protocol::RequestPayload::EspFlash {
        port,
        firmware_path,
        baud,
        reset,
        layout,
    } = payload
    else {
        return unexpected();
    };

    let id = job_id();
    let job = Arc::new(Job::new());
    remember(&jobs, id.clone(), Arc::clone(&job));

    tokio::spawn(async move {
        let (progress, mut lines) =
            tokio::sync::mpsc::unbounded_channel::<crate::esp::OutputLine>();
        let collecting = Arc::clone(&job);
        let pump = tokio::spawn(async move {
            while let Some(line) = lines.recv().await {
                collecting.push(line.text);
            }
        });

        let outcome = engine
            .esp_flash_reporting(port, firmware_path, baud, reset, layout, progress)
            .await;

        // The pump ends when the call above drops its sender, so waiting for
        // it here is what puts every line in the log before the outcome does.
        drop(pump.await);
        job.finish(match outcome {
            Ok(crate::protocol::ResponsePayload::EspSuccess(output)) => Ok(output),
            Ok(_) => Err("the engine answered with something this route does not serve".to_owned()),
            Err(e) => Err(e.to_string()),
        });
    });

    (
        axum::http::StatusCode::ACCEPTED,
        axum::Json(serde_json::json!({
            "job": id,
            "stream": format!("/v1/jobs/{id}/stream"),
        })),
    )
        .into_response()
}

/// The output of a job, one event per line, ending with its outcome.
///
/// The mechanism the capture stream already uses: an id on every event, and
/// `Last-Event-ID` to resume from it. A client that reconnects after the job
/// finished still gets everything, because the log is kept.
#[cfg(feature = "esp")]
async fn job_stream(
    axum::extract::State(jobs): axum::extract::State<Jobs>,
    axum::extract::Path(id): axum::extract::Path<String>,
    axum::extract::Query(query): axum::extract::Query<JobQuery>,
    headers: axum::http::HeaderMap,
) -> Result<
    axum::response::Sse<
        impl futures_core::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>,
    >,
    axum::response::Response,
> {
    let Some(job) = find(&jobs, &id) else {
        return Err(problem(
            axum::http::StatusCode::NOT_FOUND,
            "no-such-job",
            &format!("no job '{id}' is known"),
        ));
    };

    let resume = headers
        .get("last-event-id")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<usize>().ok());
    // An event id is the line's position counted from one, so the id last seen
    // is also the number of lines already delivered.
    let mut sent = query.after.or(resume).unwrap_or(0);

    let stream = async_stream::stream! {
        // Subscribed before the first read, so a line written between the read
        // and the wait bumps a revision this reader has not seen and it comes
        // straight back rather than waiting for the next one.
        let mut revisions = job.revision.subscribe();
        loop {
            let (lines, outcome) = job.since(sent);
            for text in lines {
                sent += 1;
                yield Ok(axum::response::sse::Event::default()
                    .id(sent.to_string())
                    .event("line")
                    .data(serde_json::json!({ "text": text }).to_string()));
            }
            if let Some(outcome) = outcome {
                let done = match outcome {
                    Ok(output) => serde_json::json!({ "ok": true, "output": output }),
                    Err(error) => serde_json::json!({ "ok": false, "error": error }),
                };
                yield Ok(axum::response::sse::Event::default()
                    .event("done")
                    .data(done.to_string()));
                break;
            }
            if revisions.changed().await.is_err() {
                break;
            }
        }
    };

    Ok(axum::response::Sse::new(stream).keep_alive(axum::response::sse::KeepAlive::default()))
}

// ------------------------------------------------------------------- jobs
//
// A job is one run of an external tool. It exists because flashing is the one
// operation too slow to answer inside a request, and it is deliberately not a
// general task system: there is one producer, the log is the whole state, and
// the registry dies with the listener.

/// How many finished jobs the registry keeps.
///
/// A finished job stays so a client that reconnects can still read the
/// outcome. Without a cap, a daemon that flashes all day would hold every run
/// it ever made.
#[cfg(feature = "esp")]
const JOBS_KEPT: usize = 16;

/// What a job has printed, and how it ended.
#[cfg(feature = "esp")]
#[derive(Default)]
struct JobLog {
    lines: Vec<String>,
    outcome: Option<Result<String, String>>,
}

/// One run of an external tool.
#[cfg(feature = "esp")]
struct Job {
    log: std::sync::Mutex<JobLog>,
    revision: tokio::sync::watch::Sender<u64>,
}

#[cfg(feature = "esp")]
impl Job {
    fn new() -> Self {
        Self {
            log: std::sync::Mutex::new(JobLog::default()),
            revision: tokio::sync::watch::channel(0).0,
        }
    }

    fn push(&self, text: String) {
        self.change(|log| log.lines.push(text));
    }

    fn finish(&self, outcome: Result<String, String>) {
        self.change(|log| log.outcome = Some(outcome));
    }

    fn change(&self, write: impl FnOnce(&mut JobLog)) {
        write(
            &mut self
                .log
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        self.revision.send_modify(|revision| *revision += 1);
    }

    /// Everything past `sent`, and the outcome when there is one.
    ///
    /// Both come from one lock on purpose. The outcome is set after the last
    /// line, so a snapshot carrying it carries every line before it, and a
    /// reader can end the stream without wondering what it missed.
    fn since(&self, sent: usize) -> (Vec<String>, Option<Result<String, String>>) {
        let log = self
            .log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        (
            log.lines.get(sent..).unwrap_or_default().to_vec(),
            log.outcome.clone(),
        )
    }

    fn is_finished(&self) -> bool {
        self.log
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .outcome
            .is_some()
    }
}

/// The jobs this listener knows, oldest first.
#[cfg(feature = "esp")]
type Jobs = Arc<std::sync::Mutex<std::collections::VecDeque<(String, Arc<Job>)>>>;

/// Put a job in the registry, dropping old finished ones.
#[cfg(feature = "esp")]
fn remember(jobs: &Jobs, id: String, job: Arc<Job>) {
    let mut known = jobs
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    known.push_back((id, job));
    // A running job is somebody's stream, so only finished ones are dropped.
    while known.len() > JOBS_KEPT && known.front().is_some_and(|(_, job)| job.is_finished()) {
        known.pop_front();
    }
    drop(known);
}

/// The job with this id, if the registry still has it.
#[cfg(feature = "esp")]
fn find(jobs: &Jobs, id: &str) -> Option<Arc<Job>> {
    jobs.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .iter()
        .find(|(known, _)| known == id)
        .map(|(_, job)| Arc::clone(job))
}

/// An id no other job in this process has had.
///
/// The clock and a counter: the counter keeps two jobs started in the same
/// nanosecond apart, and the clock keeps a job apart from one that had the
/// same counter before the listener was restarted.
#[cfg(feature = "esp")]
fn job_id() -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

    let count = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let clock = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| u64::try_from(since.as_nanos()).unwrap_or(0));
    format!("{clock:x}{count:x}")
}

// ---------------------------------------------------------- the description
//
// `/v1/openapi.json` takes paths from `ROUTES`, query and body schemas from the
// extractor types, and response schemas from the JSON each handler emits.
// Summaries and response shapes are maintained here, with tests checking that
// the published description stays aligned with the served routes.

/// The interface as `OpenAPI`, for a reader or a generator.
fn openapi_document(server_url: &str, token_configured: bool) -> serde_json::Value {
    let mut paths = serde_json::Map::new();
    for route in ROUTES {
        let Some((method, path)) = route.split_once(' ') else {
            continue;
        };
        let (query, body) = shapes(route);
        let mut operation = serde_json::json!({
            "summary": describe(route),
            "operationId": operation_id(method, path),
            "parameters": parameters(path, query.as_ref()),
        });
        if token_configured && *route != "GET /v1/health" {
            operation["security"] = serde_json::json!([{ "token": [] }]);
        }
        if let Some(body) = body {
            operation["requestBody"] = serde_json::json!({
                "required": true,
                "content": { "application/json": { "schema": body } },
            });
        }
        operation["responses"] = responses(route);

        paths
            .entry(path.to_owned())
            .or_insert_with(|| serde_json::json!({}))[method.to_lowercase()] = operation;
    }

    let mut document = serde_json::json!({
        "openapi": "3.1.0",
        "info": {
            "title": "devserial",
            "version": env!("CARGO_PKG_VERSION"),
            "summary": "The serial daemon over HTTP.",
            "description": "Every request names this listener in its Host header, and every body declares Content-Type: application/json. A bearer token is required when configured.",
            "license": { "name": "GPL-3.0-or-later" },
        },
        "servers": [{ "url": server_url }],
        "paths": paths,
    });
    if token_configured {
        document["components"] = serde_json::json!({
            "securitySchemes": {
                "token": { "type": "http", "scheme": "bearer" },
            },
        });
    }
    document
}

/// The interface, described for a generator.
async fn openapi(
    axum::extract::State(api): axum::extract::State<Api>,
    headers: axum::http::HeaderMap,
) -> axum::Json<serde_json::Value> {
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok());
    let scheme = if api.tls_leaf.is_some() {
        "https"
    } else {
        "http"
    };
    let server_url = host
        .filter(|host| {
            host_matches_listener(
                host,
                api.bind_ip,
                api.bound_addr.port(),
                api.tls_leaf.as_deref(),
            )
        })
        .map_or_else(
            || format!("{scheme}://{}", api.bound_addr),
            |host| format!("{scheme}://{host}"),
        );
    axum::Json(openapi_document(&server_url, api.token_configured))
}

/// What one route is for, in one sentence.
///
/// The only hand-written part of the description, and the test below fails
/// when a route has no sentence here.
fn describe(route: &str) -> &'static str {
    match route {
        "GET /v1/health" => "Whether the interface is answering.",
        "GET /v1/version" => "What this build is, and every route it serves.",
        "GET /v1/ports" => "The ports the daemon holds, and what the operating system reports.",
        "PUT /v1/ports/{port}" => "Open a port, or change the settings of one already open.",
        "DELETE /v1/ports/{port}" => "Close a port the daemon holds.",
        "GET /v1/ports/{port}" => "Link state and buffer statistics of one port.",
        "GET /v1/ports/{port}/stats" => "Buffer statistics of one port.",
        "GET /v1/ports/{port}/lines" => "A page of captured lines.",
        "GET /v1/ports/{port}/lines/stream" => "The capture as it grows, one event per line.",
        "DELETE /v1/ports/{port}/lines" => "Discard the buffer, optionally archiving it first.",
        "GET /v1/ports/{port}/bytes" => {
            "A page of the raw log: the bytes as they arrived, in hex, before they became lines."
        }
        "GET /v1/ports/{port}/bytes/stream" => "The raw log as it grows, one event per chunk.",
        "GET /v1/ports/{port}/search" => "Search the capture.",
        "POST /v1/ports/{port}/export" => "Write the capture to a file the daemon can reach.",
        "POST /v1/ports/{port}/write" => "Write bytes to the port, as text or as hex.",
        "POST /v1/ports/{port}/break" => "Hold the line in the break condition.",
        "POST /v1/ports/{port}/signals" => "Set DTR, RTS or both.",
        "POST /v1/ports/{port}/macros/{name}" => "Run a macro from the configuration.",
        "POST /v1/ports/{port}/transfers" => "Send or receive a file with a modem protocol.",
        "GET /v1/ports/{port}/terminal" => {
            "The terminal screen of the port, at once or after the next change."
        }
        "POST /v1/ports/{port}/terminal/keys" => {
            "Type text and named keys into the terminal, taking the keyboard."
        }
        "POST /v1/ports/{port}/terminal/wait" => {
            "Wait until the screen shows a pattern, the device is quiet, or both."
        }
        "DELETE /v1/ports/{port}/terminal/keyboard" => "Give up the keyboard of the terminal.",
        "PUT /v1/ports/{port}/terminal/size" => "Change the size of the terminal.",
        "GET /v1/openapi.json" => "This description.",
        #[cfg(feature = "esp")]
        "GET /v1/ports/{port}/esp" => "What the attached board says about itself.",
        #[cfg(feature = "esp")]
        "POST /v1/ports/{port}/esp/flash" => "Start flashing firmware, and name the job doing it.",
        #[cfg(feature = "esp")]
        "POST /v1/ports/{port}/esp/erase" => "Erase the flash of the attached board.",
        #[cfg(feature = "esp")]
        "POST /v1/ports/{port}/esp/write-bin" => "Write a raw binary to an address in flash.",
        #[cfg(feature = "esp")]
        "POST /v1/ports/{port}/esp/read-flash" => {
            "Read the flash, or a range of it, into a new file."
        }
        #[cfg(feature = "esp")]
        "GET /v1/jobs/{job}/stream" => "The output of a job, one event per line.",
        _ => "",
    }
}

/// The query parameters and the request body of one route, as schemas.
///
/// Derived from the structs the handlers deserialize, so a field that is
/// renamed or dropped changes the description with it.
fn shapes(route: &str) -> (Option<serde_json::Value>, Option<serde_json::Value>) {
    let query = |schema: serde_json::Value| (Some(schema), None);
    let body = |schema: serde_json::Value| (None, Some(schema));
    match route {
        "GET /v1/ports" => query(schema_of::<PortsQuery>()),
        "GET /v1/ports/{port}/lines" => query(schema_of::<LinesQuery>()),
        "GET /v1/ports/{port}/lines/stream" => query(schema_of::<StreamQuery>()),
        "DELETE /v1/ports/{port}/lines" => query(schema_of::<ClearQuery>()),
        "GET /v1/ports/{port}/bytes" => query(schema_of::<BytesQuery>()),
        "GET /v1/ports/{port}/bytes/stream" => query(schema_of::<StreamQuery>()),
        "GET /v1/ports/{port}/search" => query(schema_of::<SearchQuery>()),
        "PUT /v1/ports/{port}" => body(schema_of::<crate::protocol::PortSettings>()),
        "POST /v1/ports/{port}/export" => body(schema_of::<ExportBody>()),
        "POST /v1/ports/{port}/write" => body(schema_of::<WriteBody>()),
        "POST /v1/ports/{port}/break" => body(schema_of::<BreakBody>()),
        "POST /v1/ports/{port}/signals" => body(schema_of::<SignalsBody>()),
        "POST /v1/ports/{port}/transfers" => body(schema_of::<TransferBody>()),
        "GET /v1/ports/{port}/terminal" => query(schema_of::<crate::terminal::TermView>()),
        "POST /v1/ports/{port}/terminal/keys" => body(schema_of::<KeysBody>()),
        "POST /v1/ports/{port}/terminal/wait" => body(schema_of::<crate::terminal::TermWaitFor>()),
        "DELETE /v1/ports/{port}/terminal/keyboard" => query(schema_of::<KeyboardQuery>()),
        "PUT /v1/ports/{port}/terminal/size" => body(schema_of::<SizeBody>()),
        #[cfg(feature = "esp")]
        "GET /v1/ports/{port}/esp" => query(schema_of::<EspResetQuery>()),
        #[cfg(feature = "esp")]
        "POST /v1/ports/{port}/esp/flash" => body(schema_of::<EspFlashBody>()),
        #[cfg(feature = "esp")]
        "POST /v1/ports/{port}/esp/erase" => body(schema_of::<EspResetBody>()),
        #[cfg(feature = "esp")]
        "POST /v1/ports/{port}/esp/write-bin" => body(schema_of::<EspWriteBinBody>()),
        #[cfg(feature = "esp")]
        "POST /v1/ports/{port}/esp/read-flash" => body(schema_of::<EspReadFlashBody>()),
        #[cfg(feature = "esp")]
        "GET /v1/jobs/{job}/stream" => query(schema_of::<JobQuery>()),
        _ => (None, None),
    }
}

/// One type's JSON schema, as a value this document can carry.
fn schema_of<T: schemars::JsonSchema>() -> serde_json::Value {
    serde_json::to_value(schemars::schema_for!(T)).unwrap_or_default()
}

/// The parameters of one route: the path placeholders, then the query.
fn parameters(path: &str, query: Option<&serde_json::Value>) -> Vec<serde_json::Value> {
    let mut parameters: Vec<serde_json::Value> = path
        .split('/')
        .filter_map(|segment| segment.strip_prefix('{')?.strip_suffix('}'))
        .map(|name| {
            serde_json::json!({
                "name": name,
                "in": "path",
                "required": true,
                "schema": { "type": "string" },
            })
        })
        .collect();

    let properties = query
        .and_then(|schema| schema.get("properties"))
        .and_then(serde_json::Value::as_object);
    let required = query
        .and_then(|schema| schema.get("required"))
        .and_then(serde_json::Value::as_array);
    for (name, schema) in properties.into_iter().flatten() {
        parameters.push(serde_json::json!({
            "name": name,
            "in": "query",
            "required": required.is_some_and(|fields| fields.iter().any(|field| field == name)),
            "schema": schema,
        }));
    }
    parameters
}

/// What a route answers with.
///
/// One success and one catch-all, because every failure this interface
/// produces is a problem document and listing them per route would say the
/// same thing twenty times.
fn responses(route: &str) -> serde_json::Value {
    let (code, description) = if route.ends_with("/esp/flash") {
        ("202", "the job was started")
    } else if route.ends_with("/stream") {
        ("200", "an event stream")
    } else {
        ("200", "the request was carried out")
    };
    let content = if route.ends_with("/stream") {
        serde_json::json!({
            "text/event-stream": {
                "schema": {
                    "type": "string",
                    "description": "A UTF-8 server-sent event stream.",
                },
            },
        })
    } else {
        serde_json::json!({
            "application/json": { "schema": success_schema(route) },
        })
    };
    serde_json::json!({
        code: { "description": description, "content": content },
        "default": {
            "description": "a problem document (RFC 9457)",
            "content": {
                "application/problem+json": { "schema": problem_schema() },
            },
        },
    })
}

/// The JSON schema for one response body as the handler actually emits it.
fn success_schema(route: &str) -> serde_json::Value {
    use serde_json::json;

    let string = || json!({ "type": "string" });
    let integer = || json!({ "type": "integer", "format": "int64" });
    let unsigned = || json!({ "type": "integer", "minimum": 0 });
    let strings = || json!({ "type": "array", "items": string() });
    match route {
        "GET /v1/health" => object_schema(json!({ "status": string() }), &["status"]),
        "GET /v1/version" => object_schema(
            json!({
                "name": string(),
                "version": string(),
                "api": string(),
                "features": strings(),
                "routes": strings(),
            }),
            &["name", "version", "api", "features", "routes"],
        ),
        "GET /v1/ports" => object_schema(
            json!({
                "ports": { "type": "array", "items": port_info_schema() },
                "hardware": strings(),
            }),
            &["ports"],
        ),
        "PUT /v1/ports/{port}" => object_schema(
            json!({ "port": string(), "settings": string() }),
            &["port", "settings"],
        ),
        "DELETE /v1/ports/{port}" => object_schema(json!({ "port": string() }), &["port"]),
        "GET /v1/ports/{port}" => object_schema(
            json!({
                "port": string(),
                "state": connection_state_schema(),
                "stats": buffer_stats_schema(),
            }),
            &["port", "state", "stats"],
        ),
        "GET /v1/ports/{port}/stats" => buffer_stats_schema(),
        "GET /v1/ports/{port}/lines" => object_schema(
            json!({
                "total_lines": unsigned(),
                "next_after_id": integer(),
                "lines": { "type": "array", "items": stored_line_schema() },
            }),
            &["total_lines", "next_after_id", "lines"],
        ),
        "GET /v1/ports/{port}/bytes" => object_schema(
            json!({
                "next_after_id": integer(),
                "first_id": integer(),
                "last_id": integer(),
                "chunks": { "type": "array", "items": raw_chunk_schema() },
            }),
            &["next_after_id", "first_id", "last_id", "chunks"],
        ),
        "DELETE /v1/ports/{port}/lines" => object_schema(
            json!({
                "lines_cleared": unsigned(),
                "archive": { "type": ["string", "null"] },
            }),
            &["lines_cleared", "archive"],
        ),
        "GET /v1/ports/{port}/search" => object_schema(
            json!({
                "truncated": { "type": "boolean" },
                "results": { "type": "array", "items": stored_line_schema() },
            }),
            &["truncated", "results"],
        ),
        _ => action_response_schema(route),
    }
}

/// Response schemas for actions and optional hardware operations.
fn action_response_schema(route: &str) -> serde_json::Value {
    use serde_json::json;

    let string = || json!({ "type": "string" });
    let unsigned = || json!({ "type": "integer", "minimum": 0 });
    let strings = || json!({ "type": "array", "items": string() });
    match route {
        "POST /v1/ports/{port}/export" => object_schema(
            json!({
                "lines_exported": unsigned(),
                "path": string(),
                "format": schema_of::<crate::export::ExportFormat>(),
            }),
            &["lines_exported", "path", "format"],
        ),
        "POST /v1/ports/{port}/write" => {
            object_schema(json!({ "bytes_written": unsigned() }), &["bytes_written"])
        }
        "POST /v1/ports/{port}/break" => {
            object_schema(json!({ "duration_ms": unsigned() }), &["duration_ms"])
        }
        "POST /v1/ports/{port}/signals" => {
            object_schema(json!({ "applied": strings() }), &["applied"])
        }
        "POST /v1/ports/{port}/macros/{name}" => {
            object_schema(json!({ "executed": strings() }), &["executed"])
        }
        "POST /v1/ports/{port}/transfers" => object_schema(
            json!({
                "bytes_transferred": unsigned(),
                "file_name": string(),
                "protocol": {
                    "type": "string",
                    "enum": ["xmodem", "xmodem-crc", "xmodem1k", "ymodem", "zmodem"],
                },
                "path": { "type": ["string", "null"] },
            }),
            &["bytes_transferred", "file_name", "protocol", "path"],
        ),
        "GET /v1/ports/{port}/terminal" | "PUT /v1/ports/{port}/terminal/size" => {
            schema_of::<crate::terminal::TermScreen>()
        }
        "POST /v1/ports/{port}/terminal/keys" => object_schema(
            json!({
                "bytes_written": unsigned(),
                "generation": unsigned(),
                "keyboard": schema_of::<Option<crate::terminal::KeyboardHolder>>(),
            }),
            &["bytes_written", "generation", "keyboard"],
        ),
        "POST /v1/ports/{port}/terminal/wait" => object_schema(
            json!({
                "matched": { "type": "boolean" },
                "matched_text": { "type": ["string", "null"] },
                "screen": schema_of::<crate::terminal::TermScreen>(),
            }),
            &["matched", "matched_text", "screen"],
        ),
        "DELETE /v1/ports/{port}/terminal/keyboard" => {
            object_schema(json!({ "released": { "type": "boolean" } }), &["released"])
        }
        "GET /v1/openapi.json" => json!({ "type": "object" }),
        #[cfg(feature = "esp")]
        "GET /v1/ports/{port}/esp"
        | "POST /v1/ports/{port}/esp/erase"
        | "POST /v1/ports/{port}/esp/write-bin"
        | "POST /v1/ports/{port}/esp/read-flash" => {
            object_schema(json!({ "output": string() }), &["output"])
        }
        #[cfg(feature = "esp")]
        "POST /v1/ports/{port}/esp/flash" => object_schema(
            json!({ "job": string(), "stream": string() }),
            &["job", "stream"],
        ),
        _ => panic!("missing success schema for REST route '{route}'"),
    }
}

fn object_schema(properties: serde_json::Value, required: &[&str]) -> serde_json::Value {
    let mut schema = serde_json::json!({
        "type": "object",
        "required": required,
    });
    schema["properties"] = properties;
    schema
}

fn port_info_schema() -> serde_json::Value {
    object_schema(
        serde_json::json!({
            "name": { "type": "string" },
            "state": connection_state_schema(),
            "total_lines": { "type": "integer", "minimum": 0 },
        }),
        &["name", "state", "total_lines"],
    )
}

fn connection_state_schema() -> serde_json::Value {
    serde_json::json!({
        "oneOf": [
            { "type": "string", "enum": ["Connected", "Reconnecting"] },
            {
                "type": "object",
                "properties": {
                    "Disconnected": {
                        "type": "object",
                        "properties": {
                            "since_ms": { "type": "integer", "minimum": 0 },
                            "attempts": { "type": "integer", "minimum": 0 },
                        },
                        "required": ["since_ms", "attempts"],
                    },
                },
                "required": ["Disconnected"],
            },
        ],
    })
}

fn buffer_stats_schema() -> serde_json::Value {
    object_schema(
        serde_json::json!({
            "total_lines": { "type": "integer", "minimum": 0 },
            "total_bytes": { "type": "integer", "minimum": 0 },
            "last_timestamp_ns": { "type": ["integer", "null"] },
            "db_size_bytes": { "type": "integer", "minimum": 0 },
        }),
        &[
            "total_lines",
            "total_bytes",
            "last_timestamp_ns",
            "db_size_bytes",
        ],
    )
}

fn stored_line_schema() -> serde_json::Value {
    object_schema(
        serde_json::json!({
            "id": { "type": "integer" },
            "timestamp": { "type": "string" },
            "timestamp_ns": { "type": "string" },
            "payload": { "type": "string" },
        }),
        &["id", "timestamp", "timestamp_ns", "payload"],
    )
}

fn raw_chunk_schema() -> serde_json::Value {
    object_schema(
        serde_json::json!({
            "id": { "type": "integer" },
            "timestamp": { "type": "string" },
            "timestamp_ns": { "type": "string" },
            "bytes": { "type": "integer", "minimum": 0 },
            "data": {
                "type": "string",
                "description": "The bytes of the chunk as hex, two digits a byte.",
            },
        }),
        &["id", "timestamp", "timestamp_ns", "bytes", "data"],
    )
}

fn problem_schema() -> serde_json::Value {
    object_schema(
        serde_json::json!({
            "type": { "type": "string", "format": "uri-reference" },
            "title": { "type": "string" },
            "status": { "type": "integer", "minimum": 400, "maximum": 599 },
            "detail": { "type": "string" },
        }),
        &["type", "title", "status", "detail"],
    )
}

/// A name for one route, built from its method and path.
fn operation_id(method: &str, path: &str) -> String {
    let mut id = method.to_lowercase();
    // The leading empty segment and the version carry nothing that tells two
    // routes apart.
    for segment in path.split('/').skip(2) {
        let cleaned: String = segment
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_lowercase()
                } else {
                    '_'
                }
            })
            .collect();
        for word in cleaned.split('_').filter(|word| !word.is_empty()) {
            id.push('_');
            id.push_str(word);
        }
    }
    id
}

// ------------------------------------------------------------- parameters

/// `GET /v1/ports`
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct PortsQuery {
    hardware: Option<bool>,
}

/// `DELETE /v1/ports/{port}/lines`
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct ClearQuery {
    archive: Option<bool>,
}

/// `POST /v1/ports/{port}/export`
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct ExportBody {
    path: String,
    format: Option<crate::export::ExportFormat>,
    start_line: Option<i64>,
    end_line: Option<i64>,
}

/// `POST /v1/ports/{port}/write`
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct WriteBody {
    /// What to write. A `0x` prefix is read as hex without `hex` being set,
    /// unless `text` is.
    data: String,
    /// Read `data` as hex even when it carries no prefix.
    #[serde(default)]
    hex: bool,
    /// Write `data` as the text it is, even when it starts with `0x`.
    #[serde(default)]
    text: bool,
}

/// `POST /v1/ports/{port}/terminal/keys`
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct KeysBody {
    /// Text and named keys, in order, such as `["admin", {"key": "Enter"}]`.
    input: Vec<crate::terminal::TermInput>,
    /// Take the keyboard even if someone else holds it.
    #[serde(default)]
    take: bool,
    /// A name for this caller, so two HTTP callers do not share the keyboard.
    /// `http` when left out.
    client: Option<String>,
}

/// `DELETE /v1/ports/{port}/terminal/keyboard`
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct KeyboardQuery {
    /// The name the keys were sent under; `http` when left out.
    client: Option<String>,
}

/// `PUT /v1/ports/{port}/terminal/size`
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct SizeBody {
    rows: u16,
    cols: u16,
}

/// `POST /v1/ports/{port}/break`
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct BreakBody {
    /// How long to hold the line, in milliseconds.
    duration_ms: Option<u64>,
}

/// `POST /v1/ports/{port}/signals`
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct SignalsBody {
    /// Data terminal ready.
    dtr: Option<bool>,
    /// Request to send.
    rts: Option<bool>,
}

/// `POST /v1/ports/{port}/transfers`
///
/// One route for both directions, told apart by `direction`, because a
/// transfer is the same operation with the file going the other way.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(tag = "direction", rename_all = "lowercase")]
enum TransferBody {
    /// Send a file the daemon can read.
    Send {
        /// Path on the machine the daemon runs on.
        path: String,
        protocol: crate::modem::FileTransferProtocol,
    },
    /// Receive a file into a directory the daemon can write to.
    Receive {
        /// Directory on the machine the daemon runs on.
        directory: String,
        protocol: crate::modem::FileTransferProtocol,
    },
}

/// `POST /v1/ports/{port}/esp/flash`
#[cfg(feature = "esp")]
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct EspFlashBody {
    /// Path to the firmware, on the machine the daemon runs on.
    firmware: String,
    /// Baud rate for the flash itself, not for the port afterwards.
    baud: Option<u32>,
    /// Reset strategy before synchronization.
    #[serde(default)]
    reset: crate::protocol::EspResetBefore,
    /// Partition table, bootloader and target partition, when the defaults do
    /// not fit the board.
    #[serde(flatten)]
    layout: crate::protocol::EspFlashLayout,
}

/// Reset choice on an ESP information request.
#[cfg(feature = "esp")]
#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct EspResetQuery {
    /// Reset strategy before synchronization.
    #[serde(default)]
    reset: crate::protocol::EspResetBefore,
}

/// Body for an ESP operation with no input besides the reset choice.
#[cfg(feature = "esp")]
#[derive(Debug, Default, serde::Deserialize, schemars::JsonSchema)]
struct EspResetBody {
    /// Reset strategy before synchronization.
    #[serde(default)]
    reset: crate::protocol::EspResetBefore,
}

/// `POST /v1/ports/{port}/esp/write-bin`
#[cfg(feature = "esp")]
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct EspWriteBinBody {
    /// Path to the binary, on the machine the daemon runs on.
    path: String,
    /// Flash address, such as `0x1000`.
    address: String,
    /// Reset strategy before synchronization.
    #[serde(default)]
    reset: crate::protocol::EspResetBefore,
}

/// `POST /v1/ports/{port}/esp/read-flash`
#[cfg(feature = "esp")]
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct EspReadFlashBody {
    /// Absolute path of the file to create, on the machine the daemon runs on.
    /// An existing file is never overwritten.
    path: String,
    /// Flash address to start at, such as `0x10000`. Default: 0.
    address: Option<String>,
    /// Number of bytes to read, such as `0x400000`. Default: to the end of the flash.
    length: Option<String>,
    /// Baud rate for the transfer. Default: 115200.
    baud: Option<u32>,
    /// Reset strategy before synchronization.
    #[serde(default)]
    reset: crate::protocol::EspResetBefore,
}

/// `GET /v1/jobs/{job}/stream`
#[cfg(feature = "esp")]
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct JobQuery {
    /// The last event id already seen, so the stream resumes after it.
    after: Option<usize>,
}

/// `GET /v1/ports/{port}/lines`
///
/// Every field of `ReadWindow` is reachable, so the HTTP caller can ask the
/// same questions the CLI and the MCP server can. `since` is RFC 3339 rather
/// than a nanosecond count, parsed by the same function the MCP server uses.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct LinesQuery {
    start: Option<i64>,
    after: Option<i64>,
    tail: Option<u32>,
    since: Option<String>,
    limit: Option<u32>,
    wait_ms: Option<u64>,
}

/// `GET /v1/ports/{port}/lines/stream`
///
/// The live stream supports incremental resumption and a per-read wait. A
/// finite start, tail, timestamp or limit applies to a page, not an open-ended
/// stream, so those fields are deliberately absent here.
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct StreamQuery {
    after: Option<i64>,
    wait_ms: Option<u64>,
}

/// `GET /v1/ports/{port}/bytes`
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
struct BytesQuery {
    /// Chunks after this id. Take it from `next_after_id` of the last page.
    after: Option<i64>,
    /// Start at the newest chunks that together hold at most this many bytes.
    tail: Option<u64>,
    /// Only chunks that arrived after this RFC 3339 time.
    since: Option<String>,
    /// The most bytes to return, in whole chunks (default 65536, at most
    /// 1048576).
    limit: Option<u64>,
    /// Wait up to this many milliseconds for bytes when there are none.
    wait_ms: Option<u64>,
}

impl BytesQuery {
    fn window(self) -> Result<crate::protocol::BytesWindow, String> {
        Ok(crate::protocol::BytesWindow {
            after_id: self.after,
            tail_bytes: self.tail,
            since_ns: parse_time(self.since.as_deref())?,
            limit_bytes: self.limit,
            wait_ms: self.wait_ms,
        })
    }
}

impl LinesQuery {
    fn window(self) -> Result<crate::protocol::ReadWindow, String> {
        Ok(crate::protocol::ReadWindow {
            start_id: self.start,
            after_id: self.after,
            tail: self.tail,
            since_ns: parse_time(self.since.as_deref())?,
            limit: self.limit,
            wait_ms: self.wait_ms,
        })
    }
}

/// `GET /v1/ports/{port}/search`
#[derive(Debug, serde::Deserialize, schemars::JsonSchema)]
struct SearchQuery {
    q: String,
    mode: Option<crate::protocol::SearchMode>,
    from: Option<String>,
    to: Option<String>,
    limit: Option<u32>,
}

impl SearchQuery {
    fn payload(self, port: String) -> Result<crate::protocol::RequestPayload, String> {
        Ok(crate::protocol::RequestPayload::Search {
            port,
            query: self.q,
            mode: self.mode.unwrap_or_default(),
            start_ns: parse_time(self.from.as_deref())?,
            end_ns: parse_time(self.to.as_deref())?,
            limit: self.limit,
        })
    }
}

/// An RFC 3339 instant as the store counts them.
///
/// The same shape the MCP server accepts, so the three transports take the
/// same input rather than each inventing a time format.
fn parse_time(value: Option<&str>) -> Result<Option<i64>, String> {
    value
        .map(|text| {
            let parsed = chrono::DateTime::parse_from_rfc3339(text)
                .map_err(|e| format!("invalid time '{text}': {e}"))?;
            parsed
                .timestamp_nanos_opt()
                .ok_or_else(|| format!("time '{text}' is outside the supported timestamp range"))
        })
        .transpose()
}

/// Compare two secrets in time that does not depend on where they differ.
///
/// A plain comparison stops at the first different byte, and over a network
/// that difference in time tells a patient caller how much of a guess was
/// right.
fn same_secret(presented: &str, expected: &str) -> bool {
    let (presented, expected) = (presented.as_bytes(), expected.as_bytes());
    let mut difference = presented.len() ^ expected.len();
    for index in 0..presented.len().max(expected.len()) {
        let a = presented.get(index).copied().unwrap_or(0);
        let b = expected.get(index).copied().unwrap_or(0);
        difference |= usize::from(a ^ b);
    }
    std::hint::black_box(difference) == 0
}

/// Refuse a request a browser sends on behalf of another site.
///
/// The host check and the JSON requirement keep a web page from posting to
/// this interface, but a page can still make its visitor's browser send a
/// plain `GET`, and some of those do something: asking a chip about itself
/// resets it, a line stream costs the daemon work. Browsers say where a
/// request comes from, and a request from another site is refused whatever
/// its method. A caller that is not a browser sends no such header.
async fn refuse_cross_site(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let from_elsewhere = request
        .headers()
        .get("sec-fetch-site")
        .and_then(|value| value.to_str().ok())
        .is_some_and(|site| matches!(site, "cross-site" | "same-site"));
    if from_elsewhere {
        return problem(
            axum::http::StatusCode::FORBIDDEN,
            "cross-site-request",
            "this interface does not serve requests that a web page of another site makes",
        );
    }
    next.run(request).await
}

/// Refuse a request that carries no valid bearer token, when one is required.
///
/// No token is configured for a loopback bind, and then this passes everything
/// through. That is the decided trade and it is stated in the module header.
async fn require_token(
    axum::extract::State(guards): axum::extract::State<Arc<Guards>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let Some(expected) = guards.token.as_ref() else {
        return next.run(request).await;
    };

    let presented = request
        .headers()
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "));

    if presented.is_some_and(|presented| same_secret(presented, expected)) {
        return next.run(request).await;
    }

    problem(
        axum::http::StatusCode::UNAUTHORIZED,
        "unauthorized",
        "a bearer token is required for this interface",
    )
}

/// Refuse a body that does not declare itself as JSON.
///
/// The second half of the loopback decision, and the reason it is only on the
/// methods that carry a body: a cross-origin `fetch` with `PUT` or `DELETE`
/// needs a CORS preflight, which this server never grants, so those are
/// already out of a web page's reach. `POST` is a simple method and is not,
/// unless it declares a content type a form cannot set. `GET` changes nothing
/// and is covered by the host check alone.
async fn require_json_body(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let carries_body = matches!(
        *request.method(),
        axum::http::Method::POST | axum::http::Method::PUT | axum::http::Method::PATCH
    );
    if !carries_body {
        return next.run(request).await;
    }

    let declared = request
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();

    // A parameter such as `; charset=utf-8` is allowed; the type is what counts.
    if declared
        .split(';')
        .next()
        .map(str::trim)
        .is_some_and(|kind| kind.eq_ignore_ascii_case("application/json"))
    {
        return next.run(request).await;
    }

    problem(
        axum::http::StatusCode::UNSUPPORTED_MEDIA_TYPE,
        "not-json",
        "a body has to declare Content-Type: application/json",
    )
}

/// Turn Axum extractor rejections into the same problem format as handler errors.
async fn normalize_problem_response(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let response = next.run(request).await;
    if !response.status().is_client_error() && !response.status().is_server_error() {
        return response;
    }
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    if content_type
        .split(';')
        .next()
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/problem+json"))
    {
        return response;
    }

    let (parts, body) = response.into_parts();
    let status = parts.status;
    let detail = axum::body::to_bytes(body, 64 * 1024)
        .await
        .ok()
        .map(|bytes| String::from_utf8_lossy(&bytes).trim().to_owned())
        .filter(|detail| !detail.is_empty())
        .unwrap_or_else(|| "the request could not be decoded".to_owned());
    let mut normalized = problem(status, "invalid-request", &detail);
    if let Some(allow) = parts.headers.get(axum::http::header::ALLOW) {
        normalized
            .headers_mut()
            .insert(axum::http::header::ALLOW, allow.clone());
    }
    normalized
}

/// Refuse a Host header that does not name the bound listener.
///
/// A page in the user's browser can reach loopback, and DNS rebinding lets an
/// attacker's hostname resolve there and carry their origin along. Loopback
/// therefore uses a strict allowlist. A network bind accepts its IP address,
/// while a wildcard bind accepts IP literals only.
async fn require_local_host(
    axum::extract::State(guards): axum::extract::State<Arc<Guards>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let host = request
        .headers()
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();

    if host_matches_listener(
        host,
        guards.bind_ip,
        guards.port,
        guards.tls_leaf.as_deref(),
    ) {
        return next.run(request).await;
    }

    problem(
        axum::http::StatusCode::MISDIRECTED_REQUEST,
        "host-not-local",
        "the Host header does not name this listener",
    )
}

/// Whether a `Host` header names this listener on a loopback name.
///
/// A missing port means the default for the scheme, which is never ours, so a
/// header without one is refused rather than assumed.
fn host_is_local(host: &str, port: u16) -> bool {
    let Some((name, given_port)) = host_and_port(host) else {
        return false;
    };
    given_port == port && matches!(name, "localhost" | "127.0.0.1" | "::1")
}

/// Whether a Host header names this listener's configured address.
///
/// A loopback listener keeps the strict local-name allowlist that prevents
/// DNS rebinding. A non-loopback listener accepts its concrete address; a
/// wildcard listener accepts only IP-literal destinations of its address
/// family. Over TLS a non-loopback listener also accepts any name its
/// certificate is valid for, because a client that reached it under another
/// name has already refused the certificate; an arbitrary DNS name is still
/// refused.
fn host_matches_listener(
    host: &str,
    bind_ip: std::net::IpAddr,
    port: u16,
    tls_leaf: Option<&rustls::pki_types::CertificateDer<'_>>,
) -> bool {
    if bind_ip.is_loopback() {
        return host_is_local(host, port);
    }

    let Some((name, given_port)) = host_and_port(host) else {
        return false;
    };
    if given_port != port {
        return false;
    }
    if bind_ip.is_unspecified() && host_is_local(host, port) {
        return true;
    }
    if tls_leaf.is_some_and(|leaf| tls::covers(leaf, name)) {
        return true;
    }
    let Ok(host_ip) = name.parse::<std::net::IpAddr>() else {
        return false;
    };

    match bind_ip {
        std::net::IpAddr::V4(bind) if bind.is_unspecified() => {
            matches!(host_ip, std::net::IpAddr::V4(host) if !host.is_unspecified() && !host.is_loopback())
        }
        std::net::IpAddr::V6(bind) if bind.is_unspecified() => {
            matches!(host_ip, std::net::IpAddr::V6(host) if !host.is_unspecified() && !host.is_loopback())
        }
        _ => host_ip == bind_ip,
    }
}

/// Split an authority into its host and explicit port.
fn host_and_port(host: &str) -> Option<(&str, u16)> {
    if let Some(bracketed) = host.strip_prefix('[') {
        let (name, suffix) = bracketed.split_once(']')?;
        let port = suffix.strip_prefix(':')?.parse().ok()?;
        return Some((name, port));
    }

    let (name, port) = host.rsplit_once(':')?;
    if name.contains(':') {
        return None;
    }
    Some((name, port.parse().ok()?))
}

/// An error in the shape RFC 9457 describes.
///
/// A typed `type` a client can branch on and a `detail` a person can read,
/// rather than a bare string that has to be parsed.
fn problem(status: axum::http::StatusCode, kind: &str, detail: &str) -> axum::response::Response {
    use axum::response::IntoResponse as _;

    let body = serde_json::json!({
        "type": format!("https://devserial.dev/problem/{kind}"),
        "title": status.canonical_reason().unwrap_or("Error"),
        "status": status.as_u16(),
        "detail": detail,
    });
    let mut response = (status, axum::Json(body)).into_response();
    response.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("application/problem+json"),
    );
    response
}

/// Plain HTTP connections served at once.
///
/// Only loopback serves plain HTTP, so only programs on this machine can
/// open connections here. One that opened thousands still took a task and a
/// file descriptor each, and the daemon then could not open a serial port.
const MAX_PLAIN_CONNECTIONS: usize = 64;

/// A listener that accepts a connection only while a place is free.
///
/// A connection over the limit waits in the kernel's backlog until one ends,
/// rather than being refused: on loopback the cause is a busy local client,
/// which should be slowed, not failed.
struct Limited {
    inner: tokio::net::TcpListener,
    places: Arc<tokio::sync::Semaphore>,
}

impl Limited {
    fn new(inner: tokio::net::TcpListener) -> Self {
        Self::with_places(inner, MAX_PLAIN_CONNECTIONS)
    }

    fn with_places(inner: tokio::net::TcpListener, places: usize) -> Self {
        Self {
            inner,
            places: Arc::new(tokio::sync::Semaphore::new(places)),
        }
    }
}

impl axum::serve::Listener for Limited {
    type Io = Held;
    type Addr = std::net::SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        // The semaphore is never closed, so acquiring cannot fail.
        let place = Arc::clone(&self.places)
            .acquire_owned()
            .await
            .expect("the connection limit is never closed");
        let (stream, peer) = axum::serve::Listener::accept(&mut self.inner).await;
        (
            Held {
                stream,
                _place: place,
            },
            peer,
        )
    }

    fn local_addr(&self) -> std::io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

/// A connection with its place; dropping it frees the place.
struct Held {
    stream: tokio::net::TcpStream,
    _place: tokio::sync::OwnedSemaphorePermit,
}

impl tokio::io::AsyncRead for Held {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for Held {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.stream).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        bufs: &[std::io::IoSlice<'_>],
    ) -> std::task::Poll<std::io::Result<usize>> {
        std::pin::Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An engine with its own data directory, so a route test can actually
    /// reach one rather than asserting against a stub.
    fn test_engine() -> (crate::engine::CommandEngine, tempfile::TempDir) {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut settings = crate::config::Config::default();
        settings.global.data_dir = dir.path().to_path_buf();
        settings.global.archive_dir = dir.path().join("archive");
        let engine = crate::engine::CommandEngine::new(
            crate::port_manager::PortManagerHandle::new(),
            Arc::new(std::sync::Mutex::new(
                crate::state::StateDb::open_memory().expect("state"),
            )),
            Arc::new(settings),
        );
        (engine, dir)
    }

    fn config(bind: &str, port: u16) -> RestConfig {
        RestConfig {
            enabled: false,
            bind: bind.to_string(),
            port,
            token: None,
            tls_cert: None,
            tls_key: None,
        }
    }

    /// The same, serving the certificate in `pair`.
    fn tls_config(bind: &str, port: u16, pair: &testing::Pair) -> RestConfig {
        RestConfig {
            tls_cert: Some(pair.cert.clone()),
            tls_key: Some(pair.key.clone()),
            ..config(bind, port)
        }
    }

    /// One HTTPS request, spoken by hand over a TLS client that trusts only
    /// the test certificate, and asks for it as `localhost`.
    async fn https(
        addr: std::net::SocketAddr,
        trusted: &rustls::pki_types::CertificateDer<'static>,
        path: &str,
        token: Option<&str>,
        host: &str,
    ) -> String {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(trusted.clone())
            .expect("trusting the test certificate");
        let client = rustls::ClientConfig::builder_with_provider(tls::provider())
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = tokio_rustls::TlsConnector::from(Arc::new(client));
        let tcp = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let name = rustls::pki_types::ServerName::try_from("localhost").expect("a name");
        let mut stream = connector.connect(name, tcp).await.expect("TLS handshake");

        let auth = token.map_or_else(String::new, |t| format!("Authorization: Bearer {t}\r\n"));
        let request =
            format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n{auth}Connection: close\r\n\r\n");
        stream.write_all(request.as_bytes()).await.expect("write");
        let mut response = Vec::new();
        // A server that closes without close_notify is an error to rustls,
        // but what arrived before it is the answer.
        drop(
            tokio::time::timeout(
                std::time::Duration::from_secs(5),
                stream.read_to_end(&mut response),
            )
            .await,
        );
        String::from_utf8_lossy(&response).into_owned()
    }

    /// The three failures a person can act on are told apart.
    ///
    /// One message for all of them would leave the reader guessing which of
    /// the three questions to ask: is something else listening, do I need
    /// privileges, or is that not my address.
    #[test]
    fn the_three_bind_failures_read_differently() {
        let addr: std::net::SocketAddr = "127.0.0.1:9600".parse().unwrap();

        let in_use = bind_failure(addr, &std::io::Error::from(std::io::ErrorKind::AddrInUse));
        assert!(in_use.contains("9600"), "{in_use}");
        assert!(in_use.contains("in use"), "{in_use}");

        let denied = bind_failure(
            "127.0.0.1:443".parse().unwrap(),
            &std::io::Error::from(std::io::ErrorKind::PermissionDenied),
        );
        assert!(
            denied.contains("443") && denied.contains("1024"),
            "{denied}"
        );

        let missing = bind_failure(
            "192.168.1.9:9600".parse().unwrap(),
            &std::io::Error::from(std::io::ErrorKind::AddrNotAvailable),
        );
        assert!(missing.contains("192.168.1.9"), "{missing}");

        // Anything else still says what happened rather than nothing.
        let other = bind_failure(addr, &std::io::Error::from(std::io::ErrorKind::Other));
        assert!(other.contains("127.0.0.1:9600"), "{other}");

        let all = [&in_use, &denied, &missing];
        for (i, a) in all.iter().enumerate() {
            for b in all.iter().skip(i + 1) {
                assert_ne!(a, b, "two failures read the same");
            }
        }
    }

    /// A bind that leaves the machine refuses to start without a token.
    // Needs a runtime: building an engine spawns the port manager's task.
    #[tokio::test]
    async fn a_non_loopback_bind_without_a_token_is_refused() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pair = testing::pair(dir.path(), "server");
        let wanted = tls_config("0.0.0.0", 0, &pair);
        let mut server = RestServer::new(&wanted);
        let refused = server
            .enable(&wanted, &test_engine().0)
            .expect_err("0.0.0.0 without a token has to be refused");
        assert!(refused.contains("token"), "{refused}");
        assert!(refused.contains("--token-file"), "{refused}");
        assert!(!server.state().listening);
    }

    /// A bind that leaves the machine refuses to start without TLS, token or
    /// not, and the refusal says where a certificate is set, including the
    /// configuration file the window and the terminal rely on.
    #[tokio::test]
    async fn a_non_loopback_bind_without_tls_is_refused() {
        let engine = test_engine().0;
        let mut with_token = config("0.0.0.0", 0);
        with_token.token = Some("lan-secret-of-sixteen".to_owned());
        let mut server = RestServer::new(&with_token);
        let refused = server
            .enable(&with_token, &engine)
            .expect_err("a token over plain HTTP has to be refused");
        assert!(refused.contains("TLS"), "{refused}");
        assert!(
            refused.contains("--tls-cert") && refused.contains("--tls-key"),
            "{refused}"
        );
        assert!(refused.contains("[rest]"), "{refused}");
        assert!(refused.contains("127.0.0.1"), "{refused}");
        assert!(!server.state().listening);

        let refused = server
            .enable(&config("0.0.0.0", 0), &engine)
            .expect_err("neither token nor TLS has to be refused");
        assert!(refused.contains("a token and TLS"), "{refused}");
    }

    /// Half a pair, a relative path, an unreadable file and a key that belongs
    /// to another certificate are all refused before anything binds, each
    /// with a sentence that names the file.
    #[tokio::test]
    async fn an_unusable_certificate_is_refused_with_a_reason() {
        let dir = tempfile::tempdir().expect("temp dir");
        let first = testing::pair(dir.path(), "first");
        let second = testing::pair(dir.path(), "second");
        let engine = test_engine().0;
        let mut server = RestServer::new(&config("127.0.0.1", 0));

        let mut half = config("127.0.0.1", 0);
        half.tls_cert = Some(first.cert.clone());
        let refused = server.enable(&half, &engine).expect_err("a cert alone");
        assert!(refused.contains("tls_key is not"), "{refused}");
        assert!(refused.contains("--tls-key"), "{refused}");

        let mut half = config("127.0.0.1", 0);
        half.tls_key = Some(first.key.clone());
        let refused = server.enable(&half, &engine).expect_err("a key alone");
        assert!(refused.contains("tls_cert is not"), "{refused}");

        let mut mismatched = tls_config("127.0.0.1", 0, &first);
        mismatched.tls_key = Some(second.key);
        let refused = server
            .enable(&mismatched, &engine)
            .expect_err("a key from another certificate");
        assert!(refused.contains("does not fit"), "{refused}");
        assert!(refused.contains("second.key"), "{refused}");

        let mut relative = tls_config("127.0.0.1", 0, &first);
        relative.tls_cert = Some("server.crt".into());
        let refused = server
            .enable(&relative, &engine)
            .expect_err("a relative path");
        assert!(refused.contains("not an absolute path"), "{refused}");

        let mut missing = tls_config("127.0.0.1", 0, &first);
        missing.tls_cert = Some(dir.path().join("absent.crt"));
        let refused = server
            .enable(&missing, &engine)
            .expect_err("a missing file");
        assert!(refused.contains("absent.crt"), "{refused}");

        let mut swapped = tls_config("127.0.0.1", 0, &first);
        swapped.tls_cert = Some(first.key);
        let refused = server
            .enable(&swapped, &engine)
            .expect_err("a key as certificate");
        assert!(refused.contains("first.key"), "{refused}");

        assert!(!server.state().listening, "nothing was bound on the way");
    }

    /// A network bind with a token and TLS starts and serves HTTPS: health
    /// answers without the token, a guarded route with it and not without
    /// it, and plain HTTP to the same port gets no HTTP answer at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_network_bind_with_token_and_tls_serves_https() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pair = testing::pair(dir.path(), "server");
        let mut wanted = tls_config("0.0.0.0", 0, &pair);
        wanted.token = Some("lan-secret-of-sixteen".to_owned());
        let (engine, _data) = test_engine();
        let mut server = RestServer::new(&wanted);
        let state = server.enable(&wanted, &engine).expect("token and TLS");
        assert!(state.listening && state.tls && state.token_required);
        assert!(
            state.url().starts_with("https://0.0.0.0:"),
            "{}",
            state.url()
        );

        let addr: std::net::SocketAddr = format!("127.0.0.1:{}", state.port)
            .parse()
            .expect("loopback address for the wildcard listener");
        let host = addr.to_string();

        let health = https(addr, &pair.der, "/v1/health", None, &host).await;
        assert!(health.starts_with("HTTP/1.1 200"), "{health}");

        let refused = https(addr, &pair.der, "/v1/version", None, &host).await;
        assert!(refused.starts_with("HTTP/1.1 401"), "{refused}");

        let allowed = https(
            addr,
            &pair.der,
            "/v1/ports",
            Some("lan-secret-of-sixteen"),
            &host,
        )
        .await;
        assert!(allowed.starts_with("HTTP/1.1 200"), "{allowed}");

        let plain = tokio::task::spawn_blocking(move || get(addr, "/v1/health", None))
            .await
            .expect("the plain request");
        assert!(
            !plain.starts_with("HTTP/"),
            "plain HTTP was answered: {plain}"
        );

        // A repeated enable is the same listener, certificate included.
        wanted.port = state.port;
        let again = server.enable(&wanted, &engine).expect("idempotent");
        assert_eq!(again.port, state.port);
        assert!(
            https(addr, &pair.der, "/v1/health", None, &host)
                .await
                .starts_with("HTTP/1.1 200")
        );
    }

    /// A client that opens a connection and never speaks holds up only itself:
    /// the handshake runs per connection, so the next client is served.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_client_does_not_block_the_next_one() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pair = testing::pair(dir.path(), "server");
        let wanted = tls_config("127.0.0.1", 0, &pair);
        let (engine, _data) = test_engine();
        let mut server = RestServer::new(&wanted);
        let state = server.enable(&wanted, &engine).expect("loopback with TLS");
        let addr: std::net::SocketAddr = format!("127.0.0.1:{}", state.port).parse().unwrap();

        let _silent = tokio::net::TcpStream::connect(addr).await.expect("connect");
        let health = https(addr, &pair.der, "/v1/health", None, &addr.to_string()).await;
        assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    }

    /// Loopback may use TLS too, and then reports and describes itself as
    /// HTTPS; without a token none is required, as on plain loopback.
    #[tokio::test(flavor = "multi_thread")]
    async fn loopback_may_serve_tls() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pair = testing::pair(dir.path(), "server");
        let wanted = tls_config("127.0.0.1", 0, &pair);
        let (engine, _data) = test_engine();
        let mut server = RestServer::new(&wanted);
        assert!(
            server.state().tls,
            "a configured pair shows before the start"
        );
        let state = server.enable(&wanted, &engine).expect("loopback with TLS");
        assert!(state.tls && !state.token_required);
        assert_eq!(state.url(), format!("https://127.0.0.1:{}/v1", state.port));

        let addr: std::net::SocketAddr = format!("127.0.0.1:{}", state.port).parse().unwrap();
        let openapi = https(addr, &pair.der, "/v1/openapi.json", None, &addr.to_string()).await;
        assert!(openapi.starts_with("HTTP/1.1 200"), "{openapi}");
        assert_eq!(
            body_of(&openapi)["servers"][0]["url"],
            format!("https://{addr}")
        );

        // Loopback without TLS is what it always was.
        let (_plain, plain_addr, _plain_engine, _plain_dir) = listening(None);
        let health = tokio::task::spawn_blocking(move || get(plain_addr, "/v1/health", None))
            .await
            .expect("the plain request");
        assert!(health.starts_with("HTTP/1.1 200"), "{health}");
    }

    /// An address that is not an address is reported before anything binds.
    // Needs a runtime: building an engine spawns the port manager's task.
    #[tokio::test]
    async fn a_bind_that_is_not_an_address_is_reported() {
        let mut server = RestServer::new(&config("localhost", 0));
        let refused = server
            .enable(&config("localhost", 0), &test_engine().0)
            .expect_err("a name is not an address");
        assert!(refused.contains("localhost"), "{refused}");
    }

    /// Enabling an already active listener with unchanged settings succeeds.
    #[tokio::test(flavor = "multi_thread")]
    async fn repeated_enable_of_the_same_listener_is_idempotent() {
        let (mut server, addr, engine, _dir) = listening(None);
        let state = server
            .enable(&config("127.0.0.1", addr.port()), &engine)
            .expect("the requested listener is already serving");
        assert!(state.listening);
        assert_eq!(state.port, addr.port());
        assert!(state.reason.is_none());
        assert!(get(addr, "/v1/health", None).starts_with("HTTP/1.1 200"));
    }

    /// A replacement bind failure leaves the listener that is still serving intact.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_failed_token_change_preserves_the_running_state() {
        let (mut server, addr, engine, _dir) = listening(None);
        let mut retry = config("127.0.0.1", addr.port());
        retry.token = Some("replacement-token".to_owned());

        let refused = server
            .enable(&retry, &engine)
            .expect_err("the existing socket cannot be bound twice");
        assert!(refused.contains("in use"), "{refused}");
        let state = server.state();
        assert!(state.listening, "the original listener is still serving");
        assert_eq!(state.port, addr.port());
        assert!(
            !state.token_required,
            "the original listener needs no token"
        );
        assert!(
            state
                .reason
                .as_deref()
                .is_some_and(|reason| reason.contains("in use"))
        );
        assert!(get(addr, "/v1/version", None).starts_with("HTTP/1.1 200"));

        let recovered = server
            .enable(&config("127.0.0.1", addr.port()), &engine)
            .expect("the original listener is still serving");
        assert!(recovered.reason.is_none());
    }

    /// A name is not loopback, however much it looks like one.
    ///
    /// Resolving it would let `localhost.attacker.example` through the check
    /// that decides whether a token is needed.
    #[test]
    fn only_an_address_counts_as_loopback() {
        assert!(config("127.0.0.1", 9600).binds_loopback());
        assert!(config("::1", 9600).binds_loopback());
        assert!(!config("localhost", 9600).binds_loopback());
        assert!(!config("0.0.0.0", 9600).binds_loopback());
        assert!(!config("192.168.1.9", 9600).binds_loopback());
    }

    /// The route each request variant is served by, or why it has none.
    ///
    /// This is the ratchet. The match has no catch-all, so a new variant in
    /// `RequestPayload` does not compile until it is named here, and the test
    /// below then checks that whatever it names is a route the router actually
    /// serves. A request that grew a transport in the vocabulary but not on the
    /// wire would otherwise be invisible.
    fn served_by(
        payload: &crate::protocol::RequestPayload,
    ) -> Result<&'static [&'static str], &'static str> {
        use crate::protocol::RequestPayload as R;
        match payload {
            R::Ping => Ok(&["GET /v1/health"]),
            R::ListPorts | R::ListHardware => Ok(&["GET /v1/ports"]),
            R::OpenPort { .. } | R::ReconfigurePort { .. } => Ok(&["PUT /v1/ports/{port}"]),
            R::ClosePort { .. } => Ok(&["DELETE /v1/ports/{port}"]),
            R::GetStatus { .. } => Ok(&["GET /v1/ports/{port}"]),
            R::GetStats { .. } => Ok(&["GET /v1/ports/{port}/stats"]),
            // Two routes, one request: a page and the same page as it grows.
            R::ReadLines { .. } => Ok(&[
                "GET /v1/ports/{port}/lines",
                "GET /v1/ports/{port}/lines/stream",
            ]),
            R::ReadBytes { .. } => Ok(&[
                "GET /v1/ports/{port}/bytes",
                "GET /v1/ports/{port}/bytes/stream",
            ]),
            // The open line comes with every page that reaches the end.
            R::GetOpenLine { .. } => Err(
                "the open line is part of the page that GET /v1/ports/{port}/lines returns at the end of the capture",
            ),
            R::Clear { .. } => Ok(&["DELETE /v1/ports/{port}/lines"]),
            // Deleting around a line is decided by a person looking at the
            // capture, in the window or with the command line. Nothing over
            // HTTP, or offered to an agent, asks for it yet.
            R::DeleteLines { .. } => Err(
                "deleting the lines around a line is a person's decision, made in the window or on the command line",
            ),
            R::Search { .. } => Ok(&["GET /v1/ports/{port}/search"]),
            R::TermScreen { .. } => Ok(&["GET /v1/ports/{port}/terminal"]),
            R::TermKeys { .. } => Ok(&["POST /v1/ports/{port}/terminal/keys"]),
            R::TermWait { .. } => Ok(&["POST /v1/ports/{port}/terminal/wait"]),
            R::TermRelease { .. } => Ok(&["DELETE /v1/ports/{port}/terminal/keyboard"]),
            R::TermResize { .. } => Ok(&["PUT /v1/ports/{port}/terminal/size"]),
            R::Export { .. } => Ok(&["POST /v1/ports/{port}/export"]),

            R::Shutdown => Err(
                "stopping the daemon over HTTP would let a caller remove the thing answering it",
            ),
            // #114. A lease belongs to a client on this machine's socket; over
            // HTTP every request already resets the idle timer, which is all a
            // caller there needs.
            R::RenewLease { .. } | R::ReleaseLease { .. } => Err(
                "a lease is held by a local client over the daemon's socket; HTTP requests reset the idle timer themselves",
            ),
            R::SetIdleTimeout { .. } | R::GetLifecycle => {
                Err("the daemon's lifecycle is reached through the daemon, as the HTTP switch is")
            }
            // #115. GET /v1/version already reports the build to an HTTP
            // caller; this one is how a local client compares itself.
            R::Identify => Err(
                "GET /v1/version reports the build over HTTP; Identify serves the local clients comparing themselves",
            ),
            R::WriteData { .. } => Ok(&["POST /v1/ports/{port}/write"]),
            R::SendBreak { .. } => Ok(&["POST /v1/ports/{port}/break"]),
            R::SetSignal { .. } => Ok(&["POST /v1/ports/{port}/signals"]),
            R::ExecuteMacro { .. } => Ok(&["POST /v1/ports/{port}/macros/{name}"]),
            // One route for both, told apart by the direction in the body.
            R::SendFile { .. } | R::ReceiveFile { .. } => Ok(&["POST /v1/ports/{port}/transfers"]),
            #[cfg(feature = "esp")]
            R::EspInfo { .. } => Ok(&["GET /v1/ports/{port}/esp"]),
            // Two routes, one request: starting the flash and watching it.
            #[cfg(feature = "esp")]
            R::EspFlash { .. } => Ok(&[
                "POST /v1/ports/{port}/esp/flash",
                "GET /v1/jobs/{job}/stream",
            ]),
            #[cfg(feature = "esp")]
            R::EspErase { .. } => Ok(&["POST /v1/ports/{port}/esp/erase"]),
            #[cfg(feature = "esp")]
            R::EspWriteBin { .. } => Ok(&["POST /v1/ports/{port}/esp/write-bin"]),
            #[cfg(feature = "esp")]
            R::EspReadFlash { .. } => Ok(&["POST /v1/ports/{port}/esp/read-flash"]),

            // Recorded exceptions, each with the reason it is one.
            R::RestStatus | R::RestEnable { .. } | R::RestDisable => {
                Err("the switch is reached through the daemon, not through the thing it switches")
            }
        }
    }

    /// One of every request variant, so the ratchet can walk them.
    #[allow(
        clippy::too_many_lines,
        reason = "one entry per request, nothing to split"
    )]
    fn every_request() -> Vec<crate::protocol::RequestPayload> {
        use crate::protocol::{ReadWindow, RequestPayload as R, SearchMode};
        let port = || "/dev/ttyUSB0".to_string();
        let mut all = vec![
            R::Ping,
            R::ListPorts,
            R::ListHardware,
            R::OpenPort {
                name: port(),
                settings: crate::protocol::PortSettings::default(),
            },
            R::ReconfigurePort {
                name: port(),
                settings: crate::protocol::PortSettings::default(),
            },
            R::ClosePort { name: port() },
            R::ReadLines {
                port: port(),
                window: ReadWindow::default(),
            },
            R::ReadBytes {
                port: port(),
                window: crate::protocol::BytesWindow::default(),
            },
            R::GetStatus { port: port() },
            R::WriteData {
                port: port(),
                data: "x".into(),
                is_hex: false,
                literal: false,
            },
            R::SendBreak {
                port: port(),
                duration_ms: None,
            },
            R::SendFile {
                port: port(),
                file_path: "f".into(),
                protocol: crate::modem::FileTransferProtocol::Zmodem,
            },
            R::ReceiveFile {
                port: port(),
                output_dir: ".".into(),
                protocol: crate::modem::FileTransferProtocol::Zmodem,
            },
            R::SetSignal {
                port: port(),
                dtr: None,
                rts: None,
            },
            R::ExecuteMacro {
                port: port(),
                macro_name: "reset".into(),
            },
            R::Search {
                port: port(),
                query: "q".into(),
                mode: SearchMode::Substring,
                start_ns: None,
                end_ns: None,
                limit: None,
            },
            R::Export {
                port: port(),
                output_path: "o".into(),
                file_format: None,
                start_line: None,
                end_line: None,
            },
            R::Clear {
                port: port(),
                archive_current: None,
            },
            R::DeleteLines {
                port: port(),
                above: Some(1),
                below: None,
                through: None,
                archive_current: None,
                dry_run: None,
            },
            R::GetStats { port: port() },
            R::TermScreen {
                port: port(),
                view: crate::terminal::TermView::default(),
            },
            R::TermKeys {
                port: port(),
                client: crate::terminal::TermClient::this_process(
                    crate::terminal::TermClientKind::Http,
                ),
                input: Vec::new(),
                take: false,
            },
            R::TermWait {
                port: port(),
                until: crate::terminal::TermWaitFor::default(),
            },
            R::TermRelease {
                port: port(),
                client: "c".into(),
            },
            R::TermResize {
                port: port(),
                rows: 24,
                cols: 80,
            },
            R::RestStatus,
            R::RestEnable {
                bind: None,
                port: None,
                token: None,
                tls_cert: None,
                tls_key: None,
            },
            R::RestDisable,
            R::RenewLease {
                client: "c".into(),
                kind: crate::protocol::LeaseKind::Gui,
            },
            R::ReleaseLease { client: "c".into() },
            R::SetIdleTimeout { seconds: 900 },
            R::GetLifecycle,
            R::Identify,
            R::Shutdown,
        ];
        #[cfg(feature = "esp")]
        all.extend([
            R::EspFlash {
                port: port(),
                firmware_path: "f".into(),
                baud: None,
                reset: crate::protocol::EspResetBefore::Auto,
                layout: crate::protocol::EspFlashLayout::default(),
            },
            R::EspInfo {
                port: port(),
                reset: crate::protocol::EspResetBefore::Auto,
            },
            R::EspErase {
                port: port(),
                reset: crate::protocol::EspResetBefore::Auto,
            },
            R::EspWriteBin {
                port: port(),
                file_path: "f".into(),
                address: "0x0".into(),
                reset: crate::protocol::EspResetBefore::Auto,
            },
            R::EspReadFlash {
                port: port(),
                file_path: "/f".into(),
                address: None,
                length: None,
                baud: None,
                reset: crate::protocol::EspResetBefore::Auto,
            },
        ]);
        all
    }

    /// Every request variant has a route, or a reason it has none.
    ///
    /// Both halves matter. A variant claiming a route the router does not
    /// serve would be a promise nothing keeps, and a variant with neither
    /// would be an operation the interface silently cannot do.
    #[test]
    fn every_request_has_a_route_or_a_recorded_reason() {
        for payload in every_request() {
            match served_by(&payload) {
                Ok(routes) => {
                    assert!(!routes.is_empty(), "{payload:?} claims no route at all");
                    for route in routes {
                        assert!(
                            ROUTES.contains(route),
                            "{payload:?} claims {route}, which the router does not serve"
                        );
                    }
                }
                Err(reason) => assert!(
                    !reason.is_empty(),
                    "{payload:?} has neither a route nor a reason"
                ),
            }
        }
    }

    /// Every route the interface advertises is claimed by some request.
    ///
    /// The other direction: a route in the list that nothing maps to would be
    /// advertised by `/v1/version` and answer nothing useful.
    #[test]
    fn every_route_serves_a_request() {
        let claimed: std::collections::BTreeSet<&str> = every_request()
            .iter()
            .filter_map(|payload| served_by(payload).ok())
            .flat_map(<[&str]>::iter)
            .copied()
            .collect();
        // Two routes describe the build rather than carrying out a request,
        // so they are the ones with nothing to claim them.
        let about_itself = ["GET /v1/version", "GET /v1/openapi.json"];
        for route in ROUTES {
            if about_itself.contains(route) {
                continue;
            }
            assert!(
                claimed.contains(route),
                "{route} is advertised but no request maps to it"
            );
        }
    }

    /// A `Host` header from somewhere else is refused.
    #[test]
    fn only_a_loopback_host_on_our_port_passes() {
        assert!(host_is_local("127.0.0.1:9600", 9600));
        assert!(host_is_local("localhost:9600", 9600));
        assert!(host_is_local("[::1]:9600", 9600));
        assert!(host_matches_listener(
            "192.168.1.9:9600",
            "192.168.1.9".parse().unwrap(),
            9600,
            None
        ));
        assert!(host_matches_listener(
            "192.168.1.12:9600",
            "0.0.0.0".parse().unwrap(),
            9600,
            None
        ));

        // A rebound name, the attack this guard exists for.
        assert!(!host_is_local("localhost.attacker.example:9600", 9600));
        assert!(!host_is_local("evil.example:9600", 9600));
        assert!(!host_matches_listener(
            "192.168.1.9:9600",
            "127.0.0.1".parse().unwrap(),
            9600,
            None
        ));
        assert!(!host_matches_listener(
            "attacker.example:9600",
            "0.0.0.0".parse().unwrap(),
            9600,
            None
        ));
        // The right name on the wrong port is not this listener.
        assert!(!host_is_local("127.0.0.1:9601", 9600));
        // No port means the scheme default, which is never ours.
        assert!(!host_is_local("127.0.0.1", 9600));
        assert!(!host_is_local("", 9600));
    }

    /// Over TLS, a name the certificate covers passes on a network bind, and
    /// a name it does not cover is refused as before. Loopback is unchanged.
    #[test]
    fn a_tls_listener_accepts_the_names_its_certificate_covers() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pair = testing::pair(dir.path(), "server");
        let leaf = Some(&pair.der);
        let any: std::net::IpAddr = "0.0.0.0".parse().unwrap();
        let concrete: std::net::IpAddr = "192.0.2.10".parse().unwrap();

        assert!(host_matches_listener(
            "devserial.example:9600",
            any,
            9600,
            leaf
        ));
        assert!(host_matches_listener(
            "devserial.example:9600",
            concrete,
            9600,
            leaf
        ));
        assert!(!host_matches_listener(
            "devserial.example:9601",
            any,
            9600,
            leaf
        ));
        assert!(!host_matches_listener(
            "attacker.example:9600",
            any,
            9600,
            leaf
        ));
        assert!(!host_matches_listener(
            "devserial.example:9600",
            any,
            9600,
            None
        ));
        // Loopback keeps its own allowlist, certificate or not.
        assert!(!host_matches_listener(
            "devserial.example:9600",
            "127.0.0.1".parse().unwrap(),
            9600,
            leaf
        ));
    }

    /// One HTTP request, spoken by hand.
    ///
    /// No client crate for two GETs: a raw request is fewer moving parts than
    /// a dependency, and it proves the listener speaks HTTP rather than that a
    /// client library agrees with a server library.
    fn get(addr: std::net::SocketAddr, path: &str, token: Option<&str>) -> String {
        send(addr, "GET", path, token, None, Some(&addr.to_string()))
    }

    /// One HTTP request, spoken by hand.
    ///
    /// `host` overrides the `Host` header so the guard can be tested; `body`
    /// carries JSON and sets the content type unless the caller wants it
    /// missing, which is the other guard.
    fn send(
        addr: std::net::SocketAddr,
        method: &str,
        path: &str,
        token: Option<&str>,
        body: Option<&str>,
        host: Option<&str>,
    ) -> String {
        use std::io::{Read as _, Write as _};

        let mut stream = std::net::TcpStream::connect(addr).expect("connect");
        let auth = token.map_or_else(String::new, |t| format!("Authorization: Bearer {t}\r\n"));
        let host = host.map_or_else(String::new, |h| format!("Host: {h}\r\n"));
        let body_headers = body.map_or_else(String::new, |b| {
            format!(
                "Content-Type: application/json\r\nContent-Length: {}\r\n",
                b.len()
            )
        });
        let request = format!(
            "{method} {path} HTTP/1.1\r\n{host}{auth}{body_headers}Connection: close\r\n\r\n{}",
            body.unwrap_or_default()
        );
        stream.write_all(request.as_bytes()).expect("write");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("timeout");
        let mut response = String::new();
        drop(stream.read_to_string(&mut response));
        response
    }

    /// A body with no content type at all, for the guard that wants one.
    fn send_untyped(addr: std::net::SocketAddr, method: &str, path: &str, body: &str) -> String {
        use std::io::{Read as _, Write as _};

        let mut stream = std::net::TcpStream::connect(addr).expect("connect");
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).expect("write");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("timeout");
        let mut response = String::new();
        drop(stream.read_to_string(&mut response));
        response
    }

    /// The JSON body of a response, for a test that reads it.
    fn body_of(response: &str) -> serde_json::Value {
        let body = response
            .split_once("\r\n\r\n")
            .map_or("", |(_, body)| body)
            .trim();
        serde_json::from_str(body).unwrap_or_else(|e| panic!("body is not JSON: {e}\n{response}"))
    }

    /// A listener on an ephemeral loopback port.
    ///
    /// The tests using this need a multi-threaded runtime. The request below
    /// blocks its thread, and on a current-thread runtime that thread is also
    /// the one driving the server, so the request waits for an answer nobody
    /// is left to write. It shows up as an empty response rather than as a
    /// deadlock, which is why it is worth a note.
    fn listening(
        token: Option<&str>,
    ) -> (
        RestServer,
        std::net::SocketAddr,
        crate::engine::CommandEngine,
        tempfile::TempDir,
    ) {
        let mut config = config("127.0.0.1", 0);
        config.token = token.map(str::to_owned);
        let (engine, dir) = test_engine();
        let mut server = RestServer::new(&config);
        let state = server.enable(&config, &engine).expect("binding loopback");

        // The port was ephemeral, so the address comes from the state.
        let addr = format!("{}:{}", state.bind, state.port)
            .parse()
            .expect("the state carries a usable address");
        (server, addr, engine, dir)
    }

    /// #114: a request over HTTP resets the idle timer. The listener on its
    /// own does not, and neither do the routes that only describe the build,
    /// so a health probe cannot keep the daemon alive.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_http_request_resets_the_idle_timer_and_listening_does_not() {
        use crate::lifecycle::{Lifecycle, tests::ManualClock};
        const MIN: std::time::Duration = std::time::Duration::from_secs(60);

        let clock = ManualClock::new();
        let (engine, _dir) = test_engine();
        let engine = engine.with_lifecycle(Lifecycle::new(
            15 * MIN,
            crate::protocol::IdleSource::Default,
            clock.clone(),
        ));
        let config = config("127.0.0.1", 0);
        let mut server = RestServer::new(&config);
        let state = server.enable(&config, &engine).expect("binding loopback");
        let addr: std::net::SocketAddr = format!("{}:{}", state.bind, state.port)
            .parse()
            .expect("address");

        clock.advance(14 * MIN);
        for path in ["/v1/health", "/v1/version", "/v1/openapi.json"] {
            let answer = get(addr, path, None);
            assert!(answer.starts_with("HTTP/1.1 200"), "{path}: {answer}");
        }
        clock.advance(MIN);
        assert!(
            engine.lifecycle().idle_expired(),
            "listening or describing the build reset the timer"
        );

        let ports = get(addr, "/v1/ports", None);
        assert!(ports.starts_with("HTTP/1.1 200"), "{ports}");
        assert!(
            !engine.lifecycle().idle_expired(),
            "an HTTP request did not reset the timer"
        );
        clock.advance(14 * MIN);
        assert!(!engine.lifecycle().idle_expired());
    }

    /// The listener answers both routes, and says what it is.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_listener_answers_health_and_version() {
        let (_server, addr, _engine, _dir) = listening(None);

        let health = get(addr, "/v1/health", None);
        assert!(health.starts_with("HTTP/1.1 200"), "{health}");
        assert!(health.contains("\"status\":\"ok\""), "{health}");

        let version = get(addr, "/v1/version", None);
        assert!(version.starts_with("HTTP/1.1 200"), "{version}");
        assert!(version.contains(env!("CARGO_PKG_VERSION")), "{version}");
        assert!(version.contains("\"rest\""), "{version}");

        // A path nothing serves is a 404 rather than something else.
        let absent = get(addr, "/v1/nothing-here", None);
        assert!(absent.starts_with("HTTP/1.1 404"), "{absent}");
    }

    /// A non-loopback listener accepts an IP Host header when the token is
    /// valid, and over TLS a name its certificate covers.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_token_protected_wildcard_listener_accepts_its_lan_host() {
        let dir = tempfile::tempdir().expect("temp dir");
        let pair = testing::pair(dir.path(), "server");
        let mut config = tls_config("0.0.0.0", 0, &pair);
        config.token = Some("lan-secret-of-sixteen".to_owned());
        let (engine, _dir) = test_engine();
        let mut server = RestServer::new(&config);
        let state = server
            .enable(&config, &engine)
            .expect("wildcard bind with token and TLS");
        let addr: std::net::SocketAddr = format!("127.0.0.1:{}", state.port)
            .parse()
            .expect("loopback address for the wildcard listener");
        let lan_host = format!("192.0.2.44:{}", state.port);

        let allowed = https(
            addr,
            &pair.der,
            "/v1/version",
            Some("lan-secret-of-sixteen"),
            &lan_host,
        )
        .await;
        assert!(allowed.starts_with("HTTP/1.1 200"), "{allowed}");

        let openapi = https(
            addr,
            &pair.der,
            "/v1/openapi.json",
            Some("lan-secret-of-sixteen"),
            &lan_host,
        )
        .await;
        assert!(openapi.starts_with("HTTP/1.1 200"), "{openapi}");
        let document = body_of(&openapi);
        assert_eq!(document["servers"][0]["url"], format!("https://{lan_host}"));
        assert_eq!(
            document["paths"]["/v1/ports"]["get"]["security"][0]["token"],
            serde_json::json!([])
        );
        assert!(document["paths"]["/v1/health"]["get"]["security"].is_null());
        assert_eq!(
            document["components"]["securitySchemes"]["token"]["scheme"],
            "bearer"
        );

        // The name on the certificate is this listener.
        let named = format!("devserial.example:{}", state.port);
        let by_name = https(
            addr,
            &pair.der,
            "/v1/version",
            Some("lan-secret-of-sixteen"),
            &named,
        )
        .await;
        assert!(by_name.starts_with("HTTP/1.1 200"), "{by_name}");

        // Any other DNS name is still refused on a wildcard bind, even with a token.
        let rebound = https(
            addr,
            &pair.der,
            "/v1/version",
            Some("lan-secret-of-sixteen"),
            &format!("attacker.example:{}", state.port),
        )
        .await;
        assert!(rebound.starts_with("HTTP/1.1 421"), "{rebound}");
    }

    /// A configured token is enforced, and health stays reachable without it.
    ///
    /// Health has to answer before a caller is told it is not allowed in,
    /// otherwise "is anything there" and "may I in" give the same answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_token_is_enforced_but_health_is_not_behind_it() {
        let (_server, addr, _engine, _dir) = listening(Some("s3cret"));

        let health = get(addr, "/v1/health", None);
        assert!(health.starts_with("HTTP/1.1 200"), "{health}");

        let refused = get(addr, "/v1/version", None);
        assert!(refused.starts_with("HTTP/1.1 401"), "{refused}");
        assert!(
            refused.contains("application/problem+json"),
            "an error is a problem document: {refused}"
        );

        let wrong = get(addr, "/v1/version", Some("wrong"));
        assert!(wrong.starts_with("HTTP/1.1 401"), "{wrong}");

        let allowed = get(addr, "/v1/version", Some("s3cret"));
        assert!(allowed.starts_with("HTTP/1.1 200"), "{allowed}");
    }

    /// Stopping ends the listener rather than leaving it accepting.
    #[tokio::test(flavor = "multi_thread")]
    async fn stopping_closes_the_socket() {
        let (mut server, addr, _engine, _dir) = listening(None);
        assert!(get(addr, "/v1/health", None).starts_with("HTTP/1.1 200"));

        let state = server.disable();
        assert!(!state.listening);

        // The abort is not instant, so this waits rather than asserting on the
        // first attempt and reporting a race as a defect.
        for _ in 0..50 {
            if std::net::TcpStream::connect(addr).is_err() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!("the socket was still accepting a second after being stopped");
    }

    /// A token on loopback is reported as required.
    ///
    /// The middleware enforces whatever the router was built with, so a state
    /// that said otherwise would be a lie about the running listener.
    #[test]
    fn a_configured_token_is_reported_as_required() {
        let mut loopback = config("127.0.0.1", 0);
        assert!(!token_required(&loopback));
        loopback.token = Some("s3cret".to_string());
        assert!(token_required(&loopback));
        assert!(token_required(&config("0.0.0.0", 0)));
    }

    /// A listener with a mock port already open and some captured lines.
    async fn listening_with_lines() -> (
        RestServer,
        std::net::SocketAddr,
        crate::engine::CommandEngine,
        tempfile::TempDir,
        Arc<std::sync::Mutex<crate::storage::SqliteStorage>>,
    ) {
        let (server, addr, engine, dir) = listening(None);

        let (mock, _control) = crate::testutil::mock_serial::mock_serial(4096);
        let storage = Arc::new(std::sync::Mutex::new(
            crate::storage::SqliteStorage::open_memory().expect("storage"),
        ));
        engine
            .port_manager()
            .open(
                "mock_rest_port".into(),
                mock,
                crate::config::PortConfig::default(),
                Arc::clone(&storage),
            )
            .await
            .expect("open the mock port");

        storage
            .lock()
            .expect("storage")
            .insert_lines(&[
                (1_767_225_600_000_000_000, "boot ok"),
                (1_767_225_600_500_000_000, "value = 42"),
                (1_767_225_601_000_000_000, "Guru Meditation"),
            ])
            .expect("insert");

        (server, addr, engine, dir, storage)
    }

    /// The reading routes answer, and answer about the right port.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_reading_routes_answer() {
        let (_server, addr, _engine, _dir, _storage) = listening_with_lines().await;
        let port = "mock_rest_port";

        let ports = get(addr, "/v1/ports", None);
        assert!(ports.starts_with("HTTP/1.1 200"), "{ports}");
        assert!(ports.contains(port), "{ports}");

        let status = get(addr, &format!("/v1/ports/{port}"), None);
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        assert_eq!(body_of(&status)["port"], port);

        let counted = get(addr, &format!("/v1/ports/{port}/stats"), None);
        assert!(counted.starts_with("HTTP/1.1 200"), "{counted}");
        assert_eq!(body_of(&counted)["total_lines"], 3);

        let lines = get(addr, &format!("/v1/ports/{port}/lines"), None);
        assert!(lines.starts_with("HTTP/1.1 200"), "{lines}");
        let body = body_of(&lines);
        assert_eq!(body["total_lines"], 3);
        assert_eq!(body["lines"].as_array().map(Vec::len), Some(3));

        let found = get(
            addr,
            &format!("/v1/ports/{port}/search?q=Guru&mode=substring"),
            None,
        );
        assert!(found.starts_with("HTTP/1.1 200"), "{found}");
        assert_eq!(body_of(&found)["results"].as_array().map(Vec::len), Some(1));

        // A port that is not managed is a refusal, not an empty answer.
        let absent = get(addr, "/v1/ports/nope/stats", None);
        assert!(absent.starts_with("HTTP/1.1 400"), "{absent}");
        assert!(absent.contains("application/problem+json"), "{absent}");
        assert!(
            body_of(&absent)["type"]
                .as_str()
                .is_some_and(|kind| kind.contains("operation-failed")),
            "a problem document names its type: {absent}"
        );
    }

    /// A line on the wire is the record the export writes.
    ///
    /// Compared against the `jsonl` export of the same lines rather than
    /// against a shape written out here, because the point is that there is one
    /// definition and both go through it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_line_on_the_wire_is_the_line_in_the_export() {
        let (_server, addr, _engine, _dir, storage) = listening_with_lines().await;

        let response = get(addr, "/v1/ports/mock_rest_port/lines", None);
        let wire = body_of(&response)["lines"].clone();

        let stored = storage
            .lock()
            .expect("storage")
            .read_lines(1, 100)
            .expect("read");
        let exported =
            crate::export::to_string(&stored, crate::export::ExportFormat::Jsonl).expect("export");
        let from_file: Vec<serde_json::Value> = exported
            .lines()
            .map(|line| serde_json::from_str(line).expect("jsonl line"))
            .collect();

        assert_eq!(
            wire,
            serde_json::Value::Array(from_file),
            "the wire and the export disagree about the same lines"
        );
    }

    /// Every field of the read window is reachable, and time is RFC 3339.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_read_window_field_is_reachable() {
        let (_server, addr, _engine, _dir, _storage) = listening_with_lines().await;
        let base = "/v1/ports/mock_rest_port/lines";

        // tail
        let tail = body_of(&get(addr, &format!("{base}?tail=2"), None));
        assert_eq!(tail["lines"].as_array().map(Vec::len), Some(2));

        // after
        let after = body_of(&get(addr, &format!("{base}?after=1"), None));
        assert_eq!(after["lines"].as_array().map(Vec::len), Some(2));

        // start and limit
        let start = body_of(&get(addr, &format!("{base}?start=2&limit=1"), None));
        assert_eq!(start["lines"].as_array().map(Vec::len), Some(1));
        assert_eq!(
            start["lines"][0]["id"], 2,
            "the line id is named id since M2"
        );

        // since, as RFC 3339: the third line only.
        let since = body_of(&get(
            addr,
            &format!("{base}?since=2026-01-01T00%3A00%3A00.700Z"),
            None,
        ));
        assert_eq!(since["lines"].as_array().map(Vec::len), Some(1));

        // wait_ms is accepted rather than rejected as unknown.
        let waited = get(addr, &format!("{base}?after=3&wait_ms=1"), None);
        assert!(waited.starts_with("HTTP/1.1 200"), "{waited}");

        // A time that is not a time is refused, and says which value.
        let bad = get(addr, &format!("{base}?since=yesterday"), None);
        assert!(bad.starts_with("HTTP/1.1 400"), "{bad}");
        assert!(bad.contains("yesterday"), "{bad}");

        // RFC 3339 can represent dates outside the nanosecond range stored by
        // the engine; those must be rejected rather than mapped to epoch zero.
        let out_of_range = get(
            addr,
            &format!("{base}?since=2500-01-01T00%3A00%3A00Z"),
            None,
        );
        assert!(out_of_range.starts_with("HTTP/1.1 400"), "{out_of_range}");
        assert!(
            out_of_range.contains("supported timestamp range"),
            "{out_of_range}"
        );
    }

    /// The two guards refuse what they exist to refuse.
    ///
    /// Without them, a page in the user's own browser could reach the
    /// interface: `POST` is a simple method, and a rebound hostname resolves
    /// to loopback while carrying the attacker's origin.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_body_without_json_and_a_foreign_host_are_refused() {
        let (_server, addr, _engine, _dir, _storage) = listening_with_lines().await;
        let path = "/v1/ports/mock_rest_port/export";
        let body = r#"{"path":"/tmp/does-not-matter"}"#;

        let untyped = send_untyped(addr, "POST", path, body);
        assert!(untyped.starts_with("HTTP/1.1 415"), "{untyped}");
        assert!(untyped.contains("application/problem+json"), "{untyped}");
        assert!(
            body_of(&untyped)["type"]
                .as_str()
                .is_some_and(|kind| kind.contains("not-json")),
            "{untyped}"
        );

        let foreign = send(
            addr,
            "GET",
            "/v1/ports",
            None,
            None,
            Some("localhost.attacker.example:9600"),
        );
        assert!(foreign.starts_with("HTTP/1.1 421"), "{foreign}");
        assert!(
            body_of(&foreign)["type"]
                .as_str()
                .is_some_and(|kind| kind.contains("host-not-local")),
            "{foreign}"
        );

        // And the same request with the right host passes, so the refusal is
        // the header rather than the route.
        let allowed = send(
            addr,
            "GET",
            "/v1/ports",
            None,
            None,
            Some(&format!("localhost:{}", addr.port())),
        );
        assert!(allowed.starts_with("HTTP/1.1 200"), "{allowed}");
    }

    /// Extractor rejections use the same problem media type as handler failures.
    #[tokio::test(flavor = "multi_thread")]
    async fn extractor_errors_are_problem_documents() {
        let (_server, addr, _engine, _dir, _storage) = listening_with_lines().await;

        let bad_query = get(addr, "/v1/ports?hardware=perhaps", None);
        assert!(bad_query.starts_with("HTTP/1.1 400"), "{bad_query}");
        assert!(
            bad_query.contains("application/problem+json"),
            "{bad_query}"
        );
        assert_eq!(body_of(&bad_query)["status"], 400);

        let bad_json = post(addr, "/v1/ports/mock_rest_port/write", r#"{"data":"#);
        assert!(bad_json.starts_with("HTTP/1.1 400"), "{bad_json}");
        assert!(bad_json.contains("application/problem+json"), "{bad_json}");
        assert_eq!(body_of(&bad_json)["status"], 400);

        let wrong_method = get(addr, "/v1/ports/mock_rest_port/write", None);
        assert!(wrong_method.starts_with("HTTP/1.1 405"), "{wrong_method}");
        assert!(
            wrong_method.to_ascii_lowercase().contains("allow: post"),
            "{wrong_method}"
        );
        assert_eq!(body_of(&wrong_method)["status"], 405);
    }

    /// Opening and closing a port over HTTP reaches the daemon's port manager.
    #[tokio::test(flavor = "multi_thread")]
    async fn closing_a_port_over_http_closes_it_on_the_daemon() {
        let (_server, addr, engine, _dir, _storage) = listening_with_lines().await;

        let closed = send(
            addr,
            "DELETE",
            "/v1/ports/mock_rest_port",
            None,
            None,
            Some(&addr.to_string()),
        );
        assert!(closed.starts_with("HTTP/1.1 200"), "{closed}");

        assert!(
            engine.port_manager().list().await.is_empty(),
            "the daemon still holds the port the route said it closed"
        );
    }

    /// The PUT response handles the engine's already-open-port result.
    #[test]
    fn put_response_accepts_a_reconfigured_port() {
        use axum::response::IntoResponse as _;

        let response = port_open_response(crate::protocol::ResponsePayload::PortReconfigured {
            name: "ttyUSB0".to_owned(),
            config_summary: "115200 8N1".to_owned(),
        })
        .expect("a reconfiguration is a successful PUT")
        .into_response();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
    }

    /// One POST with a JSON body, from the right host.
    fn post(addr: std::net::SocketAddr, path: &str, body: &str) -> String {
        send(
            addr,
            "POST",
            path,
            None,
            Some(body),
            Some(&addr.to_string()),
        )
    }

    /// The write route hands the engine what the body said.
    ///
    /// A port the daemon holds for a mock has no hardware handle, so nothing
    /// reaches a wire here and the hardware gate is where that is seen. What
    /// this pins down is the step before it: an invalid hex string fails while
    /// it is being decoded, which only happens when `hex` arrived as true, and
    /// the same string without it is taken as text and gets to the port.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_write_route_hands_the_engine_what_the_body_said() {
        let (_server, addr, _engine, _dir, _storage) = listening_with_lines().await;
        let path = "/v1/ports/mock_rest_port/write";

        let hex = post(addr, path, r#"{"data":"zz","hex":true}"#);
        assert!(hex.starts_with("HTTP/1.1 400"), "{hex}");
        assert!(hex.contains("invalid hex digit 'zz'"), "{hex}");

        let text = post(addr, path, r#"{"data":"zz"}"#);
        assert!(text.contains("no hardware handle"), "{text}");

        // A prefix says hex on its own, as it does everywhere else.
        let prefixed = post(addr, path, r#"{"data":"0xzz"}"#);
        assert!(prefixed.contains("invalid hex digit"), "{prefixed}");
    }

    /// Break, signals and macros are carried out by the engine.
    ///
    /// A mock port has no hardware handle, so the engine's own refusal is what
    /// comes back. That refusal is the evidence: it can only be produced by a
    /// request that reached the engine with the right port in it.
    #[tokio::test(flavor = "multi_thread")]
    async fn break_signals_and_macros_reach_the_engine() {
        let (_server, addr, _engine, _dir, _storage) = listening_with_lines().await;

        let broken = post(
            addr,
            "/v1/ports/mock_rest_port/break",
            r#"{"duration_ms":5}"#,
        );
        assert!(broken.starts_with("HTTP/1.1 400"), "{broken}");
        assert!(broken.contains("no hardware handle"), "{broken}");

        // Nothing to set is refused by the engine rather than passed on.
        let nothing = post(addr, "/v1/ports/mock_rest_port/signals", "{}");
        assert!(nothing.contains("at least one of dtr or rts"), "{nothing}");

        let signalled = post(addr, "/v1/ports/mock_rest_port/signals", r#"{"dtr":true}"#);
        assert!(signalled.contains("no hardware handle"), "{signalled}");

        // The name in the path is the macro that is looked up: an unknown one
        // is refused by name, a known one gets as far as the port.
        let unknown = post(addr, "/v1/ports/mock_rest_port/macros/not-a-macro", "{}");
        assert!(unknown.contains("unknown macro 'not-a-macro'"), "{unknown}");
        let known = post(addr, "/v1/ports/mock_rest_port/macros/reset", "{}");
        assert!(known.contains("no hardware handle"), "{known}");
    }

    /// A transfer reaches the engine in both directions.
    ///
    /// Against a port that does not exist, so the modem protocol never starts
    /// and the test measures the route rather than the timing of a handshake.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_transfer_reaches_the_engine_in_both_directions() {
        let (_server, addr, _engine, _dir, _storage) = listening_with_lines().await;
        let path = "/v1/ports/nope/transfers";

        let sending = post(
            addr,
            path,
            r#"{"direction":"send","path":"/tmp/does-not-matter.bin","protocol":"zmodem"}"#,
        );
        assert!(sending.starts_with("HTTP/1.1 400"), "{sending}");
        // The port is looked at before the file, so a request for a port
        // that is not open reads nothing from disk.
        assert!(
            sending.contains("port 'nope' is not open"),
            "the refusal names the port from the path: {sending}"
        );

        let receiving = post(
            addr,
            path,
            r#"{"direction":"receive","directory":"/tmp","protocol":"ymodem"}"#,
        );
        assert!(receiving.starts_with("HTTP/1.1 400"), "{receiving}");
        assert!(receiving.contains("nope"), "{receiving}");

        // A direction the interface does not have is refused before anything
        // touches a port.
        let sideways = post(addr, path, r#"{"direction":"sideways","path":"/tmp/x"}"#);
        assert!(
            sideways.starts_with("HTTP/1.1 422") || sideways.starts_with("HTTP/1.1 400"),
            "{sideways}"
        );
        assert!(!sideways.contains("nope"), "{sideways}");
    }

    /// The ESP routes are there with the feature and absent without it.
    ///
    /// The answer with the feature is a refusal on this machine, because there
    /// is no board and usually no espflash either. What it is not is a 404,
    /// which is the whole difference this test measures.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_esp_routes_follow_the_feature() {
        let (_server, addr, _engine, _dir, _storage) = listening_with_lines().await;
        let answer = get(addr, "/v1/ports/mock_rest_port/esp", None);

        #[cfg(feature = "esp")]
        assert!(!answer.starts_with("HTTP/1.1 404"), "{answer}");
        #[cfg(not(feature = "esp"))]
        assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");

        let advertised = ROUTES.iter().any(|route| route.contains("/esp"));
        assert_eq!(advertised, cfg!(feature = "esp"));
    }

    /// The flash route answers with a job, and the job's stream carries it.
    ///
    /// The flash cannot succeed here: there is no board, and usually no
    /// espflash. That is what makes this a test of the job rather than of the
    /// tool. A client that only ever got the `202` would be left waiting, so
    /// the outcome has to arrive on the stream whatever it is.
    #[cfg(feature = "esp")]
    #[tokio::test(flavor = "multi_thread")]
    async fn the_flash_route_answers_with_a_job_and_streams_its_outcome() {
        let (_server, addr, _engine, _dir, _storage) = listening_with_lines().await;

        let started = post(
            addr,
            "/v1/ports/mock_rest_port/esp/flash",
            r#"{"firmware":"/nonexistent/firmware.bin"}"#,
        );
        assert!(started.starts_with("HTTP/1.1 202"), "{started}");
        let body = body_of(&started);
        let job = body["job"]
            .as_str()
            .expect("the answer names a job")
            .to_owned();
        assert_eq!(body["stream"], format!("/v1/jobs/{job}/stream"));

        let seen = stream_until(
            addr,
            &format!("/v1/jobs/{job}/stream"),
            None,
            "event: done",
            1,
        );
        assert!(seen.starts_with("HTTP/1.1 200"), "{seen}");
        assert!(seen.contains("text/event-stream"), "{seen}");
        assert!(
            seen.contains(r#""ok":false"#),
            "the outcome has to reach the client: {seen}"
        );

        // A job nobody started is a refusal rather than a stream that never
        // says anything.
        let absent = get(addr, "/v1/jobs/nosuchjob/stream", None);
        assert!(absent.starts_with("HTTP/1.1 404"), "{absent}");
        assert!(absent.contains("no-such-job"), "{absent}");
    }

    /// The layout of a flash travels from the request body to the flash, so a
    /// table that is not there is reported rather than ignored.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_flash_route_hands_its_layout_on() {
        let (_server, addr, _engine, dir, _storage) = listening_with_lines().await;
        // Only the first bytes of an ELF count before the port is opened.
        let firmware = dir.path().join("app.elf");
        std::fs::write(&firmware, b"\x7fELF-not-really").unwrap();
        let missing = dir.path().join("gone.csv");

        let started = post(
            addr,
            "/v1/ports/mock_rest_port/esp/flash",
            &serde_json::json!({
                "firmware": firmware,
                "partition_table": missing,
                "target_app_partition": "ota_0",
            })
            .to_string(),
        );
        assert!(started.starts_with("HTTP/1.1 202"), "{started}");
        let job = body_of(&started)["job"].as_str().unwrap().to_owned();
        let seen = stream_until(
            addr,
            &format!("/v1/jobs/{job}/stream"),
            None,
            "event: done",
            1,
        );
        assert!(
            seen.contains("could not read the partition table"),
            "the layout did not reach the flash: {seen}"
        );
    }

    /// The fields of a read travel from the request body to the read, so a path
    /// that cannot be used is refused before anything happens to the chip.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_read_flash_route_hands_its_path_on() {
        let (_server, addr, _engine, dir, _storage) = listening_with_lines().await;

        let relative = post(
            addr,
            "/v1/ports/mock_rest_port/esp/read-flash",
            r#"{"path":"backup.bin"}"#,
        );
        assert!(relative.contains("not an absolute path"), "{relative}");

        let kept = dir.path().join("backup.bin");
        std::fs::write(&kept, b"a backup").unwrap();
        let existing = post(
            addr,
            "/v1/ports/mock_rest_port/esp/read-flash",
            &serde_json::json!({ "path": kept }).to_string(),
        );
        assert!(existing.contains("exists already"), "{existing}");
        assert_eq!(std::fs::read(&kept).unwrap(), b"a backup");
    }

    /// Every route the interface advertises is actually mounted.
    ///
    /// The list is what `/v1/version` hands out and what the description is
    /// built from, so a path in it that the router does not carry would be a
    /// promise broken at a 404. The answers here are mostly refusals — an
    /// empty body is not an export, and nothing can be flashed on this
    /// machine — so what this looks at is whether anything is served at all.
    #[tokio::test(flavor = "multi_thread")]
    async fn every_advertised_route_is_mounted() {
        let (_server, addr, _engine, _dir, _storage) = listening_with_lines().await;

        // One route answers 404 by right: a job that was never started. So one
        // is started, and the sweep asks about that.
        #[cfg(feature = "esp")]
        let flashing = {
            let started = post(
                addr,
                "/v1/ports/mock_rest_port/esp/flash",
                r#"{"firmware":"/nonexistent/firmware.bin"}"#,
            );
            body_of(&started)["job"]
                .as_str()
                .unwrap_or_default()
                .to_owned()
        };
        #[cfg(not(feature = "esp"))]
        let flashing = String::new();

        for route in ROUTES {
            let (method, template) = route.split_once(' ').expect("a method and a path");
            let path = template
                .replace("{port}", "mock_rest_port")
                .replace("{name}", "reset")
                .replace("{job}", &flashing);

            // A stream never ends, so it is read only until it has said what
            // it is.
            let answer = if template.ends_with("/stream") {
                stream_until(addr, &path, None, "HTTP/1.1", 1)
            } else if method == "GET" {
                get(addr, &path, None)
            } else {
                send(
                    addr,
                    method,
                    &path,
                    None,
                    Some("{}"),
                    Some(&addr.to_string()),
                )
            };

            assert!(
                answer.starts_with("HTTP/1.1 "),
                "{route} answered nothing at all: {answer}"
            );
            assert!(
                !answer.starts_with("HTTP/1.1 404"),
                "{route} is advertised but not served"
            );
        }
    }

    /// The description covers every route the interface serves, and no more.
    ///
    /// This is the second ratchet. A route added to the list without a
    /// sentence, or a description that drifts from the list, fails here rather
    /// than being published as a specification nobody checked.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_description_covers_every_route() {
        let (_server, addr, _engine, _dir, _storage) = listening_with_lines().await;

        let response = get(addr, "/v1/openapi.json", None);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        let document = body_of(&response);
        assert_eq!(document["openapi"], "3.1.0");
        // The server it names is the one it is answering on.
        assert_eq!(
            document["servers"][0]["url"],
            format!("http://127.0.0.1:{}", addr.port())
        );

        let paths = document["paths"]
            .as_object()
            .expect("the document has paths");
        let mut names = std::collections::BTreeSet::new();
        for route in ROUTES {
            let (method, path) = route
                .split_once(' ')
                .expect("a route is a method and a path");
            let operation = paths
                .get(path)
                .and_then(|entry| entry.get(method.to_lowercase()))
                .unwrap_or_else(|| panic!("{route} is served but not described"));

            assert!(
                operation["summary"].as_str().is_some_and(|s| !s.is_empty()),
                "{route} is described without saying what it is for"
            );
            let name = operation["operationId"]
                .as_str()
                .unwrap_or_default()
                .to_owned();
            assert!(!name.is_empty(), "{route} is described without a name");
            assert!(
                names.insert(name),
                "{route} shares its name with another route"
            );

            // Every placeholder in the path is a parameter of the operation.
            let declared: Vec<&str> = operation["parameters"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|p| p["in"] == "path")
                .filter_map(|p| p["name"].as_str())
                .collect();
            for placeholder in path
                .split('/')
                .filter_map(|s| s.strip_prefix('{')?.strip_suffix('}'))
            {
                assert!(
                    declared.contains(&placeholder),
                    "{route} hides {placeholder}"
                );
            }
        }

        // Nothing is described that is not served.
        let described: usize = paths
            .values()
            .filter_map(serde_json::Value::as_object)
            .map(serde_json::Map::len)
            .sum();
        assert_eq!(
            described,
            ROUTES.len(),
            "the description and the route list disagree"
        );

        // The bodies come from the structs the handlers read, which is what
        // makes this a description rather than a second hand-written list.
        let write = &paths["/v1/ports/{port}/write"]["post"]["requestBody"]["content"]["application/json"]
            ["schema"];
        assert!(
            write["properties"]["data"].is_object() && write["properties"]["hex"].is_object(),
            "the write body is not described from its own struct: {write}"
        );
        let lines = &paths["/v1/ports/{port}/lines"]["get"]["parameters"];
        let query: Vec<&str> = lines
            .as_array()
            .into_iter()
            .flatten()
            .filter(|p| p["in"] == "query")
            .filter_map(|p| p["name"].as_str())
            .collect();
        for field in ["start", "after", "tail", "since", "limit", "wait_ms"] {
            assert!(query.contains(&field), "{field} is not described: {lines}");
        }

        let flash = &paths["/v1/ports/{port}/esp/flash"]["post"]["requestBody"]["content"]["application/json"]
            ["schema"];
        assert!(
            flash["$defs"]["EspResetBefore"]
                .to_string()
                .contains("usb-reset"),
            "the ESP reset strategy is missing from the HTTP contract: {flash}"
        );

        assert_openapi_metadata(&document);
    }

    /// Check query contracts, success bodies, errors and feature-dependent security.
    fn assert_openapi_metadata(document: &serde_json::Value) {
        let paths = &document["paths"];

        let search = &paths["/v1/ports/{port}/search"]["get"];
        let q = search["parameters"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|parameter| parameter["name"] == "q")
            .expect("search query has q");
        assert_eq!(q["required"], true, "q is required by SearchQuery");

        let stream = &paths["/v1/ports/{port}/lines/stream"]["get"];
        let stream_query: Vec<&str> = stream["parameters"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|parameter| parameter["in"] == "query")
            .filter_map(|parameter| parameter["name"].as_str())
            .collect();
        assert_eq!(stream_query, ["after", "wait_ms"]);
        let stream_success = &stream["responses"]["200"]["content"];
        assert!(stream_success["text/event-stream"]["schema"].is_object());
        assert!(stream_success["application/json"].is_null());

        let json_success = &paths["/v1/ports"]["get"]["responses"]["200"]["content"];
        assert!(json_success["application/json"]["schema"]["properties"]["ports"].is_object());
        assert_eq!(
            json_success["application/json"]["schema"]["required"],
            serde_json::json!(["ports"]),
            "hardware is omitted unless requested"
        );
        assert!(json_success["application/json"]["schema"]["properties"]["hardware"].is_object());
        let line_schema = &paths["/v1/ports/{port}/lines"]["get"]["responses"]["200"]["content"]["application/json"]
            ["schema"]["properties"]["lines"]["items"];
        assert_eq!(line_schema["properties"]["timestamp"]["type"], "string");
        assert_eq!(line_schema["properties"]["timestamp_ns"]["type"], "string");
        assert_eq!(
            line_schema["required"],
            serde_json::json!(["id", "timestamp", "timestamp_ns", "payload"])
        );
        assert!(json_success["text/event-stream"].is_null());
        assert!(
            paths["/v1/ports"]["get"]["responses"]["default"]["content"]["application/problem+json"]["schema"].is_object()
        );
        let transfer_schema = &paths["/v1/ports/{port}/transfers"]["post"]["responses"]["200"]["content"]
            ["application/json"]["schema"];
        let protocols = [
            crate::modem::FileTransferProtocol::Xmodem,
            crate::modem::FileTransferProtocol::XmodemCrc,
            crate::modem::FileTransferProtocol::Xmodem1k,
            crate::modem::FileTransferProtocol::Ymodem,
            crate::modem::FileTransferProtocol::Zmodem,
        ]
        .into_iter()
        .map(|protocol| serde_json::to_value(protocol).expect("serialize transfer protocol"))
        .collect::<Vec<_>>();
        assert_eq!(
            transfer_schema["properties"]["protocol"]["enum"],
            serde_json::Value::Array(protocols)
        );
        assert_eq!(
            serde_json::to_value(crate::modem::FileTransferProtocol::Xmodem1k)
                .expect("serialize transfer protocol"),
            "xmodem1k"
        );
        assert_eq!(
            transfer_schema["properties"]["path"]["type"],
            serde_json::json!(["string", "null"])
        );
        assert_eq!(
            transfer_schema["required"],
            serde_json::json!(["bytes_transferred", "file_name", "protocol", "path"])
        );
        assert!(document["components"].is_null());
        assert!(paths["/v1/ports"]["get"]["security"].is_null());
    }

    /// Open a stream, read what arrives, and hang up.
    ///
    /// A streaming response never closes, so this reads until it has seen the
    /// marker it was told to wait for or the deadline passes, then drops the
    /// socket. Dropping is the point of the second test: it is what a client
    /// going away looks like from the server's side.
    fn stream_until(
        addr: std::net::SocketAddr,
        path: &str,
        last_event_id: Option<i64>,
        marker: &str,
        events: usize,
    ) -> String {
        use std::io::{Read as _, Write as _};

        let mut stream = std::net::TcpStream::connect(addr).expect("connect");
        let resume =
            last_event_id.map_or_else(String::new, |id| format!("Last-Event-ID: {id}\r\n"));
        let request = format!(
            "GET {path} HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\n{resume}\r\n"
        );
        stream.write_all(request.as_bytes()).expect("write");
        stream
            .set_read_timeout(Some(std::time::Duration::from_millis(250)))
            .expect("timeout");

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut seen = String::new();
        let mut buf = [0u8; 2048];
        while std::time::Instant::now() < deadline {
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    seen.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if seen.matches(marker).count() >= events {
                        break;
                    }
                }
                Err(_) => {}
            }
        }
        seen
    }

    /// The stream carries every line with its id, and resumes from it.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_stream_carries_line_ids_and_resumes_from_them() {
        let (_server, addr, _engine, _dir, storage) = listening_with_lines().await;
        let path = "/v1/ports/mock_rest_port/lines/stream";

        let unsupported = get(addr, &format!("{path}?tail=1"), None);
        assert!(unsupported.starts_with("HTTP/1.1 400"), "{unsupported}");
        assert!(
            unsupported.contains("application/problem+json"),
            "{unsupported}"
        );

        let first = stream_until(addr, path, None, "event: line", 3);
        assert!(first.starts_with("HTTP/1.1 200"), "{first}");
        assert!(
            first.contains("text/event-stream"),
            "the stream has to say what it is: {first}"
        );
        assert_eq!(first.matches("event: line").count(), 3, "{first}");
        assert!(
            first.contains("id: 1") && first.contains("id: 3"),
            "{first}"
        );
        assert!(first.contains("Guru Meditation"), "{first}");

        // A line written while nobody was listening.
        storage
            .lock()
            .expect("storage")
            .insert_lines(&[(1_767_225_602_000_000_000, "after the gap")])
            .expect("insert");

        // Resuming from the second line gives the third and the new one, and
        // not the two the client already had.
        let resumed = stream_until(addr, path, Some(2), "event: line", 2);
        assert_eq!(resumed.matches("event: line").count(), 2, "{resumed}");
        assert!(resumed.contains("Guru Meditation"), "{resumed}");
        assert!(resumed.contains("after the gap"), "{resumed}");
        assert!(
            !resumed.contains("boot ok"),
            "resuming replayed a line the client had already seen: {resumed}"
        );
    }

    /// A client that goes away leaves the daemon holding nothing.
    ///
    /// Measured rather than assumed: the streaming response holds a clone of
    /// the engine, so the count of engines sharing the listener state rises
    /// while it runs and falls back when the socket is dropped. A loop that
    /// kept running would keep its clone and the count would stay up.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_client_that_hangs_up_releases_the_engine() {
        let (_server, addr, engine, _dir, _storage) = listening_with_lines().await;
        let before = engine.shared_handles();

        let seen = stream_until(
            addr,
            "/v1/ports/mock_rest_port/lines/stream",
            None,
            "event: line",
            3,
        );
        assert_eq!(seen.matches("event: line").count(), 3, "{seen}");

        // The socket is dropped by now. Give the server a moment to notice.
        for _ in 0..100 {
            if engine.shared_handles() == before {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        panic!(
            "two seconds after the client hung up the daemon still holds {} engines, was {before}",
            engine.shared_handles()
        );
    }

    /// A connection over the limit waits until one ends.
    #[tokio::test]
    async fn plain_connections_wait_for_a_free_place() {
        use axum::serve::Listener as _;
        let inner = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = inner.local_addr().unwrap();
        let mut limited = Limited::with_places(inner, 1);
        let _a = tokio::net::TcpStream::connect(addr).await.unwrap();
        let _b = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (first, _) = limited.accept().await;
        let waiting = tokio::time::timeout(std::time::Duration::from_millis(200), limited.accept());
        assert!(waiting.await.is_err(), "a second connection got in");
        drop(first);
        let second = tokio::time::timeout(std::time::Duration::from_secs(2), limited.accept());
        assert!(second.await.is_ok(), "the freed place was not given on");
    }

    /// The raw log comes as hex, with what a caller needs to go on.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_raw_log_is_served_in_hex() {
        let (_server, addr, _engine, _dir, storage) = listening_with_lines().await;
        storage
            .lock()
            .expect("storage")
            .insert_chunks(&[
                (1_767_225_600_000_000_000, &[0xff, 0x00, b'\r', b'\n'][..]),
                (1_767_225_601_000_000_000, b"OK"),
            ])
            .expect("insert");
        let path = "/v1/ports/mock_rest_port/bytes";

        let all = get(addr, path, None);
        assert!(all.starts_with("HTTP/1.1 200"), "{all}");
        assert!(all.contains(r#""data":"FF000D0A""#), "{all}");
        assert!(all.contains(r#""data":"4F4B""#), "{all}");
        assert!(all.contains(r#""next_after_id":2"#), "{all}");
        assert!(all.contains(r#""first_id":1"#), "{all}");

        let rest = get(addr, &format!("{path}?after=1"), None);
        assert!(!rest.contains("FF000D0A"), "{rest}");
        assert!(rest.contains("4F4B"), "{rest}");

        let unknown = get(addr, &format!("{path}?start=1"), None);
        assert!(unknown.starts_with("HTTP/1.1 400"), "{unknown}");

        // The stream starts at what arrives next, unless told where to go on.
        let resumed = stream_until(addr, &format!("{path}/stream"), Some(1), "event: chunk", 1);
        assert!(resumed.contains("text/event-stream"), "{resumed}");
        assert!(resumed.contains("id: 2"), "{resumed}");
        assert!(!resumed.contains("FF000D0A"), "{resumed}");
    }

    /// Stopping the interface ends the streams it was serving.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_stream_ends_when_the_interface_is_stopped() {
        use std::io::{Read as _, Write as _};

        let (mut server, addr, _engine, _dir, _storage) = listening_with_lines().await;
        let mut stream = std::net::TcpStream::connect(addr).expect("connect");
        write!(
            stream,
            "GET /v1/ports/mock_rest_port/lines/stream?after=3 HTTP/1.1\r\nHost: {addr}\r\n\r\n"
        )
        .expect("request");
        stream
            .set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .expect("timeout");
        let mut head = [0_u8; 12];
        stream.read_exact(&mut head).expect("the answer begins");
        assert_eq!(&head, b"HTTP/1.1 200");

        server.disable();

        // The stream has no line left to send and would wait for the next
        // one. What ends the connection is the interface having been stopped.
        let closed = tokio::task::spawn_blocking(move || {
            let mut rest = Vec::new();
            stream.read_to_end(&mut rest).is_ok()
        })
        .await
        .expect("join");
        assert!(
            closed,
            "five seconds after the stop the stream was still open"
        );
    }

    /// On loopback a path means what it says; beyond it a file is a name.
    #[test]
    fn a_network_listener_holds_files_to_one_directory() {
        use crate::protocol::RequestPayload;
        let data = tempfile::tempdir().expect("temp dir");
        let export = |path: &str| RequestPayload::Export {
            port: "p".into(),
            output_path: path.into(),
            file_format: None,
            start_line: None,
            end_line: None,
        };

        let local = FileScope::of("127.0.0.1".parse().expect("ip"), data.path());
        let mut payload = export("/tmp/anywhere.txt");
        local.hold(&mut payload).expect("loopback is not held");
        assert_eq!(payload, export("/tmp/anywhere.txt"));

        let network = FileScope::of("0.0.0.0".parse().expect("ip"), data.path());
        let refusal = network
            .hold(&mut export("/etc/cron.d/x"))
            .expect_err("an absolute path is refused");
        assert_eq!(refusal.status(), axum::http::StatusCode::FORBIDDEN);
        assert!(network.hold(&mut export("../x")).is_err());

        let mut named = export("capture.txt");
        network.hold(&mut named).expect("a plain name is taken");
        let files = data.path().join(crate::confine::FILES_DIR);
        assert_eq!(
            named,
            export(&files.join("capture.txt").display().to_string())
        );
        assert!(files.is_dir(), "the directory is there to be written to");
    }
}
