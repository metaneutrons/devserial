// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! devserial's own SSH client, for `devserial://` targets.
//!
//! # Whom it trusts
//!
//! A daemon's host key is checked against devserial's own `known_hosts`, by
//! host and port. A key that differs from the recorded one is refused, and so
//! is an unknown one, unless the target came from a link whose fingerprint it
//! matches; then it is recorded. There is no "accept on first sight": a
//! machine is trusted because somebody copied its link or compared its
//! fingerprint, never because it answered.
//!
//! # Which keys it offers
//!
//! In this order, at most five, so a server's limit on attempts is not used
//! up: this machine's devserial key, the keys of a running SSH agent, and the
//! unencrypted Ed25519 and ECDSA keys in `~/.ssh`. A pairing offers the
//! devserial key alone, created if needed, since that is the key the daemon
//! will then know.
//!
//! # Connections
//!
//! One SSH connection per daemon is kept and shared by the requests, each of
//! which opens a channel of its own, so only the first request pays for the
//! handshake. A connection that has broken is replaced on the next request.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use russh::client::Handle;
use russh::keys::{HashAlg, PrivateKey, PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate};
use russh::{ChannelMsg, Disconnect};

use super::keys::{self, ClientKeyStore};
use super::link::Pairing;
use super::server::PAIR_USER_PREFIX;
use crate::remote::RemoteTarget;

/// The user name a client logs in with. The server goes by the key.
const LOGIN: &str = "devserial";

/// How long establishing a connection may take.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Keys offered at most, below the server's limit on attempts.
const MAX_OFFERS: usize = 5;

/// Where the client keeps its state and which keys it may offer.
#[derive(Debug, Clone)]
pub struct ClientOptions {
    /// devserial's SSH state of this machine: `known_hosts`, and the client
    /// key where it is kept in a file.
    pub dir: PathBuf,
    /// Where the devserial client key is kept.
    pub store: ClientKeyStore,
    /// Offer the keys of a running SSH agent.
    pub agent: bool,
    /// Offer the unencrypted keys in this directory (normally `~/.ssh`).
    pub ssh_dir: Option<PathBuf>,
}

impl ClientOptions {
    /// The options for this user on this machine.
    #[must_use]
    ///
    /// In the App Sandbox only devserial's own key is offered: the agent's
    /// socket and `~/.ssh` lie outside the container, and reaching for them
    /// would only be refused.
    pub fn for_user() -> Self {
        let dir = keys::state_dir(&crate::paths::default_data_dir());
        let sandboxed = crate::paths::in_app_sandbox();
        Self {
            store: ClientKeyStore::for_platform(dir.clone()),
            dir,
            agent: !sandboxed,
            ssh_dir: if sandboxed { None } else { home_ssh_dir() },
        }
    }
}

fn home_ssh_dir() -> Option<PathBuf> {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|home| !home.is_empty())?;
    Some(PathBuf::from(home).join(".ssh"))
}

/// Channels a client opens on one connection at once, below the server's
/// limit of 32. A request beyond it waits for a channel to finish.
const MAX_CHANNELS: usize = 24;

/// A shared connection and the channels it may still open.
pub struct Link {
    handle: Handle<HostCheck>,
    channels: tokio::sync::Semaphore,
}

type Connected = Arc<Link>;

/// The shared connections, by client state, host and port: two identities in
/// one process never share a login.
fn connections() -> &'static Mutex<HashMap<String, Connected>> {
    static CONNECTIONS: OnceLock<Mutex<HashMap<String, Connected>>> = OnceLock::new();
    CONNECTIONS.get_or_init(Mutex::default)
}

fn key_of(target: &RemoteTarget, options: &ClientOptions) -> String {
    format!(
        "{}|{}:{}",
        options.dir.display(),
        target.destination(),
        target_port(target)
    )
}

fn target_port(target: &RemoteTarget) -> u16 {
    target
        .port()
        .unwrap_or(crate::config::DEFAULT_SSH_SERVER_PORT)
}

/// Send one request line to the daemon behind a `devserial://` target and
/// return its answer line, without the newline.
///
/// # Errors
/// Returns a readable reason, naming the target, when the connection, the
/// host key check or the login fails, or the daemon gives no answer.
pub async fn exchange(target: &RemoteTarget, line: &[u8]) -> Result<Vec<u8>, String> {
    exchange_with(target, line, &ClientOptions::for_user()).await
}

