// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! The daemon's own SSH server.
//!
//! It runs as a child process of the daemon (`devserial ssh-server`), not
//! inside it. The daemon holds the serial ports, and the SSH server is the
//! part that talks to the network before anybody has logged in: the SSH
//! library had several advisories in 2026 for allocations an unauthenticated
//! peer could drive (all fixed in the version used). Should such a fault
//! recur, it ends the child, which the daemon starts again, and not the
//! process that holds the devices.
//!
//! What it serves is exactly what `ssh host devserial ipc-bridge` serves: one
//! request line per channel, answered by the daemon and sent back. Nothing
//! else is offered. Public keys are the only way to log in, there is no shell,
//! no forwarding and no subsystem, and a channel that asks for a command
//! other than the bridge is refused, so a stock `ssh -p 2222 host devserial
//! ipc-bridge` works and nothing more does.
//!
//! The server holds a lease on the daemon (`SSH server` in `daemon
//! --status`), since a daemon that stopped through idleness would take the
//! only way in from another machine with it. It ends with the daemon that
//! started it: its stdin is a pipe from the daemon, which the system closes
//! however the daemon ends. As a second line it also stops when the daemon
//! stops answering.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use russh::server::{Auth, Msg, PublicKeyOffer, Session, VerifiedPublicKey};
use russh::{Channel, ChannelId, ChannelMsg, MethodKind, MethodSet};
use tokio::net::TcpListener;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use super::{invite, keys, pake, policy};
use crate::ipc::IpcClient;

/// The user name a client presents with a pairing token: `pair-<token>`.
pub const PAIR_USER_PREFIX: &str = "pair-";

/// Connections served at once. More wait for a free place.
const MAX_CONNECTIONS: usize = 16;

/// Connections one address may have open before they have logged in.
///
/// The limit above is shared, so one address that opened sixteen connections
/// and sat on them until the login deadline locked everyone else out, again
/// and again. Logged-in connections do not count: a monitor and a few
/// commands from one machine are the normal case.
const MAX_PENDING_PER_PEER: usize = 4;

/// Channels one connection may have open at once.
const MAX_CHANNELS: usize = 32;

/// How long a connection may take to log in before it is dropped.
const LOGIN_DEADLINE: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(30)
};

/// How long an idle connection is kept.
const IDLE: Duration = Duration::from_mins(10);

/// What every connection needs.
pub struct Shared {
    /// The SSH state directory: host key, allowed keys, invitations.
    pub dir: PathBuf,
    /// The daemon the requests go to.
    pub client: IpcClient,
    /// The one directory file requests may name files in, see [`policy`].
    pub files: PathBuf,
}

/// The library's configuration for this server.
fn config(host_key: russh::keys::PrivateKey) -> russh::server::Config {
    let mut config = russh::server::Config::default();
    // Keyboard-interactive carries nothing but pairing by code (see
    // `pake`); a password is never asked for.
    config.methods = MethodSet::from(&[MethodKind::PublicKey, MethodKind::KeyboardInteractive][..]);
    config.auth_rejection_time = Duration::from_secs(1);
    // OpenSSH asks with "none" first to learn the methods; answering that
    // at once costs nothing and tells nobody anything.
    config.auth_rejection_time_initial = Some(Duration::ZERO);
    config.keys = vec![host_key];
    config.max_auth_attempts = 6;
    config.inactivity_timeout = Some(IDLE);
    config.keepalive_interval = Some(Duration::from_secs(30));
    config.keepalive_max = 3;
    config.nodelay = true;
    config
}

