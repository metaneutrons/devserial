# Patched dependencies

## winit 0.30.13

A copy of the crate as published on crates.io, with one change on macOS:
`Window::set_blur` does nothing, and the two private CoreGraphics functions it
called, `CGSMainConnectionID` and `CGSSetWindowBackgroundBlurRadius`, are no
longer declared.

App Review rejected the Mac App Store build for referencing
`_CGSSetWindowBackgroundBlurRadius`. winit calls `set_blur` on every window it
creates, with radius 0 unless a blur is requested, so the symbol was in the
binary although devserial never asks for a blur.

`Cargo.toml` points `winit` here through `[patch.crates-io]`. When eframe moves
to a winit release without these calls, drop the patch and this folder. To
check a build: `nm -u target/release/devserial | grep CGS` must print nothing.
