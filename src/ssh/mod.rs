// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! The daemon's own SSH server, for machines without one, and the client
//! that reaches it.
//!
//! `--remote host` goes through the `ssh` of this machine to the SSH server of
//! the other one. Where that machine has no SSH server (Windows, mostly), its
//! daemon can listen itself (`[ssh_server] enabled = true`), and a client
//! reaches it as `devserial://host[:port]`. It is still SSH: the same
//! protocol, host keys and public keys, with devserial keeping its own
//! `known_hosts` and its own list of allowed keys, and offering nothing but
//! the devserial bridge.
//!
//! Getting two machines to know each other takes one step: `devserial remote
//! code` on the daemon's machine shows a code that the person types on the
//! other one (see the `pake` module), or `devserial remote invite` prints a
//! link with its host key and a one-time token, and the client uses the link
//! once (see [`link`] and the `invite` module). A key that is already set up can be allowed directly with
//! `devserial remote allow`.

pub mod link;

#[cfg(feature = "ssh")]
pub mod client;
#[cfg(feature = "ssh")]
pub mod invite;
#[cfg(feature = "ssh")]
pub mod keys;
#[cfg(feature = "ssh")]
pub mod pake;
#[cfg(feature = "ssh")]
pub mod policy;
#[cfg(feature = "ssh")]
pub mod server;

