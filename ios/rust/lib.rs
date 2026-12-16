// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Entry point of the iOS and iPadOS app.
//!
//! `main` in the Xcode project calls [`devserial_ios_main`], which runs
//! devserial's window. winit starts the UIKit application from there and does
//! not return while the app runs.

/// Writes the window toolkit's messages to standard error, which Xcode's
/// console and `simctl launch --console-pty` show.
struct StderrLog;

impl log::Log for StderrLog {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Info
    }
    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            eprintln!(
                "[{}] {}: {}",
                record.level(),
                record.target(),
                record.args()
            );
        }
    }
    fn flush(&self) {}
}

static LOG: StderrLog = StderrLog;

/// Run devserial's window. Returns only when the window could not start.
#[unsafe(no_mangle)]
pub extern "C" fn devserial_ios_main() -> i32 {
    if log::set_logger(&LOG).is_ok() {
        log::set_max_level(log::LevelFilter::Info);
    }
    // The daemon's socket is a path relative to the container, which is too
    // deep for a Unix socket path in the simulator; see `paths`.
    if let Some(home) = std::env::var_os("HOME") {
        let _ = std::env::set_current_dir(home);
    }
    // Like the command line, the app takes a daemon from DEVSERIAL_REMOTE;
    // Xcode's scheme or `simctl launch` can set it for a test run.
    let remote = std::env::var(devserial::remote::ENV_REMOTE)
        .ok()
        .and_then(|spec| devserial::remote::RemoteTarget::parse(&spec, None).ok());
    let target = devserial::standalone::DaemonTarget::default().with_remote(remote);
    match devserial::monitor::run_monitor_gui(target) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("devserial: {e}");
            1
        }
    }
}

/// How far the on-screen keyboard covers the window from below, in UIKit
/// points; zero when it is hidden. The scene bridge calls this whenever the
/// keyboard's frame changes.
#[unsafe(no_mangle)]
pub extern "C" fn devserial_ios_keyboard_inset(points: f64) {
    #[allow(clippy::cast_possible_truncation)]
    devserial::monitor::set_keyboard_inset(points as f32);
}

/// The window's interface orientation, `UIKit`'s raw value. The scene bridge
/// calls this when the scene connects and whenever the orientation changes.
#[unsafe(no_mangle)]
pub extern "C" fn devserial_ios_interface_orientation(orientation: i64) {
    devserial::monitor::set_interface_orientation(orientation);
}