/// Serve connections from `listener` until `shutdown` resolves.
///
/// # Errors
/// Returns a readable reason when accepting connections fails for good.
pub async fn serve(
    listener: TcpListener,
    host_key: russh::keys::PrivateKey,
    shared: Arc<Shared>,
    shutdown: impl std::future::Future<Output = ()>,
) -> Result<(), String> {
    let host: Arc<str> = keys::fingerprint(host_key.public_key()).into();
    let config = Arc::new(config(host_key));
    let places = Arc::new(Semaphore::new(MAX_CONNECTIONS));
    let pending = Pending::default();
    tokio::pin!(shutdown);
    loop {
        let permit = tokio::select! {
            () = &mut shutdown => return Ok(()),
            permit = Arc::clone(&places).acquire_owned() => {
                permit.map_err(|_| "the connection limit closed".to_string())?
            }
        };
        let (stream, peer) = tokio::select! {
            () = &mut shutdown => return Ok(()),
            accepted = listener.accept() => match accepted {
                Ok(accepted) => accepted,
                Err(e) => {
                    // A peer that resets before the accept completes is not
                    // a reason to stop listening. Out of file descriptors is
                    // not either, but it fails again at once: the pause keeps
                    // that from spinning.
                    tracing::warn!(error = %e, "accept failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            },
        };
        let Some(slot) = pending.take(peer.ip()) else {
            tracing::info!(%peer, "refused a connection: too many from this address are logging in");
            continue;
        };
        let _ = stream.set_nodelay(true);
        let config = Arc::clone(&config);
        let shared = Arc::clone(&shared);
        let host = Arc::clone(&host);
        tokio::spawn(async move {
            let _permit = permit;
            connection(config, stream, peer, shared, host, slot).await;
        });
    }
}

/// One connection, from the version exchange to the end.
async fn connection(
    config: Arc<russh::server::Config>,
    stream: tokio::net::TcpStream,
    peer: SocketAddr,
    shared: Arc<Shared>,
    host: Arc<str>,
    slot: PendingSlot,
) {
    let logged_in = Arc::new(AtomicBool::new(false));
    let handler = Connection {
        shared,
        host,
        pending: Some(slot),
        pairing: CodePairing::Idle,
        peer,
        logged_in: Arc::clone(&logged_in),
        channels: Arc::new(Semaphore::new(MAX_CHANNELS)),
        opened: HashMap::new(),
    };
    // The deadline runs from the accept: the version exchange counts, or a
    // peer that connects and says nothing would keep its place until the
    // idle timeout.
    let deadline = tokio::time::sleep(LOGIN_DEADLINE);
    tokio::pin!(deadline);
    let starting = russh::server::start_stream(config, stream, handler);
    let session = tokio::select! {
        started = starting => match started {
            Ok((_handle, session)) => session,
            Err(e) => {
                tracing::debug!(%peer, error = %e, "SSH handshake failed");
                return;
            }
        },
        () = &mut deadline => {
            tracing::info!(%peer, "dropped a connection that did not start SSH in time");
            return;
        }
    };
    tokio::pin!(session);
    let ended = tokio::select! {
        ended = &mut session => Some(ended),
        () = &mut deadline => None,
    };
    let ended = match ended {
        Some(ended) => ended,
        // Dropping the session closes the connection.
        None if !logged_in.load(Ordering::Acquire) => {
            tracing::info!(%peer, "dropped a connection that did not log in in time");
            return;
        }
        None => session.await,
    };
    if let Err(e) = ended {
        tracing::debug!(%peer, error = %e, "SSH connection ended with an error");
    }
}

/// How many connections from each address have not logged in yet.
#[derive(Clone, Default)]
struct Pending(Arc<std::sync::Mutex<HashMap<std::net::IpAddr, usize>>>);

impl Pending {
    /// A place for one more connection from `ip`, unless it has its share.
    fn take(&self, ip: std::net::IpAddr) -> Option<PendingSlot> {
        let mut counts = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = counts.entry(ip).or_insert(0);
        if *count >= MAX_PENDING_PER_PEER {
            return None;
        }
        *count += 1;
        drop(counts);
        Some(PendingSlot {
            pending: self.clone(),
            ip,
        })
    }
}

/// One connection that has not logged in. Dropping it frees the place:
/// at the login, or when the connection ends.
struct PendingSlot {
    pending: Pending,
    ip: std::net::IpAddr,
}

impl Drop for PendingSlot {
    fn drop(&mut self) {
        let mut counts = self
            .pending
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(count) = counts.get_mut(&self.ip) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.ip);
            }
        }
    }
}

