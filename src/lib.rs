// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

/// Copyright line shown wherever the program names itself.
///
/// The year lives here rather than at each site that prints it. `resources/`
/// `macos.m` carries its own copy for the native About panel, which cannot
/// read a Rust constant.
pub const COPYRIGHT: &str = "\u{a9} 2026 Fabian Schmieder";

pub mod agent_skill;
#[cfg(all(feature = "monitor", target_vendor = "apple"))]
pub mod apple;
pub mod assets;
pub mod cli;
pub mod color;
pub mod config;
pub mod confine;
pub mod control;
pub mod demo;
pub mod discovery;
pub mod engine;
#[cfg(feature = "esp")]
pub mod esp;
pub mod export;
#[cfg(feature = "monitor")]
pub mod gui_ipc;
pub mod hex;
pub mod identity;
pub mod ipc;
pub mod lifecycle;
pub mod mirror;
pub mod modem;
#[cfg(feature = "monitor")]
pub mod monitor;
pub mod paths;
pub mod platform;
pub mod port_manager;
pub mod protocol;
pub mod reader;
pub mod remote;
#[cfg(feature = "rest")]
pub mod rest;
pub mod send_history;
pub mod serial_params;
pub mod server;
pub mod ssh;
#[cfg(feature = "monitor")]
pub mod staging;
pub mod standalone;
pub mod state;
pub mod storage;
pub mod surface;
#[cfg(any(feature = "monitor", feature = "tui"))]
pub mod term_link;
pub mod terminal;
pub mod transport;
#[cfg(feature = "tui")]
pub mod tui;

#[cfg(any(test, feature = "testutil"))]
pub mod testutil;

#[cfg(all(feature = "monitor", target_os = "macos"))]
mod native;

#[cfg(any(target_os = "ios", test))]
mod usb_ipad;
#[cfg(any(target_os = "ios", test))]
mod usb_protocol;
