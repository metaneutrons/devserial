// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Pairing by a short code that a person types, bound to the key exchange
//! with SPAKE2.
//!
//! A link from `devserial remote invite` carries the host key and 128 random
//! bits, and is copied, not typed. A phone or tablet that found a daemon on
//! the network has no link: the person reads a code of six digits off the
//! daemon's machine (`devserial remote code`) and types it in. Six digits are
//! about 20 bits. Sent as a token they could be tried out, and a client that
//! does not know the daemon's host key yet could be talking to anybody.
//!
//! So the code is never sent. Both sides run SPAKE2 (RFC 9382) with the code
//! as the password, inside the SSH connection (keyboard-interactive, user
//! [`USER`]). The daemon's host key fingerprint, as each side sees it, is one
//! of the identities, so a machine in the middle, which shows the client
//! another host key, ends up with keys that do not match on either side. Each
//! side then proves that it holds the same key with an HMAC over the host key
//! and the client key that is to be allowed:
//!
//! 1. The daemon sends its SPAKE2 message.
//! 2. The client sends its message, its public key and its proof.
//! 3. The daemon checks the proof. Wrong code: one try is used up. Right code:
//!    the client key is allowed, the code is used up, and the daemon sends its
//!    own proof.
//! 4. The client checks that proof. Only then does it record the host key,
//!    and logs in with its key as always.
//!
//! What an attacker gets is one guess per try, checked online by the daemon,
//! and [`MAX_TRIES`] tries per code before the code is gone: a chance of 3 in
//! a million. Watching the exchange teaches nothing about the code, SPAKE2 is
//! built for that.
//!
//! The daemon keeps the pending code in one file. A try takes the file away
//! while it runs, so tries do not overlap, and puts it back afterwards unless
//! the code was used or its tries are spent. A try abandoned halfway counts
//! for nothing: the attacker learns nothing from it.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::hmac;
use ring::rand::SecureRandom as _;
use spake2::{Ed25519Group, Identity, Password, Spake2};

/// The user name a client presents for pairing by code.
pub const USER: &str = "pair-code";

/// The keyboard-interactive submethod naming this protocol and its version.
pub const SUBMETHOD: &str = "devserial-spake2-v1";

/// Digits in a code.
pub const DIGITS: usize = 6;

/// Wrong codes a pending code survives. The next wrong one ends it.
pub const MAX_TRIES: u32 = 3;

/// How long a code is valid unless told otherwise.
pub const DEFAULT_VALIDITY: Duration = Duration::from_mins(5);

/// The longest a code may be valid. A code is read off a screen and typed in
/// right away; anything longer only gives a guesser more time.
pub const MAX_VALIDITY: Duration = Duration::from_hours(1);

/// The SPAKE2 identity of the client side.
const CLIENT_IDENTITY: &[u8] = b"devserial client";

/// Directory of the pending code in the SSH state directory. Not the one of
/// the invitations, which sweeps out whatever it cannot read.
const CODE_DIR: &str = "pairing-code";

/// File of the pending code in [`CODE_DIR`].
const CODE_FILE: &str = "code";

/// What the HMAC of each side covers besides the key, so neither proof can
/// stand in for the other.
const CLIENT_LABEL: &[u8] = b"devserial pairing v1: client proof";
const SERVER_LABEL: &[u8] = b"devserial pairing v1: daemon proof";

/// A code waiting to be typed in on another machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pending {
    code: String,
    expires: u64,
    failures: u32,
}

/// Make a new code, replacing any pending one. Returns the code.
///
/// # Errors
/// Returns a readable reason when no randomness is available or the code
/// cannot be stored.
pub fn create(dir: &Path, valid: Duration) -> Result<String, String> {
    let code = random_code()?;
    let pending = Pending {
        code: code.clone(),
        expires: now_secs().saturating_add(valid.as_secs()),
        failures: 0,
    };
    let pairing = pairing_dir(dir);
    crate::paths::create_private_dir(&pairing)
        .map_err(|e| format!("cannot create {}: {e}", pairing.display()))?;
    // A try that holds the old code must not bring it back over this one.
    let _ = std::fs::remove_file(taken_path(dir));
    store(dir, &pending).map_err(|e| format!("cannot store the code: {e}"))?;
    Ok(code)
}

/// Withdraw the pending code, if there is one, also when a try holds it at
/// this moment: the marker goes too, so that try cannot put the code back.
pub fn withdraw(dir: &Path) {
    let _ = std::fs::remove_file(code_path(dir));
    let _ = std::fs::remove_file(taken_path(dir));
}

/// The marker a try leaves while it holds the code. A code is only put back
/// while its marker is there, so a code that was withdrawn or replaced during
/// the try stays withdrawn or replaced.
fn taken_path(dir: &Path) -> std::path::PathBuf {
    let mut path = code_path(dir).into_os_string();
    path.push(".taken");
    path.into()
}

