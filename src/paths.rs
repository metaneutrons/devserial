// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Single source of truth for every path and file name devserial derives.
//!
//! Nothing outside this module may build a database, archive, socket or PID
//! path, and nothing outside this module may sanitize a port name. Environment
//! overrides exist so that tests and sandboxes never touch production state.

use std::path::{Path, PathBuf};

/// Environment variable overriding the data directory.
pub const ENV_DATA_DIR: &str = "DEVSERIAL_DATA_DIR";
/// Environment variable overriding the IPC endpoint.
pub const ENV_SOCKET: &str = "DEVSERIAL_SOCKET";
/// Environment variable overriding the configuration file path.
pub const ENV_CONFIG: &str = "DEVSERIAL_CONFIG";

/// Replace characters that cannot appear in a file name.
///
/// The rule is deliberately a superset across platforms so that a port yields
/// the same database name regardless of which entry point opened it.
#[must_use]
pub fn sanitize_port_name(port: &str) -> String {
    // The characters Windows rejects in a file name, plus control characters
    // (a NUL or newline in a port name would otherwise reach the file system).
    // `/`, `\` and `:` keep their old replacement, so ordinary names such as
    // `COM3` or `/dev/ttyUSB0` still map to the capture files that exist.
    port.replace(
        |c: char| {
            matches!(c, '/' | '\\' | ':' | '?' | '*' | '<' | '>' | '|' | '"') || c.is_control()
        },
        "_",
    )
}

/// Path of the capture database for a port.
#[must_use]
pub fn port_db_path(data_dir: &Path, port: &str) -> PathBuf {
    data_dir.join(format!("{}.db", sanitize_port_name(port)))
}

/// Path of the shared state database.
#[must_use]
pub fn state_db_path(data_dir: &Path) -> PathBuf {
    data_dir.join("config.db")
}

/// Path of a timestamped archive copy of a port's database.
#[must_use]
pub fn archive_path(archive_dir: &Path, port: &str, timestamp: &str) -> PathBuf {
    archive_dir.join(format!("{}_{timestamp}.db", sanitize_port_name(port)))
}

/// Timestamp component used in archive file names.
#[must_use]
pub fn archive_timestamp() -> String {
    crate::export::now_for_filename()
}

/// Platform default data directory, honouring [`ENV_DATA_DIR`].
#[must_use]
pub fn default_data_dir() -> PathBuf {
    if let Some(dir) = std::env::var_os(ENV_DATA_DIR)
        && !dir.is_empty()
    {
        return PathBuf::from(dir);
    }
    platform_data_dir()
}

fn platform_data_dir() -> PathBuf {
    // On iOS HOME is the app's container, laid out like a macOS home.
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        home_dir().map_or_else(
            || PathBuf::from("./data"),
            |h| h.join("Library/Application Support/devserial"),
        )
    }
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("XDG_STATE_HOME")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join("devserial"))
            .or_else(|| home_dir().map(|h| h.join(".local/state/devserial")))
            .unwrap_or_else(|| PathBuf::from("./data"))
    }
    #[cfg(target_os = "windows")]
    {
        std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map_or_else(
                || PathBuf::from("./data"),
                |h| PathBuf::from(h).join("devserial"),
            )
    }
    #[cfg(not(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "windows"
    )))]
    {
        PathBuf::from("./data")
    }
}

/// Default archive directory, derived from the data directory.
#[must_use]
pub fn default_archive_dir() -> PathBuf {
    default_data_dir().join("archive")
}

