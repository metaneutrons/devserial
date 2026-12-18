// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Native platform integration.
//!
//! All foreign function calls in the crate live here, behind safe wrappers, so
//! that the rest of the code contains no `unsafe` and no `#[cfg(target_os)]`
//! branches for native menus. Every platform provides the same surface; on
//! platforms without native integration the wrappers are inert.

/// State of the focused widget, mirrored into the native edit menu.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
// The shape mirrors the seven independent menu items of the native Edit menu.
#[allow(clippy::struct_excessive_bools)]
pub struct EditState {
    /// A text input currently has keyboard focus.
    pub text_focused: bool,
    /// The focused text input has a selection.
    pub text_selection: bool,
    /// The focused text input is non-empty.
    pub text_not_empty: bool,
    /// The capture buffer contains at least one line.
    pub buffer_not_empty: bool,
    /// Lines are selected in the capture buffer.
    pub buffer_selection: bool,
    /// An undo step is available.
    pub can_undo: bool,
    /// A redo step is available.
    pub can_redo: bool,
}

/// Native menu items that can request an action once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MenuRequest {
    /// Export dialog requested.
    Export,
    /// Open-port dialog requested.
    OpenPort,
    /// Port settings dialog requested.
    PortSettings,
    /// Connect or disconnect toggle requested.
    ToggleConnect,
    /// Scale the interface up a step.
    ZoomIn,
    /// Scale the interface down a step.
    ZoomOut,
    /// Return the interface to its unscaled size.
    ZoomReset,
    /// Put the cursor in the filter field.
    FocusFilter,
    /// Put the cursor in the send field.
    FocusInput,
    /// Open the searchable send history.
    SendHistory,
    /// Toggle semantic colours in the monitor display.
    ToggleColor,
    /// Quit the application, as closing every window would (#114).
    Quit,
}

impl MenuRequest {
    /// Every request, so the tests can walk the whole set.
    pub const ALL: &'static [Self] = &[
        Self::Export,
        Self::OpenPort,
        Self::PortSettings,
        Self::ToggleConnect,
        Self::ZoomIn,
        Self::ZoomOut,
        Self::ZoomReset,
        Self::FocusFilter,
        Self::FocusInput,
        Self::SendHistory,
        Self::ToggleColor,
        Self::Quit,
    ];
}

#[cfg(target_os = "macos")]
mod macos {
    use super::{EditState, MenuRequest};

