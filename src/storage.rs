// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Fabian Schmieder

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

/// Maximum send history entries kept per port.
const SEND_HISTORY_CAP: u32 = 1000;

/// A single stored line from the serial buffer.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredLine {
    /// Monotonically increasing line ID (1-based).
    pub id: i64,
    /// Nanosecond UTC timestamp at ingestion.
    pub timestamp_ns: i64,
    /// The line payload.
    pub payload: String,
}

/// Buffer statistics.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct BufferStats {
    pub total_lines: u64,
    pub total_bytes: u64,
    pub last_timestamp_ns: Option<i64>,
    pub db_size_bytes: u64,
}

/// One side of a line, by id: the lines before it or the lines after it. The
/// line itself is on neither side.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineBound {
    /// Lines with a smaller id.
    Above(i64),
    /// Lines with a larger id.
    Below(i64),
}

impl LineBound {
    /// The line the bound is taken around.
    #[must_use]
    pub const fn id(self) -> i64 {
        match self {
            Self::Above(id) | Self::Below(id) => id,
        }
    }

    /// The SQL condition on `id` and its parameters.
    ///
    /// `through` limits a deletion below a line to the lines up to and
    /// including that id. A capture that is running adds lines at the end;
    /// without the limit, "below" would take lines that arrived after the
    /// person asking had looked, and the count they were shown would not be
    /// what went. It has no meaning above a line, where nothing arrives.
    fn clause(self, through: Option<i64>) -> (&'static str, Vec<i64>) {
        match (self, through) {
            (Self::Above(id), _) => ("id < ?1", vec![id]),
            (Self::Below(id), None) => ("id > ?1", vec![id]),
            (Self::Below(id), Some(last)) => ("id > ?1 AND id <= ?2", vec![id, last]),
        }
    }
}

/// Optional time range for queries.
#[derive(Debug, Clone, Copy)]
pub struct TimeRange {
    pub start_ns: i64,
    pub end_ns: i64,
}

/// Errors from the storage layer.
#[derive(Debug, thiserror::Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid regex: {0}")]
    InvalidRegex(#[from] regex::Error),
    #[error("archive file already exists: {}", .0.display())]
    ArchiveExists(std::path::PathBuf),
}

/// Static counter for generating unique in-memory database URIs.
static NEXT_MEM_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// Connection pragmas applied to every connection.
const PRAGMAS: &str = "PRAGMA busy_timeout=5000;";

/// Pragmas applied to file-backed writer connections only.
const WRITE_PRAGMAS: &str = "PRAGMA journal_mode=WAL;
     PRAGMA synchronous=NORMAL;";

/// One command of the send history, as the searchable list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendHistoryEntry {
    /// What was sent, without the line ending.
    pub command: String,
    /// When it was last sent, in nanoseconds since the Unix epoch.
    pub timestamp_ns: i64,
}

/// Capture schema. The single definition, used by file and in-memory databases
/// alike so that tests exercise the same tables as production.
const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS lines (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        timestamp_ns INTEGER NOT NULL,
        payload TEXT NOT NULL
    );
    CREATE INDEX IF NOT EXISTS idx_timestamp ON lines(timestamp_ns);
    CREATE TABLE IF NOT EXISTS send_history (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        timestamp_ns INTEGER NOT NULL,
        command TEXT NOT NULL
    );
    CREATE TABLE IF NOT EXISTS raw_chunks (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        timestamp_ns INTEGER NOT NULL,
        data BLOB NOT NULL
    );";

/// Running totals of the `lines` table, kept by triggers.
///
/// The byte total was a `SUM` over every payload, a scan of the whole buffer,
/// and it ran on every status request while the port's storage lock was held,
/// so the reader's next insert waited for it. On a buffer of millions of lines
/// that is seconds. The triggers live in the file, so they also count what an
/// older devserial or another process writes. The first open of an existing
/// file counts once, in the same transaction that creates the triggers, so no
/// insert falls between the count and the first trigger.
const TOTALS_TABLE: &str = "CREATE TABLE IF NOT EXISTS line_totals (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        lines INTEGER NOT NULL,
        bytes INTEGER NOT NULL
    );";

const TOTALS_TRIGGERS: &str = "
    CREATE TRIGGER IF NOT EXISTS line_totals_insert AFTER INSERT ON lines BEGIN
        UPDATE line_totals SET lines = lines + 1,
            bytes = bytes + LENGTH(CAST(NEW.payload AS BLOB)) WHERE id = 1;
    END;
    CREATE TRIGGER IF NOT EXISTS line_totals_delete AFTER DELETE ON lines BEGIN
        UPDATE line_totals SET lines = lines - 1,
            bytes = bytes - LENGTH(CAST(OLD.payload AS BLOB)) WHERE id = 1;
    END;
    CREATE TRIGGER IF NOT EXISTS line_totals_update AFTER UPDATE OF payload ON lines BEGIN
        UPDATE line_totals SET bytes = bytes - LENGTH(CAST(OLD.payload AS BLOB))
            + LENGTH(CAST(NEW.payload AS BLOB)) WHERE id = 1;
    END;";

/// Create the totals and their triggers, counting once if they are new.
fn ensure_totals(conn: &mut Connection) -> Result<(), StorageError> {
    let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
    tx.execute_batch(TOTALS_TABLE)?;
    let present: i64 = tx.query_row("SELECT COUNT(*) FROM line_totals", [], |r| r.get(0))?;
    if present == 0 {
        tx.execute(
            "INSERT INTO line_totals (id, lines, bytes)
                SELECT 1, COUNT(*), COALESCE(SUM(LENGTH(CAST(payload AS BLOB))), 0) FROM lines",
            [],
        )?;
    }
    tx.execute_batch(TOTALS_TRIGGERS)?;
    tx.commit()?;
    Ok(())
}

/// SQLite-backed storage for a single port's serial data.
///
/// Maintains separate connections for writing and reading to maximize concurrency
/// under `SQLite` WAL mode, preventing long reads from blocking high-rate ingestion.
pub struct SqliteStorage {
    write_conn: std::sync::Mutex<Connection>,
    read_conn: std::sync::Mutex<Connection>,
    db_path: PathBuf,
}

impl SqliteStorage {
    /// Open or create a database for the given port.
    ///
    /// # Errors
    /// Returns error if the database cannot be opened or initialized.
    pub fn open(path: &Path) -> Result<Self, StorageError> {
        if let Some(parent) = path.parent() {
            crate::paths::create_private_dir(parent)?;
        }

        let existed = path.exists();
        let mut write_conn = Connection::open(path)?;
        // The write-ahead and shared-memory files copy the mode of the main
        // file, so restricting it once covers all three.
        if !existed {
            crate::paths::restrict_to_owner(path)?;
        }
        write_conn.execute_batch(WRITE_PRAGMAS)?;
        write_conn.execute_batch(PRAGMAS)?;
        write_conn.execute_batch(SCHEMA)?;
        ensure_totals(&mut write_conn)?;

        let read_conn = Connection::open(path)?;
        read_conn.execute_batch(PRAGMAS)?;

        Ok(Self {
            write_conn: std::sync::Mutex::new(write_conn),
            read_conn: std::sync::Mutex::new(read_conn),
            db_path: path.to_path_buf(),
        })
    }

