// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! Copy files through a directory both the window and the daemon can reach.
//!
//! In the App Sandbox a path the user picked in an open or save panel is
//! readable or writable by the process that showed the panel and by nobody
//! else. The daemon is another process, so a file it has to read or write
//! travels through the data directory, which lies inside the container and
//! belongs to both. An input is copied in before the request and removed when
//! its guard drops. An output is written by the daemon into a fresh directory
//! and moved to the destination the user picked once the operation succeeded.
//!
//! Everything here is plain file handling over a root the caller passes, so
//! the tests need no sandbox.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

/// Directory below the data directory that holds the staged files.
const STAGING_DIR: &str = "staging";

/// Leftovers older than this are removed at start. A crash can leave a staged
/// directory behind, and nothing else would ever clear it.
pub const STALE_AFTER: Duration = Duration::from_hours(24);

/// Counter that keeps two directories created in the same instant apart.
static COUNTER: AtomicU64 = AtomicU64::new(0);

/// The staging root below a data directory.
#[must_use]
pub fn staging_root_in(data_dir: &Path) -> PathBuf {
    data_dir.join(STAGING_DIR)
}

/// The staging root of this window, `<data dir>/staging`.
///
/// It is derived from the data directory the window resolved from its
/// configuration, which is the one the daemon reads too, so both name the
/// same place. In the sandbox that place is inside the container.
#[must_use]
pub fn staging_root() -> PathBuf {
    staging_root_in(&crate::standalone::gui_data_dir())
}

/// A name no other process can predict and no other call repeats.
///
/// The process id and the counter keep calls apart, the clock keeps restarts
/// apart, and a randomly seeded hash makes the whole name hard to guess for a
/// process that only knows the others.
fn unique_name() -> String {
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seed = RandomState::new().build_hasher().finish();
    format!(
        "{}-{}-{nanos:x}-{seed:016x}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}

/// Create `<root>/<kind>/<unique>`, owner-only, and fail if it exists.
fn create_unique_dir(root: &Path, kind: &str) -> io::Result<PathBuf> {
    let parent = root.join(kind);
    crate::paths::create_private_dir(&parent)?;
    let dir = parent.join(unique_name());
    // Only Unix sets a mode on it.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    // Not recursive: a name that already exists must be an error.
    builder.create(&dir)?;
    Ok(dir)
}

/// A bare file name, which is the only thing allowed below a staging directory.
fn check_file_name(name: &str) -> io::Result<()> {
    let plain = !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains(['/', '\\', '\0'])
        && Path::new(name).file_name().is_some_and(|n| n == name);
    if plain {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("'{name}' is not a plain file name"),
        ))
    }
}

/// A staged copy of an input file. Dropping it removes the copy.
#[derive(Debug)]
pub struct Staged {
    /// `<root>/in/<unique>`, what the drop removes.
    dir: PathBuf,
    path: PathBuf,
}

impl Staged {
    /// Where the copy lies, the path to put in a request.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for Staged {
    fn drop(&mut self) {
        // Nothing to report to: the next start sweeps what is left.
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Copy `picked` to `<staging_root>/in/<unique>/<file name>`.
///
/// # Errors
/// Returns the error of reading `picked` or writing the copy. In the sandbox a
/// path that was typed and not picked fails here with `PermissionDenied`.
pub fn stage_input(staging_root: &Path, picked: &Path) -> io::Result<Staged> {
    let name = picked
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "the path names no file"))?;
    check_file_name(name)?;
    let dir = create_unique_dir(staging_root, "in")?;
    let path = dir.join(name);
    let staged = Staged { dir, path };
    // The guard exists before the copy, so a failed copy cleans up after itself.
    std::fs::copy(picked, &staged.path)?;
    Ok(staged)
}

/// A place for the daemon to write an output. Dropping it removes the place.
#[derive(Debug)]
pub struct StagedOutput {
    /// `<root>/out/<unique>`, what the drop removes.
    dir: PathBuf,
    path: PathBuf,
}

