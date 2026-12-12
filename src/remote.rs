// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Reaching a daemon on another machine over SSH.
//!
//! The daemon owns the serial ports of the machine it runs on, so a device
//! plugged into another computer needs that computer's daemon. Instead of a
//! network listener of its own, devserial borrows the one the machine already
//! has: every request becomes one `ssh host devserial ipc-bridge`, and the
//! bridge hands it to the daemon there over that daemon's local socket. SSH
//! does the authentication and the encryption, and its connection sharing
//! keeps a request at a few milliseconds once the first one has logged in.
//!
//! A client in this mode never starts a daemon on its own machine. A broken
//! connection is an error that names the host, not a quiet switch to the local
//! ports, which would send commands meant for one device to another.

#[cfg(unix)]
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

use crate::protocol::{RequestPayload, RpcRequest, RpcResponse};

/// Environment variable naming the SSH destination, as `--remote` does.
pub const ENV_REMOTE: &str = "DEVSERIAL_REMOTE";
/// Environment variable naming the program to run on the remote machine.
pub const ENV_REMOTE_PROGRAM: &str = "DEVSERIAL_REMOTE_PROGRAM";

/// How long an idle shared SSH connection stays open after the last request.
#[cfg(unix)]
const CONTROL_PERSIST: Duration = Duration::from_secs(120);

/// Largest response the bridge passes on, matching the daemon's own limit.
const MAX_FRAME_BYTES: usize = 64 * 1024 * 1024;

/// A daemon on another machine, reached through `ssh`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTarget {
    destination: String,
    port: Option<u16>,
    program: String,
    /// Refuse a host whose key is not already known, whatever the user's
    /// `~/.ssh/config` says. Set for a target found through discovery.
    strict_host_keys: bool,
}

impl RemoteTarget {
    /// Parse a destination: `host`, `user@host`, or `ssh://[user@]host[:port]`.
    ///
    /// A plain destination is handed to `ssh` as it stands, so a `Host` alias
    /// from `~/.ssh/config` works. `program` is the devserial binary on the
    /// remote machine; `None` means `devserial` from the remote `PATH`.
    ///
    /// # Errors
    /// Returns a readable reason for an empty destination, a port that is not
    /// a number, or one that would be read by `ssh` as an option.
    pub fn parse(spec: &str, program: Option<String>) -> Result<Self, String> {
        let spec = spec.trim();
        let (destination, port) = match spec.strip_prefix("ssh://") {
            Some(rest) => {
                let rest = rest.trim_end_matches('/');
                // An IPv6 literal is written in brackets, so a colon inside
                // them is not a port separator.
                let (host, port) = match rest.strip_prefix('[') {
                    Some(bracketed) => {
                        let (host, after) = bracketed
                            .split_once(']')
                            .ok_or_else(|| format!("unclosed `[` in {spec}"))?;
                        (host, after.strip_prefix(':'))
                    }
                    None => match rest.split_once('@') {
                        Some((user, host)) => match host.rsplit_once(':') {
                            Some((h, p)) => (&rest[..=user.len() + h.len()], Some(p)),
                            None => (rest, None),
                        },
                        None => match rest.rsplit_once(':') {
                            Some((h, p)) => (h, Some(p)),
                            None => (rest, None),
                        },
                    },
                };
                let port = port
                    .map(|p| {
                        p.parse::<u16>()
                            .map_err(|_| format!("`{p}` in {spec} is not a port number"))
                    })
                    .transpose()?;
                (host.to_string(), port)
            }
            None => (spec.to_string(), None),
        };
        if destination.is_empty() {
            return Err("the remote destination is empty".to_string());
        }
        if destination.starts_with('-') {
            return Err(format!(
                "`{destination}` would be read by ssh as an option, not a host"
            ));
        }
        let program = program
            .map(|p| p.trim().to_string())
            .filter(|p| !p.is_empty())
            .unwrap_or_else(|| "devserial".to_string());
        Ok(Self {
            destination,
            port,
            program,
            strict_host_keys: false,
        })
    }

    /// Only connect to a host whose key `ssh` already knows.
    ///
    /// A target taken from an mDNS announcement is a claim anyone on the
    /// segment can make. `BatchMode` already refuses to ask about an unknown
    /// key, but a user's configuration can say `StrictHostKeyChecking
    /// accept-new` or `no`, and then a forged announcement would be trusted on
    /// first sight. A command-line option outranks the configuration, so this
    /// one closes that path: the first connection to a discovered machine has
    /// to be made by hand, once, where the user sees the key.
    #[must_use]
    pub const fn with_strict_host_keys(mut self) -> Self {
        self.strict_host_keys = true;
        self
    }

    /// The SSH destination, as given to `ssh`.
    #[must_use]
    pub fn destination(&self) -> &str {
        &self.destination
    }

