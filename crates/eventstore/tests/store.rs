//! Behaviour of the append-only event store, exercised through its public API.

use std::error::Error as _;

use eventstore::{AppendError, Error, NewEvent, Store, StoredEvent};
use proptest::prelude::*;
use rusqlite::Connection;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn event(kind: &str, payload: &str) -> NewEvent {
    NewEvent {
        kind: kind.to_owned(),
        payload: payload.to_owned(),
    }
}

fn stored(version: u64, kind: &str, payload: &str) -> StoredEvent {
    StoredEvent {
        version,
        kind: kind.to_owned(),
        payload: payload.to_owned(),
    }
}

/// Unwrap a version conflict into its two fields.
fn conflict(result: Result<u64, Error>) -> Result<(u64, u64), Box<dyn std::error::Error>> {
    match result {
        Err(Error::Append(AppendError::VersionConflict { expected, actual })) => {
            Ok((expected, actual))
        }
        other => Err(format!("expected a version conflict, got {other:?}").into()),
    }
}

/// Assert that an append was refused because its command id is taken.
fn refused_as_reused(result: Result<u64, Error>) -> TestResult {
    match result {
        Err(error) if error.append() == Some(AppendError::CommandReused) => Ok(()),
        other => Err(format!("expected command reuse, got {other:?}").into()),
    }
}

#[test]
fn append_one_and_two_events_then_load_in_order() -> TestResult {
    let mut store = Store::open_in_memory()?;

    assert_eq!(store.append("c1", "s1", 0, &[event("a", "1")])?, 1);
    assert_eq!(
        store.append("c2", "s1", 1, &[event("b", "2"), event("c", "3")])?,
        3
    );

    assert_eq!(
        store.load("s1")?,
        vec![
            stored(1, "a", "1"),
            stored(2, "b", "2"),
            stored(3, "c", "3")
        ]
    );
    assert_eq!(store.version("s1")?, 3);
    Ok(())
}

#[test]
fn unknown_stream_has_version_zero_and_no_events() -> TestResult {
    let store = Store::open_in_memory()?;

    assert_eq!(store.version("nope")?, 0);
    assert_eq!(store.load("nope")?, Vec::new());
    assert_eq!(store.version("")?, 0);
    Ok(())
}

#[test]
fn version_below_actual_is_a_conflict() -> TestResult {
    let mut store = Store::open_in_memory()?;
    store.append("c1", "s1", 0, &[event("a", "1"), event("b", "2")])?;

    assert_eq!(
        conflict(store.append("c2", "s1", 1, &[event("c", "3")]))?,
        (1, 2)
    );
    Ok(())
}

#[test]
fn version_above_actual_is_a_conflict() -> TestResult {
    let mut store = Store::open_in_memory()?;
    store.append("c1", "s1", 0, &[event("a", "1"), event("b", "2")])?;

    assert_eq!(
        conflict(store.append("c2", "s1", 3, &[event("c", "3")]))?,
        (3, 2)
    );
    Ok(())
}

#[test]
fn conflict_on_unknown_stream_reports_expected_and_zero() -> TestResult {
    let mut store = Store::open_in_memory()?;

    assert_eq!(
        conflict(store.append("c1", "s1", 2, &[event("a", "1")]))?,
        (2, 0)
    );
    Ok(())
}

#[test]
fn refused_append_leaves_the_store_unchanged() -> TestResult {
    let mut store = Store::open_in_memory()?;
    store.append("c1", "s1", 0, &[event("a", "1")])?;

    assert_eq!(
        conflict(store.append("c2", "s1", 7, &[event("b", "2")]))?,
        (7, 1)
    );

    assert_eq!(store.load("s1")?, vec![stored(1, "a", "1")]);
    assert_eq!(store.version("s1")?, 1);
    assert_eq!(store.receipt("c2")?, None);
    Ok(())
}

