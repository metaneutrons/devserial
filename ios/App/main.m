// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

// The whole app is devserial's window, built in Rust (ios/rust). winit
// starts the UIKit application from there.
extern int devserial_ios_main(void);

int main(int argc, char *argv[]) {
    (void)argc;
    (void)argv;
    return devserial_ios_main();
}