/// The server's side of one connection.
struct Connection {
    shared: Arc<Shared>,
    /// Its place among the connections of its address that have not logged
    /// in; given up at the login.
    pending: Option<PendingSlot>,
    /// This server's host key fingerprint, one of the identities of a
    /// pairing by code.
    host: Arc<str>,
    /// Where a pairing by code on this connection stands.
    pairing: CodePairing,
    peer: SocketAddr,
    logged_in: Arc<AtomicBool>,
    channels: Arc<Semaphore>,
    /// Channels opened and not yet asked for the bridge. Nothing is read
    /// from one before that: what a client sends ahead waits in the channel.
    opened: HashMap<ChannelId, (Channel<Msg>, OwnedSemaphorePermit)>,
}

/// A pairing by code on one connection (see [`pake`]).
enum CodePairing {
    /// None started.
    Idle,
    /// The daemon's message is out; the client's proof is awaited. The code
    /// is held while this lasts.
    Proving(Box<pake::Daemon>),
    /// The client key is allowed and the daemon's proof is out.
    Paired,
}

impl Drop for Connection {
    fn drop(&mut self) {
        // A try the client abandoned taught it nothing; the code stays.
        if let CodePairing::Proving(daemon) =
            std::mem::replace(&mut self.pairing, CodePairing::Idle)
        {
            pake::give_back(&self.shared.dir, &daemon.abandon());
        }
    }
}