/// Take the pending code for one try. Nobody else can try while it is out.
/// `None` when there is none, or it has expired.
#[must_use]
pub fn take(dir: &Path) -> Option<Pending> {
    let path = code_path(dir);
    let text = std::fs::read_to_string(&path).ok()?;
    // Whoever moves the file away holds the code; a second try loses here.
    std::fs::rename(&path, taken_path(dir)).ok()?;
    let pending = parse(&text)?;
    (pending.expires > now_secs()).then_some(pending)
}

/// Put a code back after a try that neither used it nor got it wrong.
pub fn give_back(dir: &Path, pending: &Pending) {
    let taken = taken_path(dir);
    // No marker: the code was withdrawn or replaced while this try held it.
    // A code in place: a new one was made. Either way this one is over.
    let still_ours = taken.exists() && !code_path(dir).exists();
    if still_ours
        && pending.expires > now_secs()
        && let Err(e) = store(dir, pending)
    {
        tracing::warn!(error = %e, "could not restore the pairing code");
    }
    let _ = std::fs::remove_file(taken);
}

/// Count a wrong try. Returns the tries left; at none, the code is gone.
#[must_use]
pub fn fail(dir: &Path, mut pending: Pending) -> u32 {
    pending.failures += 1;
    let left = MAX_TRIES.saturating_sub(pending.failures);
    if left > 0 {
        give_back(dir, &pending);
    }
    left
}

/// The code as a person may have typed it, reduced to its digits: spaces and
/// dashes are fine, anything else is not a code.
#[must_use]
pub fn normalize(typed: &str) -> Option<String> {
    let digits: String = typed
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .collect();
    (digits.len() == DIGITS && digits.bytes().all(|b| b.is_ascii_digit())).then_some(digits)
}

/// The code grouped for reading: `123 456`.
#[must_use]
pub fn display(code: &str) -> String {
    let (head, tail) = code.split_at(code.len() / 2);
    format!("{head} {tail}")
}

/// The daemon's side of one exchange, between sending its message and
/// checking the client's proof.
pub struct Daemon {
    spake: Spake2<Ed25519Group>,
    host: String,
    pending: Pending,
}

/// What the daemon concluded from the client's answer.
pub enum Verdict {
    /// The proof holds. Allow `client_key`, then send `proof`.
    Right {
        /// The client key to allow, an OpenSSH public key line.
        client_key: String,
        /// The daemon's proof, for the client.
        proof: Vec<u8>,
        /// The code, used up once the key is recorded; given back if that
        /// fails.
        pending: Pending,
    },
    /// The proof does not hold: wrong code, or not the host key the client
    /// saw. Count it with [`fail`].
    Wrong(Pending),
    /// The answer does not have the shape of one. Nothing was tried.
    Malformed(Pending),
}

impl Daemon {
    /// Start with a pending code. `host` is this daemon's host key
    /// fingerprint. Returns the message for the client.
    #[must_use]
    pub fn start(pending: Pending, host: &str) -> (Self, Vec<u8>) {
        let (spake, message) = Spake2::<Ed25519Group>::start_b(
            &Password::new(pending.code.as_bytes()),
            &Identity::new(CLIENT_IDENTITY),
            &Identity::new(host.as_bytes()),
        );
        (
            Self {
                spake,
                host: host.to_string(),
                pending,
            },
            message,
        )
    }

    /// Give up without an answer from the client, handing the code back.
    #[must_use]
    pub fn abandon(self) -> Pending {
        self.pending
    }

    /// Check the client's message and proof for `client_key`.
    #[must_use]
    pub fn finish(self, message: &[u8], client_key: &str, proof: &[u8]) -> Verdict {
        let Self {
            spake,
            host,
            pending,
        } = self;
        if client_key.is_empty() || client_key.len() > 4096 || client_key.contains('\n') {
            return Verdict::Malformed(pending);
        }
        let Ok(key) = spake.finish(message) else {
            return Verdict::Malformed(pending);
        };
        let key = hmac::Key::new(hmac::HMAC_SHA256, &key);
        let client = transcript(CLIENT_LABEL, &host, client_key);
        if hmac::verify(&key, &client, proof).is_err() {
            return Verdict::Wrong(pending);
        }
        let proof = hmac::sign(&key, &transcript(SERVER_LABEL, &host, client_key));
        Verdict::Right {
            client_key: client_key.to_string(),
            proof: proof.as_ref().to_vec(),
            pending,
        }
    }
}

/// The client's side of one exchange.
pub struct Client {
    spake: Spake2<Ed25519Group>,
    host: String,
}

