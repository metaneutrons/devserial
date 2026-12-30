// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! TLS for the HTTP interface: loading the certificate, and serving over it.
//!
//! A bind that leaves the machine needs a token, and a token sent over plain
//! HTTP is a password every host on the path can read and replay. TLS is what
//! makes the token worth having there, which is why a network bind needs both.
//!
//! The certificate is loaded when the listener is enabled, not on the first
//! connection, so a wrong path or a key that belongs to another certificate is
//! the answer to `devserial rest --enable` rather than a silent failure later.
//! It is not reloaded: a renewed certificate takes a disable and an enable.

use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};

/// How long a client has to finish the handshake.
///
/// The handshake runs in the connection's own task, so a slow client holds
/// only itself up; the limit is what stops it holding a task forever.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// A certificate and key, read and checked against each other.
#[derive(Clone)]
pub(super) struct Tls {
    /// What every connection is handed to.
    pub(super) acceptor: tokio_rustls::TlsAcceptor,
    /// The certificate served, for the names it covers.
    pub(super) leaf: Arc<CertificateDer<'static>>,
}

/// Read the certificate chain and key, and build the server configuration.
///
/// Both paths have to be absolute: the daemon reads them, and its working
/// directory is whatever it was started in, which is rarely where the person
/// who wrote the path was standing.
///
/// # Errors
/// Returns a readable reason for a relative path, an unreadable or empty file,
/// or a key that does not belong to the certificate.
pub(super) fn load(cert: &std::path::Path, key: &std::path::Path) -> Result<Tls, String> {
    for (name, path) in [("tls_cert", cert), ("tls_key", key)] {
        if !path.is_absolute() {
            return Err(format!(
                "{name} '{}' is not an absolute path. The daemon reads it, and its working \
                 directory is not yours.",
                path.display()
            ));
        }
    }

    let chain = CertificateDer::pem_file_iter(cert)
        .and_then(Iterator::collect::<Result<Vec<_>, _>>)
        .map_err(|e| format!("cannot read the certificate {}: {e}", cert.display()))?;
    let Some(leaf) = chain.first().cloned() else {
        return Err(format!(
            "{} holds no PEM certificate (-----BEGIN CERTIFICATE-----).",
            cert.display()
        ));
    };
    let private = PrivateKeyDer::from_pem_file(key)
        .map_err(|e| format!("cannot read the private key {}: {e}", key.display()))?;

    let config = rustls::ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("cannot set up TLS: {e}"))?
        .with_no_client_auth()
        .with_single_cert(chain, private)
        .map_err(|e| {
            format!(
                "the key {} does not fit the certificate {}: {e}",
                key.display(),
                cert.display()
            )
        })?;

    Ok(Tls {
        acceptor: tokio_rustls::TlsAcceptor::from(Arc::new(config)),
        leaf: Arc::new(leaf),
    })
}

/// The cryptography TLS runs on: *ring*.
///
/// Named rather than taken from the process default, so the choice does not
/// depend on which other crate enabled which rustls feature.
///
/// rustls 0.23.48 deprecated this provider because it has no post-quantum key
/// exchange; its answer is aws-lc-rs, which needs cmake and NASM on every
/// release platform. I accept classical key exchange for a listener on a
/// local network instead, and the allow is the record of that choice.
#[allow(deprecated)]
pub(super) fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Whether the served certificate is valid for the name a request gives.
///
/// A browser that reached this listener through a rebound DNS name checks the
/// certificate against that name and stops, so a name the certificate covers
/// is one the client deliberately chose. That is what lets a TLS listener
/// accept its DNS name, where a plain one accepts addresses only.
pub(super) fn covers(leaf: &CertificateDer<'_>, name: &str) -> bool {
    let Ok(name) = rustls::pki_types::ServerName::try_from(name) else {
        return false;
    };
    rustls::server::ParsedCertificate::try_from(leaf)
        .is_ok_and(|parsed| rustls::client::verify_server_name(&parsed, &name).is_ok())
}

/// HTTPS connections served at once.
const MAX_CONNECTIONS: usize = 64;