    /// The destination in the form [`Self::parse`] reads back.
    #[must_use]
    pub fn spec(&self) -> String {
        self.port.map_or_else(
            || self.destination.clone(),
            |port| {
                if self.destination.contains(':') && !self.destination.contains('@') {
                    format!("ssh://[{}]:{port}", self.destination)
                } else {
                    format!("ssh://{}:{port}", self.destination)
                }
            },
        )
    }

    /// The target from `--remote`, else from [`ENV_REMOTE`], or `None` for the
    /// local daemon. The program comes from [`ENV_REMOTE_PROGRAM`].
    ///
    /// # Errors
    /// Returns the parse error of whichever source named the destination.
    pub fn from_flag_or_env(flag: Option<&str>) -> Result<Option<Self>, String> {
        let spec = match flag {
            Some(spec) => spec.to_string(),
            None => match std::env::var(ENV_REMOTE) {
                Ok(spec) if !spec.trim().is_empty() => spec,
                _ => return Ok(None),
            },
        };
        let program = std::env::var(ENV_REMOTE_PROGRAM).ok();
        Self::parse(&spec, program).map(Some)
    }

    /// How the target appears in messages: `ssh host`.
    #[must_use]
    pub fn describe(&self) -> String {
        self.port.map_or_else(
            || format!("ssh {}", self.destination),
            |port| format!("ssh {}:{port}", self.destination),
        )
    }

    /// The `ssh` invocation for one request.
    ///
    /// `BatchMode` keeps a password prompt from hanging an MCP server that
    /// has no terminal to show it on: the key has to be in the agent or
    /// unencrypted. Connection sharing is switched on with a control socket
    /// of devserial's own, so a user's `~/.ssh/config` needs nothing for it;
    /// Windows' OpenSSH has no control sockets and connects every time.
    fn command(&self) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("ssh");
        cmd.arg("-T").args(["-o", "BatchMode=yes"]);
        if self.strict_host_keys {
            cmd.args(["-o", "StrictHostKeyChecking=yes"]);
        }
        #[cfg(unix)]
        {
            cmd.args(["-o", "ControlMaster=auto"])
                .args(["-o", "ControlPath=~/.ssh/devserial-%C"])
                .args([
                    "-o".to_string(),
                    format!("ControlPersist={}", CONTROL_PERSIST.as_secs()),
                ]);
        }
        if let Some(port) = self.port {
            cmd.arg("-p").arg(port.to_string());
        }
        cmd.arg("--")
            .arg(&self.destination)
            .arg(&self.program)
            .arg("ipc-bridge")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        cmd
    }

    /// Send one request to the remote daemon and return its response line.
    ///
    /// # Errors
    /// Returns a readable reason when `ssh` cannot be started, the connection
    /// or the remote program fails before answering, or the answer is too
    /// large. The reason carries what `ssh` or the bridge wrote to stderr.
    pub async fn exchange(&self, request: &RpcRequest) -> Result<Vec<u8>, String> {
        let mut child = self
            .command()
            .spawn()
            .map_err(|e| format!("cannot run ssh for {}: {e}", self.describe()))?;

        let mut line = serde_json::to_vec(request).map_err(|e| e.to_string())?;
        line.push(b'\n');
        let mut stdin = child.stdin.take().ok_or("ssh has no stdin")?;
        let stdout = child.stdout.take().ok_or("ssh has no stdout")?;
        let mut stderr = child.stderr.take().ok_or("ssh has no stderr")?;

        // A request that does not reach the bridge shows up as a missing
        // answer, with ssh's own reason on stderr, so a write error here is
        // not reported on its own.
        let _ = stdin.write_all(&line).await;
        let _ = stdin.flush().await;
        drop(stdin);

        let mut reader = BufReader::new(stdout).take(MAX_FRAME_BYTES as u64 + 1);
        let mut answer = Vec::new();
        let read = reader.read_until(b'\n', &mut answer).await;
        let mut err_text = String::new();
        let _ = stderr.read_to_string(&mut err_text).await;
        let status = child.wait().await.ok();

        if answer.len() > MAX_FRAME_BYTES {
            return Err(format!(
                "the answer from {} exceeds {MAX_FRAME_BYTES} bytes",
                self.describe()
            ));
        }
        if read.is_ok() && answer.ends_with(b"\n") {
            answer.pop();
            return Ok(answer);
        }

        let reason = err_text.trim();
        let reason = if reason.is_empty() {
            status.and_then(|s| s.code()).map_or_else(
                || "ssh ended without an answer".to_string(),
                |code| format!("ssh exited with status {code} and no answer"),
            )
        } else {
            reason.to_string()
        };
        Err(format!("no answer from {}: {reason}", self.describe()))
    }
}

/// Requests that go to whatever daemon is running and never start one.
///
/// A lease renewal or release keeps that rule over SSH too: otherwise a
/// window left open on one machine would bring back a daemon on another one
/// that stopped on purpose.
const fn starts_no_daemon(payload: &RequestPayload) -> bool {
    matches!(
        payload,
        RequestPayload::RenewLease { .. } | RequestPayload::ReleaseLease { .. }
    )
}