#[test]
fn replaying_a_command_is_idempotent() -> TestResult {
    let mut store = Store::open_in_memory()?;
    let first = store.append("c1", "s1", 0, &[event("a", "1"), event("b", "2")])?;
    assert_eq!(first, 2);

    assert_eq!(store.append("c1", "s1", 0, &[event("a", "1")])?, 2);
    assert_eq!(store.append("c1", "s1", 2, &[])?, 2);

    assert_eq!(
        store.load("s1")?,
        vec![stored(1, "a", "1"), stored(2, "b", "2")]
    );
    assert_eq!(store.version("s1")?, 2);
    assert_eq!(store.receipt("c1")?, Some(2));
    Ok(())
}

#[test]
fn reusing_a_command_on_another_stream_is_refused() -> TestResult {
    let mut store = Store::open_in_memory()?;
    store.append("c1", "s1", 0, &[event("a", "1")])?;

    refused_as_reused(store.append("c1", "s2", 0, &[event("a", "1")]))?;

    assert_eq!(store.version("s2")?, 0);
    assert_eq!(store.load("s2")?, Vec::new());
    assert_eq!(store.version("s1")?, 1);
    Ok(())
}

#[test]
fn replay_then_reuse_is_still_refused() -> TestResult {
    let mut store = Store::open_in_memory()?;
    store.append("c1", "s1", 0, &[event("a", "1")])?;
    assert_eq!(store.append("c1", "s1", 0, &[])?, 1);

    refused_as_reused(store.append("c1", "s1-other", 0, &[]))?;
    Ok(())
}

#[test]
fn empty_batch_records_the_receipt_and_returns_expected() -> TestResult {
    let mut store = Store::open_in_memory()?;

    assert_eq!(store.append("c1", "s1", 0, &[])?, 0);
    assert_eq!(store.receipt("c1")?, Some(0));
    assert_eq!(store.version("s1")?, 0);
    assert_eq!(store.load("s1")?, Vec::new());

    assert_eq!(store.append("c2", "s1", 0, &[event("a", "1")])?, 1);
    assert_eq!(store.append("c3", "s1", 1, &[])?, 1);
    assert_eq!(store.receipt("c3")?, Some(1));
    assert_eq!(store.load("s1")?, vec![stored(1, "a", "1")]);
    Ok(())
}

#[test]
fn empty_batch_is_still_checked_against_the_version() -> TestResult {
    let mut store = Store::open_in_memory()?;
    store.append("c1", "s1", 0, &[event("a", "1")])?;

    assert_eq!(conflict(store.append("c2", "s1", 0, &[]))?, (0, 1));
    assert_eq!(store.receipt("c2")?, None);
    Ok(())
}

#[test]
fn receipt_is_none_before_and_some_after_the_append() -> TestResult {
    let mut store = Store::open_in_memory()?;

    assert_eq!(store.receipt("c1")?, None);

    store.append("c1", "s1", 0, &[event("a", "1"), event("b", "2")])?;

    assert_eq!(store.receipt("c1")?, Some(2));
    assert_eq!(store.receipt("c2")?, None);
    Ok(())
}

#[test]
fn streams_are_independent() -> TestResult {
    let mut store = Store::open_in_memory()?;

    store.append("c1", "a", 0, &[event("a1", "1"), event("a2", "2")])?;
    store.append("c2", "b", 0, &[event("b1", "1")])?;

    assert_eq!(store.version("a")?, 2);
    assert_eq!(store.version("b")?, 1);
    assert_eq!(
        store.load("a")?,
        vec![stored(1, "a1", "1"), stored(2, "a2", "2")]
    );
    assert_eq!(store.load("b")?, vec![stored(1, "b1", "1")]);

    store.append("c3", "a", 2, &[event("a3", "3")])?;

    assert_eq!(store.version("a")?, 3);
    assert_eq!(store.version("b")?, 1);
    assert_eq!(store.load("b")?, vec![stored(1, "b1", "1")]);
    Ok(())
}