/// The one prompt of the daemon's first step: the client answers with its
/// message, its public key and its proof, each as one line.
const PAIRING_PROMPTS: &[(std::borrow::Cow<'static, str>, bool)] = &[
    (std::borrow::Cow::Borrowed("message"), true),
    (std::borrow::Cow::Borrowed("key"), true),
    (std::borrow::Cow::Borrowed("proof"), true),
];

impl Connection {
    /// One step of a pairing by code.
    fn pair_by_code(&mut self, response: Option<russh::server::Response<'_>>) -> Auth {
        match (
            std::mem::replace(&mut self.pairing, CodePairing::Idle),
            response,
        ) {
            (CodePairing::Idle, None) => {
                let Some(pending) = pake::take(&self.shared.dir) else {
                    tracing::info!(peer = %self.peer, "refused a pairing by code: no code is pending");
                    return Auth::reject();
                };
                let (daemon, message) = pake::Daemon::start(pending, &self.host);
                self.pairing = CodePairing::Proving(Box::new(daemon));
                Auth::Partial {
                    name: std::borrow::Cow::Borrowed(pake::SUBMETHOD),
                    instructions: std::borrow::Cow::Owned(crate::hex::encode(&message)),
                    prompts: std::borrow::Cow::Borrowed(PAIRING_PROMPTS),
                }
            }
            (CodePairing::Proving(daemon), Some(response)) => {
                let answers: Vec<_> = response.take(PAIRING_PROMPTS.len() + 1).collect();
                let parsed = match answers.as_slice() {
                    [message, key, proof] => unhex(message)
                        .zip(std::str::from_utf8(key).ok())
                        .zip(unhex(proof)),
                    _ => None,
                };
                let verdict = match parsed {
                    Some(((message, key), proof)) => daemon.finish(&message, key, &proof),
                    None => pake::Verdict::Malformed(daemon.abandon()),
                };
                self.judge(verdict)
            }
            (CodePairing::Paired, Some(_)) => {
                self.logged_in.store(true, Ordering::Release);
                self.pending = None;
                Auth::Accept
            }
            (CodePairing::Proving(daemon), None) => {
                pake::give_back(&self.shared.dir, &daemon.abandon());
                Auth::reject()
            }
            _ => Auth::reject(),
        }
    }

    /// Act on the daemon's verdict about a client's proof.
    fn judge(&mut self, verdict: pake::Verdict) -> Auth {
        match verdict {
            pake::Verdict::Right {
                client_key,
                proof,
                pending,
            } => {
                let recorded = russh::keys::PublicKey::from_openssh(&client_key)
                    .map_err(|e| e.to_string())
                    .and_then(|mut key| {
                        // A key of a kind that cannot log in would be
                        // recorded, the code would be spent, and the client
                        // told it is paired while every login fails.
                        if !keys::can_log_in(&key) {
                            return Err(format!(
                                "a {} key cannot log in; devserial accepts Ed25519 and ECDSA keys",
                                key.algorithm()
                            ));
                        }
                        key.set_comment(format!(
                            "paired by code {} from {}",
                            chrono::Local::now().format("%Y-%m-%d %H:%M"),
                            self.peer.ip()
                        ));
                        keys::allow(&self.shared.dir, std::slice::from_ref(&key))
                            .map(|_| keys::fingerprint(&key))
                    });
                match recorded {
                    Ok(fingerprint) => {
                        tracing::info!(peer = %self.peer, key = %fingerprint, "paired a new client key by code");
                        self.pairing = CodePairing::Paired;
                        Auth::Partial {
                            name: std::borrow::Cow::Borrowed(pake::SUBMETHOD),
                            instructions: std::borrow::Cow::Owned(crate::hex::encode(&proof)),
                            prompts: std::borrow::Cow::Borrowed(&[]),
                        }
                    }
                    Err(e) => {
                        // Nothing was paired, so the code still stands.
                        tracing::warn!(error = %e, "could not record a key paired by code");
                        pake::give_back(&self.shared.dir, &pending);
                        Auth::reject()
                    }
                }
            }
            pake::Verdict::Wrong(pending) => {
                let left = pake::fail(&self.shared.dir, pending);
                tracing::warn!(peer = %self.peer, tries_left = left, "refused a pairing: wrong code");
                Auth::reject()
            }
            pake::Verdict::Malformed(pending) => {
                pake::give_back(&self.shared.dir, &pending);
                tracing::info!(peer = %self.peer, "refused a pairing: the answer was malformed");
                Auth::reject()
            }
        }
    }

    /// Whether the key is allowed, or brings a valid invitation in `user`. A
    /// key let in by an invitation is added to the allowed keys first, so the
    /// next connection needs none.
    fn admit(&self, user: &str, key: &russh::keys::PublicKey) -> bool {
        if keys::is_allowed(&self.shared.dir, key) {
            return true;
        }
        let Some(token) = user.strip_prefix(PAIR_USER_PREFIX) else {
            return false;
        };
        let Some(expires) = invite::redeem(&self.shared.dir, token) else {
            tracing::warn!(
                peer = %self.peer,
                key = %keys::fingerprint(key),
                "refused a pairing: the invitation is unknown, used or expired"
            );
            return false;
        };
        let mut paired = key.clone();
        paired.set_comment(format!(
            "paired {} from {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M"),
            self.peer.ip()
        ));
        match keys::allow(&self.shared.dir, &[paired]) {
            Ok(_) => {
                tracing::info!(
                    peer = %self.peer,
                    key = %keys::fingerprint(key),
                    "paired a new client key"
                );
                true
            }
            Err(e) => {
                // Nothing was paired, so the invitation still stands.
                tracing::warn!(error = %e, "could not record a paired key");
                invite::give_back(&self.shared.dir, token, expires);
                false
            }
        }
    }
}

// The trait's methods are async; these answer without waiting.
#[allow(clippy::unused_async_trait_impl)]
impl russh::server::Handler for Connection {
    type Error = russh::Error;

