// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Swift passes a borrowed UTF-8 C string for the duration of a call.
//! The returned string is owned by Rust until Swift calls `monitor_free`.
#![allow(unsafe_code)]
use std::ffi::{CStr, CString, c_char};

#[unsafe(no_mangle)]
extern "C" fn monitor_request(input: *const c_char) -> *mut c_char {
    if input.is_null() {
        return std::ptr::null_mut();
    }
    let reply = std::panic::catch_unwind(|| {
        // SAFETY: Swift uses withCString and never retains the input pointer.
        let text = unsafe { CStr::from_ptr(input) }.to_str().ok()?;
        CString::new(super::request(text)).ok()
    });
    reply
        .ok()
        .flatten()
        .map_or_else(std::ptr::null_mut, CString::into_raw)
}

#[unsafe(no_mangle)]
extern "C" fn monitor_free(result: *mut c_char) {
    if !result.is_null() {
        // SAFETY: the Swift wrapper frees each monitor_request result exactly once.
        unsafe {
            drop(CString::from_raw(result));
        }
    }
}
