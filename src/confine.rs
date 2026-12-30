// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Where a request from another machine may name a file.
//!
//! Someone at the daemon's own machine reaches every file their account
//! does, so a path in a request from there means what it says. A request
//! that came over the network is different: a key on devserial's own SSH
//! server, or the token of an HTTP interface bound to more than loopback, is
//! meant to reach the devices. Left alone it would also read any file the
//! daemon can read, by sending it to a port, and overwrite any file the
//! daemon can write, by exporting or receiving onto it.
//!
//! Such a request is therefore held to one directory,
//! `<data_dir>/ssh-files` on the daemon's machine, and names a file in it by
//! its plain name. Firmware to flash, a file to send, an export or a flash
//! backup go there. An absolute path, a path with a separator, `.` or `..`
//! is refused. The directory keeps the name it got when the SSH server was
//! its only user.

use std::path::Path;

use crate::protocol::RequestPayload;

/// The directory below the data directory that file requests are held to.
pub const FILES_DIR: &str = "ssh-files";

/// Rewrite the file names `payload` carries into paths inside `files`.
/// `through` names the way in for the refusal, as in "through the HTTP
/// interface". A request that names no file is left as it is.
///
/// # Errors
/// Returns the reason a request is refused.
pub fn files(payload: &mut RequestPayload, files: &Path, through: &str) -> Result<(), String> {
    match payload {
        RequestPayload::SendFile { file_path, .. } => {
            *file_path = inside(files, file_path, through)?;
        }
        RequestPayload::Export { output_path, .. } => {
            *output_path = inside(files, output_path, through)?;
        }
        RequestPayload::ReceiveFile { output_dir, .. } => {
            *output_dir = if matches!(output_dir.as_str(), "" | ".") {
                files.display().to_string()
            } else {
                inside(files, output_dir, through)?
            };
        }
        #[cfg(feature = "esp")]
        RequestPayload::EspFlash {
            firmware_path,
            layout,
            ..
        } => {
            *firmware_path = inside(files, firmware_path, through)?;
            for path in [&mut layout.partition_table, &mut layout.bootloader]
                .into_iter()
                .flatten()
            {
                *path = inside(files, path, through)?;
            }
        }
        #[cfg(feature = "esp")]
        RequestPayload::EspWriteBin { file_path, .. }
        | RequestPayload::EspReadFlash { file_path, .. } => {
            *file_path = inside(files, file_path, through)?;
        }
        // Every request that names a file is above. The SSH policy lists all
        // requests without a catch-all and calls this for the file ones, so
        // a new request with a path does not compile there until it is
        // placed, and that is the reminder to add it here.
        _ => {}
    }
    Ok(())
}

/// `name` as a path inside `files`, if it is a plain file name.
fn inside(files: &Path, name: &str, through: &str) -> Result<String, String> {
    let plain = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', ':', '\0'])
        && !windows_device(name);
    if !plain {
        return Err(format!(
            "`{name}`: through {through} a file is a plain name in {} on the daemon's machine",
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

    #[test]
    fn a_request_without_a_file_is_left_alone() {
        let mut payload = RequestPayload::Ping;
        files(&mut payload, Path::new("/data/ssh-files"), "the test").unwrap();
        assert_eq!(payload, RequestPayload::Ping);
    }

    #[test]
    fn the_refusal_names_the_way_in() {
        let mut payload = RequestPayload::SendFile {
            port: "COM3".to_string(),
            file_path: "/etc/passwd".to_string(),
            protocol: FileTransferProtocol::Xmodem,
        };
        let refusal = files(
            &mut payload,
            Path::new("/data/ssh-files"),
            "the HTTP interface",
        )
        .unwrap_err();
        assert!(refusal.contains("through the HTTP interface"), "{refusal}");
        assert!(refusal.contains("/etc/passwd"), "{refusal}");
    }
}
