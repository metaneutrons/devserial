// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

fn main() {
    build_identity();
    main_thread_stack();

    // The target, not the host this script runs on: a build for iOS runs it
    // on a Mac.
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "macos" {
        println!("cargo:rerun-if-changed=resources/macos.m");
        cc::Build::new()
            .file("resources/macos.m")
            .compile("devserial_macos");
        println!("cargo:rustc-link-lib=framework=Cocoa");
        if std::env::var_os("CARGO_FEATURE_MONITOR").is_some() {
            println!("cargo:rerun-if-changed=apple");
            let result = std::process::Command::new("bash")
                .arg("apple/compile.sh")
                .args(
                    ["OUT_DIR", "CARGO_CFG_TARGET_ARCH", "PROFILE"]
                        .map(|key| std::env::var_os(key).expect("Cargo environment")),
                )
                .status()
                .expect("start Swift compiler");
            assert!(result.success(), "SwiftUI build failed");
        }
    }

    #[cfg(windows)]
    if os == "windows" {
        println!("cargo:rerun-if-changed=resources/icon.ico");
        let mut res = winres::WindowsResource::new();
        res.set_icon("resources/icon.ico");
        res.set("ProductName", "devserial");
        res.set("FileDescription", "devserial MCP & Serial Monitor");
        res.set("LegalCopyright", "Copyright (C) 2026 Fabian Schmieder");
        res.set("OriginalFilename", "devserial.exe");
        if let Err(e) = res.compile() {
            eprintln!("Warning: failed to compile Windows resource: {e}");
        }
    }
}

/// Give the main thread of the Windows binary the 8 MiB it has on Linux and
/// macOS, instead of the 1 MiB Windows reserves by default.
///
/// The command line is built by clap's derive, which builds every option of
/// every subcommand in one function. Unoptimised MSVC code gives each of the
/// builder's temporaries its own stack slot, and with about 150 options that
/// one frame is some 860 KiB. It fits when `main` parses the command line,
/// but not when the agent skill builds the same tree again further down to
/// write its command reference: `devserial skill` overflowed the stack. An
/// optimised build reuses the slots and needs about 110 KiB there, so a
/// release fits either way. The size is the stack the other platforms give
/// the same code, so a debug build behaves the same on all of them.
fn main_thread_stack() {
    const STACK: u32 = 8 * 1024 * 1024;
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    let env = std::env::var("CARGO_CFG_TARGET_ENV").unwrap_or_default();
    if os == "windows" {
        if env == "msvc" {
            println!("cargo:rustc-link-arg-bins=/STACK:{STACK}");
        } else {
            println!("cargo:rustc-link-arg-bins=-Wl,--stack,{STACK}");
        }
    }
}

/// The commit the binary is built from and whether the tree had changes, so
/// a client can tell a daemon from another build (#115). Without git, as from
/// a source archive, both stay empty and a comparison says it cannot tell.
fn build_identity() {
    // The tree's state can change without a commit, so any source change has
    // to run this again; a stale "clean" would hide the development case.
    for path in [
        "src",
        "resources",
        "Cargo.toml",
        "Cargo.lock",
        "build.rs",
        ".git/HEAD",
        ".git/index",
    ] {
        println!("cargo:rerun-if-changed={path}");
    }
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|out| out.status.success())
            .map(|out| String::from_utf8_lossy(&out.stdout).trim().to_string())
    };
    // A build without a git checkout, such as the Debian package built in a
    // container that has no git, hands the commit in through the environment.
    // It is cut to the length `--short=12` gives, and a value that is not hex
    // is ignored rather than put into the binary.
    println!("cargo:rerun-if-env-changed=DEVSERIAL_BUILD_COMMIT");
    let from_env = std::env::var("DEVSERIAL_BUILD_COMMIT")
        .ok()
        .map(|value| value.trim().chars().take(12).collect::<String>())
        .filter(|value| !value.is_empty() && value.chars().all(|c| c.is_ascii_hexdigit()));
    let commit = from_env
        .or_else(|| git(&["rev-parse", "--short=12", "HEAD"]))
        .unwrap_or_default();
    let dirty = if commit.is_empty() {
        ""
    } else {
        match git(&["status", "--porcelain", "--untracked-files=no"]) {
            Some(changes) if changes.is_empty() => "0",
            Some(_) => "1",
            None => "",
        }
    };
    // Tells two builds of the same modified tree apart: the daemon may still
    // run the binary from before the last rebuild. Only compared when both
    // sides are modified.
    // SOURCE_DATE_EPOCH, when set, makes the stamp reproducible: it is whole
    // seconds, scaled to the nanoseconds the stamp is in otherwise.
    println!("cargo:rerun-if-env-changed=SOURCE_DATE_EPOCH");
    let stamp = std::env::var("SOURCE_DATE_EPOCH")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map_or_else(
            || {
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map_or(0, |since| since.as_nanos())
            },
            |seconds| u128::from(seconds) * 1_000_000_000,
        );
    println!("cargo:rustc-env=DEVSERIAL_COMMIT={commit}");
    println!("cargo:rustc-env=DEVSERIAL_DIRTY={dirty}");
    println!("cargo:rustc-env=DEVSERIAL_BUILD_STAMP={stamp}");
}