/// [`exchange`] with the client's state and keys given.
///
/// # Errors
/// As [`exchange`].
pub async fn exchange_with(
    target: &RemoteTarget,
    line: &[u8],
    options: &ClientOptions,
) -> Result<Vec<u8>, String> {
    // The shared connections are driven by a runtime of their own. The
    // library runs a connection's session on the runtime that connected it,
    // and the callers' runtimes differ: a lease is renewed from a thread
    // whose runtime runs only for a moment each minute, and a connection
    // made there would leave every later request waiting.
    //
    // A caller that gives up, such as a request past its timeout, drops this
    // future; the guard then ends the work there too, so that it does not
    // keep a channel of the connection for itself.
    let (target, line, options) = (target.clone(), line.to_vec(), options.clone());
    let mut work = AbortOnDrop(
        ssh_runtime().spawn(async move { exchange_on_ssh_runtime(&target, &line, &options).await }),
    );
    (&mut work.0)
        .await
        .map_err(|e| format!("the SSH client stopped: {e}"))?
}

/// A task on the SSH runtime that ends when its caller stops waiting.
struct AbortOnDrop<T>(tokio::task::JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// A session channel, asked for once more when the server is short of them.
///
/// The server frees a channel's place only when it has finished with it,
/// a moment after this side has, so a burst of requests can find it full
/// although this side keeps below its limit.
async fn open_channel(
    handle: &Handle<HostCheck>,
) -> Result<russh::Channel<russh::client::Msg>, russh::Error> {
    match handle.channel_open_session().await {
        Err(russh::Error::ChannelOpenFailure(russh::ChannelOpenFailure::ResourceShortage)) => {
            tokio::time::sleep(Duration::from_millis(250)).await;
            handle.channel_open_session().await
        }
        opened => opened,
    }
}

/// The runtime the client's connections live on.
fn ssh_runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("devserial-ssh")
            .enable_all()
            .build()
            .expect("a runtime for the SSH client")
    })
}

async fn exchange_on_ssh_runtime(
    target: &RemoteTarget,
    line: &[u8],
    options: &ClientOptions,
) -> Result<Vec<u8>, String> {
    let name = key_of(target, options);
    if let Some(handle) = cached(&name) {
        match request(&handle, line).await {
            Ok(answer) => return Ok(answer),
            // A shared connection that broke since its last use is replaced
            // below. The request never reached the daemon if the channel
            // could not be opened, so sending it again is safe.
            Err(Failure::NoChannel(e)) => {
                tracing::debug!(target = %name, error = %e, "shared SSH connection is gone");
                let mut shared = connections().lock().unwrap_or_else(PoisonError::into_inner);
                if shared
                    .get(&name)
                    .is_some_and(|now| Arc::ptr_eq(now, &handle))
                {
                    shared.remove(&name);
                }
            }
            Err(Failure::Answer(e)) => return Err(format!("{}: {e}", target.describe())),
        }
    }
    // One connection attempt per target at a time. Two requests that start
    // together with a pairing link would otherwise both present the token,
    // and the one that comes second is refused although the pairing worked.
    let gate = connect_gate(&name);
    let connecting = gate.lock().await;
    let handle = if let Some(handle) = cached(&name) {
        // Made by the request this one waited for.
        handle
    } else {
        let handle = Arc::new(Link {
            handle: connect(target, options).await?,
            channels: tokio::sync::Semaphore::new(MAX_CHANNELS),
        });
        connections()
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(name, Arc::clone(&handle));
        handle
    };
    drop(connecting);
    request(&handle, line).await.map_err(|failure| {
        let (Failure::NoChannel(e) | Failure::Answer(e)) = failure;
        format!("{}: {e}", target.describe())
    })
}

/// The shared connection to a target, if there is one still open.
fn cached(name: &str) -> Option<Connected> {
    connections()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(name)
        .filter(|link| !link.handle.is_closed())
        .cloned()
}

/// The lock that lets one request at a time connect to a target.
fn connect_gate(name: &str) -> Arc<tokio::sync::Mutex<()>> {
    static GATES: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    Arc::clone(
        GATES
            .get_or_init(Mutex::default)
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(name.to_string())
            .or_default(),
    )
}

/// Drop the shared connection to a target, for tests and after a change of
/// keys.
pub fn forget(target: &RemoteTarget, options: &ClientOptions) {
    connections()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&key_of(target, options));
}

/// Why a request failed.
enum Failure {
    /// No channel could be opened: the request was not sent.
    NoChannel(String),
    /// The request went out and no usable answer came back.
    Answer(String),
}

