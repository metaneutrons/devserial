// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! What a key on the daemon's own SSH server may ask for.
//!
//! Over `--remote host` the caller has logged in to the machine with the
//! machine's `ssh`, so a request that names a file there reaches no further
//! than that login already does. A key on devserial's own server is meant to
//! reach the devices and nothing else. Requests through it are therefore
//! held to these rules before they reach the daemon:
//!
//! - **A file is a plain name in one directory**, `<data_dir>/ssh-files` on
//!   the daemon's machine. Firmware to flash, a file to send, an export or a
//!   flash backup go there, and nothing outside it is read or written. An
//!   absolute path, a path with a separator, `.` or `..` is refused.
//! - **The HTTP interface stays as it is.** Starting it would open another
//!   way in, chosen by whoever holds the key; stopping it would take one
//!   away that somebody else relies on.
//! - **The daemon keeps running.** Stopping it, or shortening its idle
//!   period, would also stop the SSH server, and nobody could reach the
//!   machine again until someone on it starts the daemon. A lease a client
//!   ends is its own; the server renews its own lease every minute.
//!
//! Ports are opened by name as on the machine itself. Which device nodes
//! the daemon may open is up to the account it runs under.
//!
//! The match over the requests has no catch-all, so a new request does not
//! compile until it is placed under one of the rules.

use std::path::Path;

use crate::protocol::RequestPayload;

/// The directory below the data directory that file requests are held to.
pub const FILES_DIR: &str = "ssh-files";

/// Hold `payload` to the rules of the module, rewriting the file names it
/// carries into paths inside `files`.
///
/// # Errors
/// Returns the reason a request is refused.
pub fn confine(payload: &mut RequestPayload, files: &Path) -> Result<(), String> {
    match payload {
        RequestPayload::SendFile { file_path, .. } => *file_path = inside(files, file_path)?,
        RequestPayload::Export { output_path, .. } => *output_path = inside(files, output_path)?,
        RequestPayload::ReceiveFile { output_dir, .. } => {
            *output_dir = if matches!(output_dir.as_str(), "" | ".") {
                files.display().to_string()
            } else {
                inside(files, output_dir)?
            };
        }
        #[cfg(feature = "esp")]
        RequestPayload::EspFlash {
            firmware_path,
            layout,
            ..
        } => {
            *firmware_path = inside(files, firmware_path)?;
            for path in [&mut layout.partition_table, &mut layout.bootloader]
                .into_iter()
                .flatten()
            {
                *path = inside(files, path)?;
            }
        }
        #[cfg(feature = "esp")]
        RequestPayload::EspWriteBin { file_path, .. }
        | RequestPayload::EspReadFlash { file_path, .. } => {
            *file_path = inside(files, file_path)?;
        }
        #[cfg(feature = "rest")]
        RequestPayload::RestEnable { .. } | RequestPayload::RestDisable => {
            return Err(
                "the HTTP interface is not started or stopped through devserial's SSH server"
                    .to_string(),
            );
        }
        RequestPayload::Shutdown | RequestPayload::SetIdleTimeout { .. } => {
            return Err(
                "the daemon is not stopped, nor its idle period changed, through devserial's \
                 SSH server: that server would stop with it"
                    .to_string(),
            );
        }
        #[cfg(feature = "esp")]
        RequestPayload::EspInfo { .. } | RequestPayload::EspErase { .. } => {}
        #[cfg(feature = "rest")]
        RequestPayload::RestStatus => {}
        RequestPayload::Ping
        | RequestPayload::Identify
        | RequestPayload::ListPorts
        | RequestPayload::ListHardware
        | RequestPayload::OpenPort { .. }
        | RequestPayload::ReconfigurePort { .. }
        | RequestPayload::ClosePort { .. }
        | RequestPayload::ReadLines { .. }
        | RequestPayload::GetStatus { .. }
        | RequestPayload::GetOpenLine { .. }
        | RequestPayload::TermScreen { .. }
        | RequestPayload::TermKeys { .. }
        | RequestPayload::TermWait { .. }
        | RequestPayload::TermRelease { .. }
        | RequestPayload::TermResize { .. }
        | RequestPayload::WriteData { .. }
        | RequestPayload::SendBreak { .. }
        | RequestPayload::SetSignal { .. }
        | RequestPayload::ExecuteMacro { .. }
        | RequestPayload::Search { .. }
        | RequestPayload::Clear { .. }
        | RequestPayload::DeleteLines { .. }
        | RequestPayload::GetStats { .. }
        | RequestPayload::RenewLease { .. }
        | RequestPayload::ReleaseLease { .. }
        | RequestPayload::GetLifecycle => {}
    }
    Ok(())
}

