//! The history layer through its public API: files, replays and refusals.

#![allow(clippy::unnecessary_wraps)]

use std::error::Error as StdError;
use std::path::{Path, PathBuf};

use eventstore::{NewEvent, Store, StoredEvent};
use history::{Error, Head, History, Prefix, Refusal};
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn StdError>>;

/// A head with a few bytes in every field.
fn prefix() -> Prefix {
    Prefix::new(b"model", b"tools", b"system", b"shared")
}

/// A head that differs from [`prefix`] in one field only.
fn other() -> Prefix {
    Prefix::new(b"model", b"tools", b"other", b"shared")
}

/// A history in memory.
fn memory() -> Result<History, Box<dyn StdError>> {
    Ok(History::open_in_memory()?)
}

/// A history in a fresh temporary file, with the directory and path that hold it.
fn on_disk() -> Result<(TempDir, PathBuf, History), Box<dyn StdError>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("history.db");
    let history = History::open(&path)?;
    Ok((dir, path, history))
}

/// The store's rows for one stream, oldest first.
fn rows(path: &Path, stream: &str) -> Result<Vec<StoredEvent>, Box<dyn StdError>> {
    Ok(Store::open(path)?.load(stream)?)
}

/// The refusal a result carries, or a test failure naming what came back instead.
fn refused(result: Result<Head, Error>) -> Result<Refusal, Box<dyn StdError>> {
    match result {
        Err(Error::Refused(reason)) => Ok(reason),
        Err(error) => Err(format!("expected a refusal, got {error}").into()),
        Ok(head) => Err(format!("expected a refusal, got the head {head:?}").into()),
    }
}

/// The lowercase digits a payload uses.
const DIGITS: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
];

/// `text` as the crate writes it into a payload, spelled out here so the test does not
/// borrow the crate's own encoder.
fn hex(text: &[u8]) -> String {
    let mut hex = String::with_capacity(text.len() * 2);
    for byte in text {
        hex.push(DIGITS[usize::from(byte >> 4)]);
        hex.push(DIGITS[usize::from(byte & 0x0f)]);
    }
    hex
}

#[test]
fn a_created_history_records_its_head() -> TestResult {
    let mut history = memory()?;
    let head = history.create("command-1", "main", prefix())?;

    assert_eq!(head, history.head("main")?);
    assert_eq!(history.prefix("main")?, prefix());
    assert_eq!(head.length, 6, "the bytes of the shared history");
    assert_eq!(head.versions, 1);
    assert_eq!(head.fork, None);
    assert_eq!(head.hash, prefix().hash());
    Ok(())
}

#[test]
fn an_append_grows_the_head_and_the_version() -> TestResult {
    let mut history = memory()?;
    history.create("command-1", "main", prefix())?;
    let head = history.append("command-2", "main", b" and more")?;

    assert_eq!(head.length, 15);
    assert_eq!(head.versions, 2);
    assert_eq!(head.prefix, prefix(), "the head's bytes are untouched");
    assert_eq!(history.head("main")?, head);
    Ok(())
}

#[test]
fn a_head_with_no_history_bytes_still_has_a_length() -> TestResult {
    let empty = Prefix::new(b"model", b"tools", b"system", b"");
    let mut history = memory()?;
    let head = history.create("command-1", "empty", empty.clone())?;
    assert_eq!(head.length, 0);
    assert_eq!(history.prefix("empty")?, empty);

    let grown = history.append("command-2", "empty", b"abc")?;
    assert_eq!(grown.length, 3);
    Ok(())
}

#[test]
fn a_fork_shares_the_length_of_the_version_it_names() -> TestResult {
    let mut history = memory()?;
    let created = history.create("command-1", "main", prefix())?;
    let grown = history.append("command-2", "main", b" and more")?;

    let early = history.fork("command-3", "side", "main", 1, prefix())?;
    assert_eq!(early.length, created.length, "version 1 of the parent");
    assert_eq!(
        early.fork,
        Some(history::ForkPoint {
            parent: "main".to_owned(),
            at: 1,
        })
    );
    assert_eq!(early.versions, 2, "the fork event and the head event");

    let late = history.fork("command-4", "tip", "main", 2, prefix())?;
    assert_eq!(late.length, grown.length, "version 2, the parent's head");

    assert_eq!(history.head("main")?, grown, "the parent is untouched");
    assert_eq!(history.head("side")?, early);
    assert_eq!(history.head("tip")?, late);
    Ok(())
}

#[test]
fn a_fork_of_a_fork_names_its_own_parent() -> TestResult {
    let mut history = memory()?;
    history.create("command-1", "main", prefix())?;
    history.append("command-2", "main", b" and more")?;
    history.fork("command-3", "side", "main", 2, prefix())?;

    let side = history.fork("command-4", "twig", "side", 1, prefix())?;
    // Version 1 of `side` is its fork event, which shares version 2 of `main`.
    assert_eq!(side.length, 15);
    assert_eq!(
        side.fork,
        Some(history::ForkPoint {
            parent: "side".to_owned(),
            at: 1,
        })
    );
    Ok(())
}

