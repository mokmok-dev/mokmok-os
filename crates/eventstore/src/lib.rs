//! Append-only event store on `SQLite`.
//!
//! The store is the write side of an event-sourced system: every write is a
//! batch of events appended to one stream at an exact expected version, and a
//! command identifier makes each write idempotent. Replaying a command that was
//! already applied returns the recorded version instead of appending twice.
//!
//! ```no_run
//! use eventstore::{NewEvent, Store};
//!
//! # fn main() -> Result<(), eventstore::Error> {
//! let mut store = Store::open_in_memory()?;
//! let events = [NewEvent {
//!     kind: "account.opened".to_owned(),
//!     payload: "{}".to_owned(),
//! }];
//! let version = store.append("command-1", "account-1", 0, &events)?;
//! assert_eq!(version, 1);
//! # Ok(())
//! # }
//! ```
//!
//! The connection is a single synchronous handle, so there is no async runtime
//! and no background writer. Opening a store configures the connection for
//! `SQLite`'s write-ahead log, which lets several stores share one file.

use std::fmt;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

/// Connection settings and schema applied to every store on open.
///
/// Times are deliberately absent from the schema: behaviour stays deterministic
/// for mutation testing and for property tests.
const SETUP: &str = "\
PRAGMA journal_mode = WAL;
PRAGMA foreign_keys = ON;
PRAGMA busy_timeout = 5000;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS events (
    stream_id TEXT NOT NULL,
    version INTEGER NOT NULL,
    kind TEXT NOT NULL,
    payload TEXT NOT NULL,
    PRIMARY KEY (stream_id, version)
) STRICT;
CREATE TABLE IF NOT EXISTS receipts (
    command_id TEXT PRIMARY KEY,
    stream_id TEXT NOT NULL,
    version INTEGER NOT NULL
) STRICT;
";

/// Largest version of a stream, `0` when the stream has no events yet.
const MAX_VERSION_SQL: &str = "SELECT COALESCE(MAX(version), 0) FROM events WHERE stream_id = ?1";

/// Version and stream recorded for an already applied command.
const RECEIPT_SQL: &str = "SELECT stream_id, version FROM receipts WHERE command_id = ?1";

/// Every stream that holds at least one event.
const STREAMS_SQL: &str = "SELECT DISTINCT stream_id FROM events ORDER BY stream_id ASC";

/// One event about to be appended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewEvent {
    /// Event type, for example `account.opened`.
    pub kind: String,
    /// Event body, opaque to the store.
    pub payload: String,
}

/// One event as it was persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredEvent {
    /// Position of the event inside its stream, starting at `1`.
    pub version: u64,
    /// Event type, for example `account.opened`.
    pub kind: String,
    /// Event body, opaque to the store.
    pub payload: String,
}

/// Why an append was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppendError {
    /// The stream is not at the version the caller expected.
    VersionConflict {
        /// Version the caller asked for.
        expected: u64,
        /// Version the stream is actually at.
        actual: u64,
    },
    /// The command identifier was already used for a different stream.
    CommandReused,
}

/// Everything an operation can fail with.
#[derive(Debug)]
pub enum Error {
    /// The database refused the operation.
    Db(rusqlite::Error),
    /// The append was refused for a logical reason.
    Append(AppendError),
}

impl Error {
    /// The append error, when this failure is one.
    #[must_use]
    pub const fn append(&self) -> Option<AppendError> {
        match self {
            Self::Append(reason) => Some(*reason),
            Self::Db(_) => None,
        }
    }
}

impl fmt::Display for AppendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VersionConflict { expected, actual } => {
                write!(f, "version conflict: expected {expected}, actual {actual}")
            }
            Self::CommandReused => {
                f.write_str("command id was already applied to a different stream")
            }
        }
    }
}

impl std::error::Error for AppendError {}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(error) => write!(f, "database error: {error}"),
            Self::Append(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Db(error) => Some(error),
            Self::Append(_) => None,
        }
    }
}

impl From<rusqlite::Error> for Error {
    fn from(error: rusqlite::Error) -> Self {
        Self::Db(error)
    }
}

impl From<AppendError> for Error {
    fn from(error: AppendError) -> Self {
        Self::Append(error)
    }
}

/// An append-only store of events, grouped into streams.
#[derive(Debug)]
pub struct Store {
    conn: Connection,
}

impl Store {
    /// Open an empty store that lives in memory and disappears on drop.
    ///
    /// # Errors
    ///
    /// Fails when the connection cannot be configured or the schema cannot be
    /// created.
    pub fn open_in_memory() -> Result<Self, Error> {
        Self::prepare(Connection::open_in_memory()?)
    }

