// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Native macOS application entry. The CLI and daemon still start in Rust.
#![allow(unsafe_code)]
use crate::apple::request;

#[path = "../apple/ffi.rs"]
mod ffi;

unsafe extern "C" {
    fn monitor_run(options: *const std::ffi::c_char);
}

pub fn launch(options: &serde_json::Value) {
    let json = std::ffi::CString::new(options.to_string()).expect("JSON escapes NUL");
    // SAFETY: the CLI calls this on its main thread. Swift copies the string
    // before entering App.main(), and json stays alive throughout the call.
    unsafe {
        monitor_run(json.as_ptr());
    }
}

// Preserve the original SSH host key policy and custom program for a CLI launch.
// A display string alone does not carry these connection options.
pub static INITIAL_REMOTE: std::sync::OnceLock<crate::remote::RemoteTarget> =
    std::sync::OnceLock::new();

pub fn monitor(
    target: &crate::standalone::DaemonTarget,
    initial: Option<(&str, &crate::config::PortConfig)>,
) {
    if let Some(remote) = &target.remote {
        let _ = INITIAL_REMOTE.set(remote.clone());
    }
    let mut options = serde_json::json!({
        "socket":target.socket.as_ref().map_or_else(String::new,|p|p.display().to_string()),
        "config":target.config_path.as_ref().map_or_else(String::new,|p|p.display().to_string()),
        "host":target.remote.as_ref().map_or_else(String::new,crate::remote::RemoteTarget::spec)
    });
    if let Some((port, c)) = initial {
        options["port"] = port.into();
        options["baud"] = c.baudrate.to_string().into();
        options["dataBits"] = c.data_bits.to_string().into();
        options["stopBits"] = c.stop_bits.to_string().into();
        options["parity"] = c.parity.to_string().to_lowercase().into();
        options["flow"] = c.flow_control.to_string().to_lowercase().into();
    }
    launch(&options);
}