#[test]
fn a_missing_version_of_a_parent_is_refused() -> TestResult {
    let mut history = memory()?;
    history.create("command-1", "main", prefix())?;
    history.append("command-2", "main", b" and more")?;

    // Version 0 does not exist, and the head is at version 3.
    for at in [0, 4, 9] {
        let error = history.fork("command-9", "side", "main", at, prefix());
        assert_eq!(refused(error)?, Refusal::MissingVersion, "at {at}");
    }
    assert!(
        matches!(history.head("side"), Err(Error::Missing)),
        "a refused fork wrote nothing"
    );
    Ok(())
}

#[test]
fn a_refused_fork_leaves_no_stream_behind() -> TestResult {
    let (_dir, path, mut history) = on_disk()?;
    history.create("command-1", "main", prefix())?;
    assert_eq!(
        refused(history.fork("command-2", "side", "main", 1, other()))?,
        Refusal::HashMismatch
    );

    let store = Store::open(&path)?;
    assert_eq!(store.version("history/side")?, 0);
    assert_eq!(store.version("history/main")?, 1);
    assert_eq!(store.receipt("command-2")?, None);
    Ok(())
}

#[test]
fn a_fork_with_a_different_head_is_refused() -> TestResult {
    let mut history = memory()?;
    history.create("command-1", "main", prefix())?;

    assert_eq!(
        refused(history.fork("command-2", "side", "main", 1, other()))?,
        Refusal::HashMismatch
    );
    assert!(matches!(history.prefix("side"), Err(Error::Missing)));
    // The same history and bytes are still allowed.
    assert!(
        history
            .fork("command-3", "side", "main", 1, prefix())
            .is_ok()
    );
    Ok(())
}

#[test]
fn a_fork_of_an_unknown_parent_is_refused() -> TestResult {
    let mut history = memory()?;
    assert_eq!(
        refused(history.fork("command-1", "side", "main", 1, prefix()))?,
        Refusal::UnknownParent
    );
    assert!(matches!(history.head("main"), Err(Error::Missing)));
    Ok(())
}

#[test]
fn a_second_create_is_refused() -> TestResult {
    let mut history = memory()?;
    let created = history.create("command-1", "main", prefix())?;
    assert_eq!(
        refused(history.create("command-2", "main", other()))?,
        Refusal::AlreadyUsed
    );
    assert_eq!(history.head("main")?, created, "the first head stands");
    assert_eq!(history.prefix("main")?, prefix());
    Ok(())
}

#[test]
fn a_fork_onto_a_used_history_is_refused() -> TestResult {
    let mut history = memory()?;
    history.create("command-1", "main", prefix())?;
    history.create("command-2", "side", prefix())?;

    assert_eq!(
        refused(history.fork("command-3", "side", "main", 1, prefix()))?,
        Refusal::AlreadyUsed
    );
    assert_eq!(history.head("side")?.versions, 1, "the fork wrote nothing");
    Ok(())
}

#[test]
fn an_append_without_a_head_is_refused() -> TestResult {
    let mut history = memory()?;
    assert_eq!(
        refused(history.append("command-1", "ghost", b"x"))?,
        Refusal::NoPrefix
    );
    assert!(matches!(history.head("ghost"), Err(Error::Missing)));
    Ok(())
}

#[test]
fn a_replayed_command_id_returns_the_recorded_head() -> TestResult {
    let (_dir, path, mut history) = on_disk()?;
    let created = history.create("command-1", "main", prefix())?;
    let again = history.create("command-1", "main", prefix())?;
    assert_eq!(again, created);
    assert_eq!(rows(&path, "history/main")?.len(), 1, "nothing was written");

    let grown = history.append("command-2", "main", b" and more")?;
    assert_eq!(history.append("command-2", "main", b" and more")?, grown);
    assert_eq!(rows(&path, "history/main")?.len(), 2);
    Ok(())
}

#[test]
fn a_replayed_fork_returns_the_recorded_child() -> TestResult {
    let mut history = memory()?;
    history.create("command-1", "main", prefix())?;
    let forked = history.fork("command-2", "side", "main", 1, prefix())?;
    assert_eq!(
        history.fork("command-2", "side", "main", 1, prefix())?,
        forked
    );
    assert_eq!(history.head("side")?.versions, 2);
    Ok(())
}