    async fn auth_publickey_offered(
        &mut self,
        user: &str,
        offer: PublicKeyOffer<'_>,
    ) -> Result<Auth, Self::Error> {
        // A key that could be let in proceeds to the signature; any other is
        // turned down before the client has to sign anything.
        let could = keys::is_allowed(&self.shared.dir, offer.public_key)
            || user.starts_with(PAIR_USER_PREFIX);
        Ok(if could { Auth::Accept } else { Auth::reject() })
    }

    async fn auth_publickey(
        &mut self,
        user: &str,
        key: VerifiedPublicKey<'_>,
    ) -> Result<Auth, Self::Error> {
        if self.admit(user, key.public_key) {
            self.logged_in.store(true, Ordering::Release);
            self.pending = None;
            tracing::debug!(peer = %self.peer, key = %keys::fingerprint(key.public_key), "logged in");
            Ok(Auth::Accept)
        } else {
            tracing::info!(
                peer = %self.peer,
                key = %keys::fingerprint(key.public_key),
                "refused a key that is not allowed"
            );
            Ok(Auth::reject())
        }
    }

    async fn auth_keyboard_interactive<'a>(
        &'a mut self,
        user: &str,
        submethods: &str,
        response: Option<russh::server::Response<'a>>,
    ) -> Result<Auth, Self::Error> {
        if user != pake::USER || (response.is_none() && submethods != pake::SUBMETHOD) {
            return Ok(Auth::reject());
        }
        Ok(self.pair_by_code(response))
    }

    async fn channel_open_session(
        &mut self,
        channel: Channel<Msg>,
        reply: russh::server::ChannelOpenHandle,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        let Ok(place) = Arc::clone(&self.channels).try_acquire_owned() else {
            reply
                .reject(russh::ChannelOpenFailure::ResourceShortage)
                .await;
            return Ok(());
        };
        self.opened.insert(channel.id(), (channel, place));
        reply.accept().await;
        Ok(())
    }

    async fn exec_request(
        &mut self,
        channel: ChannelId,
        data: &[u8],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        // Only a channel that asks for the bridge, once, is served.
        match self.opened.remove(&channel) {
            Some((opened, place)) if is_bridge_command(data) => {
                session.channel_success(channel)?;
                let shared = Arc::clone(&self.shared);
                tokio::spawn(async move {
                    let _place = place;
                    serve_channel(opened, &shared).await;
                });
                Ok(())
            }
            _ => {
                session.channel_failure(channel)?;
                session.close(channel)
            }
        }
    }

    async fn shell_request(
        &mut self,
        channel: ChannelId,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.opened.remove(&channel);
        session.channel_failure(channel)?;
        session.close(channel)
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        _name: &str,
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.opened.remove(&channel);
        session.channel_failure(channel)?;
        session.close(channel)
    }

    async fn channel_close(
        &mut self,
        channel: ChannelId,
        _session: &mut Session,
    ) -> Result<(), Self::Error> {
        self.opened.remove(&channel);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // the library's signature
    async fn pty_request(
        &mut self,
        channel: ChannelId,
        _term: &str,
        _col_width: u32,
        _row_height: u32,
        _pix_width: u32,
        _pix_height: u32,
        _modes: &[(russh::Pty, u32)],
        session: &mut Session,
    ) -> Result<(), Self::Error> {
        session.channel_failure(channel)
    }
}

/// Bytes from a hex line of a pairing answer.
fn unhex(line: &[u8]) -> Option<Vec<u8>> {
    std::str::from_utf8(line)
        .ok()
        .and_then(|text| crate::hex::decode(text).ok())
}

/// Whether an exec request asks for the bridge: `ipc-bridge` alone, or after
/// a program name as `ssh host devserial ipc-bridge` sends it.
fn is_bridge_command(command: &[u8]) -> bool {
    std::str::from_utf8(command).is_ok_and(|command| {
        let words: Vec<&str> = command.split_whitespace().collect();
        matches!(words.as_slice(), ["ipc-bridge"] | [_, "ipc-bridge"])
    })
}