/// One request on its own channel of a connection.
async fn request(shared: &Link, line: &[u8]) -> Result<Vec<u8>, Failure> {
    let _channel_place = shared
        .channels
        .acquire()
        .await
        .map_err(|e| Failure::NoChannel(e.to_string()))?;
    let mut channel = match open_channel(&shared.handle).await {
        Ok(channel) => channel,
        // The server is there and said no: a new connection would not help.
        Err(russh::Error::ChannelOpenFailure(reason)) => {
            return Err(Failure::Answer(format!(
                "the daemon's SSH server refused a channel: {reason:?}"
            )));
        }
        Err(e) => return Err(Failure::NoChannel(e.to_string())),
    };
    let failed = |e: russh::Error| Failure::Answer(e.to_string());
    channel
        .exec(true, "devserial ipc-bridge")
        .await
        .map_err(failed)?;
    channel.data_bytes(line.to_vec()).await.map_err(failed)?;
    channel.eof().await.map_err(failed)?;

    let limit = crate::remote::max_frame_bytes();
    let mut answer = Vec::new();
    let mut errors = Vec::new();
    while let Some(message) = channel.wait().await {
        match message {
            ChannelMsg::Data { data } => {
                answer.extend_from_slice(&data);
                if answer.len() > limit {
                    return Err(Failure::Answer(format!("the answer exceeds {limit} bytes")));
                }
            }
            ChannelMsg::ExtendedData { data, .. } if errors.len() < 4096 => {
                errors.extend_from_slice(&data);
            }
            ChannelMsg::Failure => {
                return Err(Failure::Answer(
                    "the server refused the devserial bridge".to_string(),
                ));
            }
            ChannelMsg::Close => break,
            _ => {}
        }
    }
    if answer.ends_with(b"\n") {
        answer.pop();
        return Ok(answer);
    }
    let reason = String::from_utf8_lossy(&errors).trim().to_string();
    Err(Failure::Answer(if reason.is_empty() {
        "the daemon gave no answer".to_string()
    } else {
        reason
    }))
}

/// Connect, check the host key, and log in.
async fn connect(
    target: &RemoteTarget,
    options: &ClientOptions,
) -> Result<Handle<HostCheck>, String> {
    let expected = target.pairing().map(|p| p.fingerprint.clone());
    let mut handle = open_session(target, options, expected, None).await?;
    let describe = target.describe();

    if let Some(Pairing {
        token: Some(token), ..
    }) = target.pairing()
    {
        let key = options.store.load_or_create()?;
        let user = format!("{PAIR_USER_PREFIX}{token}");
        if offer_key(&mut handle, &user, key).await? {
            return Ok(handle);
        }
        return Err(format!(
            "{describe} refused the invitation: it was used already, has expired, or \
             belongs to another machine. Make a new one there with `devserial remote invite`."
        ));
    }

    let unreadable = match log_in(&mut handle, options).await? {
        LogIn::Accepted => return Ok(handle),
        LogIn::Refused { unreadable } => unreadable,
    };
    let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
    // An identity this surface may not read explains the refusal better
    // than the list of keys that were tried.
    if let Some(reason) = unreadable {
        return Err(format!("{describe}: {reason}"));
    }
    let own = options
        .store
        .public_key()
        .ok()
        .flatten()
        .and_then(|key| key.to_openssh().ok());
    let allow_hint = own.map_or_else(String::new, |line| {
        format!(", or allow this key there with `devserial remote allow \"{line}\"`")
    });
    Err(format!(
        "{describe} allows none of this machine's keys. Pair with a code from \
         `devserial remote code` or a link from `devserial remote invite` there{allow_hint}."
    ))
}

/// Connect and check the host key, without logging in. With `seen`, a host
/// key not known yet is let through and kept there, for a pairing by code
/// to authenticate; a key that differs from the recorded one never is.
async fn open_session(
    target: &RemoteTarget,
    options: &ClientOptions,
    expected: Option<String>,
    seen: Option<Arc<Mutex<Option<PublicKey>>>>,
) -> Result<Handle<HostCheck>, String> {
    let host = target.destination().to_string();
    let port = target_port(target);
    let describe = target.describe();
    let refusal = Arc::new(Mutex::new(None));
    let check = HostCheck {
        host: host.clone(),
        port,
        known_hosts: keys::known_hosts_path(&options.dir),
        expected,
        seen,
        refusal: Arc::clone(&refusal),
    };
    let config = Arc::new(russh::client::Config {
        inactivity_timeout: Some(Duration::from_mins(5)),
        keepalive_interval: Some(Duration::from_secs(30)),
        keepalive_max: 3,
        nodelay: true,
        ..russh::client::Config::default()
    });
    let connecting = russh::client::connect(config, (host.as_str(), port), check);
    let handle = match tokio::time::timeout(CONNECT_TIMEOUT, connecting).await {
        Ok(Ok(handle)) => handle,
        Ok(Err(e)) => {
            let refused = refusal
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            return Err(refused.unwrap_or_else(|| format!("cannot connect to {describe}: {e}")));
        }
        Err(_) => {
            return Err(format!(
                "{describe} did not answer within {CONNECT_TIMEOUT:?}"
            ));
        }
    };

    Ok(handle)
}

