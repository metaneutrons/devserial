// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! The `devserial://` link: a daemon reached through its own SSH server.
//!
//! `devserial://host[:port]` names the daemon. A link from `devserial remote
//! invite` adds what the client needs to trust it the first time, after `#`:
//! the host key as `fp=SHA256:…` and, for a pairing, a one-time token as
//! `pair=…`. Only the part before `#` names the target; the rest is used once
//! and never stored with it.
//!
//! This part is built into every binary, so one without the SSH client still
//! recognises such a target and says what it lacks.

/// The scheme of a target reached through the daemon's own SSH server.
pub const SCHEME: &str = "devserial://";

/// Bytes of randomness in a pairing token.
pub const TOKEN_BYTES: usize = 16;

/// What a link says about the daemon beyond its address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pairing {
    /// The daemon's host key, `SHA256:…`.
    pub fingerprint: String,
    /// A one-time token that lets this client's key in, if the link has one.
    pub token: Option<String>,
}

/// Whether text has the shape of a token, checked before it names a file.
#[must_use]
pub fn is_token(token: &str) -> bool {
    token.len() == TOKEN_BYTES * 2
        && token
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The link for a daemon at `host:port` with this host key and, for an
/// invitation, a token.
#[must_use]
pub fn link(host: &str, port: u16, fingerprint: &str, token: Option<&str>) -> String {
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    let mut link = format!("{SCHEME}{host}:{port}#fp={fingerprint}");
    if let Some(token) = token {
        link.push_str("&pair=");
        link.push_str(token);
    }
    link
}

/// Split the part after `#` of a link into what it says.
///
/// # Errors
/// Returns a readable reason for a fragment without a fingerprint, with a
/// malformed one, or with something devserial does not know.
pub fn parse_fragment(fragment: &str) -> Result<Pairing, String> {
    let mut fingerprint = None;
    let mut token = None;
    for part in fragment.split('&').filter(|part| !part.is_empty()) {
        match part.split_once('=') {
            Some(("fp", value)) => fingerprint = Some(value.to_string()),
            Some(("pair", value)) => token = Some(value.to_string()),
            _ => return Err(format!("`{part}` is not part of a devserial link")),
        }
    }
    let fingerprint = fingerprint.ok_or("the link names no host key (`#fp=SHA256:…`)")?;
    if !fingerprint.starts_with("SHA256:") || fingerprint.len() < 20 {
        return Err(format!("`{fingerprint}` is not a SHA256 fingerprint"));
    }
    if let Some(token) = &token
        && !is_token(token)
    {
        return Err("the pairing token in the link is malformed".to_string());
    }
    Ok(Pairing { fingerprint, token })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FP: &str = "SHA256:47DEQpj8HBSa+/TImW+5JCeuQeRkm5NMpJWZG3hSuFU";

    #[test]
    fn a_link_reads_back() {
        let token = "5a".repeat(16);
        let token = token.as_str();
        let text = link("bench.local", 2222, FP, Some(token));
        let fragment = text.split_once('#').expect("fragment").1;
        assert_eq!(
            parse_fragment(fragment).expect("parse"),
            Pairing {
                fingerprint: FP.to_string(),
                token: Some(token.to_string())
            }
        );
        assert!(link("fe80::1", 2222, FP, None).starts_with("devserial://[fe80::1]:2222#"));
    }

    #[test]
    fn a_link_without_a_host_key_or_with_noise_is_refused() {
        assert!(parse_fragment("pair=0123456789abcdef0123456789abcdef").is_err());
        assert!(parse_fragment("fp=MD5:aa").is_err());
        assert!(parse_fragment(&format!("fp={FP}&pair=short")).is_err());
        assert!(parse_fragment(&format!("fp={FP}&user=root")).is_err());
    }
}
