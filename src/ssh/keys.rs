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
//! - The **client key** of this machine, created on first use: one identity
//!   for every surface, in an owner-only file in the data directory or in the
//!   credential store, see [`ClientKeyStore`] for which wins and who may read
//!   the macOS keychain. A client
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

/// Set to `1` to let the CLI, the MCP server and the HTTP interface read the
/// client key from the macOS login keychain, and to make a new one there.
///
/// macOS may ask once per build in a dialog. The window reads the keychain
/// without this, since somebody is there to answer.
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
/// Whether a key is of a kind that can log in afterwards.
pub(crate) fn can_log_in(key: &PublicKey) -> bool {
    supported(&key.algorithm())
}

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
    if install_private(path, text.as_bytes())? {
        Ok(key)
    } else {
        // Another process was first; its key is the one.
        read_private(path)?
            .ok_or_else(|| format!("{} vanished while it was created", path.display()))
    }
}

/// Put `contents` at `path` as an owner-only file, unless a file is there
/// already. Returns whether it was put there.
///
/// The contents are written and synced under a name of their own first and
/// then linked into place, which either succeeds whole or finds the file of
/// whoever was first. A reader never sees a half-written key, and a crash
/// leaves at most a stray staging file, not an empty key that would stop the
/// server for good. On a file system without hard links (FAT, exFAT, some
/// network shares) the file is created in place instead, as before.
///
/// Installers of the same file take turns, so that the removal of an empty
/// file left by an earlier build cannot remove a key another process has
/// just put there.
fn install_private(path: &Path, contents: &[u8]) -> Result<bool, String> {
    static STAGED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let name = path
        .file_name()
        .map_or_else(|| "key".into(), |name| name.to_string_lossy().into_owned());
    let _turn = lock_file(parent, &format!(".{name}.lock"))?;
    // An empty key file is what a crash between create and write left with
    // earlier versions; it holds no key and is replaced.
    if std::fs::metadata(path).is_ok_and(|meta| meta.len() == 0) {
        let _ = std::fs::remove_file(path);
    }
    let staging = parent.join(format!(
        ".{name}.{}.{}.new",
        std::process::id(),
        STAGED.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    let written = create_private_file(&staging).and_then(|mut file| {
        file.write_all(contents)?;
        file.sync_all()
    });
    if let Err(e) = written {
        let _ = std::fs::remove_file(&staging);
        return Err(format!("cannot write {}: {e}", staging.display()));
    }
    let linked = std::fs::hard_link(&staging, path);
    let _ = std::fs::remove_file(&staging);
    match linked {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e)
            if matches!(
                e.kind(),
                std::io::ErrorKind::Unsupported | std::io::ErrorKind::PermissionDenied
            ) || e.raw_os_error() == Some(NO_LINKS) =>
        {
            create_in_place(path, contents)
        }
        Err(e) => Err(format!("cannot create {}: {e}", path.display())),
    }
}

/// `ENOTSUP`/`EOPNOTSUPP`, which some systems give for a link the file
/// system cannot make and Rust does not map to `Unsupported` everywhere.
/// On Windows, `ERROR_INVALID_FUNCTION`, which FAT volumes give for a link.
#[cfg(any(target_os = "macos", target_os = "ios"))]
const NO_LINKS: i32 = 45;
#[cfg(windows)]
const NO_LINKS: i32 = 1;
#[cfg(not(any(target_os = "macos", target_os = "ios", windows)))]
const NO_LINKS: i32 = 95;

/// [`install_private`] where hard links are not available.
fn create_in_place(path: &Path, contents: &[u8]) -> Result<bool, String> {
    match create_private_file(path) {
        Ok(mut file) => {
            if let Err(e) = file.write_all(contents).and_then(|()| file.sync_all()) {
                drop(file);
                let _ = std::fs::remove_file(path);
                return Err(format!("cannot write {}: {e}", path.display()));
            }
            Ok(true)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(format!("cannot create {}: {e}", path.display())),
    }
}

/// A private key from a file, `None` when there is no file.
fn read_private(path: &Path) -> Result<Option<PrivateKey>, String> {
    match std::fs::read_to_string(path) {
        // What a crash between create and write left with earlier versions:
        // no key, to be replaced by a new one.
        Ok(text) if text.is_empty() => Ok(None),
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
    lock_file(dir, ALLOWED_LOCK_FILE)
}

/// Hold an exclusive lock on the file `name` in `dir` until the returned
/// file is dropped. It works across processes.
fn lock_file(dir: &Path, name: &str) -> Result<std::fs::File, String> {
    crate::paths::create_private_dir(dir)
        .map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
    let path = dir.join(name);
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

/// Where this machine's client key is kept, and which surfaces may read it.
///
/// A machine has one client identity, so a key paired from the window is the
/// key the CLI and the MCP server present, and the other way round:
///
/// - **The key file wins.** Where `client_ed25519_key` exists, it is the
///   identity everywhere, and the credential store is not consulted.
/// - **Otherwise the credential store** (login keychain, Credential Manager)
///   holds it, and a marker file beside the key file, with the public key,
///   says so. The marker lets every surface know where the identity is
///   without reading the store, and gives `remote key` the public half. An
///   entry in the store without the marker is never read.
/// - **On macOS reading the keychain may show a dialog**: macOS ties an item
///   to the build that made it. The window may read it, since a person is in
///   front of it. The CLI, the MCP server and the HTTP interface read it only
///   with [`ENV_KEYCHAIN`]. Without it they refuse with a hint rather than
///   wait on a dialog nobody answers, or make a second identity.
/// - **A new key** goes to the store where [`ENV_KEYCHAIN`] asks for it on
///   macOS, and always on Windows, whose Credential Manager does not ask.
///   Everywhere else it goes to the file.
/// - **In the App Sandbox** (the Mac App Store build) the store is the app's
///   own keychain: the data protection keychain, in the access group of the
///   app's identifier, bound to this Mac and never synchronized. It belongs to
///   the app, not to one build, so macOS shows no dialog, and every surface
///   reads it and keeps a new key there.
#[derive(Debug, Clone)]
pub struct ClientKeyStore {
    dir: PathBuf,
    keychain: Keychain,
    backend: Backend,
}

/// What a surface may do with the credential store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keychain {
    /// Never touch it.
    Off,
    /// Read the identity from it when it lives there; new keys go to the file.
    Read,
    /// Read it, and keep a new key there.
    Use,
}

/// The system a surface runs on, as far as the credential store goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum System {
    MacOs,
    /// macOS in the App Sandbox, where the store is the app's own keychain.
    MacOsSandboxed,
    Windows,
    Other,
}

/// What a surface may do with the credential store.
///
/// On macOS the window (`interactive`) reads a key kept in the keychain,
/// since a person is there to answer the dialog macOS may show. The CLI, the
/// MCP server and the HTTP interface touch the keychain only when the user
/// opted in with [`ENV_KEYCHAIN`]. On Windows the Credential Manager shows no
/// dialog and is the store for every surface, and so is the app's own
/// keychain in the App Sandbox. Elsewhere there is only the file.
const fn keychain_for(system: System, interactive: bool, opted_in: bool) -> Keychain {
    match system {
        System::Windows | System::MacOsSandboxed => Keychain::Use,
        System::MacOs if opted_in => Keychain::Use,
        System::MacOs if interactive => Keychain::Read,
        System::MacOs | System::Other => Keychain::Off,
    }
}

#[derive(Debug, Clone)]
enum Backend {
    Os,
    #[cfg(test)]
    Memory(std::sync::Arc<std::sync::Mutex<Option<String>>>),
}

/// The window sets this, so the keychain may be read from it.
static INTERACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Mark this process as one with a person in front of it (the window), where
/// a keychain dialog can be answered.
pub fn set_interactive() {
    INTERACTIVE.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// Lock held while the client key is made or moved.
const CLIENT_LOCK_FILE: &str = "client_ed25519_key.lock";

/// File beside the key file that says the identity lives in the store.
const STORE_MARKER_FILE: &str = "client_ed25519_key.in-store.pub";

impl ClientKeyStore {
    /// The store for this process: on Windows the Credential Manager, on
    /// macOS the keychain only with [`ENV_KEYCHAIN`] or, for reading, from
    /// the window, and the file everywhere else.
    #[must_use]
    pub fn for_platform(dir: PathBuf) -> Self {
        let opted_in = std::env::var(ENV_KEYCHAIN).is_ok_and(|value| value.trim() == "1");
        let system = if cfg!(windows) {
            System::Windows
        } else if cfg!(any(target_os = "macos", target_os = "ios"))
            && crate::paths::in_app_sandbox()
        {
            System::MacOsSandboxed
        } else if cfg!(target_os = "macos") {
            System::MacOs
        } else {
            System::Other
        };
        let keychain = keychain_for(
            system,
            INTERACTIVE.load(std::sync::atomic::Ordering::Relaxed),
            opted_in,
        );
        Self::new(dir, keychain)
    }

    /// A store with the key file in `dir` and the given use of the system's
    /// credential store.
    #[must_use]
    pub const fn new(dir: PathBuf, keychain: Keychain) -> Self {
        Self {
            dir,
            keychain,
            backend: Backend::Os,
        }
    }

    /// Only the key file in `dir`.
    #[must_use]
    pub const fn file_only(dir: PathBuf) -> Self {
        Self::new(dir, Keychain::Off)
    }

    #[cfg(test)]
    fn with_memory(
        dir: PathBuf,
        keychain: Keychain,
    ) -> (Self, std::sync::Arc<std::sync::Mutex<Option<String>>>) {
        let memory = std::sync::Arc::default();
        let store = Self {
            dir,
            keychain,
            backend: Backend::Memory(std::sync::Arc::clone(&memory)),
        };
        (store, memory)
    }

    fn store_name() -> &'static str {
        if cfg!(windows) {
            "the Credential Manager"
        } else if crate::paths::in_app_sandbox() {
            "the app's keychain"
        } else {
            "the login keychain"
        }
    }

    fn file(&self) -> PathBuf {
        self.dir.join(CLIENT_KEY_FILE)
    }

    fn marker(&self) -> PathBuf {
        self.dir.join(STORE_MARKER_FILE)
    }

    // Where there is no credential store, `system_store::load` is a `const`
    // stub and this could be `const` too; with the keychain or the Credential
    // Manager behind it, it cannot. One signature for all platforms.
    #[cfg_attr(
        not(any(target_os = "macos", target_os = "ios", windows)),
        allow(clippy::missing_const_for_fn)
    )]
    fn store_load(&self) -> Result<Option<String>, String> {
        match &self.backend {
            Backend::Os => system_store::load(),
            #[cfg(test)]
            Backend::Memory(memory) => Ok(memory.lock().expect("memory").clone()),
        }
    }

    fn store_save(&self, text: &str) -> Result<(), String> {
        match &self.backend {
            Backend::Os => system_store::store(text),
            #[cfg(test)]
            Backend::Memory(memory) => {
                *memory.lock().expect("memory") = Some(text.to_string());
                Ok(())
            }
        }
    }

    /// Record that the identity lives in the store, with its public key.
    fn mark(&self, key: &PrivateKey) -> Result<(), String> {
        let line = key
            .public_key()
            .to_openssh()
            .map_err(|e| format!("cannot encode a key: {e}"))?;
        crate::paths::create_private_dir(&self.dir)
            .map_err(|e| format!("cannot create {}: {e}", self.dir.display()))?;
        std::fs::write(self.marker(), format!("{line}\n"))
            .map_err(|e| format!("cannot write {}: {e}", self.marker().display()))
    }

    /// Where the identity is, for messages: the key file, the store, or the
    /// key file it would be created in.
    #[must_use]
    pub fn location(&self) -> String {
        if !self.file().exists() && self.marker().exists() {
            Self::store_name().to_string()
        } else {
            self.file().display().to_string()
        }
    }

    /// The public half of the identity, read without the credential store.
    ///
    /// # Errors
    /// Returns a readable reason when a stored key cannot be read.
    pub fn public_key(&self) -> Result<Option<PublicKey>, String> {
        if let Some(key) = read_private(&self.file())? {
            return Ok(Some(key.public_key().clone()));
        }
        match std::fs::read_to_string(self.marker()) {
            Ok(text) => PublicKey::from_openssh(text.trim())
                .map(Some)
                .map_err(|e| format!("{} is unusable: {e}", self.marker().display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(format!("cannot read {}: {e}", self.marker().display())),
        }
    }

    /// The client key, `None` if this machine has none yet.
    ///
    /// # Errors
    /// Returns a readable reason when a stored key cannot be read, or when
    /// it lives in the store and this surface may not read it.
    pub fn load(&self) -> Result<Option<PrivateKey>, String> {
        if let Some(key) = read_private(&self.file())? {
            return Ok(Some(key));
        }
        // The store counts only where devserial put the key and said so: an
        // entry without the marker is not read, so nothing stray is adopted.
        if !self.marker().exists() {
            return Ok(None);
        }
        if self.keychain == Keychain::Off {
            return Err(format!(
                "this machine's devserial key is in {}, which only the window reads \
                 on its own. Set {ENV_KEYCHAIN}=1 to use it here (macOS may ask once \
                 per build), or move the key to a file with \
                 `{ENV_KEYCHAIN}=1 devserial remote key --to-file`.",
                Self::store_name()
            ));
        }
        match self.store_load() {
            Ok(Some(text)) => PrivateKey::from_openssh(text.as_bytes())
                .map(Some)
                .map_err(|e| format!("the key in {} is unusable: {e}", Self::store_name())),
            Ok(None) => Err(format!(
                "{} names a key in {} that is not there any more. Remove the file to \
                 make a new key, and pair again.",
                self.marker().display(),
                Self::store_name()
            )),
            Err(e) => Err(format!("cannot read {}: {e}", Self::store_name())),
        }
    }

    /// The client key, created if this machine has none yet.
    ///
    /// # Errors
    /// Returns a readable reason when the key cannot be read or stored.
    pub fn load_or_create(&self) -> Result<PrivateKey, String> {
        if let Some(key) = self.load()? {
            return Ok(key);
        }
        // Two surfaces that start at once would each make a key, and the
        // store, unlike the file, keeps whichever came last. The second one
        // to get the lock finds the first one's key.
        let _lock = lock_file(&self.dir, CLIENT_LOCK_FILE)?;
        if let Some(key) = self.load()? {
            return Ok(key);
        }
        let comment = client_comment();
        if self.keychain == Keychain::Use {
            let key = generate(&comment)?;
            let text = key
                .to_openssh(LineEnding::LF)
                .map_err(|e| format!("cannot encode a new key: {e}"))?;
            match self.store_save(&text) {
                Ok(()) => {
                    self.mark(&key)?;
                    return Ok(key);
                }
                Err(e) => tracing::warn!(
                    error = %e,
                    file = %self.file().display(),
                    "the credential store refused the client key; keeping it in a file"
                ),
            }
        }
        load_or_create_file(&self.file(), &comment)
    }

    /// Move an identity kept in the store into the key file, so every
    /// surface reads it without the store. The store's copy stays.
    ///
    /// # Errors
    /// Returns a readable reason when there is no key in the store, this
    /// surface may not read it, or the file cannot be written.
    pub fn move_to_file(&self) -> Result<PrivateKey, String> {
        let _lock = lock_file(&self.dir, CLIENT_LOCK_FILE)?;
        if let Some(key) = read_private(&self.file())? {
            return Ok(key);
        }
        if self.keychain == Keychain::Off {
            return Err(format!(
                "reading {} needs {ENV_KEYCHAIN}=1",
                Self::store_name()
            ));
        }
        let key = self
            .load()?
            .ok_or_else(|| format!("{} holds no devserial key", Self::store_name()))?;
        let text = key
            .to_openssh(LineEnding::LF)
            .map_err(|e| format!("cannot encode the key: {e}"))?;
        if !install_private(&self.file(), text.as_bytes())? {
            // Somebody made a key file meanwhile, and the file wins.
            return read_private(&self.file())?
                .ok_or_else(|| format!("{} vanished", self.file().display()));
        }
        let _ = std::fs::remove_file(self.marker());
        Ok(key)
    }
}

/// The comment of a new client key: the short host name only, since it
/// travels to every daemon that allows the key.
fn client_comment() -> String {
    let host = gethostname::gethostname().to_string_lossy().into_owned();
    let short = host.split('.').next().unwrap_or_default();
    format!(
        "devserial@{}",
        if short.is_empty() { "client" } else { short }
    )
}

/// The operating system's credential store, where devserial has one.
#[cfg(any(target_os = "macos", target_os = "ios", windows))]
mod system_store {
    use std::sync::Arc;

    use keyring_core::{CredentialStore, Entry, Error};

    const SERVICE: &str = "devserial";
    const ACCOUNT: &str = "ssh-client-key";

    #[cfg(target_os = "macos")]
    fn entry() -> Result<Entry, String> {
        if crate::paths::in_app_sandbox() {
            // The data protection keychain. It needs the application
            // identifier the store signature carries, which a sandboxed
            // build always has. The item stays on this Mac and is readable
            // once the user has logged in, so the daemon can use it too.
            let store: Arc<CredentialStore> =
                apple_native_keyring_store::protected::Store::new().map_err(|e| e.to_string())?;
            let modifiers = std::collections::HashMap::from([(
                "access-policy",
                "after-first-unlock-this-device-only",
            )]);
            return Entry::new_in_store_with_modifiers(&store, SERVICE, ACCOUNT, &modifiers)
                .map_err(|e| e.to_string());
        }
        let store: Arc<CredentialStore> =
            apple_native_keyring_store::keychain::Store::new().map_err(|e| e.to_string())?;
        Entry::new_in_store(&store, SERVICE, ACCOUNT).map_err(|e| e.to_string())
    }

    /// On iOS every app is sandboxed and its keychain is the data protection
    /// keychain, as for the sandboxed Mac app.
    #[cfg(target_os = "ios")]
    fn entry() -> Result<Entry, String> {
        let store: Arc<CredentialStore> =
            apple_native_keyring_store::protected::Store::new().map_err(|e| e.to_string())?;
        let modifiers = std::collections::HashMap::from([(
            "access-policy",
            "after-first-unlock-this-device-only",
        )]);
        Entry::new_in_store_with_modifiers(&store, SERVICE, ACCOUNT, &modifiers)
            .map_err(|e| e.to_string())
    }

    #[cfg(windows)]
    fn entry() -> Result<Entry, String> {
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
#[cfg(not(any(target_os = "macos", target_os = "ios", windows)))]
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

    fn public(store: &ClientKeyStore) -> PublicKey {
        store.public_key().expect("read").expect("a key")
    }

    #[test]
    fn the_window_and_the_cli_share_one_identity_made_by_the_cli() {
        let dir = tempfile::tempdir().expect("dir");
        // The CLI without the opt-in makes a file key.
        let (cli, _) = ClientKeyStore::with_memory(dir.path().into(), Keychain::Off);
        let made = cli.load_or_create().expect("create");
        // The window reads that file and never the keychain, even if the
        // keychain held another key.
        let (window, memory) = ClientKeyStore::with_memory(dir.path().into(), Keychain::Read);
        let other = generate("other@bench").expect("key");
        *memory.lock().expect("memory") = Some(
            other
                .to_openssh(LineEnding::LF)
                .expect("encode")
                .to_string(),
        );
        let seen = window.load().expect("load").expect("a key");
        assert_eq!(seen.public_key().key_data(), made.public_key().key_data());
        assert_eq!(public(&window).key_data(), made.public_key().key_data());
    }

    #[test]
    fn a_keychain_identity_is_read_by_the_window_and_refused_without_the_opt_in() {
        let dir = tempfile::tempdir().expect("dir");
        let (opted_in, memory) = ClientKeyStore::with_memory(dir.path().into(), Keychain::Use);
        let made = opted_in.load_or_create().expect("create");
        assert!(
            !dir.path().join(CLIENT_KEY_FILE).exists(),
            "the key went to a file"
        );
        assert_eq!(opted_in.location(), ClientKeyStore::store_name());

        let window = ClientKeyStore {
            dir: dir.path().into(),
            keychain: Keychain::Read,
            backend: Backend::Memory(std::sync::Arc::clone(&memory)),
        };
        let seen = window.load().expect("load").expect("a key");
        assert_eq!(seen.public_key().key_data(), made.public_key().key_data());

        // Without the opt-in: an error that names the way out, never a
        // second key, and the public half still from the marker.
        let cli = ClientKeyStore {
            dir: dir.path().into(),
            keychain: Keychain::Off,
            backend: Backend::Memory(std::sync::Arc::clone(&memory)),
        };
        let refused = cli.load_or_create().expect_err("refused");
        assert!(refused.contains(ENV_KEYCHAIN), "{refused}");
        assert!(
            !dir.path().join(CLIENT_KEY_FILE).exists(),
            "a second identity was made"
        );
        assert_eq!(public(&cli).key_data(), made.public_key().key_data());

        // Moved to the file, it is the same key for everybody.
        let moved = window.move_to_file().expect("move");
        assert_eq!(moved.public_key().key_data(), made.public_key().key_data());
        let after = cli.load().expect("load").expect("a key");
        assert_eq!(after.public_key().key_data(), made.public_key().key_data());
    }

    #[test]
    fn processes_that_make_a_key_at_once_end_with_one() {
        let dir = tempfile::tempdir().expect("dir");
        // All workers start before any is joined, hence the collect.
        #[allow(clippy::needless_collect)]
        let made: Vec<Vec<u8>> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..12)
                .map(|_| scope.spawn(|| host_key(dir.path()).expect("key")))
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .map(|w| {
                    w.join()
                        .expect("join")
                        .public_key()
                        .to_bytes()
                        .expect("bytes")
                })
                .collect()
        });
        assert!(
            made.windows(2).all(|pair| pair[0] == pair[1]),
            "two keys were made"
        );
        // An empty file, as a crash left it before, is replaced.
        let empty = tempfile::tempdir().expect("dir");
        std::fs::write(empty.path().join(HOST_KEY_FILE), b"").expect("write");
        host_key(empty.path()).expect("replaced");
    }

    #[test]
    fn surfaces_that_make_a_keychain_key_at_once_end_with_one() {
        let dir = tempfile::tempdir().expect("dir");
        let (first, memory) = ClientKeyStore::with_memory(dir.path().into(), Keychain::Use);
        // All workers start before any is joined, hence the collect.
        #[allow(clippy::needless_collect)]
        let made: Vec<Vec<u8>> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| {
                    let store = ClientKeyStore {
                        backend: Backend::Memory(std::sync::Arc::clone(&memory)),
                        ..first.clone()
                    };
                    scope.spawn(move || store.load_or_create().expect("key"))
                })
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .map(|w| {
                    w.join()
                        .expect("join")
                        .public_key()
                        .to_bytes()
                        .expect("bytes")
                })
                .collect()
        });
        assert!(
            made.windows(2).all(|pair| pair[0] == pair[1]),
            "two keys were made"
        );
        assert_eq!(
            public(&first).to_bytes().expect("bytes"),
            made[0],
            "the marker names another key than the store"
        );
    }

    #[test]
    fn each_surface_gets_the_keychain_use_of_the_rule() {
        // macOS: the window reads, the other surfaces stay with the file
        // unless the user opted in, and then all of them use the keychain.
        let window = keychain_for(System::MacOs, true, false);
        let cli_mcp_http = keychain_for(System::MacOs, false, false);
        assert_eq!(window, Keychain::Read);
        assert_eq!(cli_mcp_http, Keychain::Off);
        assert_eq!(keychain_for(System::MacOs, false, true), Keychain::Use);
        assert_eq!(keychain_for(System::MacOs, true, true), Keychain::Use);
        // Windows and the app's own keychain in the App Sandbox have no
        // dialog to answer; elsewhere there is no store.
        for interactive in [false, true] {
            assert_eq!(
                keychain_for(System::Windows, interactive, false),
                Keychain::Use
            );
            assert_eq!(
                keychain_for(System::MacOsSandboxed, interactive, false),
                Keychain::Use
            );
            assert_eq!(
                keychain_for(System::Other, interactive, true),
                Keychain::Off
            );
        }
    }

    #[test]
    fn the_window_and_the_cli_share_one_identity_made_by_the_window() {
        let dir = tempfile::tempdir().expect("dir");
        let (window, memory) = ClientKeyStore::with_memory(dir.path().into(), Keychain::Read);
        let made = window.load_or_create().expect("window key");
        // The window keeps a new key in the file, not the keychain.
        assert!(memory.lock().expect("memory").is_none());
        let cli = ClientKeyStore::file_only(dir.path().into());
        let seen = cli.load().expect("load").expect("the CLI finds the key");
        assert_eq!(
            seen.public_key().to_bytes().expect("bytes"),
            made.public_key().to_bytes().expect("bytes")
        );
    }

    #[test]
    fn the_key_file_wins_over_a_differing_keychain_entry() {
        let dir = tempfile::tempdir().expect("dir");
        let (keychain, _memory) = ClientKeyStore::with_memory(dir.path().into(), Keychain::Use);
        let in_store = keychain.load_or_create().expect("keychain key");
        // Somebody puts another key into the file afterwards.
        let other = generate("other").expect("key");
        let text = other.to_openssh(LineEnding::LF).expect("encode");
        assert!(install_private(&keychain.file(), text.as_bytes()).expect("install"));
        for surface in [Keychain::Use, Keychain::Read, Keychain::Off] {
            let store = ClientKeyStore {
                keychain: surface,
                ..keychain.clone()
            };
            let used = store.load().expect("load").expect("a key");
            assert_eq!(
                used.public_key().to_bytes().expect("bytes"),
                other.public_key().to_bytes().expect("bytes"),
                "{surface:?} did not take the file"
            );
            assert_ne!(
                used.public_key().to_bytes().expect("bytes"),
                in_store.public_key().to_bytes().expect("bytes")
            );
        }
    }

    #[test]
    fn a_stray_keychain_entry_is_not_adopted() {
        let dir = tempfile::tempdir().expect("dir");
        let (window, memory) = ClientKeyStore::with_memory(dir.path().into(), Keychain::Read);
        let stray = generate("stray@bench").expect("key");
        *memory.lock().expect("memory") = Some(
            stray
                .to_openssh(LineEnding::LF)
                .expect("encode")
                .to_string(),
        );
        assert!(window.load().expect("load").is_none());
        let made = window.load_or_create().expect("create");
        assert_ne!(made.public_key().key_data(), stray.public_key().key_data());
        assert!(dir.path().join(CLIENT_KEY_FILE).exists());
    }

    #[test]
    fn a_marker_without_its_key_is_reported_not_replaced() {
        let dir = tempfile::tempdir().expect("dir");
        let (opted_in, memory) = ClientKeyStore::with_memory(dir.path().into(), Keychain::Use);
        opted_in.load_or_create().expect("create");
        *memory.lock().expect("memory") = None;
        let lost = opted_in.load_or_create().expect_err("lost");
        assert!(lost.contains("not there any more"), "{lost}");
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
        let store = ClientKeyStore::file_only(dir.path().to_path_buf());
        assert!(store.load().expect("load").is_none());
        let made = store.load_or_create().expect("create");
        let again = store.load().expect("load").expect("present");
        assert_eq!(made.public_key().key_data(), again.public_key().key_data());
    }
}