/// The remote half: read one request on stdin, answer it on stdout.
///
/// Runs on the machine with the device, started by `ssh`. It is an ordinary
/// local client of that machine's daemon and starts it when needed, the way
/// a CLI command there would.
///
/// # Errors
/// Returns an error if stdin carries no request or stdout cannot be written.
pub async fn run_bridge(client: crate::ipc::IpcClient) -> Result<(), String> {
    let mut input = BufReader::new(tokio::io::stdin()).take(MAX_FRAME_BYTES as u64 + 1);
    let mut line = Vec::new();
    input
        .read_until(b'\n', &mut line)
        .await
        .map_err(|e| format!("cannot read the request: {e}"))?;
    if line.is_empty() {
        return Err("no request on stdin".to_string());
    }
    let request: RpcRequest =
        serde_json::from_slice(line.trim_ascii()).map_err(|e| format!("malformed request: {e}"))?;

    // The bridge waits as long as the caller does: a flash or a long
    // `wait_ms` read would otherwise end at the default 30 seconds here
    // while the client on the other machine is still prepared to wait.
    let client = client.with_timeout(crate::engine::remote_timeout(&request.payload));
    let outcome = if starts_no_daemon(&request.payload) {
        client.send(request.payload).await
    } else {
        client.send_starting(request.payload).await
    };
    let response = RpcResponse {
        id: request.id,
        result: outcome.map_err(|e| e.to_string()),
    };

    let mut out = serde_json::to_vec(&response).map_err(|e| e.to_string())?;
    out.push(b'\n');
    let mut stdout = tokio::io::stdout();
    stdout
        .write_all(&out)
        .await
        .map_err(|e| format!("cannot write the answer: {e}"))?;
    stdout.flush().await.map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_destinations_pass_through() {
        let t = RemoteTarget::parse("macmini", None).expect("parse");
        assert_eq!(t.describe(), "ssh macmini");
        let t = RemoteTarget::parse("ci@build.lan", Some("/opt/homebrew/bin/devserial".into()))
            .expect("parse");
        assert_eq!(t.program, "/opt/homebrew/bin/devserial");
        assert_eq!(t.port, None);
    }

    #[test]
    fn ssh_urls_carry_a_port() {
        let t = RemoteTarget::parse("ssh://ci@build.lan:2222", None).expect("parse");
        assert_eq!(t.destination, "ci@build.lan");
        assert_eq!(t.port, Some(2222));
        let t = RemoteTarget::parse("ssh://build.lan/", None).expect("parse");
        assert_eq!((t.destination.as_str(), t.port), ("build.lan", None));
        let t = RemoteTarget::parse("ssh://[fe80::1]:22", None).expect("parse");
        assert_eq!((t.destination.as_str(), t.port), ("fe80::1", Some(22)));
        let t = RemoteTarget::parse("ssh://[fe80::1]", None).expect("parse");
        assert_eq!((t.destination.as_str(), t.port), ("fe80::1", None));
    }

    #[test]
    fn bad_destinations_are_refused() {
        assert!(RemoteTarget::parse("  ", None).is_err());
        assert!(RemoteTarget::parse("-oProxyCommand=x", None).is_err());
        assert!(RemoteTarget::parse("ssh://host:http", None).is_err());
    }

    #[test]
    fn an_empty_program_falls_back_to_the_default() {
        let t = RemoteTarget::parse("h", Some("  ".into())).expect("parse");
        assert_eq!(t.program, "devserial");
    }

    #[test]
    fn a_spec_reads_back_as_the_same_target() {
        for spec in [
            "macmini",
            "ci@build.lan",
            "ssh://build.lan:2222",
            "ssh://[fe80::1]:22",
        ] {
            let t = RemoteTarget::parse(spec, None).expect("parse");
            assert_eq!(RemoteTarget::parse(&t.spec(), None).expect("reparse"), t);
        }
    }

    #[test]
    fn a_discovered_target_never_trusts_an_unknown_key() {
        fn args(t: &RemoteTarget) -> Vec<String> {
            t.command()
                .as_std()
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect()
        }
        let plain = RemoteTarget::parse("bench", None).expect("parse");
        assert!(
            !args(&plain)
                .iter()
                .any(|a| a.starts_with("StrictHostKeyChecking"))
        );
        let strict = plain.with_strict_host_keys();
        let args = args(&strict);
        let at = args
            .iter()
            .position(|a| a == "StrictHostKeyChecking=yes")
            .expect("the option is passed");
        // Before the destination, where ssh reads options.
        assert!(at < args.iter().position(|a| a == "--").expect("separator"));
    }

    #[test]
    fn leases_never_start_a_daemon() {
        assert!(starts_no_daemon(&RequestPayload::ReleaseLease {
            client: "x".into()
        }));
        assert!(!starts_no_daemon(&RequestPayload::Ping));
    }
}