    // SAFETY CONTRACT for the whole block: these symbols are implemented in
    // `resources/macos.m`, compiled into the binary by `build.rs`. All of them
    // are self-contained AppKit helpers. They take either plain scalars or
    // pointer plus length pairs that stay valid for the duration of the call,
    // and none of them retains a pointer past its return. `..._get_clipboard_text`
    // hands out an allocation that must be released with
    // `..._free_clipboard_text`, which the wrapper below always does.
    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn devserial_init_macos_app(version: *const std::ffi::c_char, data: *const u8, len: usize);
        fn devserial_get_clipboard_text() -> *const std::ffi::c_char;
        fn devserial_free_clipboard_text(ptr: *const std::ffi::c_char);
        fn devserial_choose_path(
            kind: std::ffi::c_int,
            title: *const std::ffi::c_char,
            suggested_name: *const std::ffi::c_char,
        ) -> *mut std::ffi::c_char;
        fn devserial_free_path(ptr: *mut std::ffi::c_char);
        fn devserial_check_export_requested() -> bool;
        fn devserial_check_open_port_requested() -> bool;
        fn devserial_check_port_settings_requested() -> bool;
        fn devserial_check_toggle_connect_requested() -> bool;
        fn devserial_check_zoom_in_requested() -> bool;
        fn devserial_check_zoom_out_requested() -> bool;
        fn devserial_check_zoom_reset_requested() -> bool;
        fn devserial_check_focus_filter_requested() -> bool;
        fn devserial_check_focus_input_requested() -> bool;
        fn devserial_check_send_history_requested() -> bool;
        fn devserial_check_toggle_color_requested() -> bool;
        fn devserial_check_quit_requested() -> bool;
        fn devserial_update_color_state(color_enabled: bool, locked: bool);
        fn devserial_update_edit_state(
            is_text_focused: bool,
            has_text_selection: bool,
            text_field_not_empty: bool,
            buffer_not_empty: bool,
            has_buffer_selection: bool,
            can_undo: bool,
            can_redo: bool,
        );
    }

    pub fn init_app(icon_png: &'static [u8], version: &str) {
        let Ok(version) = std::ffi::CString::new(version) else {
            return;
        };
        // SAFETY: see the block contract. `version` outlives the call and
        // `icon_png` is static.
        #[allow(unsafe_code)]
        unsafe {
            devserial_init_macos_app(version.as_ptr(), icon_png.as_ptr(), icon_png.len());
        }
    }

    pub fn clipboard_text() -> Option<String> {
        // SAFETY: see the block contract. The returned allocation is freed
        // before this function returns and never escapes as a pointer.
        #[allow(unsafe_code)]
        unsafe {
            let ptr = devserial_get_clipboard_text();
            if ptr.is_null() {
                return None;
            }
            let text = std::ffi::CStr::from_ptr(ptr).to_string_lossy().into_owned();
            devserial_free_clipboard_text(ptr);
            Some(text)
        }
    }

    /// Show a native panel. `kind` is 0 for an open panel, 1 for a directory
    /// panel and 2 for a save panel, as `devserial_choose_path` reads it.
    pub fn choose_path(kind: i32, title: &str, suggested_name: &str) -> Option<std::path::PathBuf> {
        use std::os::unix::ffi::OsStrExt;
        // A string with an interior NUL cannot cross as a C string. Neither
        // is ever one that matters, so that is a refusal, not a truncation.
        let title = std::ffi::CString::new(title).ok()?;
        let suggested = std::ffi::CString::new(suggested_name).ok()?;
        // SAFETY: see the block contract. Both strings outlive the call. The
        // helper returns NULL off the main thread and on cancel; otherwise it
        // hands out a NUL-terminated allocation that is copied and freed here
        // and never escapes as a pointer.
        #[allow(unsafe_code)]
        unsafe {
            let ptr = devserial_choose_path(kind, title.as_ptr(), suggested.as_ptr());
            if ptr.is_null() {
                return None;
            }
            let path = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(
                std::ffi::CStr::from_ptr(ptr).to_bytes(),
            ));
            devserial_free_path(ptr);
            Some(path)
        }
    }

    pub fn take_menu_request(request: MenuRequest) -> bool {
        // SAFETY: see the block contract. These are argument-free predicates
        // that clear a flag inside the helper.
        #[allow(unsafe_code)]
        unsafe {
            match request {
                MenuRequest::Export => devserial_check_export_requested(),
                MenuRequest::OpenPort => devserial_check_open_port_requested(),
                MenuRequest::PortSettings => devserial_check_port_settings_requested(),
                MenuRequest::ToggleConnect => devserial_check_toggle_connect_requested(),
                MenuRequest::ZoomIn => devserial_check_zoom_in_requested(),
                MenuRequest::ZoomOut => devserial_check_zoom_out_requested(),
                MenuRequest::ZoomReset => devserial_check_zoom_reset_requested(),
                MenuRequest::FocusFilter => devserial_check_focus_filter_requested(),
                MenuRequest::FocusInput => devserial_check_focus_input_requested(),
                MenuRequest::SendHistory => devserial_check_send_history_requested(),
                MenuRequest::ToggleColor => devserial_check_toggle_color_requested(),
                MenuRequest::Quit => devserial_check_quit_requested(),
            }
        }
    }

    /// The Mac has no on-screen keyboard whose Return goes missing.
    pub const fn take_soft_returns() -> u32 {
        0
    }

    pub fn update_color_state(color_enabled: bool, locked: bool) {
        // SAFETY: see the block contract. Scalar arguments only.
        #[allow(unsafe_code)]
        unsafe {
            devserial_update_color_state(color_enabled, locked);
        }
    }

    pub fn update_edit_state(state: EditState) {
        // SAFETY: see the block contract. Scalar arguments only.
        #[allow(unsafe_code)]
        unsafe {
            devserial_update_edit_state(
                state.text_focused,
                state.text_selection,
                state.text_not_empty,
                state.buffer_not_empty,
                state.buffer_selection,
                state.can_undo,
                state.can_redo,
            );
        }
    }
}

#[cfg(target_os = "ios")]
mod ios {
    use super::{EditState, MenuRequest};

