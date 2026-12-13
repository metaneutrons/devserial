// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Finding daemons on the local network, and being found.
//!
//! A daemon whose configuration says `[discovery] advertise = true` announces
//! `_devserial._tcp` over mDNS. The announcement is a hint and nothing more:
//! it names the machine and the port of its SSH server, and a client that
//! picks it up connects the way `--remote` always has, through `ssh host
//! devserial ipc-bridge`. The announcement opens no listener. A daemon that
//! runs its own SSH server (`[ssh_server]`) announces that one instead, as
//! transport `devserial`, and a client reaches it as `devserial://host:port`.
//!
//! # What an announcement carries
//!
//! The instance name (the host name unless configured), the devserial version
//! and the fact that the daemon is reached over SSH. Never a port name, a
//! device, a serial number or a path: those are what an observer on the
//! segment would most like to know, and a client learns them after it has
//! logged in, from the daemon itself.
//!
//! # Why a forged announcement does no harm
//!
//! Anyone on the segment can announce anything. A client that believed an
//! announcement would connect to whatever host it names, so the client does
//! not believe it: a discovered target is reached with
//! `StrictHostKeyChecking=yes`, which refuses a host whose key `ssh` does not
//! already know, whatever the user's own configuration says. A `devserial://`
//! target is held to the same rule by devserial's own client, which knows a
//! host only from a pairing link, a pairing by code or an earlier
//! connection. A forged entry
//! naming an unknown machine fails before a byte of devserial's protocol is
//! sent. A forged entry naming a known machine at another address meets that
//! machine's recorded key and fails the same way. What remains is that a
//! client offers its public key to a host it then refuses, which `ssh` does
//! for any typo, and a list in the window that can be cluttered, which is
//! capped at [`MAX_FOUND`] entries.

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

use crate::config::DiscoveryConfig;
use crate::remote::RemoteTarget;

/// The DNS-SD service type devserial announces and looks for.
pub const SERVICE_TYPE: &str = "_devserial._tcp.local.";

/// How long a search listens for answers unless told otherwise.
pub const DEFAULT_BROWSE_WINDOW: Duration = Duration::from_secs(3);

/// The most daemons one search keeps, so a flood of forged announcements
/// cannot grow the list without bound.
pub const MAX_FOUND: usize = 64;

/// TXT key for the devserial version.
const TXT_VERSION: &str = "version";
/// TXT key for how the daemon is reached.
const TXT_TRANSPORT: &str = "transport";
/// Reached through the SSH server of the machine.
const TRANSPORT_SSH: &str = "ssh";
/// Reached through the daemon's own SSH server.
const TRANSPORT_DEVSERIAL: &str = "devserial";

/// Longest instance name kept, the length of one DNS label.
const MAX_NAME_CHARS: usize = 63;
/// Longest version string kept.
const MAX_VERSION_CHARS: usize = 32;

/// An announcement this daemon makes while it runs.
///
/// Dropping it says goodbye on the network, so other machines remove the entry
/// at once rather than when its record expires.
pub struct Advertisement {
    mdns: ServiceDaemon,
    fullname: String,
}

impl Advertisement {
    /// Start announcing this daemon. `own_server` is the port of the
    /// daemon's own SSH server when it runs one; that one is announced then,
    /// and the machine's SSH server otherwise.
    ///
    /// # Errors
    /// Returns a readable reason when the host name cannot be read, the mDNS
    /// responder cannot start, or the announcement is refused.
    pub fn start(config: &DiscoveryConfig, own_server: Option<u16>) -> Result<Self, String> {
        let host = local_host_label()
            .ok_or("the host name of this machine cannot be used in an mDNS name")?;
        let name = clean_name(if config.name.trim().is_empty() {
            &host
        } else {
            &config.name
        })
        .ok_or("the discovery name is empty after removing control characters")?;
        let (transport, port) = own_server.map_or((TRANSPORT_SSH, config.ssh_port), |port| {
            (TRANSPORT_DEVSERIAL, port)
        });
        if port == 0 {
            return Err("the announced SSH port cannot be 0".to_string());
        }

        let properties = [
            (TXT_VERSION, env!("CARGO_PKG_VERSION")),
            (TXT_TRANSPORT, transport),
        ];
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            &name,
            &format!("{host}.local."),
            (),
            port,
            &properties[..],
        )
        .map_err(|e| format!("cannot build the announcement: {e}"))?
        .enable_addr_auto();
        let fullname = info.get_fullname().to_string();