/// Accept connections until told to stop, serving each over TLS.
///
/// The accept loop does nothing but accept. The handshake runs in a task per
/// connection, under a timeout, because one client that opens a socket and
/// says nothing would otherwise keep every other client waiting behind it.
///
/// The connection tasks live in a set owned by this future, so aborting it,
/// which is how the listener is stopped, ends them all with it.
pub(super) async fn serve(
    listener: tokio::net::TcpListener,
    acceptor: tokio_rustls::TlsAcceptor,
    router: axum::Router,
    shutdown: impl std::future::Future<Output = ()>,
) {
    let mut connections = tokio::task::JoinSet::new();
    let (closing, closed) = tokio::sync::watch::channel(());
    tokio::pin!(shutdown);

    loop {
        tokio::select! {
            () = &mut shutdown => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    // Every connection holds a task and a TLS session. With no
                    // bound, a peer that opens connections and never sends a
                    // request grows both until the process runs out of file
                    // descriptors, and then nobody gets in. One over the limit
                    // is closed at once; the token holders this listener is
                    // for need a handful.
                    if connections.len() >= MAX_CONNECTIONS {
                        tracing::info!(%peer, "refused an HTTPS connection: {MAX_CONNECTIONS} are open");
                        drop(stream);
                        continue;
                    }
                    connections.spawn(connection(
                        stream,
                        acceptor.clone(),
                        router.clone(),
                        closed.clone(),
                    ));
                }
                Err(error) => {
                    // Out of file descriptors, mostly. Trying again at once
                    // would spin on the same error.
                    tracing::debug!(%error, "accepting an HTTPS connection failed");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
        }
    }

    // Graceful: open connections finish the request they are on.
    closing.send_replace(());
    while connections.join_next().await.is_some() {}
}

/// One client, from handshake to hang-up.
async fn connection(
    stream: tokio::net::TcpStream,
    acceptor: tokio_rustls::TlsAcceptor,
    router: axum::Router,
    mut closing: tokio::sync::watch::Receiver<()>,
) {
    let stream = match tokio::time::timeout(HANDSHAKE_TIMEOUT, acceptor.accept(stream)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            tracing::debug!(%error, "a TLS handshake failed");
            return;
        }
        Err(_) => {
            tracing::debug!("a TLS handshake timed out");
            return;
        }
    };

    let service = hyper_util::service::TowerToHyperService::new(router);
    let served = hyper::server::conn::http1::Builder::new()
        .timer(hyper_util::rt::TokioTimer::new())
        .serve_connection(hyper_util::rt::TokioIo::new(stream), service);
    tokio::pin!(served);

    let outcome = tokio::select! {
        outcome = served.as_mut() => outcome,
        _ = closing.changed() => {
            served.as_mut().graceful_shutdown();
            served.await
        }
    };
    if let Err(error) = outcome {
        tracing::debug!(%error, "an HTTPS connection ended with an error");
    }
}

/// A self-signed certificate written to files, for tests.
///
/// Generated at run time so no key material sits in the repository.
#[cfg(test)]
pub mod testing {
    /// Certificate and key files, and the certificate for a client to trust.
    pub struct Pair {
        pub cert: std::path::PathBuf,
        pub key: std::path::PathBuf,
        pub der: rustls::pki_types::CertificateDer<'static>,
    }

    /// Write a certificate for `localhost`, `devserial.example` and 127.0.0.1.
    pub fn pair(dir: &std::path::Path, stem: &str) -> Pair {
        let generated = rcgen::generate_simple_self_signed(vec![
            "localhost".to_owned(),
            "devserial.example".to_owned(),
            "127.0.0.1".to_owned(),
        ])
        .expect("generating a certificate");
        let cert = dir.join(format!("{stem}.crt"));
        let key = dir.join(format!("{stem}.key"));
        std::fs::write(&cert, generated.cert.pem()).expect("writing the certificate");
        std::fs::write(&key, generated.signing_key.serialize_pem()).expect("writing the key");
        Pair {
            cert,
            key,
            der: generated.cert.der().clone(),
        }
    }
}