    // SAFETY CONTRACT for the block: these symbols are implemented in
    // `ios/App/SceneBridge.m`, which the app target compiles and links with
    // this library. They take no arguments and clear a flag that a key
    // command of the app's view controller set.
    #[allow(unsafe_code)]
    unsafe extern "C" {
        fn devserial_ios_take_focus_filter() -> bool;
        fn devserial_ios_take_focus_input() -> bool;
        fn devserial_ios_take_send_history() -> bool;
        fn devserial_ios_take_returns() -> u32;
    }

    pub const fn init_app(_icon_png: &'static [u8], _version: &str) {}

    pub const fn clipboard_text() -> Option<String> {
        None
    }

    pub const fn choose_path(
        _kind: i32,
        _title: &str,
        _suggested_name: &str,
    ) -> Option<std::path::PathBuf> {
        None
    }

    /// The key commands iPadOS lists while Cmd is held. They take their keys
    /// before the window sees them, so they arrive here as requests.
    pub fn take_menu_request(request: MenuRequest) -> bool {
        // SAFETY: see the block contract.
        #[allow(unsafe_code)]
        unsafe {
            match request {
                MenuRequest::FocusFilter => devserial_ios_take_focus_filter(),
                MenuRequest::FocusInput => devserial_ios_take_focus_input(),
                MenuRequest::SendHistory => devserial_ios_take_send_history(),
                _ => false,
            }
        }
    }

    /// Return presses of the on-screen keyboard, which the scene bridge
    /// takes out of the typed text because egui would drop them.
    pub fn take_soft_returns() -> u32 {
        // SAFETY: see the block contract.
        #[allow(unsafe_code)]
        unsafe {
            devserial_ios_take_returns()
        }
    }

    pub const fn update_color_state(_color_enabled: bool, _locked: bool) {}

    pub const fn update_edit_state(_state: EditState) {}
}

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
mod fallback {
    use super::{EditState, MenuRequest};

    pub const fn init_app(_icon_png: &'static [u8], _version: &str) {}

    pub const fn clipboard_text() -> Option<String> {
        None
    }

    pub const fn choose_path(
        _kind: i32,
        _title: &str,
        _suggested_name: &str,
    ) -> Option<std::path::PathBuf> {
        None
    }

    pub const fn take_menu_request(_request: MenuRequest) -> bool {
        false
    }

    pub const fn take_soft_returns() -> u32 {
        0
    }

    pub const fn update_color_state(_color_enabled: bool, _locked: bool) {}

    pub const fn update_edit_state(_state: EditState) {}
}

#[cfg(target_os = "macos")]
use macos as imp;

#[cfg(target_os = "ios")]
use ios as imp;

#[cfg(not(any(target_os = "macos", target_os = "ios")))]
use fallback as imp;

// The wrappers below cannot be const: on macOS `imp` is the Objective-C
// FFI. Off macOS `imp` is the no-op fallback, and clippy's nursery lint
// `missing_const_for_fn` then rightly observes that the wrapper could be const
// there. Marking them const would break the macOS build, and making the
// attribute conditional on the target would put the platform split in two
// places instead of one. The allow sits on each function so a new wrapper
// does not inherit it silently.

/// Initialize native application integration (dock icon, menus, about panel).
///
/// Inert on platforms without native integration.
#[allow(clippy::missing_const_for_fn)]
pub fn init_app() {
    imp::init_app(crate::assets::ICON_PNG, env!("CARGO_PKG_VERSION"));
}

/// Read the system clipboard through the platform API.
///
/// Returns `None` when the platform provides no native clipboard access; the
/// GUI framework's own clipboard is used in that case.
#[must_use]
#[allow(clippy::missing_const_for_fn)]
pub fn clipboard_text() -> Option<String> {
    imp::clipboard_text()
}

/// What a native path panel asks the user for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathChoice {
    /// One existing file to read.
    OpenFile,
    /// One existing folder, which the panel can also create.
    Directory,
    /// One file to write, named by the user, with a suggested name.
    Save,
}

impl PathChoice {
    /// The number the native helper takes for this kind of panel.
    const fn code(self) -> i32 {
        match self {
            Self::OpenFile => 0,
            Self::Directory => 1,
            Self::Save => 2,
        }
    }
}

/// Show the system's open, folder or save panel and wait for the answer.
///
/// Returns `None` when the user cancels, when the platform has no such panel
/// (see [`has_path_dialog`]) and when the call does not come from the main
/// thread, which `AppKit` requires. `suggested_name` only matters for
/// [`PathChoice::Save`]. In the App Sandbox the chosen item is the only thing
/// outside the container this process may then read or write.
#[must_use]
#[allow(clippy::missing_const_for_fn)]
pub fn choose_path(
    kind: PathChoice,
    title: &str,
    suggested_name: &str,
) -> Option<std::path::PathBuf> {
    imp::choose_path(kind.code(), title, suggested_name)
}

/// Whether [`choose_path`] can show a panel on this build.
#[must_use]
pub const fn has_path_dialog() -> bool {
    cfg!(target_os = "macos")
}

/// Consume a pending native menu request.
///
/// Returns `true` exactly once per menu activation.
#[must_use]
#[allow(clippy::missing_const_for_fn)]
pub fn take_menu_request(request: MenuRequest) -> bool {
    imp::take_menu_request(request)
}

/// Consume the Return presses of an on-screen keyboard that the window
/// toolkit did not deliver as key presses.
///
/// Only iOS and iPadOS have such presses; elsewhere this is always zero.
#[must_use]
#[allow(clippy::missing_const_for_fn)]
pub fn take_soft_returns() -> u32 {
    imp::take_soft_returns()
}

/// Publish the monitor colour setting and whether the native control is locked.
#[allow(clippy::missing_const_for_fn)]
pub fn update_color_state(color_enabled: bool, locked: bool) {
    imp::update_color_state(color_enabled, locked);
}

/// Publish the current edit state so native menu items enable and disable.
#[allow(clippy::missing_const_for_fn)]
pub fn update_edit_state(state: EditState) {
    imp::update_edit_state(state);
}

/// Whether this build has native menu integration.
#[must_use]
pub const fn has_native_menus() -> bool {
    cfg!(target_os = "macos")
}

#[cfg(test)]
mod tests {
    use super::MenuRequest;
    use std::collections::BTreeSet;

