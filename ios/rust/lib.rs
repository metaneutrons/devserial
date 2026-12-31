// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! The SwiftUI host uses the same Rust session API as macOS.
use devserial::apple::request;

#[path = "../../apple/ffi.rs"]
mod ffi;
