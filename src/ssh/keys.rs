// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! The keys of the daemon's SSH server and of the client that reaches it.
//!
//! Three kinds, all Ed25519 or ECDSA (RSA is not built in, see `Cargo.toml`):
//!
//! - The **host key** of a daemon, created the first time its server starts,
//!   in the daemon's data directory. Clients remember it per host and port in
//!   devserial's own `known_hosts`, never in `~/.ssh/known_hosts`.
//! - The **allowed keys**, one per line in the format of OpenSSH's
//!   `authorized_keys`, so a `.pub` file or a line from one can be added as it
//!   is. They are devserial's own list: an account's
//!   `~/.ssh/authorized_keys` says who may log in, which is not the same as
//!   who may flash a device.
//! - The **client key** of this machine, created on first use. It lives in an
//!   owner-only file in the data directory, as OpenSSH keeps
//!   `~/.ssh/id_ed25519`, and in the Credential Manager on Windows. The macOS
//!   login keychain is used only when [`ENV_KEYCHAIN`] asks for it: macOS ties
//!   a keychain item to the binary that made it and asks again, in a dialog,
//!   whenever another build reads it. A request from an MCP server or the
//!   window would wait on that dialog with nobody to answer it. A client
//!   also offers the keys of a running SSH agent and the unencrypted keys in
//!   `~/.ssh`, so a key that is already set up works without pairing.

use std::io::Write as _;
use std::path::{Path, PathBuf};

use russh::keys::ssh_key::LineEnding;
use russh::keys::{Algorithm, HashAlg, PrivateKey, PublicKey};

/// File of the daemon's host key in the SSH state directory.
const HOST_KEY_FILE: &str = "host_ed25519_key";
/// File of the allowed client keys in the SSH state directory.
const ALLOWED_FILE: &str = "authorized_keys";
/// Lock held while the allowed keys are read, changed and written back.
const ALLOWED_LOCK_FILE: &str = "authorized_keys.lock";
/// File of the client key where no credential store is used.
const CLIENT_KEY_FILE: &str = "client_ed25519_key";
/// File of the daemons this client knows, by host and port.
const KNOWN_HOSTS_FILE: &str = "known_hosts";

/// Set to `1` to keep the client key in the macOS login keychain.
///
/// Every devserial build that reads it then has to be allowed once in a
/// dialog, so it suits a machine where only a signed release runs.
pub const ENV_KEYCHAIN: &str = "DEVSERIAL_SSH_KEYCHAIN";

/// The SSH state of a daemon or a client below a data directory.
#[must_use]
pub fn state_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("ssh")
}

/// The client's own `known_hosts`.
#[must_use]
pub fn known_hosts_path(dir: &Path) -> PathBuf {
    dir.join(KNOWN_HOSTS_FILE)
}

/// A key as people compare it: `SHA256:` and the base64 digest, the form
/// `ssh-keygen -l` and OpenSSH's own prompts print.
#[must_use]
pub fn fingerprint(key: &PublicKey) -> String {
    key.fingerprint(HashAlg::Sha256).to_string()
}

/// Whether devserial accepts a key of this algorithm.
const fn supported(algorithm: &Algorithm) -> bool {
    matches!(algorithm, Algorithm::Ed25519 | Algorithm::Ecdsa { .. })
}

/// The same key, whatever its comment.
fn same_key(a: &PublicKey, b: &PublicKey) -> bool {
    a.key_data() == b.key_data()
}

/// The host key of the daemon whose SSH state is in `dir`, created if there
/// is none yet.
///
/// # Errors
/// Returns a readable reason when the key cannot be read, created or stored.
pub fn host_key(dir: &Path) -> Result<PrivateKey, String> {
    load_or_create_file(&dir.join(HOST_KEY_FILE), "devserial host key")
}