#[test]
fn file_database_round_trips_and_uses_wal() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("events.db");

    {
        let mut store = Store::open(&path)?;
        store.append("c1", "s1", 0, &[event("a", "1")])?;
        store.append("c2", "s1", 1, &[event("b", "2"), event("c", "3")])?;

        let probe = Connection::open(&path)?;
        let mode: String = probe.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        assert_eq!(mode.to_lowercase(), "wal");
    }

    let reopened = Store::open(&path)?;
    assert_eq!(
        reopened.load("s1")?,
        vec![
            stored(1, "a", "1"),
            stored(2, "b", "2"),
            stored(3, "c", "3")
        ]
    );
    assert_eq!(reopened.version("s1")?, 3);
    assert_eq!(reopened.receipt("c2")?, Some(3));
    Ok(())
}

#[test]
fn reopening_keeps_receipts_idempotent() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("events.db");

    {
        let mut store = Store::open(&path)?;
        store.append("c1", "s1", 0, &[event("a", "1")])?;
    }

    let mut store = Store::open(&path)?;
    assert_eq!(store.append("c1", "s1", 9, &[event("z", "9")])?, 1);
    assert_eq!(store.load("s1")?, vec![stored(1, "a", "1")]);
    refused_as_reused(store.append("c1", "s2", 0, &[]))?;
    Ok(())
}

#[test]
fn two_stores_share_one_file() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("events.db");
    let mut writer = Store::open(&path)?;
    let mut other = Store::open(&path)?;

    writer.append("c1", "s1", 0, &[event("a", "1")])?;
    other.append("c2", "s1", 1, &[event("b", "2")])?;

    assert_eq!(writer.version("s1")?, 2);
    assert_eq!(
        other.load("s1")?,
        vec![stored(1, "a", "1"), stored(2, "b", "2")]
    );
    Ok(())
}

#[test]
fn errors_describe_themselves() {
    let conflict_error = Error::from(AppendError::VersionConflict {
        expected: 4,
        actual: 2,
    });
    assert_eq!(
        conflict_error.to_string(),
        "version conflict: expected 4, actual 2"
    );
    assert_eq!(
        conflict_error.append(),
        Some(AppendError::VersionConflict {
            expected: 4,
            actual: 2
        })
    );
    assert!(conflict_error.source().is_none());

    let reused = Error::from(AppendError::CommandReused);
    assert_eq!(
        reused.to_string(),
        "command id was already applied to a different stream"
    );
    assert_eq!(reused.append(), Some(AppendError::CommandReused));
    assert!(reused.source().is_none());

    assert_eq!(
        AppendError::CommandReused.to_string(),
        "command id was already applied to a different stream"
    );

    let db_error = Error::from(rusqlite::Error::QueryReturnedNoRows);
    assert_eq!(
        db_error.to_string(),
        "database error: Query returned no rows"
    );
    assert_eq!(db_error.append(), None);
    assert!(db_error.source().is_some());
}

#[test]
fn open_reports_a_missing_directory() -> TestResult {
    let dir = tempfile::tempdir()?;
    let missing = dir.path().join("no-such-dir").join("events.db");

    match Store::open(&missing) {
        Err(error) => {
            assert_eq!(error.append(), None);
            assert!(matches!(error, Error::Db(_)));
        }
        Ok(_) => return Err("opening a missing directory should fail".into()),
    }
    Ok(())
}

/// One generated append: a stream, its events, and an optional replay pick.
#[derive(Debug, Clone)]
struct Op {
    stream: usize,
    events: Vec<(String, String)>,
    replay: Option<u8>,
}

const STREAMS: usize = 3;

fn ops_strategy() -> impl Strategy<Value = Vec<Op>> {
    let text = "[a-z]{0,8}";
    let one_op = (
        0..STREAMS,
        proptest::collection::vec((text, text), 0..3),
        proptest::option::of(0..=255u8),
    )
        .prop_map(|(stream, events, replay)| Op {
            stream,
            events,
            replay,
        });
    proptest::collection::vec(one_op, 0..12)
}

fn stream_name(index: usize) -> String {
    format!("stream-{index}")
}