impl StagedOutput {
    /// What to give the daemon: the file to write, or for
    /// [`stage_output_dir`] the directory to receive into.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Move the written file to `destination`, replacing a file that is there.
    ///
    /// For a destination the user picked in a save panel, which has already
    /// asked about replacing.
    ///
    /// # Errors
    /// Returns the error of moving the file, for example when the staged file
    /// was never written.
    pub fn deliver(self, destination: &Path) -> io::Result<()> {
        move_file(&self.path, destination, true)
    }

    /// Move the written file to `destination`, and fail with `AlreadyExists`
    /// instead of replacing a file that is there.
    ///
    /// For an operation that promises not to overwrite anything.
    ///
    /// # Errors
    /// Returns the error of moving the file, or `AlreadyExists`.
    pub fn deliver_new(self, destination: &Path) -> io::Result<()> {
        move_file(&self.path, destination, false)
    }

    /// Move every file of the staged directory into `folder`. A name that is
    /// taken there gets ` (1)`, ` (2)` before its extension, so nothing is
    /// replaced. Returns the final paths.
    ///
    /// # Errors
    /// Returns the first error of reading the staged directory or moving a
    /// file. Files moved before that stay where they went.
    pub fn deliver_all(self, folder: &Path) -> io::Result<Vec<PathBuf>> {
        let mut delivered = Vec::new();
        let mut entries = std::fs::read_dir(&self.path)?
            .collect::<io::Result<Vec<_>>>()?
            .into_iter()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .map(|e| e.path())
            .collect::<Vec<_>>();
        entries.sort();
        for source in entries {
            let Some(name) = source.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let mut attempt = 0_u32;
            loop {
                let target = folder.join(numbered_name(name, attempt));
                match move_file(&source, &target, false) {
                    Ok(()) => {
                        delivered.push(target);
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => attempt += 1,
                    Err(e) => return Err(e),
                }
            }
        }
        Ok(delivered)
    }
}

impl Drop for StagedOutput {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Create the place the daemon writes `file_name` to.
///
/// # Errors
/// Returns an error if `file_name` is not a plain name or the directory cannot
/// be created.
pub fn stage_output(staging_root: &Path, file_name: &str) -> io::Result<StagedOutput> {
    check_file_name(file_name)?;
    let dir = create_unique_dir(staging_root, "out")?;
    let path = dir.join(file_name);
    Ok(StagedOutput { dir, path })
}

/// Create a directory for the daemon to receive files into, to be delivered
/// with [`StagedOutput::deliver_all`].
///
/// # Errors
/// Returns an error if the directory cannot be created.
pub fn stage_output_dir(staging_root: &Path) -> io::Result<StagedOutput> {
    let dir = create_unique_dir(staging_root, "out")?;
    Ok(StagedOutput {
        path: dir.clone(),
        dir,
    })
}

/// `name` with ` (n)` before the extension, or `name` itself for zero.
fn numbered_name(name: &str, n: u32) -> String {
    if n == 0 {
        return name.to_string();
    }
    let path = Path::new(name);
    match (
        path.file_stem().and_then(|s| s.to_str()),
        path.extension().and_then(|e| e.to_str()),
    ) {
        (Some(stem), Some(ext)) if !stem.is_empty() => format!("{stem} ({n}).{ext}"),
        _ => format!("{name} ({n})"),
    }
}

/// Move a file, across volumes if need be.
///
/// A rename is atomic and keeps the file whole, but it fails between volumes,
/// and the destination is usually outside the container. Then the file is
/// copied and the source removed. Without `overwrite`, an existing destination
/// is an error in both ways, decided by the file system and not by a check
/// that a second writer could slip past.
fn move_file(source: &Path, destination: &Path, overwrite: bool) -> io::Result<()> {
    if overwrite {
        if std::fs::rename(source, destination).is_ok() {
            return Ok(());
        }
        std::fs::copy(source, destination)?;
        return std::fs::remove_file(source);
    }
    // A hard link is the rename that refuses to replace.
    if std::fs::hard_link(source, destination).is_ok() {
        return std::fs::remove_file(source);
    }
    let mut input = std::fs::File::open(source)?;
    let mut output = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    if let Err(e) = io::copy(&mut input, &mut output) {
        // Do not leave half a file under the name the user will look for.
        drop(output);
        let _ = std::fs::remove_file(destination);
        return Err(e);
    }
    drop(output);
    std::fs::remove_file(source)
}

/// Remove staged directories whose last change is older than `max_age`.
///
/// Called once at start in the sandbox. A directory in use by an operation
/// that outlives the age is not a case: operations last minutes. Returns how
/// many directories went.
// The count is for a log line; a caller that does not want it loses nothing.
#[allow(clippy::must_use_candidate)]
pub fn sweep_stale(staging_root: &Path, max_age: Duration) -> usize {
    let now = SystemTime::now();
    let mut removed = 0;
    for kind in ["in", "out"] {
        let Ok(entries) = std::fs::read_dir(staging_root.join(kind)) else {
            continue;
        };
        for entry in entries.flatten() {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| now.duration_since(t).ok())
                .is_some_and(|age| age > max_age);
            if old && std::fs::remove_dir_all(entry.path()).is_ok() {
                removed += 1;
            }
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn an_input_is_copied_under_its_own_name_and_removed_on_drop() {
        let root = tempfile::tempdir().unwrap();
        let picked = root.path().join("firmware.bin");
        write(&picked, "image");

        let staged = stage_input(&root.path().join("staging"), &picked).unwrap();
        assert_eq!(staged.path().file_name().unwrap(), "firmware.bin");
        assert_eq!(std::fs::read_to_string(staged.path()).unwrap(), "image");
        assert!(staged.path().starts_with(root.path().join("staging/in")));
        let dir = staged.path().parent().unwrap().to_path_buf();

        drop(staged);
        assert!(!dir.exists(), "the guard removes the unique directory");
        assert!(picked.exists(), "the picked file is never touched");
    }

    #[test]
    fn staging_a_missing_input_fails_and_leaves_nothing_behind() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("staging");
        let err = stage_input(&staging, &root.path().join("absent.bin")).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);
        let left = std::fs::read_dir(staging.join("in")).unwrap().count();
        assert_eq!(left, 0);
    }