    const PLATFORM_SOURCE: &str = include_str!("platform.rs");
    const MACOS_SOURCE: &str = include_str!("../resources/macos.m");
    const BUILD_SOURCE: &str = include_str!("../build.rs");

    /// The native function that reports a request, and the selector the menu
    /// item calls to raise it.
    ///
    /// The match has no catch-all, so a new variant does not compile until it
    /// is named here and the tests below check that both ends exist. That is
    /// the point of the table: a menu item without a reader, or a reader
    /// without a menu item, is a control that silently does nothing.
    const fn native(request: MenuRequest) -> (&'static str, &'static str) {
        match request {
            MenuRequest::Export => ("devserial_check_export_requested", "exportBuffer:"),
            MenuRequest::OpenPort => ("devserial_check_open_port_requested", "openPort:"),
            MenuRequest::PortSettings => (
                "devserial_check_port_settings_requested",
                "showPortSettings:",
            ),
            MenuRequest::ToggleConnect => {
                ("devserial_check_toggle_connect_requested", "toggleConnect:")
            }
            MenuRequest::ZoomIn => ("devserial_check_zoom_in_requested", "zoomIn:"),
            MenuRequest::ZoomOut => ("devserial_check_zoom_out_requested", "zoomOut:"),
            MenuRequest::ZoomReset => ("devserial_check_zoom_reset_requested", "zoomReset:"),
            MenuRequest::FocusFilter => ("devserial_check_focus_filter_requested", "focusFilter:"),
            MenuRequest::FocusInput => ("devserial_check_focus_input_requested", "focusInput:"),
            MenuRequest::SendHistory => {
                ("devserial_check_send_history_requested", "showSendHistory:")
            }
            MenuRequest::ToggleColor => ("devserial_check_toggle_color_requested", "toggleColor:"),
            MenuRequest::Quit => ("devserial_check_quit_requested", "quitApp:"),
        }
    }

    #[test]
    fn no_request_is_listed_twice() {
        let unique: BTreeSet<_> = MenuRequest::ALL.iter().map(|r| native(*r).0).collect();
        assert_eq!(unique.len(), MenuRequest::ALL.len(), "a duplicate in ALL");
    }