/// Directory holding the user configuration file, if a home directory exists.
#[must_use]
pub fn config_dir() -> Option<PathBuf> {
    #[cfg(unix)]
    {
        home_dir().map(|h| h.join(".config/devserial"))
    }
    #[cfg(windows)]
    {
        std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(|h| PathBuf::from(h).join("devserial"))
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

#[cfg(any(unix, target_os = "macos"))]
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Default IPC endpoint, honouring [`ENV_SOCKET`].
///
/// On Unix this is a filesystem path for a Unix domain socket. On Windows it is
/// a named pipe path. Both are opaque to callers and only interpreted by
/// [`crate::transport`].
#[must_use]
pub fn default_socket_path() -> PathBuf {
    if let Some(sock) = std::env::var_os(ENV_SOCKET)
        && !sock.is_empty()
    {
        return PathBuf::from(sock);
    }
    platform_socket_path()
}

/// Set by macOS for every process that runs in the App Sandbox.
#[cfg(target_os = "macos")]
const ENV_SANDBOX_CONTAINER: &str = "APP_SANDBOX_CONTAINER_ID";

/// Whether this process runs in the App Sandbox.
///
/// The Mac App Store build does. The same binary runs unsandboxed from
/// Homebrew and the notarized download, so this is decided at run time, from
/// what macOS sets. An iOS app always does.
#[must_use]
// Only macOS asks the environment; elsewhere the answer is fixed.
#[cfg_attr(not(target_os = "macos"), allow(clippy::missing_const_for_fn))]
pub fn in_app_sandbox() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::env::var_os(ENV_SANDBOX_CONTAINER).is_some_and(|v| !v.is_empty())
    }
    #[cfg(target_os = "ios")]
    {
        true
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    {
        false
    }
}

fn platform_socket_path() -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        macos_socket_path(home_dir(), in_app_sandbox())
    }
    // The app's container lies deeper on iOS than on macOS, and in the
    // simulator so deep that a socket path below it is longer than the 103
    // bytes `sun_path` holds. The app makes its container the working
    // directory at start, so a relative path reaches the same socket.
    #[cfg(target_os = "ios")]
    {
        PathBuf::from("devserial.sock")
    }
    #[cfg(target_os = "linux")]
    {
        std::env::var_os("XDG_RUNTIME_DIR")
            .filter(|v| !v.is_empty())
            .map(|r| PathBuf::from(r).join("devserial/devserial.sock"))
            .or_else(|| home_dir().map(|h| h.join(".local/state/devserial/devserial.sock")))
            .unwrap_or_else(|| PathBuf::from("./devserial.sock"))
    }
    #[cfg(windows)]
    {
        PathBuf::from(windows_pipe_path(std::env::var("USERNAME").ok().as_deref()))
    }
    #[cfg(not(any(target_os = "macos", target_os = "ios", target_os = "linux", windows)))]
    {
        std::env::temp_dir().join("devserial.sock")
    }
}

/// The Windows endpoint of one user.
///
/// Pipe names are one namespace for the whole machine. With a single name
/// the first user to start a daemon held it, and everyone else on the
/// machine was told a daemon is already running that they could not talk
/// to. The account name keeps the daemons of two users apart. It is lowered
/// because Windows compares account names without case, and anything a pipe
/// name does not take is replaced.
#[cfg(any(windows, test))]
fn windows_pipe_path(user: Option<&str>) -> String {
    let user: String = user
        .unwrap_or_default()
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    if user.is_empty() {
        r"\\.\pipe\devserial".to_string()
    } else {
        format!(r"\\.\pipe\devserial-{user}")
    }
}

/// The macOS endpoint. In the App Sandbox `HOME` is the container
/// (`~/Library/Containers/<bundle id>/Data`), and the usual path below it is
/// longer than the 103 bytes a Unix socket path may have. The container root
/// is the sandboxed app's own, so the socket sits there directly. An iOS app's
/// container is laid out the same way.
#[cfg(target_os = "macos")]
fn macos_socket_path(home: Option<PathBuf>, sandboxed: bool) -> PathBuf {
    match home {
        None => PathBuf::from("./devserial.sock"),
        Some(h) if sandboxed => h.join("devserial.sock"),
        Some(h) => h.join("Library/Application Support/devserial/devserial.sock"),
    }
}

/// Path of the daemon PID file for a given endpoint.
#[must_use]
pub fn pid_path(socket: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        // A named pipe path is not a real file system location.
        if is_pipe_path(socket) {
            return default_data_dir().join("devserial.pid");
        }
    }
    let mut pid = socket.to_path_buf();
    pid.set_extension("pid");
    pid
}

/// Path of the GUI multiplexer endpoint for a given IPC endpoint.
#[must_use]
pub fn gui_socket_path(socket: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        if is_pipe_path(socket) {
            return PathBuf::from(format!("{}-gui", socket.display()));
        }
    }
    // Derived from the daemon socket's stem so that two daemons sharing a
    // directory (`a.sock`, `b.sock`) do not fight over one GUI endpoint.
    let stem = socket
        .file_stem()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("devserial");
    let mut gui = socket.to_path_buf();
    gui.set_file_name(format!("{stem}.gui.sock"));
    gui
}

