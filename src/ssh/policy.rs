// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! What a key on the daemon's own SSH server may ask for.
//!
//! Over `--remote host` the caller has logged in to the machine with the
//! machine's `ssh`, so a request that names a file there reaches no further
//! than that login already does. A key on devserial's own server is meant to
//! reach the devices and nothing else. Requests through it are therefore
//! held to two rules before they reach the daemon:
//!
//! - **A file is a plain name in one directory**, `<data_dir>/ssh-files` on
//!   the daemon's machine. Firmware to flash, a file to send, an export or a
//!   flash backup go there, and nothing outside it is read or written. An
//!   absolute path, a path with a separator, `.` or `..` is refused.
//! - **The HTTP interface stays as it is.** Starting it would open another
//!   way in, chosen by whoever holds the key; stopping it would take one
//!   away that somebody else relies on.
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
        RequestPayload::EspFlash { firmware_path, .. } => {
            *firmware_path = inside(files, firmware_path)?;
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
        | RequestPayload::SetIdleTimeout { .. }
        | RequestPayload::GetLifecycle
        | RequestPayload::Shutdown => {}
    }
    Ok(())
}

/// `name` as a path inside `files`, if it is a plain file name.
fn inside(files: &Path, name: &str) -> Result<String, String> {
    let plain =
        !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':', '\0']);
    if !plain {
        return Err(format!(
            "`{name}`: through devserial's SSH server a file is a plain name in {} on the \
             daemon's machine",
            files.display()
        ));
    }
    Ok(files.join(name).display().to_string())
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
}