    #[test]
    fn two_stagings_of_one_file_do_not_collide() {
        let root = tempfile::tempdir().unwrap();
        let picked = root.path().join("a.bin");
        write(&picked, "x");
        let staging = root.path().join("staging");
        let one = stage_input(&staging, &picked).unwrap();
        let two = stage_input(&staging, &picked).unwrap();
        assert_ne!(one.path(), two.path());
    }

    #[test]
    fn unique_names_differ_in_a_tight_loop() {
        let names: std::collections::HashSet<_> = (0..1000).map(|_| unique_name()).collect();
        assert_eq!(names.len(), 1000);
    }

    #[cfg(unix)]
    #[test]
    fn staged_directories_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let out = stage_output(&root.path().join("staging"), "x.txt").unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(out.path().parent().unwrap()), 0o700);
        assert_eq!(mode(&root.path().join("staging/out")), 0o700);
    }

    #[test]
    fn a_file_name_with_a_separator_is_refused() {
        let root = tempfile::tempdir().unwrap();
        for name in ["", ".", "..", "a/b", "../x", "a\\b"] {
            let err = stage_output(root.path(), name).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "{name:?}");
        }
    }

    #[test]
    fn a_delivered_output_lands_at_the_destination_and_the_place_is_gone() {
        let root = tempfile::tempdir().unwrap();
        let out = stage_output(&root.path().join("staging"), "log.txt").unwrap();
        let dir = out.path().parent().unwrap().to_path_buf();
        write(out.path(), "lines");
        let destination = root.path().join("chosen.txt");

        out.deliver(&destination).unwrap();
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "lines");
        assert!(!dir.exists());
    }

    #[test]
    fn deliver_replaces_what_the_save_panel_already_asked_about() {
        let root = tempfile::tempdir().unwrap();
        let out = stage_output(&root.path().join("staging"), "log.txt").unwrap();
        write(out.path(), "new");
        let destination = root.path().join("chosen.txt");
        write(&destination, "old");
        out.deliver(&destination).unwrap();
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "new");
    }

    #[test]
    fn deliver_new_refuses_to_overwrite_and_keeps_the_existing_file() {
        let root = tempfile::tempdir().unwrap();
        let out = stage_output(&root.path().join("staging"), "dump.bin").unwrap();
        write(out.path(), "new");
        let destination = root.path().join("dump.bin");
        write(&destination, "old");

        let err = out.deliver_new(&destination).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&destination).unwrap(), "old");
    }

    #[test]
    fn a_failed_move_keeps_the_source() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("s.txt");
        write(&source, "data");
        let destination = root.path().join("missing").join("d.txt");
        assert!(move_file(&source, &destination, false).is_err());
        assert!(move_file(&source, &destination, true).is_err());
        assert!(source.exists());
    }

    #[test]
    fn delivering_a_missing_output_reports_an_error() {
        let root = tempfile::tempdir().unwrap();
        let out = stage_output(&root.path().join("staging"), "never.txt").unwrap();
        assert!(out.deliver(&root.path().join("d.txt")).is_err());
    }

    #[test]
    fn dropping_an_output_without_delivering_removes_it() {
        let root = tempfile::tempdir().unwrap();
        let out = stage_output(&root.path().join("staging"), "log.txt").unwrap();
        write(out.path(), "partial");
        let dir = out.path().parent().unwrap().to_path_buf();
        drop(out);
        assert!(!dir.exists());
    }

    #[test]
    fn a_received_directory_is_delivered_with_numbered_names() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("staging");
        let folder = root.path().join("downloads");
        std::fs::create_dir(&folder).unwrap();
        write(&folder.join("a.bin"), "taken");
        write(&folder.join("a (1).bin"), "taken too");
        write(&folder.join("README"), "taken");

        let out = stage_output_dir(&staging).unwrap();
        let dir = out.path().to_path_buf();
        write(&out.path().join("a.bin"), "new a");
        write(&out.path().join("b.txt"), "new b");
        write(&out.path().join("README"), "new readme");

        let mut delivered = out.deliver_all(&folder).unwrap();
        delivered.sort();
        assert_eq!(
            delivered,
            vec![
                folder.join("README (1)"),
                folder.join("a (2).bin"),
                folder.join("b.txt"),
            ]
        );
        assert_eq!(
            std::fs::read_to_string(folder.join("a.bin")).unwrap(),
            "taken"
        );
        assert_eq!(
            std::fs::read_to_string(folder.join("a (2).bin")).unwrap(),
            "new a"
        );
        assert!(!dir.exists());
    }

    #[test]
    fn numbered_names_go_before_the_extension() {
        assert_eq!(numbered_name("a.tar.gz", 0), "a.tar.gz");
        assert_eq!(numbered_name("a.tar.gz", 1), "a.tar (1).gz");
        assert_eq!(numbered_name("noext", 2), "noext (2)");
        assert_eq!(numbered_name(".hidden", 1), ".hidden (1)");
    }

    #[test]
    fn the_sweep_removes_only_what_is_older_than_the_limit() {
        let root = tempfile::tempdir().unwrap();
        let staging = root.path().join("staging");
        let kept = stage_output(&staging, "new.txt").unwrap();
        let old = stage_output(&staging, "old.txt").unwrap();
        let old_dir = old.path().parent().unwrap().to_path_buf();
        // With a zero limit everything counts as old, with a day nothing does.
        assert_eq!(sweep_stale(&staging, STALE_AFTER), 0);
        assert!(old_dir.exists());
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(sweep_stale(&staging, Duration::from_millis(1)), 2);
        assert!(!old_dir.exists());
        // The guards find their directories already gone and do not mind.
        drop(kept);
        drop(old);
    }

    #[test]
    fn the_sweep_of_a_missing_root_is_a_no_op() {
        let root = tempfile::tempdir().unwrap();
        assert_eq!(sweep_stale(&root.path().join("nope"), Duration::ZERO), 0);
    }

    #[test]
    fn the_root_is_below_the_data_directory() {
        assert_eq!(
            staging_root_in(Path::new("/data")),
            Path::new("/data/staging")
        );
    }
}