/// `name` as a path inside `files`, if it is a plain file name.
fn inside(files: &Path, name: &str) -> Result<String, String> {
    let plain = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '\0'])
        && !windows_device(name);
    if !plain {
        return Err(format!(
            "`{name}`: through devserial's SSH server a file is a plain name in {} on the \
             daemon's machine",
            files.display()
        ));
    }
    Ok(files.join(name).display().to_string())
}

/// Whether Windows would take `name` for a device or change it: `CON`,
/// `NUL`, `COM3.txt` and the like, or a name that ends in a dot or a space,
/// which Windows drops. Checked on every system, so that a rule does not
/// depend on where the daemon runs.
fn windows_device(name: &str) -> bool {
    if name.ends_with(['.', ' ']) {
        return true;
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        stem.strip_prefix(prefix).is_some_and(|rest| {
            matches!(
                rest,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::modem::FileTransferProtocol;

    fn send(path: &str) -> RequestPayload {
        RequestPayload::SendFile {
            port: "COM3".to_string(),
            file_path: path.to_string(),
            protocol: FileTransferProtocol::Xmodem,
        }
    }

    #[test]
    fn a_file_is_a_plain_name_in_the_directory() {
        let files = Path::new("/data/ssh-files");
        let mut ok = send("fw.bin");
        confine(&mut ok, files).expect("plain");
        assert_eq!(ok, send(&files.join("fw.bin").display().to_string()));

        for bad in [
            "/etc/passwd",
            "../x",
            "..",
            ".",
            "",
            "a/b",
            r"C:\Users\x",
            r"..\x",
            "x:stream",
            "COM3",
            "nul.txt",
            "Lpt1",
            "fw.bin.",
            "fw.bin ",
        ] {
            assert!(
                confine(&mut send(bad), files).is_err(),
                "{bad:?} got through"
            );
        }
    }

    #[cfg(feature = "rest")]
    #[test]
    fn the_http_interface_is_left_alone() {
        let files = Path::new("/data/ssh-files");
        assert!(confine(&mut RequestPayload::RestDisable, files).is_err());
        assert!(confine(&mut RequestPayload::RestStatus, files).is_ok());
    }

    #[test]
    fn the_daemon_is_not_stopped_through_the_server() {
        let files = Path::new("/data/ssh-files");
        assert!(confine(&mut RequestPayload::Shutdown, files).is_err());
        assert!(confine(&mut RequestPayload::SetIdleTimeout { seconds: 1 }, files).is_err());
        assert!(confine(&mut RequestPayload::GetLifecycle, files).is_ok());
    }

    #[cfg(feature = "esp")]
    #[test]
    fn a_flash_layout_names_files_in_the_directory_too() {
        let files = Path::new("/data/ssh-files");
        let flash = |bootloader: &str| RequestPayload::EspFlash {
            port: "COM3".to_string(),
            firmware_path: "fw.bin".to_string(),
            baud: None,
            reset: crate::protocol::EspResetBefore::default(),
            layout: crate::protocol::EspFlashLayout {
                bootloader: Some(bootloader.to_string()),
                ..crate::protocol::EspFlashLayout::default()
            },
        };
        assert!(confine(&mut flash("/home/me/.ssh/id_ed25519"), files).is_err());
        let mut ok = flash("boot.bin");
        confine(&mut ok, files).expect("plain");
        let RequestPayload::EspFlash { layout, .. } = ok else {
            unreachable!()
        };
        assert_eq!(
            layout.bootloader,
            Some(files.join("boot.bin").display().to_string())
        );
    }
}