/// Pair with the daemon behind `target` by the code shown there.
///
/// The code comes from `devserial remote code` on that machine, see
/// [`super::pake`]. Records the daemon's host key and allows this machine's
/// devserial key there. Returns the host key's fingerprint.
///
/// # Errors
/// Returns a readable reason when the daemon cannot be reached, has no code
/// pending, does not accept the code, or does not prove that it knows it.
pub async fn pair_by_code(
    target: &RemoteTarget,
    code: &str,
    options: &ClientOptions,
) -> Result<String, String> {
    use super::pake;
    use russh::client::KeyboardInteractiveAuthResponse as Reply;

    let describe = target.describe();
    let code = pake::normalize(code)
        .ok_or_else(|| format!("a pairing code has {} digits", pake::DIGITS))?;
    let seen = Arc::new(Mutex::new(None));
    let mut handle = open_session(target, options, None, Some(Arc::clone(&seen))).await?;
    let host_key = seen
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .take()
        .ok_or_else(|| format!("{describe} showed no host key"))?;
    let host = keys::fingerprint(&host_key);
    let key = options.store.load_or_create()?;
    let line = key
        .public_key()
        .to_openssh()
        .map_err(|e| format!("cannot write this machine's key: {e}"))?;
    let (client, message) = pake::Client::start(&code, &host);
    let failed = |e: russh::Error| format!("pairing with {describe} failed: {e}");

    let first = handle
        .authenticate_keyboard_interactive_start(pake::USER, pake::SUBMETHOD.to_string())
        .await
        .map_err(failed)?;
    let Reply::InfoRequest { instructions, .. } = first else {
        return Err(format!(
            "{describe} has no pairing code pending, or no SSH server of a devserial that knows \
             codes. Run `devserial remote code` there and try again within its time."
        ));
    };
    let daemon_message = crate::hex::decode(&instructions)
        .map_err(|_| format!("{describe} sent no valid pairing message"))?;
    let (proof, check) = client.prove(&daemon_message, &line)?;

    let second = handle
        .authenticate_keyboard_interactive_respond(vec![
            crate::hex::encode(&message),
            line,
            crate::hex::encode(&proof),
        ])
        .await
        .map_err(failed)?;
    let Reply::InfoRequest { instructions, .. } = second else {
        return Err(format!(
            "{describe} did not accept the code. Check it and try again; after {} wrong tries \
             the code ends and `devserial remote code` there makes a new one.",
            pake::MAX_TRIES
        ));
    };
    let proved = crate::hex::decode(&instructions).is_ok_and(|proof| check.daemon_proved(&proof));
    if !proved {
        let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
        return Err(format!(
            "{describe} did not prove that it knows the code. Something other than the \
             daemon you meant answers at that address; nothing was recorded here."
        ));
    }
    let port = target_port(target);
    let known = russh::keys::check_known_hosts_path(
        target.destination(),
        port,
        &host_key,
        keys::known_hosts_path(&options.dir),
    );
    if !matches!(known, Ok(true)) {
        russh::keys::known_hosts::learn_known_hosts_path(
            target.destination(),
            port,
            &host_key,
            keys::known_hosts_path(&options.dir),
        )
        .map_err(|e| format!("paired, but cannot record the host key of {describe}: {e}"))?;
    }
    let done = handle
        .authenticate_keyboard_interactive_respond(Vec::new())
        .await
        .map_err(failed)?;
    let _ = handle.disconnect(Disconnect::ByApplication, "", "en").await;
    match done {
        Reply::Success => Ok(host),
        _ => Err(format!(
            "{describe} recorded this machine's key but ended the pairing; connecting again \
             should work"
        )),
    }
}

/// How a login ended.
enum LogIn {
    Accepted,
    /// No key was accepted. `unreadable` says why the devserial key was not
    /// among them, when it could not be read here.
    Refused {
        unreadable: Option<String>,
    },
}