        let mdns = ServiceDaemon::new().map_err(|e| format!("cannot start mDNS: {e}"))?;
        mdns.register(info)
            .map_err(|e| format!("cannot announce {SERVICE_TYPE}: {e}"))?;
        tracing::info!(name = %name, host = %host, "announcing this daemon over mDNS");
        Ok(Self { mdns, fullname })
    }
}

impl Drop for Advertisement {
    fn drop(&mut self) {
        // The goodbye goes out from the responder's own thread, so wait a
        // moment for it before shutting that thread down.
        if let Ok(done) = self.mdns.unregister(&self.fullname) {
            let _ = done.recv_timeout(Duration::from_secs(1));
        }
        if let Ok(done) = self.mdns.shutdown() {
            let _ = done.recv_timeout(Duration::from_secs(1));
        }
    }
}

/// A daemon another machine announced.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Found {
    /// The name the daemon gave itself.
    pub name: String,
    /// The mDNS host name, without the trailing dot.
    pub host: String,
    /// Port of that machine's SSH server, or of the daemon's own.
    pub ssh_port: u16,
    /// Whether the port is the daemon's own SSH server.
    pub own_server: bool,
    /// The devserial version it reports.
    pub version: String,
    /// The addresses the announcement resolved to, for display.
    pub addresses: Vec<IpAddr>,
}

impl Found {
    /// Read an announcement, or `None` when it is not one devserial can use.
    ///
    /// Every field is untrusted text from the network. The host name in
    /// particular ends up as an argument to `ssh`, so it has to look like a
    /// host name and nothing else.
    #[must_use]
    pub fn from_announcement(
        fullname: &str,
        host: &str,
        port: u16,
        addresses: Vec<IpAddr>,
        property: impl Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        let own_server = match property(TXT_TRANSPORT).as_deref() {
            Some(TRANSPORT_SSH) => false,
            Some(TRANSPORT_DEVSERIAL) => true,
            _ => return None,
        };
        if port == 0 {
            return None;
        }
        let host = host.strip_suffix('.').unwrap_or(host);
        if !is_host_name(host) {
            return None;
        }
        let instance = fullname
            .strip_suffix(SERVICE_TYPE)
            .and_then(|name| name.strip_suffix('.'))
            .map(mdns_sd::instance_name_unescaped)?;
        let name = clean_name(&instance)?;
        let version = property(TXT_VERSION)
            .map(|v| clean_text(&v, MAX_VERSION_CHARS))
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "unknown".to_string());
        let mut addresses = addresses;
        addresses.sort();
        addresses.dedup();
        Some(Self {
            name,
            host: host.to_string(),
            ssh_port: port,
            own_server,
            version,
            addresses,
        })
    }

    /// The SSH destination as `--remote` takes it.
    #[must_use]
    pub fn destination(&self) -> String {
        if self.own_server {
            return format!(
                "{}{}:{}",
                crate::ssh::link::SCHEME,
                self.host,
                self.ssh_port
            );
        }
        if self.ssh_port == 22 {
            self.host.clone()
        } else {
            format!("ssh://{}:{}", self.host, self.ssh_port)
        }
    }

    /// The target to connect to, refusing a host key `ssh` does not know.
    ///
    /// # Errors
    /// Returns the parse error of the destination, which a host name that
    /// passed [`Self::from_announcement`] does not produce.
    pub fn target(&self) -> Result<RemoteTarget, String> {
        let program = std::env::var(crate::remote::ENV_REMOTE_PROGRAM).ok();
        RemoteTarget::parse(&self.destination(), program).map(RemoteTarget::with_strict_host_keys)
    }
}

