// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

//! A local copy of a capture that lives on another machine.
//!
//! The window and the terminal read the capture database of a port straight
//! from disk, which works because the daemon writes it on the same machine.
//! A daemon reached over SSH writes it on its own disk, out of reach. Rather
//! than teach both surfaces a second way of reading, this module keeps a local
//! database in step with the remote one through the same `ReadLines` request
//! the command line uses, and the surfaces read that database as they always
//! have.
//!
//! The copy keeps the remote line ids. Deleting the lines around a line names
//! that line by id, and the id goes back to the daemon that owns the capture,
//! so a local renumbering would delete the wrong lines there.
//!
//! What the copy does not follow on its own is a capture changed by somebody
//! else on the other machine: a `clear` from there is noticed, a deletion of
//! some lines is not, until the surface is opened again. Changes made through
//! the surface itself call [`CaptureMirror::resync`] and are followed at once.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use crate::ipc::IpcClient;
use crate::protocol::{LinesPage, MAX_READ_LIMIT, ReadWindow, RequestPayload, ResponsePayload};
use crate::storage::SqliteStorage;

/// How many of the newest lines a fresh copy starts with.
///
/// One full read. A capture can hold millions of lines and a surface shows the
/// newest ones, so copying all of it over SSH before showing anything would
/// make opening a remote port wait on history nobody scrolls to.
pub const INITIAL_LINES: u32 = MAX_READ_LIMIT;

/// How long one request waits on the remote daemon for new lines.
///
/// The daemon answers as soon as a line arrives, so this sets how often an
/// idle port costs a round trip, not how late a line shows up.
const WAIT_FOR_LINES: Duration = Duration::from_millis(1500);

/// Pause after a failed request, so a lost connection is not retried in a
/// tight loop.
const RETRY_AFTER: Duration = Duration::from_secs(2);

/// Pause between two looks at a remote capture that is still empty.
const EMPTY_POLL: Duration = Duration::from_millis(500);

/// The local copy of one remote port's capture.
pub struct CaptureMirror {
    port: String,
    client: Arc<IpcClient>,
    storage: SqliteStorage,
    /// The newest remote line id held, the `after_id` of the next read.
    after: tokio::sync::Mutex<i64>,
}

impl CaptureMirror {
    /// Open the copy at `path`, emptied, for `port` on the daemon `client`
    /// talks to.
    ///
    /// Emptied because a copy left from an earlier session may describe a
    /// capture that has since been cleared or recreated, and its ids would
    /// then name other lines.
    ///
    /// # Errors
    /// Returns a readable reason when the database cannot be opened.
    pub fn open(path: &Path, port: &str, client: Arc<IpcClient>) -> Result<Arc<Self>, String> {
        let storage =
            SqliteStorage::open(path).map_err(|e| format!("cannot open the local copy: {e}"))?;
        storage
            .clear(None)
            .map_err(|e| format!("cannot empty the local copy: {e}"))?;
        Ok(Arc::new(Self {
            port: port.to_string(),
            client,
            storage,
            after: tokio::sync::Mutex::new(0),
        }))
    }

    /// Fetch what is new, or start over when the remote capture was emptied.
    ///
    /// The first call fetches the newest [`INITIAL_LINES`]. Later calls wait
    /// up to `wait` for a line to arrive.
    ///
    /// # Errors
    /// Returns the reason the request failed.
    pub async fn pull(&self, wait: Duration) -> Result<(), String> {
        let mut after = self.after.lock().await;
        let window = if *after == 0 {
            ReadWindow {
                tail: Some(INITIAL_LINES),
                limit: Some(INITIAL_LINES),
                ..ReadWindow::default()
            }
        } else {
            ReadWindow {
                after_id: Some(*after),
                limit: Some(MAX_READ_LIMIT),
                wait_ms: u64::try_from(wait.as_millis()).ok().filter(|ms| *ms > 0),
                ..ReadWindow::default()
            }
        };
        let page = self.read(window).await?;
        self.apply(&page, &mut after)
    }

    /// Start the copy over from the remote capture as it is now.
    ///
    /// For a surface that has just cleared the capture or deleted lines from
    /// it, so what it reads next matches what the daemon holds.
    ///
    /// # Errors
    /// Returns the reason the local copy could not be emptied or refilled.
    pub async fn resync(&self) -> Result<(), String> {
        let mut after = self.after.lock().await;
        self.storage
            .clear(None)
            .map_err(|e| format!("cannot empty the local copy: {e}"))?;
        *after = 0;
        drop(after);
        self.pull(Duration::ZERO).await
    }