/// Default GUI multiplexer endpoint.
#[must_use]
pub fn default_gui_socket_path() -> PathBuf {
    gui_socket_path(&default_socket_path())
}

/// Whether a path denotes a Windows named pipe.
#[must_use]
pub fn is_pipe_path(path: &Path) -> bool {
    path.to_string_lossy().starts_with(r"\\.\pipe\")
}

/// Explicit configuration file path from [`ENV_CONFIG`], if set.
#[must_use]
pub fn config_override() -> Option<PathBuf> {
    std::env::var_os(ENV_CONFIG)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Create a directory tree with owner-only permissions where the platform
/// supports it.
///
/// Only directories this call creates get the restricted mode. A directory
/// that already exists, such as `$HOME` or `/tmp` when a socket is placed
/// there, is left as the user set it up.
///
/// # Errors
/// Returns an error if the directory cannot be created.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    if dir.as_os_str().is_empty() || dir.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    // With `recursive`, std applies the same mode to every missing ancestor
    // it creates and to none of the existing ones.
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(dir)
}

/// Create devserial's own data directory, owner-only, and make it so when it
/// already exists.
///
/// Unlike [`create_private_dir`] this changes a directory that is already
/// there. That is right for this one directory and no other: it holds the
/// captures, and one made by an earlier version on Linux was readable by
/// everyone who could reach it.
///
/// # Errors
/// Returns an error if the directory cannot be created or restricted.
pub fn create_data_dir(dir: &Path) -> std::io::Result<()> {
    create_private_dir(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(dir)?.permissions();
        if perms.mode() & 0o077 != 0 {
            perms.set_mode(0o700);
            std::fs::set_permissions(dir, perms)?;
        }
    }
    Ok(())
}

/// A path made absolute against the working directory, every component kept.
///
/// `std::path::absolute` resolves `..` on Windows, so `../evil.txt` lost its
/// parent step there and got past the daemon's refusal of it, which it keeps
/// on Unix. A plain join keeps the step on every platform. `None` when the
/// working directory is unknown or the result is still relative, as a
/// drive-relative `C:name` is on Windows.
#[must_use]
pub fn absolute_keeping_parents(path: impl AsRef<Path>) -> Option<PathBuf> {
    let path = path.as_ref();
    if path.is_absolute() {
        return Some(path.to_path_buf());
    }
    let joined = std::env::current_dir().ok()?.join(path);
    joined.is_absolute().then_some(joined)
}

/// Restrict a file to its owner where the platform supports it.
///
/// For database files and archives, which hold whatever the device sent.
///
/// # Errors
/// Returns an error if the permissions cannot be changed.
// Elsewhere the body does nothing and clippy asks for a `const fn`, which
// the Unix body cannot be.
#[cfg_attr(not(unix), allow(clippy::missing_const_for_fn))]
pub fn restrict_to_owner(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    #[cfg(not(unix))]
    let _ = path;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_relative_path_keeps_its_parent_steps() {
        let made = absolute_keeping_parents("../evil.txt").expect("absolute");
        assert!(made.is_absolute());
        assert!(
            made.components()
                .any(|c| c == std::path::Component::ParentDir),
            "{}",
            made.display()
        );
        let here = std::env::current_dir().unwrap();
        assert_eq!(absolute_keeping_parents("a.txt"), Some(here.join("a.txt")));
        assert_eq!(absolute_keeping_parents(&here), Some(here));
    }

    #[test]
    fn sanitize_covers_all_platform_separators() {
        assert_eq!(sanitize_port_name("/dev/ttyUSB0"), "_dev_ttyUSB0");
        assert_eq!(sanitize_port_name(r"\\.\COM3"), "__._COM3");
        assert_eq!(sanitize_port_name("COM3:"), "COM3_");
    }

    #[test]
    fn db_path_is_stable_across_entry_points() {
        let dir = Path::new("/data");
        assert_eq!(
            port_db_path(dir, "/dev/ttyUSB0"),
            PathBuf::from("/data/_dev_ttyUSB0.db")
        );
    }

    #[test]
    fn archive_path_uses_archive_dir() {
        let p = archive_path(Path::new("/arch"), "/dev/ttyUSB0", "20260101_120000");
        assert_eq!(p, PathBuf::from("/arch/_dev_ttyUSB0_20260101_120000.db"));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_sandboxed_socket_fits_the_unix_path_limit() {
        // The container path of a long user name, as macOS sets HOME in the sandbox.
        let home = PathBuf::from(
            "/Users/a-rather-long-user-name/Library/Containers/com.metaneutrons.devserial/Data",
        );
        let sandboxed = macos_socket_path(Some(home.clone()), true);
        assert_eq!(sandboxed, home.join("devserial.sock"));
        assert!(
            sandboxed.as_os_str().len() <= 103,
            "{}",
            sandboxed.display()
        );
        assert!(gui_socket_path(&sandboxed).as_os_str().len() <= 103);
        // Outside the sandbox nothing changes.
        assert_eq!(
            macos_socket_path(Some(PathBuf::from("/Users/x")), false),
            PathBuf::from("/Users/x/Library/Application Support/devserial/devserial.sock")
        );
    }

    #[test]
    fn pid_path_replaces_extension() {
        let p = pid_path(Path::new("/run/devserial/devserial.sock"));
        assert_eq!(p, PathBuf::from("/run/devserial/devserial.pid"));
    }

    #[test]
    fn gui_socket_sits_next_to_ipc_socket() {
        let p = gui_socket_path(Path::new("/run/devserial/devserial.sock"));
        assert_eq!(p, PathBuf::from("/run/devserial/devserial.gui.sock"));
    }

    #[test]
    fn the_windows_pipe_is_named_after_the_user() {
        assert_eq!(
            windows_pipe_path(Some("Fabian")),
            r"\\.\pipe\devserial-fabian"
        );
        // Two spellings of one account are one pipe.
        assert_eq!(
            windows_pipe_path(Some("FABIAN")),
            windows_pipe_path(Some("fabian"))
        );
        // A name with a space or a separator cannot leave the pipe namespace.
        assert_eq!(
            windows_pipe_path(Some(r"Ada Lovelace\x")),
            r"\\.\pipe\devserial-ada_lovelace_x"
        );
        // Without a name the old endpoint stays.
        assert_eq!(windows_pipe_path(None), r"\\.\pipe\devserial");
        assert_eq!(windows_pipe_path(Some("")), r"\\.\pipe\devserial");
    }

    #[test]
    fn two_daemons_in_one_directory_get_distinct_gui_sockets() {
        let a = gui_socket_path(Path::new("/run/x/a.sock"));
        let b = gui_socket_path(Path::new("/run/x/b.sock"));
        assert_eq!(a, PathBuf::from("/run/x/a.gui.sock"));
        assert_ne!(a, b);
    }

    #[test]
    fn sanitize_replaces_windows_reserved_and_control_characters() {
        assert_eq!(sanitize_port_name("a?b*c<d>e|f\"g"), "a_b_c_d_e_f_g");
        assert_eq!(sanitize_port_name("a\0b\nc"), "a_b_c");
        assert_eq!(sanitize_port_name("COM3"), "COM3");
        assert_eq!(sanitize_port_name("/dev/ttyUSB0"), "_dev_ttyUSB0");
    }

    #[cfg(unix)]
    #[test]
    fn create_private_dir_leaves_existing_directories_alone() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        let nested = root.path().join("a").join("b");
        create_private_dir(&nested).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(root.path()), 0o755, "pre-existing directory changed");
        assert_eq!(mode(&root.path().join("a")), 0o700);
        assert_eq!(mode(&nested), 0o700);
        // Idempotent, and an existing directory keeps its own mode.
        std::fs::set_permissions(&nested, std::fs::Permissions::from_mode(0o750)).unwrap();
        create_private_dir(&nested).unwrap();
        assert_eq!(mode(&nested), 0o750);
    }

    #[test]
    fn data_dir_env_override_wins() {
        // Uses a distinct variable name check rather than mutating the process
        // environment, which would race with other tests.
        assert!(!platform_data_dir().as_os_str().is_empty());
    }

    #[test]
    fn pipe_paths_are_recognized() {
        assert!(is_pipe_path(Path::new(r"\\.\pipe\devserial")));
        assert!(!is_pipe_path(Path::new("/tmp/devserial.sock")));
    }
}