fn run_random(ops: &[Op]) -> Result<(), String> {
    let mut store = Store::open_in_memory().map_err(|error| error.to_string())?;
    let mut model: Vec<Vec<(String, String)>> = vec![Vec::new(); STREAMS];
    let mut versions = [0u64; STREAMS];
    let mut applied: Vec<(String, usize, u64)> = Vec::new();
    let mut next_command = 0usize;

    for op in ops {
        if let Some(pick) = op.replay.filter(|_| !applied.is_empty()) {
            let (command_id, stream, recorded) = applied[usize::from(pick) % applied.len()].clone();
            let name = stream_name(stream);
            let replayed = store
                .append(&command_id, &name, 0, &[])
                .map_err(|error| format!("replaying {command_id} failed: {error}"))?;
            if replayed != recorded {
                return Err(format!(
                    "replay of {command_id} returned {replayed}, recorded {recorded}"
                ));
            }
            let loaded = store
                .load(&name)
                .map_err(|error| format!("load after replay failed: {error}"))?;
            if loaded.len() != model[stream].len() {
                return Err(format!(
                    "replay of {command_id} changed the stream: {} events, want {}",
                    loaded.len(),
                    model[stream].len()
                ));
            }
            let version = store
                .version(&name)
                .map_err(|error| format!("version after replay failed: {error}"))?;
            if version != versions[stream] {
                return Err(format!(
                    "replay of {command_id} moved version to {version}, want {}",
                    versions[stream]
                ));
            }
            continue;
        }

        let command_id = format!("command-{next_command}");
        next_command += 1;
        let events: Vec<NewEvent> = op
            .events
            .iter()
            .map(|(kind, payload)| NewEvent {
                kind: kind.clone(),
                payload: payload.clone(),
            })
            .collect();
        let expected = versions[op.stream];
        let name = stream_name(op.stream);
        let version = store
            .append(&command_id, &name, expected, &events)
            .map_err(|error| format!("appending {command_id} failed: {error}"))?;
        let want = expected + op.events.len() as u64;
        if version != want {
            return Err(format!(
                "appending {command_id} returned {version}, want {want}"
            ));
        }
        model[op.stream].extend(op.events.iter().cloned());
        versions[op.stream] = want;
        applied.push((command_id, op.stream, want));
    }

    for (index, expected) in model.iter().enumerate() {
        let name = stream_name(index);
        let loaded = store
            .load(&name)
            .map_err(|error| format!("load of {name} failed: {error}"))?;
        let got: Vec<(String, String)> = loaded
            .iter()
            .map(|event| (event.kind.clone(), event.payload.clone()))
            .collect();
        if &got != expected {
            return Err(format!("stream {name} holds {got:?}, want {expected:?}"));
        }
        let positions: Vec<u64> = loaded.iter().map(|event| event.version).collect();
        let wanted: Vec<u64> = (1..=expected.len() as u64).collect();
        if positions != wanted {
            return Err(format!("stream {name} has versions {positions:?}"));
        }
        let version = store
            .version(&name)
            .map_err(|error| format!("version of {name} failed: {error}"))?;
        if version != versions[index] {
            return Err(format!(
                "version of {name} is {version}, want {}",
                versions[index]
            ));
        }
    }
    Ok(())
}

proptest! {
    #[test]
    fn random_commands_keep_the_store_consistent(ops in ops_strategy()) {
        match run_random(&ops) {
            Ok(()) => (),
            Err(message) => return Err(TestCaseError::fail(message)),
        }
    }
}

#[test]
fn streams_lists_each_written_stream_once_in_order() -> TestResult {
    let mut store = Store::open_in_memory()?;
    assert_eq!(store.streams()?, Vec::<String>::new(), "an empty store");

    store.append("c1", "beta", 0, &[event("a", ""), event("b", "")])?;
    store.append("c2", "alpha", 0, &[event("a", "")])?;
    store.append("c3", "gamma", 0, &[event("a", "")])?;

    assert_eq!(
        store.streams()?,
        vec!["alpha".to_owned(), "beta".to_owned(), "gamma".to_owned()],
        "each stream once, in name order, however many events it holds"
    );
    Ok(())
}