    async fn read(&self, window: ReadWindow) -> Result<LinesPage, String> {
        match self
            .client
            .send(RequestPayload::ReadLines {
                port: self.port.clone(),
                window,
            })
            .await
            .map_err(|e| e.to_string())?
        {
            ResponsePayload::Lines(page) => Ok(page),
            other => Err(format!("unexpected answer to a read: {other:?}")),
        }
    }

    fn apply(&self, page: &LinesPage, after: &mut i64) -> Result<(), String> {
        // An empty remote capture with lines held here means it was cleared
        // over there. Its ids keep counting up, so nothing else needs undoing.
        if page.total_lines == 0 && page.lines.is_empty() && *after > 0 {
            self.storage
                .clear(None)
                .map_err(|e| format!("cannot empty the local copy: {e}"))?;
        }
        if !page.lines.is_empty() {
            self.storage
                .insert_with_ids(&page.lines)
                .map_err(|e| format!("cannot write the local copy: {e}"))?;
        }
        *after = (*after).max(page.next_after_id);
        Ok(())
    }
}

/// Keep `mirror` in step until the returned task is aborted.
pub fn spawn(
    mirror: &Arc<CaptureMirror>,
    runtime: &tokio::runtime::Handle,
) -> tokio::task::JoinHandle<()> {
    let mirror = Arc::clone(mirror);
    runtime.spawn(async move {
        loop {
            match mirror.pull(WAIT_FOR_LINES).await {
                Err(error) => {
                    tracing::debug!(%error, port = %mirror.port, "the remote capture could not be read");
                    tokio::time::sleep(RETRY_AFTER).await;
                }
                // An empty remote capture is asked for without a wait, as
                // the first window always is, and answers at once. Without
                // a pause here the loop would ask again and again until the
                // first line arrives.
                Ok(()) if *mirror.after.lock().await == 0 => {
                    tokio::time::sleep(EMPTY_POLL).await;
                }
                Ok(()) => {}
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::StoredLine;

    fn page(ids: &[i64], total: u64) -> LinesPage {
        LinesPage {
            lines: ids
                .iter()
                .map(|&id| StoredLine {
                    id,
                    timestamp_ns: id * 10,
                    payload: format!("line {id}"),
                })
                .collect(),
            total_lines: total,
            next_after_id: ids.last().copied().unwrap_or(0),
            open_line: None,
        }
    }

    fn mirror(dir: &tempfile::TempDir) -> Arc<CaptureMirror> {
        let client = Arc::new(IpcClient::new(dir.path().join("nobody.sock")));
        CaptureMirror::open(&dir.path().join("copy.db"), "/dev/x", client).expect("open")
    }

    #[test]
    fn the_copy_keeps_the_remote_ids() {
        let dir = tempfile::tempdir().expect("dir");
        let m = mirror(&dir);
        let mut after = 0;
        m.apply(&page(&[41, 42, 47], 3), &mut after).expect("apply");
        assert_eq!(after, 47);
        let ids: Vec<i64> = m
            .storage
            .read_lines(1, 10)
            .expect("read")
            .iter()
            .map(|l| l.id)
            .collect();
        assert_eq!(ids, [41, 42, 47]);
        // A repeated page does not duplicate anything.
        m.apply(&page(&[47], 3), &mut after).expect("apply");
        assert_eq!(m.storage.line_count().expect("count"), 3);
    }

    #[test]
    fn a_remote_clear_empties_the_copy() {
        let dir = tempfile::tempdir().expect("dir");
        let m = mirror(&dir);
        let mut after = 0;
        m.apply(&page(&[1, 2], 2), &mut after).expect("apply");
        let empty = LinesPage {
            lines: Vec::new(),
            total_lines: 0,
            next_after_id: 2,
            open_line: None,
        };
        m.apply(&empty, &mut after).expect("apply");
        assert_eq!(m.storage.line_count().expect("count"), 0);
        // New lines continue the remote numbering.
        m.apply(&page(&[3], 1), &mut after).expect("apply");
        assert_eq!(m.storage.read_lines(1, 10).expect("read")[0].id, 3);
    }

    #[test]
    fn opening_drops_an_old_copy() {
        let dir = tempfile::tempdir().expect("dir");
        let m = mirror(&dir);
        let mut after = 0;
        m.apply(&page(&[1, 2], 2), &mut after).expect("apply");
        drop(m);
        assert_eq!(mirror(&dir).storage.line_count().expect("count"), 0);
    }
}