/// Listen for announcements for `window` and return what answered.
///
/// # Errors
/// Returns a readable reason when the mDNS responder cannot start.
pub fn browse(window: Duration) -> Result<Vec<Found>, String> {
    let mdns = ServiceDaemon::new().map_err(|e| format!("cannot start mDNS: {e}"))?;
    let events = mdns
        .browse(SERVICE_TYPE)
        .map_err(|e| format!("cannot search for {SERVICE_TYPE}: {e}"))?;

    let deadline = Instant::now() + window;
    let mut found: BTreeMap<String, Found> = BTreeMap::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        match events.recv_timeout(left) {
            Ok(ServiceEvent::ServiceResolved(service)) => {
                let addresses = service
                    .get_addresses()
                    .iter()
                    .map(mdns_sd::ScopedIp::to_ip_addr)
                    .collect();
                let entry = Found::from_announcement(
                    service.get_fullname(),
                    service.get_hostname(),
                    service.get_port(),
                    addresses,
                    |key| service.get_property_val_str(key).map(str::to_string),
                );
                if let Some(entry) = entry
                    && (found.len() < MAX_FOUND || found.contains_key(service.get_fullname()))
                {
                    found.insert(service.get_fullname().to_string(), entry);
                }
            }
            Ok(ServiceEvent::ServiceRemoved(_, fullname)) => {
                found.remove(&fullname);
            }
            Ok(_) => {}
            Err(_) => break,
        }
    }
    let _ = mdns.stop_browse(SERVICE_TYPE);
    if let Ok(done) = mdns.shutdown() {
        let _ = done.recv_timeout(Duration::from_secs(1));
    }
    Ok(found.into_values().collect())
}

/// This machine's host name as one mDNS label, or `None` if it has none.
///
/// The first label only: a name such as `bench.example.org` is announced as
/// `bench.local`, which is what mDNS resolves.
pub(crate) fn local_host_label() -> Option<String> {
    let full = gethostname::gethostname().to_string_lossy().into_owned();
    let label = full.split('.').next().unwrap_or_default();
    is_host_name(label).then(|| label.to_string())
}

/// Letters, digits, hyphens and dots, not starting with a hyphen or a dot,
/// and no longer than a DNS name can be.
fn is_host_name(host: &str) -> bool {
    !host.is_empty()
        && host.len() <= 253
        && !host.starts_with(['-', '.'])
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.')
}

/// An instance name fit for display: no control characters, trimmed, capped.
fn clean_name(name: &str) -> Option<String> {
    Some(clean_text(name, MAX_NAME_CHARS)).filter(|n| !n.is_empty())
}