#[test]
fn a_command_id_cannot_be_spent_twice_on_two_histories() -> TestResult {
    let mut history = memory()?;
    history.create("command-1", "main", prefix())?;
    let error = history.create("command-1", "side", prefix());
    assert!(
        matches!(
            error,
            Err(Error::Store(eventstore::Error::Append(
                eventstore::AppendError::CommandReused
            )))
        ),
        "{error:?}"
    );
    assert!(matches!(history.head("side"), Err(Error::Missing)));
    Ok(())
}

#[test]
fn a_replayed_command_with_no_history_left_fails() -> TestResult {
    let (_dir, path, mut history) = on_disk()?;
    // A command id spent on a stream that recorded nothing: no history was ever created.
    Store::open(&path)?.append("command-1", "history/ghost", 0, &[])?;
    assert!(matches!(
        history.create("command-1", "ghost", prefix()),
        Err(Error::Missing)
    ));
    Ok(())
}

#[test]
fn a_fork_survives_a_restart() -> TestResult {
    let (_dir, path, mut history) = on_disk()?;
    let created = history.create("command-1", "main", prefix())?;
    let grown = history.append("command-2", "main", b" and more")?;
    let forked = history.fork("command-3", "side", "main", 2, prefix())?;
    drop(history);

    let mut reopened = History::open(&path)?;
    assert_eq!(reopened.head("main")?, grown);
    assert_eq!(reopened.head("side")?, forked);
    assert_eq!(reopened.prefix("side")?, prefix());
    assert_eq!(forked.length, grown.length);

    // The reopened history keeps working, and still refuses a rewritten head.
    assert_eq!(
        refused(reopened.fork("command-4", "twig", "main", 3, prefix()))?,
        Refusal::MissingVersion
    );
    let twig = reopened.fork("command-5", "twig", "main", 1, prefix())?;
    assert_eq!(twig.length, created.length);
    Ok(())
}

#[test]
fn a_fork_after_restart_forks_the_replayed_head() -> TestResult {
    let (_dir, path, mut history) = on_disk()?;
    history.create("command-1", "main", prefix())?;
    drop(history);

    let mut reopened = History::open(&path)?;
    let forked = reopened.fork("command-2", "side", "main", 1, prefix())?;
    assert_eq!(forked.length, 6);
    assert_eq!(reopened.append("command-3", "side", b"abc")?.length, 9);
    Ok(())
}

#[test]
fn the_streams_hold_one_event_per_command() -> TestResult {
    let (_dir, path, mut history) = on_disk()?;
    history.create("command-1", "main", prefix())?;
    history.append("command-2", "main", b" and more")?;
    history.fork("command-3", "side", "main", 1, prefix())?;

    let main = rows(&path, "history/main")?;
    assert_eq!(main.len(), 2);
    assert_eq!(main[0].version, 1);
    assert_eq!(main[0].kind, "prefix");
    assert_eq!(
        main[0].payload,
        format!("{} {}", hex(&prefix().bytes()), hex(&prefix().hash()))
    );
    assert_eq!(main[1].version, 2);
    assert_eq!(main[1].kind, "appended");
    assert_eq!(
        main[1].payload,
        format!("{} 15", hex(b" and more")),
        "the new bytes and the length they lead to"
    );

    let side = rows(&path, "history/side")?;
    assert_eq!(side.len(), 2, "the fork event and the child's head");
    assert_eq!(side[0].version, 1);
    assert_eq!(side[0].kind, "forked");
    assert_eq!(
        side[0].payload,
        format!("{} {} 1 6", hex(b"side"), hex(b"main")),
        "the child, the parent, the version and the shared length"
    );
    assert_eq!(side[1].version, 2);
    assert_eq!(side[1].kind, "prefix");
    Ok(())
}

#[test]
fn a_corrupt_stream_is_reported_not_guessed() -> TestResult {
    let (_dir, path, mut history) = on_disk()?;
    history.create("command-1", "main", prefix())?;
    // A row no command of this crate writes: an append with no head before it.
    Store::open(&path)?.append(
        "command-9",
        "history/ghost",
        0,
        &[NewEvent {
            kind: "appended".to_owned(),
            payload: "00 1".to_owned(),
        }],
    )?;

    assert!(matches!(history.head("ghost"), Err(Error::Corrupt)));
    assert!(matches!(
        history.append("command-10", "ghost", b"x"),
        Err(Error::Corrupt)
    ));
    assert!(matches!(
        history.fork("command-11", "side", "ghost", 1, prefix()),
        Err(Error::Corrupt)
    ));
    Ok(())
}

#[test]
fn histories_are_independent() -> TestResult {
    let mut history = memory()?;
    let main = history.create("command-1", "main", prefix())?;
    let other_head = history.create("command-2", "other", other())?;
    let grown = history.append("command-3", "main", b"abc")?;

    assert_eq!(grown.length, main.length + 3);
    assert_eq!(
        history.head("other")?,
        other_head,
        "the other history stands"
    );
    assert_eq!(history.prefix("other")?, other());
    Ok(())
}