/// Offer the keys in order until one is accepted.
async fn log_in(handle: &mut Handle<HostCheck>, options: &ClientOptions) -> Result<LogIn, String> {
    let mut offered = 0usize;
    let mut unreadable = None;
    match options.store.load() {
        Ok(Some(key)) => {
            offered += 1;
            if offer_key(handle, LOGIN, key).await? {
                return Ok(LogIn::Accepted);
            }
        }
        Ok(None) => {}
        // Keys from the agent or ~/.ssh may still be allowed.
        Err(reason) => unreadable = Some(reason),
    }
    if options.agent && offer_agent(handle, &mut offered).await {
        return Ok(LogIn::Accepted);
    }
    for key in options.ssh_dir.iter().flat_map(|dir| home_keys(dir)) {
        if offered >= MAX_OFFERS {
            break;
        }
        offered += 1;
        if offer_key(handle, LOGIN, key).await? {
            return Ok(LogIn::Accepted);
        }
    }
    Ok(LogIn::Refused { unreadable })
}

/// Offer one private key.
async fn offer_key(
    handle: &mut Handle<HostCheck>,
    user: &str,
    key: PrivateKey,
) -> Result<bool, String> {
    let hash = handle
        .best_supported_rsa_hash()
        .await
        .map_err(|e| e.to_string())?
        .flatten();
    handle
        .authenticate_publickey(user, PrivateKeyWithHashAlg::new(Arc::new(key), hash))
        .await
        .map(|result| result.success())
        .map_err(|e| format!("login failed: {e}"))
}

/// The unencrypted Ed25519 and ECDSA keys a user keeps in `~/.ssh`. One with
/// a passphrase is skipped: nothing here could ask for it, and the agent is
/// the way to offer such a key.
fn home_keys(dir: &std::path::Path) -> Vec<PrivateKey> {
    ["id_ed25519", "id_ecdsa"]
        .iter()
        .filter_map(|name| russh::keys::load_secret_key(dir.join(name), None).ok())
        .collect()
}

/// Offer the keys of a running SSH agent, counting them in `offered`.
async fn offer_agent(handle: &mut Handle<HostCheck>, offered: &mut usize) -> bool {
    #[cfg(unix)]
    {
        if let Ok(agent) = russh::keys::agent::client::AgentClient::connect_env().await {
            return offer_agent_keys(handle, agent, offered).await;
        }
    }
    #[cfg(windows)]
    {
        if let Ok(agent) = russh::keys::agent::client::AgentClient::connect_named_pipe(
            r"\\.\pipe\openssh-ssh-agent",
        )
        .await
            && offer_agent_keys(handle, agent, offered).await
        {
            return true;
        }
        if let Ok(agent) = russh::keys::agent::client::AgentClient::connect_pageant().await {
            return offer_agent_keys(handle, agent, offered).await;
        }
    }
    let _ = (handle, offered);
    false
}

/// Offer what one agent holds.
#[cfg(any(unix, windows))]
async fn offer_agent_keys<R>(
    handle: &mut Handle<HostCheck>,
    mut agent: russh::keys::agent::client::AgentClient<R>,
    offered: &mut usize,
) -> bool
where
    R: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let Ok(identities) = agent.request_identities().await else {
        return false;
    };
    for identity in identities {
        let key: PublicKey = identity.public_key().into_owned();
        if !matches!(
            key.algorithm(),
            russh::keys::Algorithm::Ed25519 | russh::keys::Algorithm::Ecdsa { .. }
        ) {
            continue;
        }
        if *offered >= MAX_OFFERS {
            return false;
        }
        *offered += 1;
        let hash: Option<HashAlg> = None;
        if handle
            .authenticate_publickey_with(LOGIN, key, hash, &mut agent)
            .await
            .is_ok_and(|result| result.success())
        {
            return true;
        }
    }
    false
}

/// The client's check of the daemon's host key.
pub struct HostCheck {
    host: String,
    port: u16,
    known_hosts: PathBuf,
    /// The fingerprint a link named, which an unknown key has to match.
    expected: Option<String>,
    /// For a pairing by code: where the host key goes, and that an unknown
    /// one may pass, to be authenticated by the code.
    seen: Option<Arc<Mutex<Option<PublicKey>>>>,
    /// Why a key was refused, for the error the caller sees.
    refusal: Arc<Mutex<Option<String>>>,
}

