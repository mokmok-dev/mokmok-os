//! Behaviour of the leased outbox through its public API.

#![allow(clippy::unnecessary_wraps)]

mod support;

use std::error::Error as StdError;

use eventstore::{AppendError, Error as StoreError, NewEvent, Store};
use outbox::{Error, Lease, Outbox, Policy, Slot};
use session::SessionPhase;
use tempfile::TempDir;

type TestResult = Result<(), Box<dyn StdError>>;

const POLICY: Policy = Policy {
    max_attempts: 2,
    ttl: 3,
};

fn memory() -> Result<Outbox, Box<dyn StdError>> {
    Ok(Outbox::open_in_memory(POLICY)?)
}

fn event(kind: &str, payload: &str) -> NewEvent {
    NewEvent {
        kind: kind.to_owned(),
        payload: payload.to_owned(),
    }
}

fn phase(outbox: &Outbox, delivery: u64) -> Result<SessionPhase, Box<dyn StdError>> {
    Ok(outbox.slot(delivery)?.session().phase())
}

fn not_allowed(result: Result<(), Error>) -> TestResult {
    match result {
        Err(Error::NotAllowed) => Ok(()),
        other => Err(format!("expected NotAllowed, got {other:?}").into()),
    }
}

fn claim_not_allowed(result: Result<Lease, Error>) -> TestResult {
    match result {
        Err(Error::NotAllowed) => Ok(()),
        other => Err(format!("expected NotAllowed, got {other:?}").into()),
    }
}

fn unknown(result: Result<Slot, Error>) -> TestResult {
    match result {
        Err(Error::UnknownDelivery) => Ok(()),
        other => Err(format!("expected UnknownDelivery, got {other:?}").into()),
    }
}

/// A file store plus its directory, kept alive for the test.
fn file_outbox(policy: Policy) -> Result<(TempDir, std::path::PathBuf, Outbox), Box<dyn StdError>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("outbox.db");
    let outbox = Outbox::open(&path, policy)?;
    Ok((dir, path, outbox))
}

#[test]
fn a_delivery_runs_from_pending_to_succeeded() -> TestResult {
    let mut outbox = memory()?;
    outbox.enqueue("c1", 7)?;
    assert_eq!(phase(&outbox, 7)?, SessionPhase::Pending);

    let lease = outbox.claim("c2", 7, 1, 10)?;
    assert_eq!(
        lease,
        Lease {
            worker: 1,
            deadline: 13
        }
    );
    assert_eq!(outbox.slot(7)?.lease(), Some(lease));

    outbox.start("c3", 7, 1, 10)?;
    assert_eq!(phase(&outbox, 7)?, SessionPhase::Running);
    assert_eq!(outbox.slot(7)?.session().attempts(), 1);
    assert_eq!(outbox.slot(7)?.lease(), Some(lease));

    outbox.succeed("c4", 7, 1, 11)?;
    let slot = outbox.slot(7)?;
    assert_eq!(slot.session().phase(), SessionPhase::Succeed);
    assert_eq!(slot.lease(), None);
    assert!(slot.is_finished());
    Ok(())
}

#[test]
fn replays_with_the_same_command_id_are_harmless() -> TestResult {
    let mut outbox = memory()?;
    outbox.enqueue("c1", 1)?;
    let pending = outbox.slot(1)?;
    outbox.enqueue("c1", 1)?;
    assert_eq!(outbox.slot(1)?, pending);

    let lease = outbox.claim("c2", 1, 3, 4)?;
    assert_eq!(outbox.claim("c2", 1, 3, 4)?, lease);
    assert_eq!(outbox.slot(1)?.lease(), Some(lease));

    outbox.start("c3", 1, 3, 4)?;
    outbox.start("c3", 1, 3, 4)?;
    assert_eq!(phase(&outbox, 1)?, SessionPhase::Running);
    assert_eq!(outbox.slot(1)?.session().attempts(), 1);
    Ok(())
}

#[test]
fn a_command_id_belongs_to_exactly_one_stream() -> TestResult {
    let mut outbox = memory()?;
    outbox.enqueue("shared", 1)?;
    match outbox.enqueue("shared", 2) {
        Err(Error::Store(StoreError::Append(AppendError::CommandReused))) => {}
        other => return Err(format!("expected CommandReused, got {other:?}").into()),
    }
    assert_eq!(phase(&outbox, 1)?, SessionPhase::Pending);
    unknown(outbox.slot(2))
}