/// Read one request line from a channel, answer it, and close the channel.
async fn serve_channel(mut channel: Channel<Msg>, shared: &Shared) {
    let limit = crate::remote::max_frame_bytes();
    let mut line = Vec::new();
    while let Some(message) = channel.wait().await {
        match message {
            ChannelMsg::Data { data } => {
                // Only the new data is searched for the line end. Searching
                // the whole buffer after each packet made a request sent in
                // many small packets cost the square of its length, and the
                // limit is several megabytes.
                let ended = data.contains(&b'\n');
                line.extend_from_slice(&data);
                if line.len() > limit {
                    let _ = channel
                        .extended_data_bytes(1, b"request too large\n".to_vec())
                        .await;
                    let _ = channel.exit_status(1).await;
                    let _ = channel.close().await;
                    return;
                }
                if ended {
                    break;
                }
            }
            ChannelMsg::Eof => break,
            _ => {}
        }
    }
    let Some(end) = line.iter().position(|b| *b == b'\n').or_else(|| {
        // A request without the final newline still counts at end of input.
        (!line.is_empty()).then_some(line.len())
    }) else {
        let _ = channel.close().await;
        return;
    };
    let status = match held_to_policy(&line[..end], &shared.files) {
        Err(Refused::Answer(answer)) => {
            let _ = channel.data_bytes(answer).await;
            0
        }
        Err(Refused::Unreadable(reason)) => {
            let _ = channel
                .extended_data_bytes(1, format!("{reason}\n").into_bytes())
                .await;
            1
        }
        Ok(request) => answer(&channel, shared, &request).await,
    };
    let _ = channel.exit_status(status).await;
    let _ = channel.eof().await;
    let _ = channel.close().await;
}

/// The request line after [`policy::confine`], or why it is refused.
fn held_to_policy(line: &[u8], files: &std::path::Path) -> Result<Vec<u8>, Refused> {
    let refuse = |id, reason: String| {
        let response = crate::protocol::RpcResponse {
            id,
            result: Err(reason),
        };
        let mut text = serde_json::to_vec(&response).unwrap_or_default();
        text.push(b'\n');
        Refused::Answer(text)
    };
    // A request this build cannot read, such as a kind from a newer
    // release, has no id to answer to: it fails as a transport error, as a
    // request the daemon cannot read does over `ssh`.
    let mut request: crate::protocol::RpcRequest = serde_json::from_slice(line)
        .map_err(|e| Refused::Unreadable(format!("not a request this devserial knows: {e}")))?;
    policy::confine(&mut request.payload, files).map_err(|reason| refuse(request.id, reason))?;
    serde_json::to_vec(&request).map_err(|e| refuse(request.id, e.to_string()))
}

/// Why a request does not reach the daemon.
enum Refused {
    /// An answer to the request, refusing it.
    Answer(Vec<u8>),
    /// The request could not be read; the reason goes to stderr.
    Unreadable(String),
}

/// Pass a request to the daemon and its answer back. Returns the exit status.
async fn answer(channel: &Channel<Msg>, shared: &Shared, request: &[u8]) -> u32 {
    match crate::remote::answer(&shared.client, request, false).await {
        Ok(answer) => {
            let _ = channel.data_bytes(answer).await;
            0
        }
        Err(e) => {
            let _ = channel
                .extended_data_bytes(1, format!("{e}\n").into_bytes())
                .await;
            1
        }
    }
}