/// The server and the client together, over a real TCP connection, against
/// a daemon of the test's own.
#[cfg(all(test, feature = "ssh"))]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use super::client::{ClientOptions, exchange_with, forget};
    use super::keys::{self, ClientKeyStore};
    use super::{invite, link, server};
    use crate::ipc::{IpcClient, IpcServer};
    use crate::protocol::{RequestPayload, ResponsePayload, RpcRequest, RpcResponse};
    use crate::remote::RemoteTarget;

    struct Bench {
        dir: tempfile::TempDir,
        port: u16,
        fingerprint: String,
        stop: tokio::sync::broadcast::Sender<()>,
    }

    impl Bench {
        fn state(&self) -> std::path::PathBuf {
            keys::state_dir(self.dir.path())
        }

        fn target(&self, fragment: Option<&str>) -> RemoteTarget {
            let mut spec = format!("devserial://127.0.0.1:{}", self.port);
            if let Some(fragment) = fragment {
                spec.push('#');
                spec.push_str(fragment);
            }
            RemoteTarget::parse(&spec, None).expect("target")
        }

        fn invitation(&self) -> RemoteTarget {
            let token = invite::create(&self.state(), invite::DEFAULT_VALIDITY).expect("invite");
            let link = link::link("127.0.0.1", self.port, &self.fingerprint, Some(&token));
            RemoteTarget::parse(&link, None).expect("link")
        }
    }

    async fn bench() -> Bench {
        let dir = tempfile::tempdir().expect("dir");
        let endpoint = dir.path().join("d.sock");
        let mut config = crate::config::Config::default();
        config.global.data_dir = dir.path().to_path_buf();
        config.global.archive_dir = dir.path().join("archive");
        let engine = crate::engine::CommandEngine::new(
            crate::port_manager::PortManagerHandle::new(),
            Arc::new(Mutex::new(
                crate::state::StateDb::open_memory().expect("state"),
            )),
            Arc::new(config),
        );
        let daemon = IpcServer::new(engine, endpoint.clone(), dir.path().join("d.pid"));
        let (stop, stopped) = tokio::sync::broadcast::channel::<()>(1);
        tokio::spawn(async move {
            let _ = daemon.run(stopped).await;
        });
        let client = IpcClient::new(endpoint).with_timeout(Duration::from_secs(5));
        while !client.is_alive().await {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let state = keys::state_dir(dir.path());
        let host_key = keys::host_key(&state).expect("host key");
        let fingerprint = keys::fingerprint(host_key.public_key());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let files = dir.path().join(super::policy::FILES_DIR);
        let shared = Arc::new(server::Shared {
            dir: state,
            client,
            files,
        });
        let mut until = stop.subscribe();
        tokio::spawn(async move {
            let _ = server::serve(listener, host_key, shared, async move {
                let _ = until.recv().await;
            })
            .await;
        });
        Bench {
            dir,
            port,
            fingerprint,
            stop,
        }
    }

    /// A client machine: its own state, its own key, nothing from `~/.ssh`
    /// or an agent.
    fn machine(dir: &tempfile::TempDir, name: &str) -> ClientOptions {
        let state = dir.path().join(name);
        ClientOptions {
            store: ClientKeyStore::file_only(state.clone()),
            dir: state,
            agent: false,
            ssh_dir: None,
        }
    }

    async fn ping(target: &RemoteTarget, options: &ClientOptions) -> Result<(), String> {
        let mut line = serde_json::to_vec(&RpcRequest {
            id: 7,
            payload: RequestPayload::Ping,
        })
        .expect("encode");
        line.push(b'\n');
        let answer = exchange_with(target, &line, options).await?;
        let response: RpcResponse = serde_json::from_slice(&answer).expect("decode");
        assert_eq!(response.id, 7);
        match response.result {
            Ok(ResponsePayload::Pong) => Ok(()),
            other => Err(format!("unexpected answer {other:?}")),
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_typed_code_pairs_a_machine_and_wrong_codes_use_it_up() {
        let bench = bench().await;
        let clients = tempfile::tempdir().expect("dir");
        let tablet = machine(&clients, "tablet");
        let other = machine(&clients, "other");
        let plain = bench.target(None);

        // No code pending: nothing to pair with.
        let refused = super::client::pair_by_code(&plain, "123456", &tablet)
            .await
            .expect_err("no code");
        assert!(refused.contains("no pairing code pending"), "{refused}");

        // The right code pairs, records the host key and allows the key.
        let code =
            super::pake::create(&bench.state(), super::pake::DEFAULT_VALIDITY).expect("code");
        let host = super::client::pair_by_code(&plain, &super::pake::display(&code), &tablet)
            .await
            .expect("paired");
        assert_eq!(host, bench.fingerprint);
        assert_eq!(keys::allowed_keys(&bench.state()).expect("keys").len(), 1);
        ping(&plain, &tablet).await.expect("known from now on");

        // The code is used up.
        let refused = super::client::pair_by_code(&plain, &code, &other)
            .await
            .expect_err("used code");
        assert!(refused.contains("no pairing code pending"), "{refused}");

        // Wrong codes end a code after its tries, and record nothing.
        let code =
            super::pake::create(&bench.state(), super::pake::DEFAULT_VALIDITY).expect("code");
        let wrong = if code == "000000" { "000001" } else { "000000" };
        for _ in 0..super::pake::MAX_TRIES {
            let refused = super::client::pair_by_code(&plain, wrong, &other)
                .await
                .expect_err("wrong code");
            assert!(refused.contains("did not accept the code"), "{refused}");
        }
        let refused = super::client::pair_by_code(&plain, &code, &other)
            .await
            .expect_err("the code is gone");
        assert!(refused.contains("no pairing code pending"), "{refused}");
        assert_eq!(keys::allowed_keys(&bench.state()).expect("keys").len(), 1);
        assert!(
            !keys::known_hosts_path(&other.dir).exists()
                || std::fs::read_to_string(keys::known_hosts_path(&other.dir))
                    .expect("read")
                    .is_empty(),
            "a refused pairing recorded the host"
        );

        let _ = bench.stop.send(());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_pairs_a_machine_once_and_only_known_keys_get_in() {
        let bench = bench().await;
        let clients = tempfile::tempdir().expect("dir");
        let laptop = machine(&clients, "laptop");
        let other = machine(&clients, "other");

        // Unknown host, no link: refused before logging in.
        let plain = bench.target(None);
        let refused = ping(&plain, &laptop).await.expect_err("an unknown host");
        assert!(refused.contains("not known yet"), "{refused}");

        // The invitation pairs the laptop, and records both sides.
        let invitation = bench.invitation();
        ping(&invitation, &laptop).await.expect("paired");
        assert_eq!(keys::allowed_keys(&bench.state()).expect("keys").len(), 1);
        forget(&plain, &laptop);
        ping(&plain, &laptop).await.expect("known from now on");

        // The same invitation does nothing for a second machine. That one
        // still learns the host key from the fingerprint in the link.
        let refused = ping(&invitation, &other).await.expect_err("a used token");
        assert!(refused.contains("refused the invitation"), "{refused}");
        let refused = ping(&plain, &other).await.expect_err("not allowed");
        assert!(
            refused.contains("allows none of this machine's keys"),
            "{refused}"
        );

        // Allowing its key by hand lets it in.
        let key = other
            .store
            .load()
            .expect("load")
            .expect("made while pairing");
        keys::allow(&bench.state(), &[key.public_key().clone()]).expect("allow");
        ping(&plain, &other).await.expect("allowed");

        // A revoked key gets no new connection.
        keys::revoke(&bench.state(), &keys::fingerprint(key.public_key())).expect("revoke");
        forget(&plain, &other);
        assert!(ping(&plain, &other).await.is_err());

        let _ = bench.stop.send(());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn requests_that_start_together_share_one_pairing() {
        let bench = bench().await;
        let clients = tempfile::tempdir().expect("dir");
        let laptop = machine(&clients, "laptop");
        let invitation = bench.invitation();
        let (a, b, c) = tokio::join!(
            ping(&invitation, &laptop),
            ping(&invitation, &laptop),
            ping(&invitation, &laptop)
        );
        a.expect("first");
        b.expect("second");
        c.expect("third");
        assert_eq!(keys::allowed_keys(&bench.state()).expect("keys").len(), 1);
        let _ = bench.stop.send(());
    }

    /// A client that trusts any host key, to talk to the server directly.
    struct Blind;

    #[allow(clippy::unused_async_trait_impl)]
    impl russh::client::Handler for Blind {
        type Error = russh::Error;

        async fn check_server_key(
            &mut self,
            _key: &russh::keys::PublicKeyOrCertificate,
        ) -> Result<bool, Self::Error> {
            Ok(true)
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_channel_that_never_asks_for_the_bridge_gets_no_answer() {
        let bench = bench().await;
        let key = keys::generate("raw@bench").expect("key");
        keys::allow(&bench.state(), &[key.public_key().clone()]).expect("allow");
        let config = Arc::new(russh::client::Config::default());
        let mut handle = russh::client::connect(config, ("127.0.0.1", bench.port), Blind)
            .await
            .expect("connect");
        let logged_in = handle
            .authenticate_publickey(
                "devserial",
                russh::keys::PrivateKeyWithHashAlg::new(Arc::new(key), None),
            )
            .await
            .expect("auth");
        assert!(logged_in.success());

        let request = b"{\"id\":1,\"payload\":{\"action\":\"Ping\"}}\n".to_vec();
        // Data without any exec request.
        let silent = handle.channel_open_session().await.expect("channel");
        silent.data_bytes(request.clone()).await.expect("data");
        silent.eof().await.expect("eof");
        // A refused command followed by the request.
        let refused = handle.channel_open_session().await.expect("channel");
        refused.exec(false, "ls").await.expect("exec");
        refused.data_bytes(request).await.expect("data");
        refused.eof().await.expect("eof");

        for mut channel in [silent, refused] {
            let answered = tokio::time::timeout(Duration::from_secs(2), async {
                while let Some(message) = channel.wait().await {
                    if matches!(message, russh::ChannelMsg::Data { .. }) {
                        return true;
                    }
                }
                false
            })
            .await
            .unwrap_or(false);
            assert!(
                !answered,
                "the daemon answered a channel without the bridge"
            );
        }
        let _ = bench.stop.send(());
    }

    /// Send a payload through the built-in server as a paired machine, and
    /// return the daemon's (or the server's) answer.
    async fn ask(
        target: &RemoteTarget,
        options: &ClientOptions,
        payload: RequestPayload,
    ) -> Result<ResponsePayload, String> {
        let mut line = serde_json::to_vec(&RpcRequest { id: 9, payload }).expect("encode");
        line.push(b'\n');
        let answer = exchange_with(target, &line, options).await?;
        let response: RpcResponse = serde_json::from_slice(&answer).expect("decode");
        response.result
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_paired_key_reaches_files_only_in_their_directory() {
        let bench = bench().await;
        let clients = tempfile::tempdir().expect("dir");
        let laptop = machine(&clients, "laptop");
        ping(&bench.invitation(), &laptop).await.expect("paired");
        let plain = bench.target(None);

        let outside = clients.path().join("stolen.txt");
        let refused = ask(
            &plain,
            &laptop,
            RequestPayload::Export {
                port: "/dev/ttyTEST".to_string(),
                output_path: outside.display().to_string(),
                file_format: None,
                start_line: None,
                end_line: None,
            },
        )
        .await
        .expect_err("an absolute path");
        assert!(refused.contains("plain name"), "{refused}");
        assert!(!outside.exists());
        let _ = bench.stop.send(());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_silent_peer_loses_its_place_at_the_login_deadline() {
        use tokio::io::AsyncReadExt as _;
        let bench = bench().await;
        let mut silent = tokio::net::TcpStream::connect(("127.0.0.1", bench.port))
            .await
            .expect("connect");
        // The server greets first; after that this peer says nothing.
        let mut buf = [0u8; 256];
        let closed = tokio::time::timeout(Duration::from_secs(6), async {
            loop {
                match silent.read(&mut buf).await {
                    Ok(0) | Err(_) => return true,
                    Ok(_) => {}
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(closed, "a peer that never started SSH kept its place");
        let _ = bench.stop.send(());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_made_on_a_parked_runtime_still_serves_others() {
        let bench = bench().await;
        let clients = tempfile::tempdir().expect("dir");
        let laptop = machine(&clients, "laptop");
        let invitation = bench.invitation();
        // Pair from a runtime that is then left alone, as the lease thread's
        // runtime is between renewals.
        let (paired_tx, paired_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let (link, options) = (invitation.clone(), laptop.clone());
        let parked = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            paired_tx
                .send(runtime.block_on(ping(&link, &options)))
                .expect("send");
            let _ = release_rx.recv();
            drop(runtime);
        });
        tokio::task::spawn_blocking(move || paired_rx.recv().expect("recv"))
            .await
            .expect("join")
            .expect("paired");
        let answered =
            tokio::time::timeout(Duration::from_secs(5), ping(&bench.target(None), &laptop)).await;
        let _ = release_tx.send(());
        parked.join().expect("thread");
        answered
            .expect("a request waited on the parked runtime")
            .expect("ping");
        let _ = bench.stop.send(());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_given_up_by_its_caller_lets_go_of_the_connection() {
        use tokio::io::AsyncReadExt as _;
        // A peer that accepts and then says nothing, so the request waits.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let clients = tempfile::tempdir().expect("dir");
        let laptop = machine(&clients, "laptop");
        let target =
            RemoteTarget::parse(&format!("devserial://127.0.0.1:{port}"), None).expect("target");
        let request = tokio::spawn(async move {
            let _ = tokio::time::timeout(
                Duration::from_millis(300),
                exchange_with(&target, b"{}\n", &laptop),
            )
            .await;
        });
        let (mut peer, _) = listener.accept().await.expect("accept");
        request.await.expect("join");
        // The work stops with the caller, and the connection closes long
        // before the 10 seconds the client would give the handshake.
        let mut buf = [0u8; 256];
        let closed = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match peer.read(&mut buf).await {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
            }
        })
        .await;
        assert!(
            closed.is_ok(),
            "the request went on after its caller gave up"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_link_for_another_machine_sends_nothing() {
        let bench = bench().await;
        let clients = tempfile::tempdir().expect("dir");
        let laptop = machine(&clients, "laptop");
        let token = invite::create(&bench.state(), invite::DEFAULT_VALIDITY).expect("invite");
        let forged = format!("fp=SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU&pair={token}");
        let refused = ping(&bench.target(Some(&forged)), &laptop)
            .await
            .expect_err("another host key");
        assert!(refused.contains("but the link names"), "{refused}");
        // The token was never presented, so it still works.
        assert!(invite::consume(&bench.state(), &token));
        let _ = bench.stop.send(());
    }
}