/// A key from a file, or a new Ed25519 key written there first.
///
/// Two processes that create the key at the same moment do not end up with
/// two: the file is created exclusively, and the one that loses reads what
/// the other wrote.
fn load_or_create_file(path: &Path, comment: &str) -> Result<PrivateKey, String> {
    if let Some(key) = read_private(path)? {
        return Ok(key);
    }
    let key = generate(comment)?;
    let text = key
        .to_openssh(LineEnding::LF)
        .map_err(|e| format!("cannot encode a new key: {e}"))?;
    if let Some(parent) = path.parent() {
        crate::paths::create_private_dir(parent)
            .map_err(|e| format!("cannot create {}: {e}", parent.display()))?;
    }
    match create_private_file(path) {
        Ok(mut file) => {
            file.write_all(text.as_bytes())
                .and_then(|()| file.sync_all())
                .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
            Ok(key)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => read_private(path)?
            .ok_or_else(|| format!("{} vanished while it was created", path.display())),
        Err(e) => Err(format!("cannot create {}: {e}", path.display())),
    }
}

/// A private key from a file, `None` when there is no file.
fn read_private(path: &Path) -> Result<Option<PrivateKey>, String> {
    match std::fs::read_to_string(path) {
        Ok(text) => PrivateKey::from_openssh(text.as_bytes())
            .map(Some)
            .map_err(|e| format!("{} is not an OpenSSH private key: {e}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// A new file only its owner can read, failing if it exists.
fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// A new Ed25519 key with a comment.
pub(crate) fn generate(comment: &str) -> Result<PrivateKey, String> {
    let mut key = PrivateKey::random(&mut rand::rng(), Algorithm::Ed25519)
        .map_err(|e| format!("cannot generate a key: {e}"))?;
    key.set_comment(comment);
    Ok(key)
}

/// Public keys from text: one per line, in the format of a `.pub` file or of
/// `authorized_keys` without options. Empty lines and `#` comments are
/// skipped.
///
/// # Errors
/// Returns a reason naming the first line that is not a key devserial
/// accepts, so a pasted key with a typo is not half added.
pub fn parse_public_keys(text: &str) -> Result<Vec<PublicKey>, String> {
    let mut keys = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let key = PublicKey::from_openssh(line).map_err(|e| {
            format!(
                "line {} is not an OpenSSH public key ({e}): {}",
                index + 1,
                shorten(line)
            )
        })?;
        if !supported(&key.algorithm()) {
            return Err(format!(
                "line {} is a {} key; devserial accepts Ed25519 and ECDSA keys \
                 (`ssh-keygen -t ed25519` makes one)",
                index + 1,
                key.algorithm()
            ));
        }
        keys.push(key);
    }
    if keys.is_empty() {
        return Err("no public key found".to_string());
    }
    Ok(keys)
}

/// The start of a line, for a message about it.
fn shorten(line: &str) -> String {
    let mut short: String = line.chars().take(40).collect();
    if short.len() < line.len() {
        short.push('…');
    }
    short
}

/// The keys allowed on the daemon whose SSH state is in `dir`.
///
/// A line that is not a usable key allows nothing; it is logged, so one bad
/// line does not lock everybody else out.
///
/// # Errors
/// Returns a readable reason when the file exists but cannot be read.
pub fn allowed_keys(dir: &Path) -> Result<Vec<PublicKey>, String> {
    let path = dir.join(ALLOWED_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
    };
    let mut keys = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        match PublicKey::from_openssh(line) {
            Ok(key) if supported(&key.algorithm()) => keys.push(key),
            Ok(key) => tracing::warn!(
                file = %path.display(),
                line = index + 1,
                algorithm = %key.algorithm(),
                "ignoring a key of an algorithm devserial does not accept"
            ),
            Err(e) => tracing::warn!(
                file = %path.display(),
                line = index + 1,
                error = %e,
                "ignoring a line that is not a public key"
            ),
        }
    }
    Ok(keys)
}

/// Whether `key` may use the daemon whose SSH state is in `dir`.
///
/// Read from the file every time, so `devserial remote allow` and `revoke`
/// take effect for the next connection without a restart.
#[must_use]
pub fn is_allowed(dir: &Path, key: &PublicKey) -> bool {
    allowed_keys(dir).is_ok_and(|keys| keys.iter().any(|allowed| same_key(allowed, key)))
}

/// Add keys to the allowed ones. Returns how many were new.
///
/// # Errors
/// Returns a readable reason when the file cannot be read or written.
pub fn allow(dir: &Path, keys: &[PublicKey]) -> Result<usize, String> {
    let _lock = lock_allowed(dir)?;
    let mut current = allowed_lines(dir)?;
    let existing = allowed_keys(dir)?;
    let mut added = 0;
    for key in keys {
        if existing.iter().any(|known| same_key(known, key))
            || current
                .iter()
                .filter_map(|line| PublicKey::from_openssh(line).ok())
                .any(|known| same_key(&known, key))
        {
            continue;
        }
        let line = key
            .to_openssh()
            .map_err(|e| format!("cannot encode a key: {e}"))?;
        current.push(line);
        added += 1;
    }
    if added > 0 {
        write_allowed(dir, &current)?;
    }
    Ok(added)
}

/// Remove the keys a fingerprint (`SHA256:…`) or a key line names. Returns
/// how many were removed.
///
/// # Errors
/// Returns a readable reason when `what` is neither a fingerprint nor a key,
/// or the file cannot be read or written.
pub fn revoke(dir: &Path, what: &str) -> Result<usize, String> {
    let what = what.trim();
    let matches: Box<dyn Fn(&PublicKey) -> bool> = if what.starts_with("SHA256:") {
        let wanted = what.to_string();
        Box::new(move |key| fingerprint(key) == wanted)
    } else {
        let wanted = PublicKey::from_openssh(what).map_err(|e| {
            format!(
                "`{}` is neither a SHA256 fingerprint nor a key: {e}",
                shorten(what)
            )
        })?;
        Box::new(move |key| same_key(key, &wanted))
    };
    let _lock = lock_allowed(dir)?;
    let lines = allowed_lines(dir)?;
    let before = lines.len();
    let kept: Vec<String> = lines
        .into_iter()
        .filter(|line| !PublicKey::from_openssh(line).is_ok_and(|key| matches(&key)))
        .collect();
    let removed = before - kept.len();
    if removed > 0 {
        write_allowed(dir, &kept)?;
    }
    Ok(removed)
}

/// The lines of the allowed-keys file, as they stand.
fn allowed_lines(dir: &Path) -> Result<Vec<String>, String> {
    let path = dir.join(ALLOWED_FILE);
    match std::fs::read_to_string(&path) {
        Ok(text) => Ok(text.lines().map(str::to_string).collect()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(format!("cannot read {}: {e}", path.display())),
    }
}

/// Hold the lock on the allowed keys until the returned file is dropped.
///
/// `allow` and `revoke` read the file, change it and write it back, from the
/// CLI and from the SSH server's process (pairing) alike. Without the lock
/// one of two overlapping changes is lost, and a lost revocation would let a
/// revoked key back in. Readers need no lock: the file is replaced in one
/// step.
fn lock_allowed(dir: &Path) -> Result<std::fs::File, String> {
    crate::paths::create_private_dir(dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let path = dir.join(ALLOWED_LOCK_FILE);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options
        .open(&path)
        .map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    file.lock()
        .map_err(|e| format!("cannot lock {}: {e}", path.display()))?;
    Ok(file)
}

/// Replace the allowed-keys file in one step, so a daemon reading it never
/// sees half a file. The caller holds [`lock_allowed`].
fn write_allowed(dir: &Path, lines: &[String]) -> Result<(), String> {
    static WRITES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let path = dir.join(ALLOWED_FILE);
    // Unique per process and write, so no two writers ever share a file.
    let staging = dir.join(format!(
        "{ALLOWED_FILE}.{}.{}.new",
        std::process::id(),
        WRITES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let _ = std::fs::remove_file(&staging);
    let mut text = lines.join("\n");
    text.push('\n');
    let mut file = create_private_file(&staging)
        .map_err(|e| format!("cannot create {}: {e}", staging.display()))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| format!("cannot write {}: {e}", staging.display()))?;
    drop(file);
    std::fs::rename(&staging, &path).map_err(|e| {
        let _ = std::fs::remove_file(&staging);
        format!("cannot replace {}: {e}", path.display())
    })
}

/// Where this machine's client key is kept.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClientKeyStore {
    /// The operating system's credential store, falling back to the file in
    /// this directory where the store cannot be reached.
    System(PathBuf),
    /// An owner-only file in this directory.
    File(PathBuf),
}

impl ClientKeyStore {
    /// The store for this platform, with the file fallback in `dir`: the
    /// Credential Manager on Windows, the file elsewhere, and the login
    /// keychain on macOS only when [`ENV_KEYCHAIN`] is `1`.
    #[must_use]
    pub fn for_platform(dir: PathBuf) -> Self {
        let keychain = cfg!(target_os = "macos")
            && std::env::var(ENV_KEYCHAIN).is_ok_and(|value| value.trim() == "1");
        if cfg!(windows) || keychain {
            Self::System(dir)
        } else {
            Self::File(dir)
        }
    }

    /// Where the key is, for messages.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::System(_) if cfg!(target_os = "macos") => "the login keychain".to_string(),
            Self::System(_) => "the Credential Manager".to_string(),
            Self::File(dir) => dir.join(CLIENT_KEY_FILE).display().to_string(),
        }
    }

    /// Where the key actually is: the credential store when it holds it,
    /// the file otherwise, since the store falls back to the file when it
    /// cannot be reached.
    #[must_use]
    pub fn location(&self) -> String {
        match self {
            Self::System(_) if matches!(system_store::load(), Ok(Some(_))) => self.describe(),
            Self::System(_) | Self::File(_) => self.file().display().to_string(),
        }
    }

    fn file(&self) -> PathBuf {
        match self {
            Self::System(dir) | Self::File(dir) => dir.join(CLIENT_KEY_FILE),
        }
    }

    /// The client key, `None` if this machine has none yet.
    ///
    /// # Errors
    /// Returns a readable reason when a stored key cannot be read.
    pub fn load(&self) -> Result<Option<PrivateKey>, String> {
        if matches!(self, Self::System(_)) {
            match system_store::load() {
                Ok(Some(text)) => {
                    return PrivateKey::from_openssh(text.as_bytes())
                        .map(Some)
                        .map_err(|e| format!("the key in {} is unusable: {e}", self.describe()));
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::debug!(error = %e, "credential store unavailable, using the file");
                }
            }
        }
        read_private(&self.file())
    }

    /// The client key, created if this machine has none yet.
    ///
    /// # Errors
    /// Returns a readable reason when the key cannot be read or stored.
    pub fn load_or_create(&self) -> Result<PrivateKey, String> {
        if let Some(key) = self.load()? {
            return Ok(key);
        }
        // The short name only: the comment travels to every daemon that
        // allows the key, and the domain says nothing those need.
        let host = gethostname::gethostname().to_string_lossy().into_owned();
        let short = host.split('.').next().unwrap_or_default();
        let comment = format!(
            "devserial@{}",
            if short.is_empty() { "client" } else { short }
        );
        if matches!(self, Self::System(_)) {
            let key = generate(&comment)?;
            let text = key
                .to_openssh(LineEnding::LF)
                .map_err(|e| format!("cannot encode a new key: {e}"))?;
            match system_store::store(&text) {
                Ok(()) => return Ok(key),
                Err(e) => tracing::warn!(
                    error = %e,
                    file = %self.file().display(),
                    "the credential store refused the client key; keeping it in a file"
                ),
            }
        }
        load_or_create_file(&self.file(), &comment)
    }
}

/// The operating system's credential store, where devserial has one.
#[cfg(any(target_os = "macos", windows))]
mod system_store {
    use std::sync::Arc;

    use keyring_core::{CredentialStore, Entry, Error};

    const SERVICE: &str = "devserial";
    const ACCOUNT: &str = "ssh-client-key";

    fn entry() -> Result<Entry, String> {
        #[cfg(target_os = "macos")]
        let store: Arc<CredentialStore> =
            apple_native_keyring_store::keychain::Store::new().map_err(|e| e.to_string())?;
        #[cfg(windows)]
        let store: Arc<CredentialStore> =
            windows_native_keyring_store::Store::new().map_err(|e| e.to_string())?;
        Entry::new_in_store(&store, SERVICE, ACCOUNT).map_err(|e| e.to_string())
    }

    pub fn load() -> Result<Option<String>, String> {
        match entry()?.get_password() {
            Ok(text) => Ok(Some(text)),
            Err(Error::NoEntry) => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn store(text: &str) -> Result<(), String> {
        entry()?.set_password(text).map_err(|e| e.to_string())
    }
}

/// No credential store on this platform: everything goes to the file.
#[cfg(not(any(target_os = "macos", windows)))]
mod system_store {
    #[allow(clippy::unnecessary_wraps)] // the same shape as the real store
    pub const fn load() -> Result<Option<String>, String> {
        Ok(None)
    }

    pub fn store(_text: &str) -> Result<(), String> {
        Err("this platform has no credential store devserial uses".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(comment: &str) -> PublicKey {
        generate(comment).expect("key").public_key().clone()
    }

    #[test]
    fn the_host_key_is_made_once_and_kept() {
        let dir = tempfile::tempdir().expect("dir");
        let first = host_key(dir.path()).expect("create");
        let again = host_key(dir.path()).expect("load");
        assert_eq!(first.public_key().key_data(), again.public_key().key_data());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(HOST_KEY_FILE))
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o077, 0, "the host key is readable by others");
        }
    }

    #[test]
    fn keys_are_allowed_once_and_revoked_by_fingerprint_or_line() {
        let dir = tempfile::tempdir().expect("dir");
        let a = key("a@bench");
        let b = key("b@bench");
        assert!(!is_allowed(dir.path(), &a));
        assert_eq!(
            allow(dir.path(), &[a.clone(), b.clone()]).expect("allow"),
            2
        );
        assert_eq!(
            allow(dir.path(), std::slice::from_ref(&a)).expect("again"),
            0
        );
        assert!(is_allowed(dir.path(), &a) && is_allowed(dir.path(), &b));

        // Another comment is still the same key.
        let mut renamed = a.clone();
        renamed.set_comment("other");
        assert!(is_allowed(dir.path(), &renamed));

        assert_eq!(revoke(dir.path(), &fingerprint(&a)).expect("revoke"), 1);
        assert!(!is_allowed(dir.path(), &a));
        let line = b.to_openssh().expect("line");
        assert_eq!(revoke(dir.path(), &line).expect("revoke"), 1);
        assert_eq!(
            allowed_keys(dir.path()).expect("keys"),
            Vec::<PublicKey>::new()
        );
        assert!(revoke(dir.path(), "not a key").is_err());
    }

    #[test]
    fn a_pasted_key_is_checked_before_anything_is_added() {
        let good = key("good").to_openssh().expect("line");
        let keys = parse_public_keys(&format!("# mine\n\n{good}\n")).expect("parse");
        assert_eq!(keys.len(), 1);
        assert!(parse_public_keys(&format!("{good}\nssh-ed25519 AAAAbroken")).is_err());
        assert!(parse_public_keys("").is_err());
    }

    #[test]
    fn overlapping_changes_are_all_kept() {
        let dir = tempfile::tempdir().expect("dir");
        let revoked = key("revoked@bench");
        allow(dir.path(), std::slice::from_ref(&revoked)).expect("allow");
        let fingerprint = fingerprint(&revoked);
        let added: Vec<PublicKey> = (0..16).map(|i| key(&format!("k{i}@bench"))).collect();
        std::thread::scope(|scope| {
            for key in &added {
                let dir = dir.path();
                scope.spawn(move || allow(dir, std::slice::from_ref(key)).expect("allow"));
            }
            let dir = dir.path();
            scope.spawn(move || revoke(dir, &fingerprint).expect("revoke"));
        });
        let allowed = allowed_keys(dir.path()).expect("keys");
        assert!(!is_allowed(dir.path(), &revoked), "a revoked key came back");
        assert_eq!(allowed.len(), added.len());
        for key in &added {
            assert!(is_allowed(dir.path(), key));
        }
    }

    #[test]
    fn a_bad_line_in_the_file_locks_nobody_else_out() {
        let dir = tempfile::tempdir().expect("dir");
        let a = key("a");
        std::fs::create_dir_all(dir.path()).expect("dir");
        std::fs::write(
            dir.path().join(ALLOWED_FILE),
            format!("garbage\n{}\n", a.to_openssh().expect("line")),
        )
        .expect("write");
        assert!(is_allowed(dir.path(), &a));
    }

    #[test]
    fn the_file_store_keeps_one_client_key() {
        let dir = tempfile::tempdir().expect("dir");
        let store = ClientKeyStore::File(dir.path().to_path_buf());
        assert!(store.load().expect("load").is_none());
        let made = store.load_or_create().expect("create");
        let again = store.load().expect("load").expect("present");
        assert_eq!(made.public_key().key_data(), again.public_key().key_data());
    }
}