/// Run the server process for the daemon at `socket`: the `ssh-server`
/// command, which the daemon starts.
///
/// # Errors
/// Returns a readable reason when the state cannot be read, the port cannot
/// be bound, or the daemon does not answer.
pub async fn run(socket: PathBuf, config: &crate::config::Config) -> Result<(), String> {
    let dir = keys::state_dir(&config.global.data_dir);
    let host_key = keys::host_key(&dir)?;
    let client = IpcClient::new(socket).with_timeout(Duration::from_secs(5));

    // The daemon starts this process before its own endpoint is up.
    let mut waited = Duration::ZERO;
    while !client.is_alive().await {
        if waited >= Duration::from_secs(30) {
            return Err("the daemon did not answer".to_string());
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
        waited += Duration::from_millis(200);
    }

    // Through a socket address where the bind is an IP address: joined as
    // text, an IPv6 address such as `::` gives `:::2222`, which is none.
    let address = config
        .ssh_server
        .bind
        .parse::<std::net::IpAddr>()
        .map_or_else(
            |_| format!("{}:{}", config.ssh_server.bind, config.ssh_server.port),
            |ip| std::net::SocketAddr::new(ip, config.ssh_server.port).to_string(),
        );
    let listener = TcpListener::bind(&address)
        .await
        .map_err(|e| format!("cannot listen on {address}: {e}"))?;
    tracing::info!(
        %address,
        host_key = %keys::fingerprint(host_key.public_key()),
        "SSH server listening"
    );

    let _lease =
        crate::ipc::LeaseKeeper::start(client.clone(), crate::protocol::LeaseKind::SshServer);
    let files = config.global.data_dir.join(policy::FILES_DIR);
    crate::paths::create_private_dir(&files)
        .map_err(|e| format!("cannot create {}: {e}", files.display()))?;
    let shared = Arc::new(Shared {
        dir,
        client: client.clone(),
        files,
    });
    serve(listener, host_key, shared, async move {
        tokio::select! {
            () = parent_gone() => {}
            () = daemon_gone(client) => {}
        }
    })
    .await
}

/// Resolves when stdin ends: the pipe from the daemon that started this
/// process is closed, because that daemon has ended.
async fn parent_gone() {
    use tokio::io::AsyncReadExt as _;
    let mut stdin = tokio::io::stdin();
    let mut buf = [0u8; 64];
    loop {
        match stdin.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
    }
    tracing::info!("the daemon that started the SSH server has ended, stopping it");
}

/// Resolves once the daemon has stopped answering for a while, so the server
/// ends with it rather than serving a daemon that is no longer there.
async fn daemon_gone(client: IpcClient) {
    let mut missed = 0u32;
    loop {
        tokio::time::sleep(Duration::from_secs(10)).await;
        if client.is_alive().await {
            missed = 0;
        } else {
            missed += 1;
            if missed >= 3 {
                tracing::info!("the daemon is gone, stopping the SSH server");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_address_cannot_take_every_place_before_logging_in() {
        let pending = Pending::default();
        let attacker: std::net::IpAddr = "192.0.2.7".parse().unwrap();
        let other: std::net::IpAddr = "192.0.2.8".parse().unwrap();
        let held: Vec<_> = (0..MAX_PENDING_PER_PEER)
            .map(|_| pending.take(attacker).expect("within the share"))
            .collect();
        assert!(pending.take(attacker).is_none(), "the share is used up");
        // Another address is not affected.
        let _other = pending.take(other).expect("another address");
        // A login or a closed connection gives the place back.
        drop(held);
        assert!(pending.take(attacker).is_some());
    }

    #[test]
    fn only_the_bridge_runs() {
        assert!(is_bridge_command(b"ipc-bridge"));
        assert!(is_bridge_command(b"devserial ipc-bridge"));
        assert!(is_bridge_command(
            b"/opt/homebrew/bin/devserial ipc-bridge\n"
        ));
        assert!(!is_bridge_command(b"sh -c 'devserial ipc-bridge'"));
        assert!(!is_bridge_command(b"devserial ipc-bridge; rm -rf /"));
        assert!(!is_bridge_command(b"ls"));
        assert!(!is_bridge_command(&[0xff, 0xfe]));
    }
}