    /// Open an in-memory database (for testing).
    ///
    /// Uses `SQLite` shared in-memory URI to allow distinct read and write connections
    /// to operate on the same in-memory database.
    ///
    /// # Errors
    /// Returns error if the database cannot be created.
    pub fn open_memory() -> Result<Self, StorageError> {
        use rusqlite::OpenFlags;

        let mem_id = NEXT_MEM_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let uri = format!("file:devserial_mem_{mem_id}?mode=memory&cache=shared");

        let mut write_conn = Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI,
        )?;
        write_conn.execute_batch(PRAGMAS)?;
        write_conn.execute_batch(SCHEMA)?;
        ensure_totals(&mut write_conn)?;

        let read_conn = Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_URI,
        )?;
        read_conn.execute_batch(PRAGMAS)?;

        Ok(Self {
            write_conn: std::sync::Mutex::new(write_conn),
            read_conn: std::sync::Mutex::new(read_conn),
            db_path: PathBuf::from(":memory:"),
        })
    }

    /// Number of buffered lines.
    ///
    /// Counts over the primary key only, so this stays cheap enough to be
    /// called from polling loops. Use [`Self::get_stats`] when byte totals are
    /// actually needed.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn line_count(&self) -> Result<u64, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let count = conn.query_row("SELECT COUNT(*) FROM lines", [], |r| r.get::<_, i64>(0))?;
        drop(conn);
        count_as_u64(count)
    }

    /// Highest line id, or zero when the buffer is empty.
    ///
    /// Resolved from the primary key index without touching row data, which
    /// makes it the right choice for change detection.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn last_id(&self) -> Result<i64, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let id: i64 = conn.query_row("SELECT COALESCE(MAX(id), 0) FROM lines", [], |r| r.get(0))?;
        drop(conn);
        Ok(id)
    }

    /// First ID in a window of the last `count` retained rows.
    ///
    /// IDs are not positions: trimming and clearing leave gaps in an
    /// AUTOINCREMENT sequence. An offset in descending ID order finds the
    /// requested row even after either operation.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn start_id_from_end(&self, count: u64) -> Result<i64, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if count == 0 {
            let last: i64 =
                conn.query_row("SELECT COALESCE(MAX(id), 0) FROM lines", [], |r| r.get(0))?;
            return Ok(last.saturating_add(1));
        }
        let offset = i64::try_from(count.saturating_sub(1)).unwrap_or(i64::MAX);
        let selected: Option<i64> = conn
            .query_row(
                "SELECT id FROM lines ORDER BY id DESC LIMIT 1 OFFSET ?1",
                params![offset],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(id) = selected {
            return Ok(id);
        }
        conn.query_row("SELECT COALESCE(MIN(id), 1) FROM lines", [], |r| r.get(0))
            .map_err(Into::into)
    }

    /// Insert a batch of lines in a single transaction.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn insert_lines(&self, lines: &[(i64, &str)]) -> Result<(), StorageError> {
        let conn = self
            .write_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = conn.unchecked_transaction()?;
        {
            let mut stmt =
                tx.prepare_cached("INSERT INTO lines (timestamp_ns, payload) VALUES (?1, ?2)")?;
            for &(ts, payload) in lines {
                stmt.execute(params![ts, payload])?;
            }
        }
        tx.commit()?;
        drop(conn);
        Ok(())
    }

    /// Insert lines under the ids they already have, skipping ids present.
    ///
    /// For a mirror of another machine's capture, whose line ids have to be
    /// the remote ones: deleting the lines around a line names it by id, and
    /// that id goes back to the daemon that owns the capture.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn insert_with_ids(&self, lines: &[StoredLine]) -> Result<(), StorageError> {
        let conn = self
            .write_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = conn.unchecked_transaction()?;
        {
            let mut stmt = tx.prepare_cached(
                "INSERT OR IGNORE INTO lines (id, timestamp_ns, payload) VALUES (?1, ?2, ?3)",
            )?;
            for line in lines {
                stmt.execute(params![line.id, line.timestamp_ns, line.payload])?;
            }
        }
        tx.commit()?;
        drop(conn);
        Ok(())
    }

    /// Append chunks of bytes as they arrived, in a single transaction.
    ///
    /// The raw log beside the lines. A line is decoded and loses its
    /// delimiter, and with it the cursor moves and screen clears that made it;
    /// the terminal of a port can only be rebuilt from the bytes themselves.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn insert_chunks(&self, chunks: &[(i64, &[u8])]) -> Result<(), StorageError> {
        if chunks.is_empty() {
            return Ok(());
        }
        let conn = self
            .write_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tx = conn.unchecked_transaction()?;
        {
            let mut stmt =
                tx.prepare_cached("INSERT INTO raw_chunks (timestamp_ns, data) VALUES (?1, ?2)")?;
            for &(ts, data) in chunks {
                stmt.execute(params![ts, data])?;
            }
        }
        tx.commit()?;
        drop(conn);
        Ok(())
    }

    /// The newest raw chunks that together stay within `max_bytes`, oldest
    /// first.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn raw_tail(&self, max_bytes: u64) -> Result<Vec<Vec<u8>>, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let limit = i64::try_from(max_bytes).unwrap_or(i64::MAX);
        let mut stmt = conn.prepare(
            "SELECT data FROM (
                 SELECT id, data, SUM(LENGTH(data)) OVER (ORDER BY id DESC) AS total
                 FROM raw_chunks)
             WHERE total <= ?1 ORDER BY id",
        )?;
        let chunks = stmt
            .query_map(params![limit], |row| row.get::<_, Vec<u8>>(0))?
            .collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        drop(conn);
        Ok(chunks)
    }

    /// Chunks of the raw log after `after_id`, oldest first, up to
    /// `max_bytes` in whole chunks: at least one when there is one, however
    /// large it is. `since_ns` leaves out what arrived at or before it.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn read_chunks(
        &self,
        after_id: i64,
        since_ns: Option<i64>,
        max_bytes: u64,
    ) -> Result<Vec<crate::protocol::RawChunk>, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare_cached(
            "SELECT id, timestamp_ns, data FROM raw_chunks
             WHERE id > ?1 AND timestamp_ns > ?2 ORDER BY id",
        )?;
        // Stepped by hand and stopped at the size limit, so that a read from
        // the start of a full log does not load all of it for one page.
        let mut rows = stmt.query(params![after_id, since_ns.unwrap_or(i64::MIN)])?;
        let mut chunks = Vec::new();
        let mut total: u64 = 0;
        while let Some(row) = rows.next()? {
            let data: Vec<u8> = row.get(2)?;
            total = total.saturating_add(data.len() as u64);
            if total > max_bytes && !chunks.is_empty() {
                break;
            }
            chunks.push(crate::protocol::RawChunk {
                id: row.get(0)?,
                timestamp_ns: row.get(1)?,
                data,
            });
        }
        drop(rows);
        drop(stmt);
        drop(conn);
        Ok(chunks)
    }

    /// The id before the newest chunks that together hold at most
    /// `max_bytes`: what to read after to get that tail. When the newest
    /// chunk alone is larger, it is the tail.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn chunk_tail_start(&self, max_bytes: u64) -> Result<i64, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let newest = || {
            conn.query_row("SELECT COALESCE(MAX(id), 0) FROM raw_chunks", [], |row| {
                row.get::<_, i64>(0)
            })
        };
        if max_bytes == 0 {
            // No tail at all: what comes after the newest chunk.
            let start = newest()?;
            drop(conn);
            return Ok(start);
        }
        let limit = i64::try_from(max_bytes).unwrap_or(i64::MAX);
        let first: Option<i64> = conn.query_row(
            "SELECT MIN(id) FROM (
                 SELECT id, SUM(LENGTH(data)) OVER (ORDER BY id DESC) AS total
                 FROM raw_chunks)
             WHERE total <= ?1",
            params![limit],
            |row| row.get(0),
        )?;
        let start = match first {
            Some(id) => id - 1,
            None => newest()? - 1,
        };
        drop(conn);
        Ok(start.max(0))
    }

    /// The oldest and the newest chunk id held, `(0, 0)` for an empty log.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn chunk_id_range(&self) -> Result<(i64, i64), StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let range = conn.query_row(
            "SELECT COALESCE(MIN(id), 0), COALESCE(MAX(id), 0) FROM raw_chunks",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        drop(conn);
        Ok(range)
    }

    /// Bytes held in the raw log.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn raw_bytes(&self) -> Result<u64, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let total = conn.query_row(
            "SELECT COALESCE(SUM(LENGTH(data)), 0) FROM raw_chunks",
            [],
            |r| r.get::<_, i64>(0),
        )?;
        drop(conn);
        count_as_u64(total)
    }

    /// Drop the oldest raw chunks until the log fits in `max_bytes`.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn trim_raw(&self, max_bytes: u64) -> Result<(), StorageError> {
        let conn = self
            .write_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let limit = i64::try_from(max_bytes).unwrap_or(i64::MAX);
        conn.execute(
            "DELETE FROM raw_chunks WHERE id <= (
                 SELECT id FROM (
                     SELECT id, SUM(LENGTH(data)) OVER (ORDER BY id DESC) AS total
                     FROM raw_chunks)
                 WHERE total > ?1 ORDER BY id DESC LIMIT 1)",
            params![limit],
        )?;
        drop(conn);
        Ok(())
    }

    /// Read lines starting from `start_id` (inclusive), up to `count` lines.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn read_lines(&self, start_id: i64, count: u32) -> Result<Vec<StoredLine>, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare_cached(
            "SELECT id, timestamp_ns, payload FROM lines WHERE id >= ?1 ORDER BY id LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![start_id, count], map_row)?;
        let res = rows.collect::<Result<Vec<_>, _>>().map_err(Into::into);
        drop(stmt);
        drop(conn);
        res
    }

    /// Read from an ID while also applying a timestamp lower bound.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn read_lines_since(
        &self,
        start_id: i64,
        since_ns: i64,
        count: u32,
    ) -> Result<Vec<StoredLine>, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare_cached(
            "SELECT id, timestamp_ns, payload FROM lines \
             WHERE id >= ?1 AND timestamp_ns >= ?2 ORDER BY id LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![start_id, since_ns, count], map_row)?;
        let res = rows.collect::<Result<Vec<_>, _>>().map_err(Into::into);
        drop(stmt);
        drop(conn);
        res
    }

    /// Get buffer statistics.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn get_stats(&self) -> Result<BufferStats, StorageError> {
        let (total_lines, total_bytes, last_timestamp_ns) = {
            let conn = self
                .read_conn
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            // Bytes, not characters: `LENGTH` of text stops at a NUL, so the
            // triggers count the payload cast to a blob.
            let (lines, bytes) = conn.query_row(
                "SELECT lines, bytes FROM line_totals WHERE id = 1",
                [],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
            )?;
            let total_lines = count_as_u64(lines)?;
            let total_bytes = count_as_u64(bytes)?;
            let last_timestamp_ns: Option<i64> =
                conn.query_row("SELECT MAX(timestamp_ns) FROM lines", [], |r| r.get(0))?;
            drop(conn);
            (total_lines, total_bytes, last_timestamp_ns)
        };

        let db_size_bytes = std::fs::metadata(&self.db_path).map_or(0, |m| m.len());

        Ok(BufferStats {
            total_lines,
            total_bytes,
            last_timestamp_ns,
            db_size_bytes,
        })
    }

    /// Search for lines containing a substring, optionally within a time range.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn search_substring(
        &self,
        query: &str,
        time_range: Option<TimeRange>,
        limit: u32,
    ) -> Result<Vec<StoredLine>, StorageError> {
        // `instr` on BLOBs compares bytes: it has no pattern syntax to escape,
        // does not stop at an embedded NUL and does not fold case, which
        // `LIKE` would do for ASCII only.
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let res = if let Some(tr) = time_range {
            let mut stmt = conn.prepare_cached(
                "SELECT id, timestamp_ns, payload FROM lines \
                 WHERE instr(CAST(payload AS BLOB), CAST(?1 AS BLOB)) > 0 AND timestamp_ns >= ?2 AND timestamp_ns <= ?3 \
                 ORDER BY id LIMIT ?4",
            )?;
            let rows = stmt.query_map(params![query, tr.start_ns, tr.end_ns, limit], map_row)?;
            let r = rows.collect::<Result<Vec<_>, _>>().map_err(Into::into);
            drop(stmt);
            r
        } else {
            let mut stmt = conn.prepare_cached(
                "SELECT id, timestamp_ns, payload FROM lines \
                 WHERE instr(CAST(payload AS BLOB), CAST(?1 AS BLOB)) > 0 ORDER BY id LIMIT ?2",
            )?;
            let rows = stmt.query_map(params![query, limit], map_row)?;
            let r = rows.collect::<Result<Vec<_>, _>>().map_err(Into::into);
            drop(stmt);
            r
        };
        drop(conn);
        res
    }

    /// Search for lines within a time range.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn search_time_range(
        &self,
        start_ns: i64,
        end_ns: i64,
        limit: u32,
    ) -> Result<Vec<StoredLine>, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare_cached(
            "SELECT id, timestamp_ns, payload FROM lines \
             WHERE timestamp_ns >= ?1 AND timestamp_ns <= ?2 ORDER BY id LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![start_ns, end_ns, limit], map_row)?;
        let res = rows.collect::<Result<Vec<_>, _>>().map_err(Into::into);
        drop(stmt);
        drop(conn);
        res
    }

    /// Clear all lines. If `archive_path` is provided, copy the DB there first.
    ///
    /// # Errors
    /// Returns error on `SQLite` or IO failure.
    pub fn clear(&self, archive_path: Option<&Path>) -> Result<(), StorageError> {
        let conn = self
            .write_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(archive) = archive_path {
            Self::archive_to(&conn, archive)?;
        }

        let tx = conn.unchecked_transaction()?;
        tx.execute_batch("DELETE FROM lines; DELETE FROM raw_chunks;")?;
        tx.commit()?;
        Self::compact_and_truncate(&conn)?;
        drop(conn);
        Ok(())
    }

    /// Compact the file and empty the write-ahead log, so deleted rows do not
    /// stay readable in free pages or in the log.
    ///
    /// `VACUUM` cannot run inside a transaction, so callers commit first.
    fn compact_and_truncate(conn: &rusqlite::Connection) -> Result<(), StorageError> {
        conn.execute_batch("VACUUM;")?;
        // The checkpoint can be refused while a reader is busy; the deletion
        // has happened either way, so that is not an error of the caller.
        let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
        Ok(())
    }

    /// Write a consistent copy of the database to `archive`.
    fn archive_to(conn: &rusqlite::Connection, archive: &Path) -> Result<(), StorageError> {
        if let Some(parent) = archive.parent()
            && !parent.as_os_str().is_empty()
        {
            crate::paths::create_private_dir(parent)?;
        }
        if archive.exists() {
            return Err(StorageError::ArchiveExists(archive.to_path_buf()));
        }
        // `VACUUM INTO` writes a consistent snapshot including everything
        // still sitting in the write-ahead log. A plain file copy would
        // silently drop the newest lines.
        let target = archive.to_string_lossy().replace('\'', "''");
        conn.execute_batch(&format!("VACUUM INTO '{target}';"))?;
        crate::paths::restrict_to_owner(archive)?;
        Ok(())
    }

    /// How many lines lie on one side of a line, not counting that line.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn count_around(
        &self,
        bound: LineBound,
        through: Option<i64>,
    ) -> Result<u64, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (condition, parameters) = bound.clause(through);
        let count = conn.query_row(
            &format!("SELECT COUNT(*) FROM lines WHERE {condition}"),
            rusqlite::params_from_iter(parameters),
            |r| r.get::<_, i64>(0),
        )?;
        drop(conn);
        count_as_u64(count)
    }

    /// Delete the lines on one side of a line; that line and the other side
    /// stay. If `archive_path` is provided, the whole database is copied
    /// there first.
    ///
    /// The file is compacted afterwards and the write-ahead log emptied, so
    /// what was deleted does not stay readable in the free pages of the file
    /// or in the log. That is the reason for deleting lines, more often than
    /// the space.
    ///
    /// `through` ends a deletion below a line at that id; see
    /// [`LineBound`]. Returns how many lines were deleted.
    ///
    /// # Errors
    /// Returns error on `SQLite` or IO failure. Nothing is deleted when the
    /// copy fails.
    pub fn delete_around(
        &self,
        bound: LineBound,
        through: Option<i64>,
        archive_path: Option<&Path>,
    ) -> Result<u64, StorageError> {
        let conn = self
            .write_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(archive) = archive_path {
            Self::archive_to(&conn, archive)?;
        }

        // One transaction, so a failure cannot leave the raw bytes gone and
        // the lines still there, or the other way round.
        let tx = conn.unchecked_transaction()?;
        Self::delete_raw_around(&tx, bound, through)?;
        let (condition, parameters) = bound.clause(through);
        let deleted = tx.execute(
            &format!("DELETE FROM lines WHERE {condition}"),
            rusqlite::params_from_iter(parameters),
        )?;
        tx.commit()?;
        Self::compact_and_truncate(&conn)?;
        drop(conn);
        count_as_u64(i64::try_from(deleted).unwrap_or(i64::MAX))
    }

    /// Delete the raw bytes on the side of a line that its lines are deleted
    /// from.
    ///
    /// Chunks do not map onto lines: one chunk can end one line and start the
    /// next. The cut is therefore made by time and errs towards deleting, so
    /// the chunk that completed the line kept goes too. That costs the
    /// rebuilt screen a little of that line; the other way round, text the
    /// person deleted would survive in the raw log.
    fn delete_raw_around(
        conn: &rusqlite::Connection,
        bound: LineBound,
        through: Option<i64>,
    ) -> Result<(), StorageError> {
        let at = |id: i64| -> Result<Option<i64>, StorageError> {
            Ok(conn
                .query_row(
                    "SELECT timestamp_ns FROM lines WHERE id = ?1",
                    params![id],
                    |r| r.get(0),
                )
                .optional()?)
        };
        // The line the cut is made at is the bound itself. When it is gone
        // (deleted earlier, or a stale id), the nearest line that survives on
        // the kept side stands in for it, so the raw bytes still follow the
        // lines. With no such line, everything on the deleted side goes.
        let nearest = |sql: &str| -> Result<Option<i64>, StorageError> {
            Ok(conn
                .query_row(sql, params![bound.id()], |r| r.get(0))
                .optional()?)
        };
        let anchor = match bound {
            LineBound::Above(_) => {
                nearest("SELECT timestamp_ns FROM lines WHERE id >= ?1 ORDER BY id LIMIT 1")?
                    .unwrap_or(i64::MAX)
            }
            LineBound::Below(_) => {
                nearest("SELECT timestamp_ns FROM lines WHERE id <= ?1 ORDER BY id DESC LIMIT 1")?
                    .unwrap_or(i64::MIN)
            }
        };
        match (bound, through) {
            (LineBound::Above(_), _) => conn.execute(
                "DELETE FROM raw_chunks WHERE timestamp_ns <= ?1",
                params![anchor],
            )?,
            (LineBound::Below(_), Some(last)) => {
                let end = at(last)?.unwrap_or(i64::MAX);
                conn.execute(
                    "DELETE FROM raw_chunks WHERE timestamp_ns >= ?1 AND timestamp_ns <= ?2",
                    params![anchor, end],
                )?
            }
            (LineBound::Below(_), None) => conn.execute(
                "DELETE FROM raw_chunks WHERE timestamp_ns >= ?1",
                params![anchor],
            )?,
        };
        Ok(())
    }

    /// Scan lines from `start_id` upwards, keeping those the predicate accepts.
    ///
    /// Reads in pages instead of pulling a fixed multiple of `limit` into
    /// memory, so a match far into a large buffer is still found. The returned
    /// flag reports whether scanning stopped at `max_scan` before the buffer
    /// was exhausted, which lets callers say "no match in the range scanned"
    /// instead of implying "no match at all".
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn scan_filtered(
        &self,
        start_id: i64,
        time_range: Option<TimeRange>,
        limit: u32,
        max_scan: u64,
        keep: &dyn Fn(&StoredLine) -> bool,
    ) -> Result<(Vec<StoredLine>, bool), StorageError> {
        const PAGE: u32 = 4096;

        let mut found = Vec::new();
        let mut cursor = start_id;
        let mut scanned: u64 = 0;

        loop {
            if found.len() >= limit as usize {
                return Ok((found, false));
            }
            if scanned >= max_scan {
                return Ok((found, true));
            }

            let page = self.read_lines(cursor, PAGE)?;
            if page.is_empty() {
                return Ok((found, false));
            }

            for line in page {
                cursor = line.id + 1;
                scanned += 1;
                let in_range = time_range.is_none_or(|tr| {
                    line.timestamp_ns >= tr.start_ns && line.timestamp_ns <= tr.end_ns
                });
                if in_range && keep(&line) {
                    found.push(line);
                    if found.len() >= limit as usize {
                        return Ok((found, false));
                    }
                }
            }
        }
    }

    /// Export a range of lines by ID (inclusive).
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn export_range(
        &self,
        start_id: i64,
        end_id: i64,
    ) -> Result<Vec<StoredLine>, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare_cached(
            "SELECT id, timestamp_ns, payload FROM lines \
             WHERE id >= ?1 AND id <= ?2 ORDER BY id",
        )?;
        let rows = stmt.query_map(params![start_id, end_id], map_row)?;
        let res = rows.collect::<Result<Vec<_>, _>>().map_err(Into::into);
        drop(stmt);
        drop(conn);
        res
    }

    /// Append a command to send history (caps at 1000 entries).
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn append_send_history(&self, command: &str) -> Result<(), StorageError> {
        let ts = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(0);
        let conn = self
            .write_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "INSERT INTO send_history (timestamp_ns, command) VALUES (?1, ?2)",
            params![ts, command],
        )?;
        // Trim to cap
        conn.execute(
            "DELETE FROM send_history WHERE id NOT IN (SELECT id FROM send_history ORDER BY id DESC LIMIT ?1)",
            params![SEND_HISTORY_CAP],
        )?;
        drop(conn);
        Ok(())
    }

    /// Load the most recent send history entries.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn load_send_history(&self, limit: u32) -> Result<Vec<String>, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt =
            conn.prepare_cached("SELECT command FROM send_history ORDER BY id DESC LIMIT ?1")?;
        let rows = stmt.query_map(params![limit], |row| row.get::<_, String>(0))?;
        let mut history: Vec<String> = rows.collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        drop(conn);
        history.reverse(); // oldest first
        Ok(history)
    }

    /// The send history for the searchable list: each command once, at the
    /// time it was last sent, newest first.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn load_send_history_entries(
        &self,
        limit: u32,
    ) -> Result<Vec<SendHistoryEntry>, StorageError> {
        let conn = self
            .read_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut stmt = conn.prepare_cached(
            // Older daemons kept a command with the line ending it was sent
            // with; without it, it is the same command.
            "SELECT rtrim(command, char(13, 10)) AS bare, MAX(timestamp_ns), MAX(id) AS last \
             FROM send_history WHERE bare <> '' GROUP BY bare ORDER BY last DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map(params![limit], |row| {
            Ok(SendHistoryEntry {
                command: row.get(0)?,
                timestamp_ns: row.get(1)?,
            })
        })?;
        let entries = rows.collect::<Result<Vec<_>, _>>()?;
        drop(stmt);
        drop(conn);
        Ok(entries)
    }

    /// Delete every occurrence of a command from the send history, also
    /// where it was kept with a line ending.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn delete_send_history_command(&self, command: &str) -> Result<(), StorageError> {
        let conn = self
            .write_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute(
            "DELETE FROM send_history WHERE rtrim(command, char(13, 10)) = ?1",
            params![command],
        )?;
        drop(conn);
        Ok(())
    }

    /// Delete the whole send history of this port.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn clear_send_history(&self) -> Result<(), StorageError> {
        let conn = self
            .write_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        conn.execute("DELETE FROM send_history", [])?;
        drop(conn);
        Ok(())
    }

    /// Trim buffer to keep only the most recent `max_lines`. No-op if 0.
    ///
    /// # Errors
    /// Returns error on `SQLite` failure.
    pub fn trim_lines(&self, max_lines: u64) -> Result<(), StorageError> {
        if max_lines == 0 {
            return Ok(());
        }
        let conn = self
            .write_conn
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // SQLite binds signed 64-bit integers, so the limit goes in as i64. A
        // limit above i64::MAX means "keep everything", and i64::MAX already
        // exceeds any row count SQLite can hold, so clamping keeps that intent.
        let limit = i64::try_from(max_lines).unwrap_or(i64::MAX);
        conn.execute(
            "DELETE FROM lines WHERE id NOT IN (SELECT id FROM lines ORDER BY id DESC LIMIT ?1)",
            params![limit],
        )?;
        drop(conn);
        Ok(())
    }

    /// Get the path to the database file.
    #[must_use]
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }
}