    /// Open a store in the file at `path`, creating it when it is missing.
    ///
    /// # Errors
    ///
    /// Fails when the file cannot be opened, configured, or filled with the
    /// schema.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        Self::prepare(Connection::open(path)?)
    }

    /// Configure a fresh connection and make sure the schema exists.
    fn prepare(conn: Connection) -> Result<Self, Error> {
        conn.execute_batch(SETUP)?;
        Ok(Self { conn })
    }

    /// Append `events` to `stream`, which must be at version `expected`.
    ///
    /// Returns the version of the last appended event, which is `expected` for
    /// an empty batch. A repeated `command_id` on the same stream is an
    /// idempotent replay: nothing is written and the recorded version is
    /// returned.
    ///
    /// # Errors
    ///
    /// Fails with [`AppendError::VersionConflict`] when the stream is not at
    /// `expected`, with [`AppendError::CommandReused`] when `command_id` already
    /// belongs to another stream, and with [`Error::Db`] when `SQLite` refuses the
    /// write.
    pub fn append(
        &mut self,
        command_id: &str,
        stream: &str,
        expected: u64,
        events: &[NewEvent],
    ) -> Result<u64, Error> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let version = if let Some((receipt_stream, version)) = receipt_in(&tx, command_id)? {
            if receipt_stream == stream {
                version
            } else {
                return Err(AppendError::CommandReused.into());
            }
        } else {
            let actual = max_version(&tx, stream)?;
            if actual != expected {
                return Err(AppendError::VersionConflict { expected, actual }.into());
            }
            let mut version = expected;
            for event in events {
                version += 1;
                tx.execute(
                    "INSERT INTO events (stream_id, version, kind, payload) VALUES (?1, ?2, ?3, ?4)",
                    params![stream, version, event.kind, event.payload],
                )?;
            }
            tx.execute(
                "INSERT INTO receipts (command_id, stream_id, version) VALUES (?1, ?2, ?3)",
                params![command_id, stream, version],
            )?;
            version
        };

        tx.commit()?;
        Ok(version)
    }

    /// Every event of `stream`, oldest first.
    ///
    /// # Errors
    ///
    /// Fails when the query cannot run or a row cannot be read.
    pub fn load(&self, stream: &str) -> Result<Vec<StoredEvent>, Error> {
        let mut stmt = self.conn.prepare(
            "SELECT version, kind, payload FROM events WHERE stream_id = ?1 ORDER BY version ASC",
        )?;
        let rows = stmt.query_map(params![stream], |row| {
            Ok(StoredEvent {
                version: row.get(0)?,
                kind: row.get(1)?,
                payload: row.get(2)?,
            })
        })?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }

    /// Current version of `stream`, `0` when the stream has no events.
    ///
    /// # Errors
    ///
    /// Fails when the query cannot run or the version cannot be read.
    pub fn version(&self, stream: &str) -> Result<u64, Error> {
        max_version(&self.conn, stream)
    }

    /// Version recorded for `command_id`, `None` when the command is unknown.
    ///
    /// # Errors
    ///
    /// Fails when the query cannot run or the version cannot be read.
    pub fn receipt(&self, command_id: &str) -> Result<Option<u64>, Error> {
        Ok(self
            .conn
            .query_row(RECEIPT_SQL, params![command_id], |row| row.get(1))
            .optional()?)
    }

    /// Every stream that holds at least one event, in ascending order.
    ///
    /// A queue needs this to find work: a stream with no events is a stream that does not
    /// exist yet, so every id it returns is one that has been written at least once.
    ///
    /// # Errors
    ///
    /// Fails when the query cannot run or a stream name cannot be read.
    pub fn streams(&self) -> Result<Vec<String>, Error> {
        let mut stmt = self.conn.prepare(STREAMS_SQL)?;
        let rows = stmt.query_map([], |row| row.get(0))?;
        Ok(rows.collect::<Result<Vec<_>, _>>()?)
    }
}

/// Version and stream recorded for a command, if it was applied already.
fn receipt_in(conn: &Connection, command_id: &str) -> Result<Option<(String, u64)>, Error> {
    Ok(conn
        .query_row(RECEIPT_SQL, params![command_id], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })
        .optional()?)
}

/// Current version of a stream, `0` when it has no events.
fn max_version(conn: &Connection, stream: &str) -> Result<u64, Error> {
    Ok(conn.query_row(MAX_VERSION_SQL, params![stream], |row| row.get(0))?)
}