#[test]
fn a_duplicate_command_is_refused_and_writes_nothing() -> TestResult {
    let (_dir, path, mut outbox) = file_outbox(POLICY)?;
    outbox.enqueue("c1", 1)?;
    not_allowed(outbox.enqueue("c2", 1))?;

    let lease = outbox.claim("c3", 1, 0, 0)?;
    claim_not_allowed(outbox.claim("c4", 1, 1, 0))?;
    not_allowed(outbox.start("c5", 1, 1, 0))?;
    not_allowed(outbox.succeed("c6", 1, 0, 0))?;

    assert_eq!(outbox.slot(1)?.lease(), Some(lease));
    let store = Store::open(&path)?;
    assert_eq!(store.version("delivery/1")?, 2);
    assert_eq!(store.receipt("c2")?, None);
    assert_eq!(store.receipt("c4")?, None);
    Ok(())
}

#[test]
fn unknown_deliveries_are_reported() -> TestResult {
    let mut outbox = memory()?;
    unknown(outbox.slot(9))?;
    match outbox.claim("c1", 9, 0, 0) {
        Err(Error::UnknownDelivery) => {}
        other => return Err(format!("expected UnknownDelivery, got {other:?}").into()),
    }
    match outbox.start("c2", 9, 0, 0) {
        Err(Error::UnknownDelivery) => {}
        other => return Err(format!("expected UnknownDelivery, got {other:?}").into()),
    }
    match outbox.cancel("c3", 9) {
        Err(Error::UnknownDelivery) => {}
        other => return Err(format!("expected UnknownDelivery, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn a_file_keeps_the_slot_and_the_lease() -> TestResult {
    let (_dir, path, mut outbox) = file_outbox(POLICY)?;
    outbox.enqueue("c1", 7)?;
    outbox.claim("c2", 7, 5, 7)?;
    outbox.start("c3", 7, 5, 8)?;
    drop(outbox);

    let mut outbox = Outbox::open(&path, POLICY)?;
    let slot = outbox.slot(7)?;
    assert_eq!(slot.session().phase(), SessionPhase::Running);
    assert_eq!(slot.session().attempts(), 1);
    assert_eq!(
        slot.lease(),
        Some(Lease {
            worker: 5,
            deadline: 10
        })
    );

    // The reloaded lease still guards writes.
    not_allowed(outbox.start("c4", 7, 4, 8))?;
    outbox.succeed("c5", 7, 5, 9)?;
    assert_eq!(phase(&outbox, 7)?, SessionPhase::Succeed);
    Ok(())
}

#[test]
fn a_reload_clears_a_reaped_lease() -> TestResult {
    let (_dir, path, mut outbox) = file_outbox(POLICY)?;
    outbox.enqueue("c1", 3)?;
    outbox.claim("c2", 3, 0, 1)?;
    outbox.reap("c3", 3, 4)?;
    assert_eq!(phase(&outbox, 3)?, SessionPhase::Pending);
    assert_eq!(outbox.slot(3)?.lease(), None);
    drop(outbox);

    let mut outbox = Outbox::open(&path, POLICY)?;
    assert_eq!(outbox.slot(3)?.lease(), None);
    assert_eq!(phase(&outbox, 3)?, SessionPhase::Pending);
    outbox.claim("c4", 3, 1, 5)?;
    Ok(())
}

#[test]
fn stored_events_use_the_documented_stream_and_payloads() -> TestResult {
    let (_dir, path, mut outbox) = file_outbox(POLICY)?;
    outbox.enqueue("c1", 7)?;
    outbox.claim("c2", 7, 5, 7)?;
    outbox.start("c3", 7, 5, 7)?;
    outbox.abandon("c4", 7, 5, 7)?;

    let store = Store::open(&path)?;
    let events = store.load("delivery/7")?;
    let kinds: Vec<&str> = events.iter().map(|event| event.kind.as_str()).collect();
    assert_eq!(kinds, vec!["enqueue", "claim", "start", "expire", "retry"]);
    let payloads: Vec<&str> = events.iter().map(|event| event.payload.as_str()).collect();
    assert_eq!(payloads, vec!["", "5 10", "", "", ""]);
    assert_eq!(
        store.load("delivery/8")?.len(),
        0,
        "an untouched stream has no events"
    );
    Ok(())
}

#[test]
fn abandon_retries_then_fails_on_the_last_attempt() -> TestResult {
    let mut outbox = memory()?;
    outbox.enqueue("c1", 1)?;
    outbox.claim("c2", 1, 0, 0)?;
    outbox.start("c3", 1, 0, 0)?;
    outbox.abandon("c4", 1, 0, 0)?;
    assert_eq!(phase(&outbox, 1)?, SessionPhase::Pending);
    assert_eq!(outbox.slot(1)?.lease(), None);

    outbox.claim("c5", 1, 0, 1)?;
    outbox.start("c6", 1, 0, 1)?;
    outbox.abandon("c7", 1, 0, 1)?;
    let slot = outbox.slot(1)?;
    assert_eq!(slot.session().phase(), SessionPhase::Failed);
    assert_eq!(slot.lease(), None);
    Ok(())
}

#[test]
fn reap_is_refused_before_the_deadline() -> TestResult {
    let mut outbox = memory()?;
    outbox.enqueue("c1", 1)?;
    outbox.claim("c2", 1, 0, 10)?;
    not_allowed(outbox.reap("c3", 1, 12))?;
    outbox.reap("c4", 1, 13)?;
    assert_eq!(phase(&outbox, 1)?, SessionPhase::Pending);
    Ok(())
}

#[test]
fn cancel_finishes_a_pending_delivery() -> TestResult {
    let mut outbox = memory()?;
    outbox.enqueue("c1", 1)?;
    outbox.cancel("c2", 1)?;
    let slot = outbox.slot(1)?;
    assert_eq!(slot.session().phase(), SessionPhase::Cancelled);
    assert!(slot.is_finished());
    not_allowed(outbox.cancel("c3", 1))?;
    not_allowed(outbox.enqueue("c4", 1))?;
    Ok(())
}

#[test]
fn a_bad_claim_payload_is_corrupt() -> TestResult {
    let (_dir, path, _) = file_outbox(POLICY)?;
    let bad = ["", "1", " ", "x 2", "1 y", "1 2 3", "-1 2"];
    {
        let mut store = Store::open(&path)?;
        for (index, payload) in bad.iter().enumerate() {
            let delivery = index + 1;
            store.append(
                &format!("seed-{delivery}"),
                &format!("delivery/{delivery}"),
                0,
                &[event("enqueue", ""), event("claim", payload)],
            )?;
        }
    }
    let outbox = Outbox::open(&path, POLICY)?;
    for delivery in 1..=bad.len() {
        match outbox.slot(delivery as u64) {
            Err(Error::Corrupt) => {}
            other => return Err(format!("delivery {delivery}: {other:?}").into()),
        }
    }
    Ok(())
}

#[test]
fn an_unknown_event_kind_is_corrupt() -> TestResult {
    let (_dir, path, _) = file_outbox(POLICY)?;
    {
        let mut store = Store::open(&path)?;
        store.append(
            "seed",
            "delivery/1",
            0,
            &[event("enqueue", ""), event("teleport", "")],
        )?;
        store.append("seed-2", "delivery/2", 0, &[event("start", "")])?;
    }
    let outbox = Outbox::open(&path, POLICY)?;
    match outbox.slot(1) {
        Err(Error::Corrupt) => {}
        other => return Err(format!("expected Corrupt, got {other:?}").into()),
    }
    // A legal event name in an illegal place is corrupt too.
    match outbox.slot(2) {
        Err(Error::Corrupt) => {}
        other => return Err(format!("expected Corrupt, got {other:?}").into()),
    }
    Ok(())
}

#[test]
fn a_refused_corrupt_stream_is_not_written() -> TestResult {
    let (_dir, path, _) = file_outbox(POLICY)?;
    {
        let mut store = Store::open(&path)?;
        store.append(
            "seed",
            "delivery/1",
            0,
            &[event("enqueue", ""), event("claim", "bad")],
        )?;
    }
    let mut outbox = Outbox::open(&path, POLICY)?;
    match outbox.claim("c1", 1, 0, 0) {
        Err(Error::Corrupt) => {}
        other => return Err(format!("expected Corrupt, got {other:?}").into()),
    }
    let store = Store::open(&path)?;
    assert_eq!(store.version("delivery/1")?, 2);
    assert_eq!(store.receipt("c1")?, None);
    Ok(())
}

#[test]
fn errors_explain_themselves() -> TestResult {
    let cases = [
        (Error::UnknownDelivery, "delivery has no events"),
        (Error::NotAllowed, "command is not allowed in this state"),
        (Error::Corrupt, "stored event is malformed"),
    ];
    for (error, expected) in cases {
        assert_eq!(error.to_string(), expected);
        assert!(StdError::source(&error).is_none());
    }

    let store = Error::from(StoreError::Append(AppendError::VersionConflict {
        expected: 1,
        actual: 2,
    }));
    assert_eq!(
        store.to_string(),
        "store error: version conflict: expected 1, actual 2"
    );
    assert!(StdError::source(&store).is_some());
    Ok(())
}

#[test]
fn a_racing_worker_loses_with_a_version_conflict() -> TestResult {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("outbox.db");
    let policy = Policy {
        max_attempts: u8::MAX,
        ttl: 1_000,
    };
    // A long stream widens the window between reading the version and appending it,
    // which makes a genuine race very likely on every round.
    {
        let mut store = Store::open(&path)?;
        let mut events = vec![event("enqueue", "")];
        for _ in 0..2_000 {
            events.push(event("claim", "9 0"));
            events.push(event("expire", ""));
            events.push(event("retry", ""));
        }
        store.append("seed", "delivery/1", 0, &events)?;
    }

    let mut conflicts = 0;
    let mut refusals = 0;
    for round in 0..40 {
        if round > 0 {
            let mut store = Store::open(&path)?;
            let version = store.version("delivery/1")?;
            store.append(
                &format!("reset-{round}"),
                "delivery/1",
                version,
                &[event("expire", ""), event("retry", "")],
            )?;
        }
        let mut first = Outbox::open(&path, policy)?;
        let mut second = Outbox::open(&path, policy)?;
        let first_id = format!("first-{round}");
        let second_id = format!("second-{round}");
        let (a, b) = std::thread::scope(|scope| {
            let a = scope.spawn(move || first.claim(&first_id, 1, 0, 5_000));
            let b = scope.spawn(move || second.claim(&second_id, 1, 1, 5_000));
            (a.join(), b.join())
        });
        let a = a.map_err(|_| "worker thread panicked")?;
        let b = b.map_err(|_| "worker thread panicked")?;

        let wins = usize::from(a.is_ok()) + usize::from(b.is_ok());
        assert_eq!(wins, 1, "round {round}: {a:?} and {b:?}");
        for loser in [a, b] {
            match loser {
                Ok(_) => {}
                Err(Error::Store(StoreError::Append(AppendError::VersionConflict { .. }))) => {
                    conflicts += 1;
                }
                Err(Error::NotAllowed) => refusals += 1,
                Err(other) => {
                    return Err(format!("unexpected loser error: {other:?}").into());
                }
            }
        }
    }
    assert!(
        conflicts > 0,
        "never saw a version conflict, only {refusals} refusals"
    );
    Ok(())
}

#[test]
fn deliveries_lists_every_stream_in_numeric_order() -> TestResult {
    let mut outbox = memory()?;
    for delivery in [10, 2, 33] {
        outbox.enqueue(&format!("c{delivery}"), delivery)?;
    }
    assert_eq!(outbox.deliveries()?, vec![2, 10, 33]);
    assert_eq!(outbox.version(10)?, 1, "one enqueue, one event");
    assert_eq!(outbox.version(99)?, 0, "a delivery that was never queued");
    Ok(())
}

#[test]
fn streams_that_are_not_deliveries_are_skipped() -> TestResult {
    let (_dir, path, mut outbox) = file_outbox(POLICY)?;
    outbox.enqueue("c1", 4)?;

    let mut store = Store::open(&path)?;
    store.append("foreign-command", "account/1", 0, &[event("opened", "")])?;
    drop(store);

    assert_eq!(
        outbox.deliveries()?,
        vec![4],
        "a stream outside the delivery prefix is not a delivery"
    );
    Ok(())
}

#[test]
fn a_delivery_stream_with_a_non_numeric_name_is_corrupt() -> TestResult {
    let (_dir, path, outbox) = file_outbox(POLICY)?;
    let mut store = Store::open(&path)?;
    store.append("c1", "delivery/seven", 0, &[event("enqueue", "")])?;
    drop(store);

    assert!(
        matches!(outbox.deliveries(), Err(Error::Corrupt)),
        "expected Corrupt, got {:?}",
        outbox.deliveries()
    );
    Ok(())
}
