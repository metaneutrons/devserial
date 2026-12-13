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
    match devserial::monitor::run_monitor_gui(devserial::standalone::DaemonTarget::default()) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("devserial: {e}");
            1
        }
    }
}