/// Map a `(id, timestamp_ns, payload)` row onto a [`StoredLine`].
/// Converts a SQLite integer that cannot be negative into `u64`.
///
/// rusqlite 0.40 no longer implements `FromSql` for `u64`, because SQLite
/// stores signed 64-bit integers and a value above `i64::MAX` could not round
/// trip. Every caller here reads a `COUNT` or a `SUM(LENGTH(...))`, neither of
/// which SQLite can report as negative, so the error path is unreachable in
/// practice. It is still reported rather than clamped: a negative count would
/// mean the engine broke its own contract, and silently turning that into a
/// plausible number would hide it.
fn count_as_u64(value: i64) -> Result<u64, StorageError> {
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, value).into())
}

fn map_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredLine> {
    Ok(StoredLine {
        id: row.get(0)?,
        timestamp_ns: row.get(1)?,
        payload: row.get(2)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    fn make_storage() -> SqliteStorage {
        SqliteStorage::open_memory().unwrap()
    }

    #[test]
    fn send_history_entries_are_unique_and_newest_first() {
        let s = make_storage();
        for command in ["ls", "uname -a", "ls", "df -h"] {
            s.append_send_history(command).unwrap();
        }
        let entries = s.load_send_history_entries(10).unwrap();
        let commands: Vec<_> = entries.iter().map(|e| e.command.as_str()).collect();
        assert_eq!(commands, ["df -h", "ls", "uname -a"]);
        assert_eq!(s.load_send_history_entries(2).unwrap().len(), 2);
    }

    #[test]
    fn send_history_entries_ignore_a_kept_line_ending() {
        let s = make_storage();
        for command in ["ls\r\n", "ls", "uname -a\n", "\r\n"] {
            s.append_send_history(command).unwrap();
        }
        let entries = s.load_send_history_entries(10).unwrap();
        let commands: Vec<_> = entries.iter().map(|e| e.command.as_str()).collect();
        assert_eq!(commands, ["uname -a", "ls"]);
        s.delete_send_history_command("ls").unwrap();
        assert_eq!(s.load_send_history(10).unwrap(), ["uname -a\n", "\r\n"]);
    }

    #[test]
    fn send_history_delete_removes_every_occurrence() {
        let s = make_storage();
        for command in ["ls", "reboot", "ls", "reboot"] {
            s.append_send_history(command).unwrap();
        }
        s.delete_send_history_command("reboot").unwrap();
        assert_eq!(s.load_send_history(10).unwrap(), ["ls", "ls"]);
        s.clear_send_history().unwrap();
        assert_eq!(s.load_send_history(10).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn test_insert_and_read_single() {
        let s = make_storage();
        s.insert_lines(&[(1_000_000, "hello")]).unwrap();

        let lines = s.read_lines(1, 10).unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].id, 1);
        assert_eq!(lines[0].timestamp_ns, 1_000_000);
        assert_eq!(lines[0].payload, "hello");
    }

    #[test]
    fn test_insert_batch_ordering() {
        let s = make_storage();
        let batch: Vec<(i64, &str)> = (0..100).map(|i| (i * 1000, "line")).collect();
        s.insert_lines(&batch).unwrap();

        let lines = s.read_lines(1, 100).unwrap();
        assert_eq!(lines.len(), 100);
        for (i, line) in lines.iter().enumerate() {
            assert_eq!(line.id, i64::try_from(i + 1).unwrap());
        }
    }

    #[test]
    fn test_insert_10k_no_gaps() {
        let s = make_storage();
        let batch: Vec<(i64, &str)> = (0..10_000).map(|i| (i * 1000, "data")).collect();
        s.insert_lines(&batch).unwrap();

        let lines = s.read_lines(1, 10_000).unwrap();
        assert_eq!(lines.len(), 10_000);
        for (i, line) in lines.iter().enumerate() {
            assert_eq!(line.id, i64::try_from(i + 1).unwrap());
        }
    }

    #[test]
    fn test_read_range() {
        let s = make_storage();
        let batch: Vec<(i64, &str)> = (0..1000).map(|i| (i * 1000, "x")).collect();
        s.insert_lines(&batch).unwrap();

        let lines = s.read_lines(500, 50).unwrap();
        assert_eq!(lines.len(), 50);
        assert_eq!(lines[0].id, 500);
        assert_eq!(lines[49].id, 549);
    }

    #[test]
    fn test_read_past_end() {
        let s = make_storage();
        s.insert_lines(&[(1000, "only")]).unwrap();

        let lines = s.read_lines(100, 50).unwrap();
        assert!(lines.is_empty(), "{lines:?}");
    }

    #[test]
    fn count_as_u64_rejects_a_negative_count() {
        // Unreachable through SQLite, but the conversion must report rather
        // than clamp, so the boundary is pinned by a test.
        assert_eq!(count_as_u64(0).unwrap(), 0);
        assert_eq!(count_as_u64(i64::MAX).unwrap(), i64::MAX.unsigned_abs());
        assert!(count_as_u64(-1).is_err());
    }

    #[test]
    fn test_get_stats() {
        let s = make_storage();
        s.insert_lines(&[(1000, "hello"), (2000, "world!")])
            .unwrap();

        let stats = s.get_stats().unwrap();
        assert_eq!(stats.total_lines, 2);
        assert_eq!(stats.total_bytes, 11); // "hello" + "world!"
        assert_eq!(stats.last_timestamp_ns, Some(2000));
    }

    #[test]
    fn test_search_substring() {
        let s = make_storage();
        s.insert_lines(&[
            (1000, "[INFO] all good"),
            (2000, "[ERROR] something broke"),
            (3000, "[INFO] recovered"),
            (4000, "[ERROR] again"),
        ])
        .unwrap();

        let results = s.search_substring("ERROR", None, 100).unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].id, 2);
        assert_eq!(results[1].id, 4);
    }

    #[test]
    fn substring_search_treats_sql_wildcards_as_literal_text() {
        let s = make_storage();
        s.insert_lines(&[(1000, "A_B 100% \\ path"), (2000, "AxB 1000 path")])
            .unwrap();

        for query in ["A_B", "100%", "\\"] {
            let results = s.search_substring(query, None, 10).unwrap();
            assert_eq!(results.len(), 1, "query {query}");
            assert_eq!(results[0].id, 1);

            let timed = s
                .search_substring(
                    query,
                    Some(TimeRange {
                        start_ns: 0,
                        end_ns: 2000,
                    }),
                    10,
                )
                .unwrap();
            assert_eq!(timed.len(), 1, "timed query {query}");
        }
    }

    #[test]
    fn test_search_substring_with_time_range() {
        let s = make_storage();
        s.insert_lines(&[
            (1000, "[ERROR] early"),
            (5000, "[ERROR] middle"),
            (9000, "[ERROR] late"),
        ])
        .unwrap();

        let results = s
            .search_substring(
                "ERROR",
                Some(TimeRange {
                    start_ns: 4000,
                    end_ns: 6000,
                }),
                100,
            )
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].payload, "[ERROR] middle");
    }

    #[test]
    fn test_search_time_range() {
        let s = make_storage();
        s.insert_lines(&[(1000, "a"), (2000, "b"), (3000, "c"), (4000, "d")])
            .unwrap();

        let results = s.search_time_range(2000, 3000, 100).unwrap();
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].payload, "b");
        assert_eq!(results[1].payload, "c");
    }

    #[test]
    fn retained_row_positions_use_ids_not_row_count() {
        let s = make_storage();
        s.insert_lines(&[(1, "a"), (2, "b"), (3, "c"), (4, "d"), (5, "e")])
            .unwrap();
        s.trim_lines(3).unwrap();

        assert_eq!(s.line_count().unwrap(), 3);
        assert_eq!(s.start_id_from_end(2).unwrap(), 4);
        assert_eq!(s.start_id_from_end(10).unwrap(), 3);
        assert_eq!(s.start_id_from_end(0).unwrap(), 6);
        let recent = s.read_lines(s.start_id_from_end(2).unwrap(), 10).unwrap();
        assert_eq!(
            recent.iter().map(|line| line.id).collect::<Vec<_>>(),
            vec![4, 5]
        );

        s.clear(None).unwrap();
        s.insert_lines(&[(6, "after clear")]).unwrap();
        assert_eq!(s.start_id_from_end(1).unwrap(), 6);
    }

    #[test]
    fn timestamp_filter_and_id_cursor_intersect() {
        let s = make_storage();
        s.insert_lines(&[(1000, "old"), (2000, "first"), (3000, "second")])
            .unwrap();
        let page = s.read_lines_since(3, 2000, 10).unwrap();
        assert_eq!(page.len(), 1);
        assert_eq!(page[0].payload, "second");
        let after_the_end = s.read_lines_since(4, 2000, 10).unwrap();
        assert!(after_the_end.is_empty(), "{after_the_end:?}");
    }

    #[test]
    fn test_clear_no_archive() {
        let s = make_storage();
        s.insert_lines(&[(1000, "data")]).unwrap();
        s.clear(None).unwrap();

        let stats = s.get_stats().unwrap();
        assert_eq!(stats.total_lines, 0);
    }

    #[test]
    fn test_clear_with_archive() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let archive_path = dir.path().join("archive.db");

        let s = SqliteStorage::open(&db_path).unwrap();
        s.insert_lines(&[(1000, "preserved")]).unwrap();
        s.clear(Some(&archive_path)).unwrap();

        // Active DB is empty
        assert_eq!(s.get_stats().unwrap().total_lines, 0);
        // Archive exists
        assert!(archive_path.exists());
    }

    #[test]
    fn test_export_range() {
        let s = make_storage();
        let batch: Vec<(i64, &str)> = (0..100).map(|i| (i * 1000, "line")).collect();
        s.insert_lines(&batch).unwrap();

        let exported = s.export_range(10, 20).unwrap();
        assert_eq!(exported.len(), 11); // inclusive
        assert_eq!(exported[0].id, 10);
        assert_eq!(exported[10].id, 20);
    }

    #[test]
    fn test_stress_100k_lines() {
        let s = make_storage();
        // Insert in batches of 1000
        for batch_start in (0..100_000).step_by(1000) {
            let batch: Vec<(i64, &str)> = (batch_start..batch_start + 1000)
                .map(|i| (i * 1000, "stress"))
                .collect();
            s.insert_lines(&batch).unwrap();
        }

        let stats = s.get_stats().unwrap();
        assert_eq!(stats.total_lines, 100_000);

        // Verify no gaps: check first and last
        let first = s.read_lines(1, 1).unwrap();
        assert_eq!(first[0].id, 1);

        let last = s.read_lines(100_000, 1).unwrap();
        assert_eq!(last[0].id, 100_000);
    }

    #[test]
    fn test_file_based_storage() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("port.db");

        let s = SqliteStorage::open(&db_path).unwrap();
        s.insert_lines(&[(1000, "persistent")]).unwrap();

        let stats = s.get_stats().unwrap();
        assert_eq!(stats.total_lines, 1);
        assert!(stats.db_size_bytes > 0);
    }

    #[tokio::test]
    async fn test_concurrent_read_and_write() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("concurrent.db");
        let storage = Arc::new(SqliteStorage::open(&db_path).unwrap());

        let storage_writer = Arc::clone(&storage);
        let write_handle = tokio::spawn(async move {
            for chunk in 0..50 {
                let lines: Vec<(i64, &str)> = (0..10)
                    .map(|i| ((chunk * 10 + i) * 1000, "concurrent_line"))
                    .collect();
                storage_writer.insert_lines(&lines).unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(2)).await;
            }
        });

        let storage_reader = Arc::clone(&storage);
        let read_handle = tokio::spawn(async move {
            let mut read_count = 0;
            for _ in 0..25 {
                let stats = storage_reader.get_stats().unwrap();
                let results = storage_reader
                    .search_substring("concurrent", None, 100)
                    .unwrap();
                if !results.is_empty() {
                    read_count += 1;
                }
                assert!(stats.total_lines <= 500);
                tokio::time::sleep(std::time::Duration::from_millis(3)).await;
            }
            read_count
        });

        write_handle.await.unwrap();
        let read_count = read_handle.await.unwrap();
        assert!(read_count > 0);

        let final_stats = storage.get_stats().unwrap();
        assert_eq!(final_stats.total_lines, 500);
    }

    #[test]
    fn deleting_around_a_line_keeps_that_line_and_the_other_side() {
        let storage = SqliteStorage::open_memory().expect("storage");
        let lines: Vec<(i64, String)> = (1..=10).map(|i| (i, format!("line {i}"))).collect();
        let refs: Vec<(i64, &str)> = lines.iter().map(|(t, p)| (*t, p.as_str())).collect();
        storage.insert_lines(&refs).expect("insert");

        // Counting does not delete, and the line itself is on neither side.
        assert_eq!(storage.count_around(LineBound::Above(4), None).unwrap(), 3);
        assert_eq!(storage.count_around(LineBound::Below(4), None).unwrap(), 6);
        assert_eq!(storage.line_count().unwrap(), 10);

        assert_eq!(
            storage
                .delete_around(LineBound::Above(4), None, None)
                .unwrap(),
            3
        );
        let left: Vec<i64> = storage
            .read_lines(1, 100)
            .unwrap()
            .iter()
            .map(|l| l.id)
            .collect();
        assert_eq!(left, vec![4, 5, 6, 7, 8, 9, 10]);

        assert_eq!(
            storage
                .delete_around(LineBound::Below(7), None, None)
                .unwrap(),
            3
        );
        let left: Vec<i64> = storage
            .read_lines(1, 100)
            .unwrap()
            .iter()
            .map(|l| l.id)
            .collect();
        assert_eq!(left, vec![4, 5, 6, 7]);

        // A bound with nothing on its side deletes nothing.
        assert_eq!(
            storage
                .delete_around(LineBound::Above(4), None, None)
                .unwrap(),
            0
        );
        assert_eq!(
            storage
                .delete_around(LineBound::Below(7), None, None)
                .unwrap(),
            0
        );
        assert_eq!(storage.line_count().unwrap(), 4);

        // Ids go on counting past a deleted tail, so no cursor is reused.
        storage.insert_lines(&[(11, "after")]).unwrap();
        assert_eq!(storage.last_id().unwrap(), 11);
    }

    #[test]
    fn a_copy_comes_first_and_a_failed_copy_deletes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let storage = SqliteStorage::open_memory().expect("storage");
        storage
            .insert_lines(&[(1, "one"), (2, "two"), (3, "three")])
            .unwrap();
        let archive = directory.path().join("copy.db");

        assert_eq!(
            storage
                .delete_around(LineBound::Above(3), None, Some(&archive))
                .unwrap(),
            2
        );
        // The copy holds what was there before.
        let copy = SqliteStorage::open(&archive).expect("the copy opens");
        assert_eq!(copy.line_count().unwrap(), 3);
        assert_eq!(storage.line_count().unwrap(), 1);

        // Counter-probe: a copy that already exists is refused, and then
        // nothing is deleted.
        let again = storage.delete_around(LineBound::Below(0), None, Some(&archive));
        assert!(matches!(again, Err(StorageError::ArchiveExists(_))));
        assert_eq!(storage.line_count().unwrap(), 1);
    }

    /// What is deleted is not left readable in the database file or in its
    /// log: the reason people delete lines, more often than the space.
    #[test]
    fn deleted_text_is_gone_from_the_file_and_the_log() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("capture.db");
        let storage = SqliteStorage::open(&path).expect("storage");
        let secret = "wifi password hunter2-SECRET-4711";
        storage
            .insert_lines(&[(1, secret), (2, "keep"), (3, "keep too")])
            .unwrap();

        // Everything the database keeps on disk: the file and its log.
        let on_disk = |path: &Path| -> Vec<u8> {
            let mut bytes = std::fs::read(path).unwrap_or_default();
            let mut log = path.as_os_str().to_owned();
            log.push("-wal");
            bytes.extend(std::fs::read(Path::new(&log)).unwrap_or_default());
            bytes
        };
        let contains = |haystack: &[u8]| {
            haystack
                .windows(secret.len())
                .any(|window| window == secret.as_bytes())
        };
        // Counter-probe: before the delete the text is there, so the check
        // below can find it.
        assert!(contains(&on_disk(&path)), "the secret was never on disk");

        assert_eq!(
            storage
                .delete_around(LineBound::Above(2), None, None)
                .unwrap(),
            1
        );
        assert!(
            !contains(&on_disk(&path)),
            "the deleted text is still in the file or the log"
        );
    }

    #[test]
    fn the_totals_follow_every_change_and_an_old_file_is_counted_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("p.db");
        let totals = |s: &SqliteStorage| {
            let stats = s.get_stats().unwrap();
            (stats.total_lines, stats.total_bytes)
        };
        {
            let s = SqliteStorage::open(&path).unwrap();
            s.insert_lines(&[(1, "abc"), (2, "a\0b"), (3, "ä")])
                .unwrap();
            assert_eq!(totals(&s), (3, 8));
            s.trim_lines(2).unwrap();
            assert_eq!(totals(&s), (2, 5));
            // A file written before the totals existed: drop them and the
            // triggers, add a line nobody counts.
            s.write_conn
                .lock()
                .unwrap()
                .execute_batch(
                    "DROP TRIGGER line_totals_insert; DROP TRIGGER line_totals_delete;
                     DROP TRIGGER line_totals_update; DROP TABLE line_totals;
                     INSERT INTO lines (timestamp_ns, payload) VALUES (4, 'xyz');",
                )
                .unwrap();
        }
        let s = SqliteStorage::open(&path).unwrap();
        assert_eq!(totals(&s), (3, 8), "counted on open");
        drop(s);
        let s = SqliteStorage::open(&path).unwrap();
        assert_eq!(totals(&s), (3, 8), "and not counted twice");
        s.clear(None).unwrap();
        assert_eq!(totals(&s), (0, 0));
    }

    #[test]
    fn the_raw_log_is_read_in_whole_chunks_up_to_a_size() {
        let storage = make_storage();
        assert_eq!(storage.chunk_id_range().unwrap(), (0, 0));
        assert_eq!(storage.chunk_tail_start(100).unwrap(), 0);
        storage
            .insert_chunks(&[(10, &[0xff, 0x00, b'a'][..]), (20, b"bc"), (30, b"defgh")])
            .unwrap();
        assert_eq!(storage.chunk_id_range().unwrap(), (1, 3));

        let data = |chunks: &[crate::protocol::RawChunk]| -> Vec<Vec<u8>> {
            chunks.iter().map(|chunk| chunk.data.clone()).collect()
        };
        // Everything fits.
        let all = storage.read_chunks(0, None, 1024).unwrap();
        assert_eq!(
            data(&all),
            [vec![0xff, 0x00, b'a'], b"bc".to_vec(), b"defgh".to_vec()]
        );
        assert_eq!((all[0].id, all[0].timestamp_ns), (1, 10));
        // Five bytes hold the first two chunks and not a part of the third.
        assert_eq!(data(&storage.read_chunks(0, None, 5).unwrap()).len(), 2);
        // A chunk larger than the limit still comes, alone.
        assert_eq!(
            data(&storage.read_chunks(2, None, 1).unwrap()),
            [b"defgh".to_vec()]
        );
        // After the newest there is nothing.
        assert_eq!(storage.read_chunks(3, None, 1024).unwrap().len(), 0);
        // Only what arrived after the time given.
        assert_eq!(
            data(&storage.read_chunks(0, Some(20), 1024).unwrap()),
            [b"defgh".to_vec()]
        );

        // The tail: seven bytes are the last two chunks, four not even the
        // last one, which is then the tail, and none is the end of the log.
        assert_eq!(storage.chunk_tail_start(7).unwrap(), 1);
        assert_eq!(storage.chunk_tail_start(4).unwrap(), 2);
        assert_eq!(storage.chunk_tail_start(0).unwrap(), 3);
        assert_eq!(storage.chunk_tail_start(u64::MAX).unwrap(), 0);
    }

    #[test]
    fn the_raw_log_keeps_bytes_as_they_came_and_trims_from_the_oldest() {
        let storage = make_storage();
        storage
            .insert_chunks(&[
                (1, b"\x1b[2J".as_slice()),
                (2, &[0xff, 0x00, b'a']),
                (3, b"bc"),
            ])
            .unwrap();
        assert_eq!(storage.raw_bytes().unwrap(), 9);
        assert_eq!(
            storage.raw_tail(u64::MAX).unwrap(),
            [b"\x1b[2J".to_vec(), vec![0xff, 0x00, b'a'], b"bc".to_vec()]
        );
        // Whole chunks only, the newest that fit.
        assert_eq!(
            storage.raw_tail(5).unwrap(),
            [vec![0xff, 0x00, b'a'], b"bc".to_vec()]
        );
        storage.trim_raw(5).unwrap();
        assert_eq!(storage.raw_bytes().unwrap(), 5);
        storage.trim_raw(0).unwrap();
        assert_eq!(storage.raw_bytes().unwrap(), 0);
    }

    #[test]
    fn clearing_and_deleting_lines_take_the_raw_bytes_with_them() {
        let storage = make_storage();
        storage
            .insert_lines(&[(10, "old"), (20, "kept"), (30, "new")])
            .unwrap();
        storage
            .insert_chunks(&[(10, b"old\n".as_slice()), (20, b"kept\n"), (30, b"new\n")])
            .unwrap();
        storage
            .delete_around(LineBound::Below(2), None, None)
            .unwrap();
        // The chunk that completed the kept line goes as well: the cut errs
        // towards deleting.
        assert_eq!(storage.raw_tail(u64::MAX).unwrap(), [b"old\n".to_vec()]);
        storage.clear(None).unwrap();
        assert_eq!(storage.raw_bytes().unwrap(), 0);
    }

    fn sparse_capture() -> SqliteStorage {
        // Lines 2 and 4 are missing, as after an earlier deletion or on a
        // mirror that holds only some ids.
        let storage = make_storage();
        let line = |id: i64, ts: i64| StoredLine {
            id,
            timestamp_ns: ts,
            payload: format!("line {id}"),
        };
        storage
            .insert_with_ids(&[line(1, 10), line(3, 30), line(5, 50)])
            .unwrap();
        storage
            .insert_chunks(&[
                (10, b"a".as_slice()),
                (20, b"b"),
                (30, b"c"),
                (40, b"d"),
                (50, b"e"),
            ])
            .unwrap();
        storage
    }

    #[test]
    fn a_missing_anchor_cuts_the_raw_bytes_at_the_nearest_kept_line() {
        // Above(2): line 3 is the nearest survivor at or after the id.
        let storage = sparse_capture();
        assert_eq!(
            storage
                .delete_around(LineBound::Above(2), None, None)
                .unwrap(),
            1
        );
        assert_eq!(
            storage.raw_tail(u64::MAX).unwrap(),
            [b"d".to_vec(), b"e".to_vec()]
        );

        // Below(4): line 3 is the nearest survivor at or before the id.
        let storage = sparse_capture();
        assert_eq!(
            storage
                .delete_around(LineBound::Below(4), None, None)
                .unwrap(),
            1
        );
        assert_eq!(
            storage.raw_tail(u64::MAX).unwrap(),
            [b"a".to_vec(), b"b".to_vec()]
        );
    }

    #[test]
    fn a_missing_anchor_with_no_kept_line_deletes_all_raw_bytes_on_that_side() {
        let storage = sparse_capture();
        storage
            .delete_around(LineBound::Above(9), None, None)
            .unwrap();
        assert_eq!(storage.line_count().unwrap(), 0);
        assert_eq!(storage.raw_bytes().unwrap(), 0);

        let storage = sparse_capture();
        storage
            .delete_around(LineBound::Below(0), None, None)
            .unwrap();
        assert_eq!(storage.line_count().unwrap(), 0);
        assert_eq!(storage.raw_bytes().unwrap(), 0);
    }

    #[test]
    fn clear_empties_the_write_ahead_log_too() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("capture.db");
        let storage = SqliteStorage::open(&path).expect("storage");
        storage.insert_lines(&[(1, "secret-WAL-text")]).unwrap();
        storage.clear(None).unwrap();
        let mut log = path.as_os_str().to_owned();
        log.push("-wal");
        let size = std::fs::metadata(Path::new(&log)).map_or(0, |m| m.len());
        assert_eq!(size, 0, "the log still holds the cleared lines");
    }

    #[test]
    fn sizes_and_search_count_bytes_past_a_nul() {
        let s = make_storage();
        s.insert_lines(&[(1, "ab\0cd"), (2, "Caf\u{e9}")]).unwrap();
        // 5 bytes plus 5 bytes (the accent takes two).
        assert_eq!(s.get_stats().unwrap().total_bytes, 10);
        let found = s.search_substring("cd", None, 10).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].id, 1);
        // An empty query matches every line, as the previous pattern did.
        assert_eq!(s.search_substring("", None, 10).unwrap().len(), 2);
    }

    #[cfg(unix)]
    #[test]
    fn new_database_files_and_archives_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("data").join("capture.db");
        let storage = SqliteStorage::open(&path).expect("storage");
        storage.insert_lines(&[(1, "x")]).unwrap();
        let archive = directory.path().join("arch").join("copy.db");
        storage.clear(Some(&archive)).unwrap();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&archive), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(archive.parent().unwrap()), 0o700);
    }
}