    #[test]
    fn the_list_holds_every_variant() {
        // One extern declaration per request. A variant that was added to the
        // enum and to the FFI but forgotten in `ALL` shows up here as a count
        // that no longer matches.
        // Assembled rather than written out, because this file is its own
        // haystack and a literal needle would match itself.
        let needle = ["_requested() -> ", "bool;"].concat();
        let declared = PLATFORM_SOURCE.matches(needle.as_str()).count();
        assert_eq!(
            declared,
            MenuRequest::ALL.len(),
            "{declared} native readers but {} requests listed",
            MenuRequest::ALL.len()
        );
    }

    /// Quit from the Dock arrives as an Apple event, not through the menu; it
    /// has to reach the same request (#114).
    #[test]
    fn the_quit_event_asks_like_the_menu() {
        assert!(MACOS_SOURCE.contains("andEventID:kAEQuitApplication"));
        let handler = MACOS_SOURCE
            .split("- (void)handleQuitEvent:")
            .nth(2)
            .expect("an implementation of handleQuitEvent");
        let body = &handler[..handler.find("\n}").expect("end of the handler")];
        assert!(
            body.contains("kAEQuitReason"),
            "logout must not wait on a question"
        );
        assert!(body.contains("g_quitRequested = YES;"));
    }

    #[test]
    fn the_native_side_answers_every_request() {
        for request in MenuRequest::ALL {
            let (function, selector) = native(*request);
            assert!(
                MACOS_SOURCE.contains(&format!("BOOL {function}(void)")),
                "macos.m has no {function}"
            );
            assert!(
                MACOS_SOURCE.contains(&format!("@selector({selector})")),
                "macos.m has no menu item calling {selector}"
            );
        }
    }

    #[test]
    fn the_color_menu_tracks_enabled_and_locked_state() {
        assert!(MACOS_SOURCE.contains("initWithTitle:@\"Color\""));
        assert!(MACOS_SOURCE.contains(
            "[g_colorMenuItem setState:color_enabled ? NSControlStateValueOn : NSControlStateValueOff];"
        ));
        assert!(MACOS_SOURCE.contains("[g_colorMenuItem setEnabled:!locked];"));
        assert!(MACOS_SOURCE.contains("return !g_colorLocked;"));
    }

    #[test]
    fn the_scale_items_carry_the_expected_keys() {
        // A menu item whose key equivalent drifted still opens from the menu,
        // so nothing else would notice. The declaration spans three lines, and
        // the key is on the last of them.
        for (title, key) in [("Zoom In", "+"), ("Zoom Out", "-"), ("Actual Size", "0")] {
            let item = format!("initWithTitle:@\"{title}\"");
            let position = MACOS_SOURCE
                .find(&item)
                .unwrap_or_else(|| panic!("macos.m has no {title} item"));
            let declaration: String = MACOS_SOURCE[position..].lines().take(3).collect();
            let expected = format!("keyEquivalent:@\"{key}\"");
            assert!(
                declaration.contains(&expected),
                "{title} does not carry {expected}"
            );
        }
    }

    #[test]
    fn sparkle_menu_loads_the_bundled_framework_at_runtime() {
        assert!(MACOS_SOURCE.contains("Contents/Frameworks/Sparkle.framework"));
        assert!(MACOS_SOURCE.contains("[sparkleBundle loadAndReturnError:&error]"));
        assert!(MACOS_SOURCE.contains("NSClassFromString(@\"SPUStandardUpdaterController\")"));
        assert!(MACOS_SOURCE.contains("@\"initWithUpdaterDelegate:userDriverDelegate:\""));
        assert!(MACOS_SOURCE.contains("initWithTitle:@\"Check for Updates…\""));
        assert!(MACOS_SOURCE.contains("@\"checkForUpdates:\""));
        assert!(MACOS_SOURCE.contains("if (![NSThread isMainThread])"));
        assert!(MACOS_SOURCE.contains("static id g_sparkleUpdaterController = nil;"));
        assert!(
            MACOS_SOURCE.contains("[checkForUpdatesItem setTarget:g_sparkleUpdaterController];")
        );

        // A direct Sparkle import or link would make the same executable fail
        // to start when used as a CLI outside the app bundle.
        assert!(!MACOS_SOURCE.contains("#import <Sparkle/"));
        assert!(!MACOS_SOURCE.contains("#include <Sparkle/"));
        assert!(!MACOS_SOURCE.contains("@import Sparkle"));
        assert!(!BUILD_SOURCE.contains("rustc-link-lib=framework=Sparkle"));
    }
}