/// What checks the daemon's proof, once the client has sent its own.
pub struct Check {
    key: hmac::Key,
    host: String,
    client_key: String,
}

impl Check {
    /// Whether the daemon proved that it knows the code and holds the host
    /// key the client saw.
    #[must_use]
    pub fn daemon_proved(&self, proof: &[u8]) -> bool {
        let expected = transcript(SERVER_LABEL, &self.host, &self.client_key);
        hmac::verify(&self.key, &expected, proof).is_ok()
    }
}

impl Client {
    /// Start with the typed code, for the daemon whose host key fingerprint
    /// is `host` as this client sees it. Returns the client's message.
    #[must_use]
    pub fn start(code: &str, host: &str) -> (Self, Vec<u8>) {
        let (spake, message) = Spake2::<Ed25519Group>::start_a(
            &Password::new(code.as_bytes()),
            &Identity::new(CLIENT_IDENTITY),
            &Identity::new(host.as_bytes()),
        );
        (
            Self {
                spake,
                host: host.to_string(),
            },
            message,
        )
    }

    /// Take the daemon's message and prove the key for `client_key`. Returns
    /// the proof and what checks the daemon's.
    ///
    /// # Errors
    /// Returns a readable reason for a daemon message that is not one.
    pub fn prove(self, message: &[u8], client_key: &str) -> Result<(Vec<u8>, Check), String> {
        let key = self
            .spake
            .finish(message)
            .map_err(|_| "the daemon sent no valid pairing message".to_string())?;
        let key = hmac::Key::new(hmac::HMAC_SHA256, &key);
        let proof = hmac::sign(&key, &transcript(CLIENT_LABEL, &self.host, client_key));
        Ok((
            proof.as_ref().to_vec(),
            Check {
                key,
                host: self.host,
                client_key: client_key.to_string(),
            },
        ))
    }
}

/// The covered text of a proof: label, host key fingerprint and client key,
/// each with its length, so no two different triples read the same.
fn transcript(label: &[u8], host: &str, client_key: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(label.len() + host.len() + client_key.len() + 16);
    for part in [label, host.as_bytes(), client_key.as_bytes()] {
        out.extend_from_slice(&u64::try_from(part.len()).unwrap_or(u64::MAX).to_be_bytes());
        out.extend_from_slice(part);
    }
    out
}

/// Six random digits, each value equally likely.
fn random_code() -> Result<String, String> {
    const RANGE: u32 = 1_000_000;
    // The largest multiple of RANGE below 2^32; values above it would make
    // the low codes more likely.
    const LIMIT: u32 = u32::MAX - (u32::MAX % RANGE);
    let rng = ring::rand::SystemRandom::new();
    loop {
        let mut bytes = [0u8; 4];
        rng.fill(&mut bytes)
            .map_err(|_| "the system random generator failed".to_string())?;
        let value = u32::from_be_bytes(bytes);
        if value < LIMIT {
            return Ok(format!("{:06}", value % RANGE));
        }
    }
}

fn pairing_dir(dir: &Path) -> PathBuf {
    dir.join(CODE_DIR)
}

fn code_path(dir: &Path) -> PathBuf {
    pairing_dir(dir).join(CODE_FILE)
}

fn store(dir: &Path, pending: &Pending) -> std::io::Result<()> {
    let path = code_path(dir);
    let staged = path.with_extension("new");
    std::fs::write(
        &staged,
        format!(
            "{} {} {}\n",
            pending.code, pending.expires, pending.failures
        ),
    )?;
    std::fs::rename(&staged, &path)
}