/// `text` without control characters, trimmed and cut to `max` characters.
fn clean_text(text: &str, max: usize) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .take(max)
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn announced(fullname: &str, host: &str, port: u16, props: &[(&str, &str)]) -> Option<Found> {
        Found::from_announcement(fullname, host, port, Vec::new(), |key| {
            props
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_string())
        })
    }

    const SSH: (&str, &str) = (TXT_TRANSPORT, TRANSPORT_SSH);

    #[test]
    fn a_plain_announcement_becomes_a_strict_ssh_target() {
        let found = announced(
            "bench._devserial._tcp.local.",
            "bench.local.",
            22,
            &[SSH, (TXT_VERSION, "0.2.19")],
        )
        .expect("usable");
        assert_eq!(found.name, "bench");
        assert_eq!(found.version, "0.2.19");
        assert_eq!(found.destination(), "bench.local");
        let target = found.target().expect("target");
        assert_eq!(target.destination(), "bench.local");
        assert_eq!(
            target,
            RemoteTarget::parse("bench.local", target_program())
                .expect("parse")
                .with_strict_host_keys()
        );
    }

    fn target_program() -> Option<String> {
        std::env::var(crate::remote::ENV_REMOTE_PROGRAM).ok()
    }

    #[test]
    fn another_ssh_port_is_part_of_the_destination() {
        let found = announced("b._devserial._tcp.local.", "b.local.", 2222, &[SSH]).expect("ok");
        assert_eq!(found.destination(), "ssh://b.local:2222");
        assert_eq!(found.version, "unknown");
    }

    #[test]
    fn an_escaped_instance_name_reads_as_written() {
        let found = announced(
            r"lab\.bench 2._devserial._tcp.local.",
            "x.local.",
            22,
            &[SSH],
        )
        .expect("ok");
        assert_eq!(found.name, "lab.bench 2");
    }

    #[test]
    fn a_host_name_that_could_be_an_option_is_dropped() {
        for host in [
            "-oProxyCommand=x.local.",
            "a b.local.",
            "a;b.local.",
            ".local.",
            "",
        ] {
            assert!(
                announced("n._devserial._tcp.local.", host, 22, &[SSH]).is_none(),
                "{host:?} was accepted"
            );
        }
    }

    #[test]
    fn a_daemons_own_server_becomes_a_devserial_target() {
        let found = announced(
            "lab._devserial._tcp.local.",
            "lab.local.",
            2222,
            &[(TXT_TRANSPORT, TRANSPORT_DEVSERIAL)],
        )
        .expect("usable");
        assert_eq!(found.destination(), "devserial://lab.local:2222");
        let target = found.target().expect("target");
        assert!(target.is_builtin());
        assert!(target.pairing().is_none());
    }

    #[test]
    fn only_known_transports_count() {
        assert!(announced("n._devserial._tcp.local.", "n.local.", 22, &[]).is_none());
        assert!(
            announced(
                "n._devserial._tcp.local.",
                "n.local.",
                22,
                &[(TXT_TRANSPORT, "http")]
            )
            .is_none()
        );
        assert!(announced("n._devserial._tcp.local.", "n.local.", 0, &[SSH]).is_none());
        assert!(announced("n._other._tcp.local.", "n.local.", 22, &[SSH]).is_none());
    }

    #[test]
    fn untrusted_text_is_cleaned_and_capped() {
        let long = "x".repeat(500);
        let found = announced(
            "a\u{1b}[31mb._devserial._tcp.local.",
            "n.local.",
            22,
            &[SSH, (TXT_VERSION, &long)],
        )
        .expect("ok");
        assert_eq!(found.name, "a[31mb");
        assert_eq!(found.version.len(), MAX_VERSION_CHARS);
    }

    #[test]
    fn the_announcement_carries_only_name_version_and_transport() {
        let properties = [
            (TXT_VERSION, env!("CARGO_PKG_VERSION")),
            (TXT_TRANSPORT, TRANSPORT_SSH),
        ];
        let info = ServiceInfo::new(
            SERVICE_TYPE,
            "bench",
            "bench.local.",
            (),
            22,
            &properties[..],
        )
        .expect("info");
        let keys: Vec<_> = info
            .get_properties()
            .iter()
            .map(|p| p.key().to_string())
            .collect();
        assert_eq!(keys, [TXT_VERSION, TXT_TRANSPORT]);
    }

    /// Announces and finds itself over the real network stack. Ignored by
    /// default because a sandbox or a CI runner may have no multicast.
    #[test]
    #[ignore = "needs multicast on a network interface"]
    fn an_announcement_is_found() {
        let config = DiscoveryConfig {
            advertise: true,
            name: format!("devserial-test-{}", std::process::id()),
            ssh_port: 22,
        };
        let advert = Advertisement::start(&config, None).expect("announce");
        let found = browse(Duration::from_secs(5)).expect("browse");
        drop(advert);
        assert!(found.iter().any(|f| f.name == config.name), "{found:?}");
    }
}
