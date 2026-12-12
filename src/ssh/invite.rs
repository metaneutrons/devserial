// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Pairing a client with a daemon in one step, without SSH set up anywhere.
//!
//! `devserial remote invite` on the daemon's machine prints a link:
//!
//! ```text
//! devserial://bench.local:2222#fp=SHA256:<host key>&pair=<token>
//! ```
//!
//! (the format is in [`super::link`]).
//!
//! The link carries what each side needs to trust the other. The client
//! compares the daemon's host key with the fingerprint and refuses any other
//! key, so a link cannot be redirected to another machine. The daemon accepts
//! the client's key because it comes with the token, and adds it to the
//! allowed keys. The token is 128 random bits, works once and expires after
//! a few minutes, so it cannot be guessed in the time it is valid and is
//! worth nothing once used. That is why a plain random token does the job
//! here without a password-authenticated key exchange: nobody types it, it is
//! copied.
//!
//! The daemon keeps only a SHA-256 of each token, one file per token, and
//! removing that file is what uses it up: of two clients presenting the same
//! token, exactly one removal succeeds.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ring::rand::SecureRandom as _;

/// Bytes of randomness in a token.
const TOKEN_BYTES: usize = super::link::TOKEN_BYTES;

/// Directory of the pending tokens in the SSH state directory.
const PENDING_DIR: &str = "pairing";

/// How long an invitation is valid unless told otherwise.
pub const DEFAULT_VALIDITY: Duration = Duration::from_mins(10);

/// Create an invitation that lets one client in during `valid`. Returns the
/// token.
///
/// # Errors
/// Returns a readable reason when no randomness is available or the token
/// cannot be stored.
pub fn create(dir: &Path, valid: Duration) -> Result<String, String> {
    let mut bytes = [0u8; TOKEN_BYTES];
    ring::rand::SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "the system random generator failed".to_string())?;
    let token = hex(&bytes);

    let pending = dir.join(PENDING_DIR);
    crate::paths::create_private_dir(&pending)
        .map_err(|e| format!("cannot create {}: {e}", pending.display()))?;
    sweep(&pending);
    let expires = now_secs().saturating_add(valid.as_secs());
    std::fs::write(token_path(&pending, &token), expires.to_string())
        .map_err(|e| format!("cannot store the invitation: {e}"))?;
    Ok(token)
}

/// Use up a token. True when it was pending and not expired; false for any
/// other token, including one used a moment ago.
#[must_use]
pub fn consume(dir: &Path, token: &str) -> bool {
    redeem(dir, token).is_some()
}

/// [`consume`], returning when the invitation would have expired, so that
/// [`give_back`] can restore it if what it was spent on fails.
#[must_use]
pub fn redeem(dir: &Path, token: &str) -> Option<u64> {
    if !super::link::is_token(token) {
        return None;
    }
    let path = token_path(&dir.join(PENDING_DIR), token);
    let text = std::fs::read_to_string(&path).ok()?;
    // Whoever removes the file holds the token; a second client loses here.
    std::fs::remove_file(&path).ok()?;
    text.trim()
        .parse::<u64>()
        .ok()
        .filter(|expires| *expires > now_secs())
}

/// Put an invitation back that [`redeem`] took, with its old expiry.
pub fn give_back(dir: &Path, token: &str, expires: u64) {
    if !super::link::is_token(token) {
        return;
    }
    let path = token_path(&dir.join(PENDING_DIR), token);
    if let Err(e) = std::fs::write(&path, expires.to_string()) {
        tracing::warn!(error = %e, "could not restore an invitation");
    }
}

/// The file standing for a token: its SHA-256, so the directory listing does
/// not hold anything that would let somebody in.
fn token_path(pending: &Path, token: &str) -> PathBuf {
    let digest = ring::digest::digest(&ring::digest::SHA256, token.as_bytes());
    pending.join(hex(digest.as_ref()))
}

/// Remove expired invitations, so unused ones do not pile up.
fn sweep(pending: &Path) {
    let Ok(entries) = std::fs::read_dir(pending) else {
        return;
    };
    let now = now_secs();
    for entry in entries.flatten() {
        let expired = std::fs::read_to_string(entry.path())
            .ok()
            .and_then(|text| text.trim().parse::<u64>().ok())
            .is_none_or(|expires| expires <= now);
        if expired {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_invitation_given_back_works_again() {
        let dir = tempfile::tempdir().expect("dir");
        let token = create(dir.path(), DEFAULT_VALIDITY).expect("create");
        let expires = redeem(dir.path(), &token).expect("redeem");
        assert!(redeem(dir.path(), &token).is_none());
        give_back(dir.path(), &token, expires);
        assert!(consume(dir.path(), &token));
    }

    #[test]
    fn a_token_works_once() {
        let dir = tempfile::tempdir().expect("dir");
        let token = create(dir.path(), DEFAULT_VALIDITY).expect("create");
        assert!(super::super::link::is_token(&token));
        assert!(consume(dir.path(), &token));
        assert!(!consume(dir.path(), &token), "a token was accepted twice");
    }

    #[test]
    fn an_expired_or_unknown_token_lets_nobody_in() {
        let dir = tempfile::tempdir().expect("dir");
        let token = create(dir.path(), Duration::ZERO).expect("create");
        assert!(!consume(dir.path(), &token));
        assert!(!consume(dir.path(), &"0".repeat(32)));
        // Not a token, and above all not a path.
        assert!(!consume(dir.path(), "../../etc/passwd"));
    }

    #[test]
    fn expired_invitations_are_swept() {
        let dir = tempfile::tempdir().expect("dir");
        let _ = create(dir.path(), Duration::ZERO).expect("create");
        let kept = create(dir.path(), DEFAULT_VALIDITY).expect("create");
        let left: Vec<_> = std::fs::read_dir(dir.path().join(PENDING_DIR))
            .expect("dir")
            .collect();
        assert_eq!(left.len(), 1);
        assert!(consume(dir.path(), &kept));
    }

    #[test]
    fn the_token_is_not_stored_as_it_is() {
        let dir = tempfile::tempdir().expect("dir");
        let token = create(dir.path(), DEFAULT_VALIDITY).expect("create");
        let names: Vec<String> = std::fs::read_dir(dir.path().join(PENDING_DIR))
            .expect("dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert!(!names.iter().any(|name| name.contains(&token)));
    }
}