fn parse(text: &str) -> Option<Pending> {
    let mut parts = text.split_whitespace();
    let code = normalize(parts.next()?)?;
    let expires = parts.next()?.parse().ok()?;
    let failures = parts.next()?.parse().ok()?;
    (failures < MAX_TRIES).then_some(Pending {
        code,
        expires,
        failures,
    })
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOST: &str = "SHA256:host";
    const KEY: &str = "ssh-ed25519 AAAA client";

    fn pending(code: &str) -> Pending {
        Pending {
            code: code.to_string(),
            expires: now_secs() + 60,
            failures: 0,
        }
    }

    /// One exchange; the daemon's verdict, and whether the client accepts
    /// the daemon's proof when there is one.
    fn exchange(
        daemon_code: &str,
        typed: &str,
        daemon_host: &str,
        seen_host: &str,
    ) -> (bool, bool) {
        let (daemon, daemon_message) = Daemon::start(pending(daemon_code), daemon_host);
        let (client, client_message) = Client::start(typed, seen_host);
        let (proof, check) = client.prove(&daemon_message, KEY).expect("prove");
        match daemon.finish(&client_message, KEY, &proof) {
            Verdict::Right {
                client_key, proof, ..
            } => {
                assert_eq!(client_key, KEY);
                (true, check.daemon_proved(&proof))
            }
            Verdict::Wrong(_) | Verdict::Malformed(_) => (false, false),
        }
    }

    #[test]
    fn the_right_code_pairs_both_ways() {
        assert_eq!(exchange("123456", "123456", HOST, HOST), (true, true));
    }

    #[test]
    fn a_wrong_code_is_refused() {
        assert_eq!(exchange("123456", "123457", HOST, HOST), (false, false));
    }

    #[test]
    fn a_machine_in_the_middle_with_another_host_key_fails_even_with_the_code() {
        // The client saw the middle's host key, the daemon has its own.
        assert_eq!(
            exchange("123456", "123456", HOST, "SHA256:middle"),
            (false, false)
        );
    }

    #[test]
    fn the_proof_covers_the_client_key() {
        let (daemon, daemon_message) = Daemon::start(pending("123456"), HOST);
        let (client, client_message) = Client::start("123456", HOST);
        let (proof, _) = client.prove(&daemon_message, KEY).expect("prove");
        let swapped = daemon.finish(&client_message, "ssh-ed25519 BBBB other", &proof);
        assert!(matches!(swapped, Verdict::Wrong(_)));
    }

    #[test]
    fn a_proof_does_not_stand_in_for_the_other_side() {
        let (daemon, daemon_message) = Daemon::start(pending("123456"), HOST);
        let (client, client_message) = Client::start("123456", HOST);
        let (proof, check) = client.prove(&daemon_message, KEY).expect("prove");
        assert!(
            !check.daemon_proved(&proof),
            "the client's proof passed as the daemon's"
        );
        assert!(matches!(
            daemon.finish(&client_message, KEY, &proof),
            Verdict::Right { .. }
        ));
    }

    #[test]
    fn garbage_is_malformed_and_costs_no_try() {
        let (daemon, _) = Daemon::start(pending("123456"), HOST);
        assert!(matches!(
            daemon.finish(b"nonsense", KEY, b"x"),
            Verdict::Malformed(_)
        ));
        let (daemon, _) = Daemon::start(pending("123456"), HOST);
        let (_, message) = Client::start("123456", HOST);
        assert!(matches!(
            daemon.finish(&message, "two\nlines", b"x"),
            Verdict::Malformed(_)
        ));
    }

    #[test]
    fn codes_are_six_digits_and_typing_is_forgiving() {
        for _ in 0..200 {
            let code = random_code().expect("code");
            assert_eq!(normalize(&code).as_deref(), Some(code.as_str()));
        }
        assert_eq!(normalize(" 123-456 ").as_deref(), Some("123456"));
        assert_eq!(normalize("123 456").as_deref(), Some("123456"));
        assert_eq!(normalize("12345"), None);
        assert_eq!(normalize("12345a"), None);
        assert_eq!(normalize("1234567"), None);
        assert_eq!(display("012345"), "012 345");
    }

    #[test]
    fn a_code_is_tried_by_one_at_a_time_and_ends_after_its_tries() {
        let dir = tempfile::tempdir().expect("dir");
        let code = create(dir.path(), DEFAULT_VALIDITY).expect("create");
        let first = take(dir.path()).expect("pending");
        assert_eq!(first.code, code);
        assert!(take(dir.path()).is_none(), "two tries at once");
        give_back(dir.path(), &first);
        let mut left = MAX_TRIES;
        while left > 0 {
            let taken = take(dir.path()).expect("still pending");
            left = fail(dir.path(), taken);
        }
        assert!(take(dir.path()).is_none(), "the code survived its tries");
    }

    #[test]
    fn an_expired_or_withdrawn_code_is_none() {
        let dir = tempfile::tempdir().expect("dir");
        let _ = create(dir.path(), Duration::ZERO).expect("create");
        assert!(take(dir.path()).is_none());
        let _ = create(dir.path(), DEFAULT_VALIDITY).expect("create");
        withdraw(dir.path());
        assert!(take(dir.path()).is_none());
    }

    #[test]
    fn a_new_code_replaces_the_old_one() {
        let dir = tempfile::tempdir().expect("dir");
        let _ = create(dir.path(), DEFAULT_VALIDITY).expect("create");
        let second = create(dir.path(), DEFAULT_VALIDITY).expect("create");
        assert_eq!(take(dir.path()).expect("pending").code, second);
    }

    #[test]
    fn an_invitation_leaves_the_code_alone() {
        let dir = tempfile::tempdir().expect("dir");
        let code = create(dir.path(), DEFAULT_VALIDITY).expect("create");
        let _ = super::super::invite::create(dir.path(), DEFAULT_VALIDITY).expect("invite");
        assert_eq!(take(dir.path()).expect("pending").code, code);
    }
}
