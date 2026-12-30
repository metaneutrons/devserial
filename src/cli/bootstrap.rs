// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Shared startup for the long-running roles.
//!
//! The daemon and the MCP server need the same four steps: build a runtime,
//! install logging, load the configuration and restore the ports that were open
//! before the last shutdown. That sequence exists once, here.

use std::path::Path;
use std::sync::Arc;

use crate::cli::CliError;
use crate::config::{Config, load_config};
use crate::port_manager::PortManagerHandle;
use crate::reader::FlushSettings;
use crate::state::StateDb;
use tracing_subscriber::EnvFilter;

/// Everything a long-running role needs to start.
pub struct Startup {
    /// Multi-threaded runtime owned by the role.
    pub runtime: tokio::runtime::Runtime,
    /// Effective configuration.
    pub config: Arc<Config>,
}

/// Load the configuration, install logging and build a runtime.
///
/// Logging is configured from `global.log_level`, which used to be ignored.
///
/// # Errors
/// Returns an error if the configuration is invalid or the runtime cannot be
/// created.
pub fn start(config_path: Option<&Path>, role: &str) -> Result<Startup, CliError> {
    let config = load_config(config_path)?;

    // An explicit RUST_LOG always wins; otherwise the configured level applies.
    let filter = EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| EnvFilter::new(config.global.log_directive()));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_ansi(false)
        .try_init();

    tracing::info!(
        role,
        version = env!("CARGO_PKG_VERSION"),
        "starting devserial"
    );
    tracing::info!(
        data_dir = %config.global.data_dir.display(),
        archive_dir = %config.global.archive_dir.display(),
        "configuration loaded"
    );

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    Ok(Startup {
        runtime,
        config: Arc::new(config),
    })
}

/// Create a port manager that honours the configured write batching.
#[must_use]
pub fn port_manager(config: &Config) -> PortManagerHandle {
    PortManagerHandle::with_flush(FlushSettings::from(&config.global))
}

/// Reopen the ports that were open when the process last stopped.
///
/// Returns the number of ports restored.
pub async fn restore_ports(
    port_manager: &PortManagerHandle,
    state_db: &Arc<std::sync::Mutex<StateDb>>,
    config: &Config,
) -> usize {
    let entries = state_db
        .lock()
        .map_or_else(|_| Vec::new(), |db| db.active_ports().unwrap_or_default());

    let mut restored = 0;
    for entry in entries {
        match port_manager
            .open_serial(
                entry.name.clone(),
                entry.config.clone(),
                config.global.data_dir.clone(),
            )
            .await
        {
            Ok(()) => {
                restored += 1;
                tracing::info!(port = %entry.name, "restored port");
            }
            // The device is not there (unplugged while the daemon was
            // stopped, or not yet enumerated after a reboot). The port used
            // to stay closed until someone opened it by hand, while a device
            // unplugged during a run comes back by itself. It now waits for
            // the device the same way.
            Err(e @ crate::port_manager::PortManagerError::Serial(_)) => {
                tracing::warn!(port = %entry.name, error = %e, "port not there yet; waiting for it");
                tokio::spawn(wait_for_device(
                    port_manager.clone(),
                    Arc::clone(state_db),
                    entry,
                    config.global.data_dir.clone(),
                ));
            }
            Err(e) => {
                tracing::warn!(port = %entry.name, error = %e, "could not restore port");
            }
        }
    }
    restored
}

/// How often a port that was missing at start is tried again.
const RESTORE_RETRY: std::time::Duration = std::time::Duration::from_secs(2);

/// Open a recorded port once its device appears.
///
/// Ends when the port is open, when something else opened it, or when it is
/// no longer recorded: `close` on a port that waits removes the record, which
/// is how a person says it is not coming back.
async fn wait_for_device(
    port_manager: PortManagerHandle,
    state_db: Arc<std::sync::Mutex<StateDb>>,
    entry: crate::state::PortEntry,
    data_dir: std::path::PathBuf,
) {
    loop {
        tokio::time::sleep(RESTORE_RETRY).await;
        let recorded = state_db
            .lock()
            .is_ok_and(|db| db.has_port(&entry.name).unwrap_or(false));
        if !recorded {
            tracing::info!(port = %entry.name, "no longer waiting for the port");
            return;
        }
        match port_manager
            .open_serial(entry.name.clone(), entry.config.clone(), data_dir.clone())
            .await
        {
            Ok(()) => {
                tracing::info!(port = %entry.name, "restored port once its device appeared");
                return;
            }
            Err(crate::port_manager::PortManagerError::Serial(_)) => {}
            // Opened meanwhile by a request, or not openable for a reason a
            // retry does not change.
            Err(e) => {
                tracing::info!(port = %entry.name, error = %e, "stopped waiting for the port");
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PortConfig;
    use crate::engine::CommandEngine;
    use crate::protocol::{RequestPayload, ResponsePayload};

    /// A port whose device is missing at start stays recorded and is waited
    /// for; closing it removes the record and ends the wait.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_missing_port_is_waited_for_until_it_is_closed() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = Config::default();
        config.global.data_dir = dir.path().to_path_buf();
        let missing = dir.path().join("ttyGONE").display().to_string();
        let state_db = Arc::new(std::sync::Mutex::new(StateDb::open_memory().unwrap()));
        state_db
            .lock()
            .unwrap()
            .port_opened(&missing, &PortConfig::default())
            .unwrap();
        let ports = PortManagerHandle::new();

        assert_eq!(restore_ports(&ports, &state_db, &config).await, 0);
        assert!(state_db.lock().unwrap().has_port(&missing).unwrap());

        let engine = CommandEngine::new(ports, Arc::clone(&state_db), Arc::new(config));
        let closed = engine
            .execute(RequestPayload::ClosePort {
                name: missing.clone(),
            })
            .await
            .unwrap();
        assert!(matches!(closed, ResponsePayload::PortClosed { .. }));
        assert!(!state_db.lock().unwrap().has_port(&missing).unwrap());

        // A port that is neither open nor waited for is still an error.
        assert!(
            engine
                .execute(RequestPayload::ClosePort {
                    name: missing.clone(),
                })
                .await
                .is_err()
        );
    }
}