impl HostCheck {
    fn refuse(&self, reason: String) -> bool {
        *self.refusal.lock().unwrap_or_else(PoisonError::into_inner) = Some(reason);
        false
    }

    fn check(&self, key: &PublicKey) -> bool {
        let at = format!("devserial://{}:{}", self.host, self.port);
        let fingerprint = keys::fingerprint(key);
        match russh::keys::check_known_hosts_path(&self.host, self.port, key, &self.known_hosts) {
            Ok(_) if self.seen.is_some() => {
                if let Some(seen) = &self.seen {
                    *seen.lock().unwrap_or_else(PoisonError::into_inner) = Some(key.clone());
                }
                true
            }
            // A link names the key it was made for. A host that is already
            // known still has to present that key: the link carries a token
            // that is sent as soon as this check passes.
            Ok(true) => match &self.expected {
                Some(expected) if *expected != fingerprint => self.refuse(format!(
                    "{at} is known with the host key {fingerprint}, but the link names \
                     {expected}. Nothing was sent; check that the link is for this machine."
                )),
                _ => true,
            },
            Err(russh::keys::Error::KeyChanged { line }) => self.refuse(format!(
                "the host key of {at} is not the one recorded (line {line} of {}): it is now \
                 {fingerprint}. If that machine was set up again, remove the line and pair anew; \
                 otherwise something else answers at that address.",
                self.known_hosts.display()
            )),
            Ok(false) => match &self.expected {
                Some(expected) if *expected == fingerprint => {
                    match russh::keys::known_hosts::learn_known_hosts_path(
                        &self.host,
                        self.port,
                        key,
                        &self.known_hosts,
                    ) {
                        Ok(()) => true,
                        Err(e) => self.refuse(format!(
                            "cannot record the host key of {at} in {}: {e}",
                            self.known_hosts.display()
                        )),
                    }
                }
                Some(expected) => self.refuse(format!(
                    "{at} presents the host key {fingerprint}, but the link names {expected}. \
                     Nothing was sent; check that the link is for this machine."
                )),
                None => self.refuse(format!(
                    "{at} is not known yet (host key {fingerprint}). Use a link from \
                     `devserial remote invite` on that machine, which names its key."
                )),
            },
            Err(e) => self.refuse(format!("cannot read {}: {e}", self.known_hosts.display())),
        }
    }
}

// The trait's method is async; this one answers without waiting.
#[allow(clippy::unused_async_trait_impl)]
impl russh::client::Handler for HostCheck {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        Ok(match server_public_key {
            PublicKeyOrCertificate::PublicKey { key, .. } => self.check(key),
            PublicKeyOrCertificate::Certificate(_) => self.refuse(
                "the server presented a certificate; devserial expects a plain host key"
                    .to_string(),
            ),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host_key() -> PublicKey {
        PrivateKey::random(&mut rand::rng(), russh::keys::Algorithm::Ed25519)
            .expect("key")
            .public_key()
            .clone()
    }

    fn check(dir: &std::path::Path, expected: Option<String>) -> HostCheck {
        HostCheck {
            seen: None,
            host: "bench".to_string(),
            port: 2222,
            known_hosts: keys::known_hosts_path(dir),
            expected,
            refusal: Arc::new(Mutex::new(None)),
        }
    }

    fn refusal(check: &HostCheck) -> String {
        check.refusal.lock().unwrap().clone().unwrap_or_default()
    }

    #[test]
    fn an_unknown_host_is_trusted_only_through_its_fingerprint() {
        let dir = tempfile::tempdir().expect("dir");
        let key = host_key();

        let blind = check(dir.path(), None);
        assert!(!blind.check(&key));
        assert!(refusal(&blind).contains("not known yet"));

        let wrong = check(dir.path(), Some(keys::fingerprint(&host_key())));
        assert!(!wrong.check(&key));
        assert!(refusal(&wrong).contains("but the link names"));

        let linked = check(dir.path(), Some(keys::fingerprint(&key)));
        assert!(linked.check(&key));
        // Recorded: from now on no link is needed.
        assert!(check(dir.path(), None).check(&key));
    }

    #[test]
    fn a_changed_host_key_is_refused_even_with_a_link() {
        let dir = tempfile::tempdir().expect("dir");
        let first = host_key();
        assert!(check(dir.path(), Some(keys::fingerprint(&first))).check(&first));

        let other = host_key();
        let linked = check(dir.path(), Some(keys::fingerprint(&other)));
        assert!(!linked.check(&other));
        assert!(refusal(&linked).contains("not the one recorded"));
    }
}
