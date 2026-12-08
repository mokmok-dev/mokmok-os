//! Behaviour of the runner through its public API.

#![allow(clippy::unnecessary_wraps)]

mod support;

use std::error::Error as StdError;

use eventstore::{AppendError, NewEvent, Store};
use runner::{Error, Failure, Runner};
use support::{
    DELIVERY, Fake, Fixture, Script, TestResult, corrupt, count, events, fixture, kinds,
    not_recorded, payloads, request,
};
use worker::{Job, Outcome};

/// One event, built by hand so a stream can be written without the runner.
fn hand(kind: &str, payload: &str) -> NewEvent {
    NewEvent {
        kind: kind.to_owned(),
        payload: payload.to_owned(),
    }
}

/// A runner over its own file store, with the model a test can read back.
fn runner(
    fake: &Fake,
) -> Result<(tempfile::TempDir, std::path::PathBuf, Runner<Fake>), Box<dyn StdError>> {
    let Fixture { dir, path, store } = fixture()?;
    Ok((dir, path, Runner::new(fake.clone(), store)))
}

#[test]
fn a_recorded_request_runs_once() -> TestResult {
    let fake = Fake::new([Script::Reply("a reply")]);
    let (_dir, path, mut runner) = runner(&fake)?;

    runner.record("record-1", DELIVERY, &request("what now"))?;
    assert_eq!(runner.run(DELIVERY), Outcome::Done);

    assert_eq!(
        kinds(&path, DELIVERY)?.join(" "),
        "requested started completed"
    );
    assert_eq!(
        payloads(&path, DELIVERY)?,
        ["what now", "1", "a reply"].map(str::to_owned)
    );
    assert_eq!(fake.calls(), 1);
    assert_eq!(fake.seen(), ["what now"].map(str::to_owned));
    Ok(())
}

#[test]
fn a_completed_run_is_not_charged_twice() -> TestResult {
    let fake = Fake::new([Script::Reply("a reply")]);
    let (_dir, path, mut runner) = runner(&fake)?;

    runner.record("record-1", DELIVERY, &request("what now"))?;
    assert_eq!(runner.run(DELIVERY), Outcome::Done);
    assert_eq!(fake.calls(), 1);

    // A crash after the reply was recorded leaves the delivery to be run again.
    assert_eq!(runner.run(DELIVERY), Outcome::Done);
    assert_eq!(runner.run(DELIVERY), Outcome::Done);

    assert_eq!(fake.calls(), 1);
    assert_eq!(events(&path, DELIVERY)?.len(), 3);
    Ok(())
}

#[test]
fn a_model_failure_is_recorded() -> TestResult {
    let fake = Fake::new([Script::Fail("model is down")]);
    let (_dir, path, mut runner) = runner(&fake)?;

    runner.record("record-1", DELIVERY, &request("what now"))?;
    assert_eq!(runner.run(DELIVERY), Outcome::Fail);

    assert_eq!(
        kinds(&path, DELIVERY)?.join(" "),
        "requested started failed"
    );
    assert_eq!(
        payloads(&path, DELIVERY)?,
        ["what now", "1", "model is down"].map(str::to_owned)
    );
    assert_eq!(fake.calls(), 1);
    Ok(())
}

#[test]
fn a_retry_after_a_failure_counts_the_attempts() -> TestResult {
    let fake = Fake::new([Script::Fail("model is down"), Script::Reply("second time")]);
    let (_dir, path, mut runner) = runner(&fake)?;

    runner.record("record-1", DELIVERY, &request("what now"))?;
    assert_eq!(runner.run(DELIVERY), Outcome::Fail);
    assert_eq!(runner.run(DELIVERY), Outcome::Done);

    assert_eq!(
        kinds(&path, DELIVERY)?.join(" "),
        "requested started failed started completed"
    );
    assert_eq!(
        payloads(&path, DELIVERY)?,
        ["what now", "1", "model is down", "2", "second time"].map(str::to_owned)
    );
    assert_eq!(fake.calls(), 2);
    Ok(())
}

#[test]
fn two_failed_attempts_are_numbered() -> TestResult {
    let fake = Fake::new([Script::Fail("first"), Script::Fail("second")]);
    let (_dir, path, mut runner) = runner(&fake)?;

    runner.record("record-1", DELIVERY, &request("what now"))?;
    assert_eq!(runner.run(DELIVERY), Outcome::Fail);
    assert_eq!(runner.run(DELIVERY), Outcome::Fail);

    assert_eq!(count(&path, DELIVERY, "started")?, 2);
    assert_eq!(count(&path, DELIVERY, "failed")?, 2);
    assert_eq!(
        payloads(&path, DELIVERY)?,
        ["what now", "1", "first", "2", "second"].map(str::to_owned)
    );
    Ok(())
}

#[test]
fn an_unrecorded_run_leaves_evidence_once() -> TestResult {
    let fake = Fake::new([Script::Reply("unused")]);
    let (_dir, path, mut runner) = runner(&fake)?;

    assert_eq!(runner.run(DELIVERY), Outcome::Fail);
    assert_eq!(kinds(&path, DELIVERY)?.join(" "), "failed");
    assert_eq!(
        payloads(&path, DELIVERY)?,
        ["no request recorded"].map(str::to_owned)
    );
    assert_eq!(fake.calls(), 0);

    // The evidence is already there, so the next attempt at the same run adds nothing.
    assert_eq!(runner.run(DELIVERY), Outcome::Fail);
    assert_eq!(events(&path, DELIVERY)?.len(), 1);
    assert_eq!(fake.calls(), 0);
    Ok(())
}

#[test]
fn a_run_can_be_recorded_after_it_was_refused() -> TestResult {
    let fake = Fake::new([Script::Reply("a reply")]);
    let (_dir, path, mut runner) = runner(&fake)?;

    assert_eq!(runner.run(DELIVERY), Outcome::Fail);
    runner.record("record-1", DELIVERY, &request("what now"))?;
    assert_eq!(runner.run(DELIVERY), Outcome::Done);

    assert_eq!(
        kinds(&path, DELIVERY)?.join(" "),
        "failed requested started completed"
    );
    assert_eq!(fake.calls(), 1);
    Ok(())
}

#[test]
fn recording_twice_with_one_command_id_adds_one_event() -> TestResult {
    let fake = Fake::new([Script::Reply("a reply")]);
    let (_dir, _path, mut runner) = runner(&fake)?;

    runner.record("record-1", DELIVERY, &request("what now"))?;
    runner.record("record-1", DELIVERY, &request("what now"))?;

    assert_eq!(runner.history(DELIVERY)?.len(), 1);
    Ok(())
}

#[test]
fn a_later_record_keeps_the_first_prompt() -> TestResult {
    let fake = Fake::new([Script::Reply("a reply")]);
    let (_dir, path, mut runner) = runner(&fake)?;

    runner.record("record-1", DELIVERY, &request("first"))?;
    runner.record("record-2", DELIVERY, &request("second"))?;
    assert_eq!(runner.run(DELIVERY), Outcome::Done);

    assert_eq!(fake.seen(), ["first"].map(str::to_owned));
    assert_eq!(count(&path, DELIVERY, "requested")?, 1);
    Ok(())
}

#[test]
fn the_prompt_comes_from_the_first_requested_event() -> TestResult {
    let fake = Fake::new([Script::Reply("a reply")]);
    let Fixture {
        dir: _dir,
        path,
        store,
    } = fixture()?;
    let mut writer = Store::open(&path)?;
    writer.append(
        "hand-1",
        "run/7",
        0,
        &[hand("requested", "first"), hand("requested", "second")],
    )?;
    let mut runner = Runner::new(fake.clone(), store);

    assert_eq!(runner.run(DELIVERY), Outcome::Done);
    assert_eq!(fake.seen(), ["first"].map(str::to_owned));
    assert_eq!(runner.history(DELIVERY)?.len(), 4);
    Ok(())
}

#[test]
fn the_history_of_an_unrecorded_run_is_an_error() -> TestResult {
    let fake = Fake::new([]);
    let (_dir, _path, runner) = runner(&fake)?;

    not_recorded(runner.history(DELIVERY))?;
    Ok(())
}

#[test]
fn the_history_of_a_refused_run_is_its_evidence() -> TestResult {
    let fake = Fake::new([]);
    let (_dir, _path, mut runner) = runner(&fake)?;

    assert_eq!(runner.run(DELIVERY), Outcome::Fail);
    let history = runner.history(DELIVERY)?;
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].payload, "no request recorded");
    Ok(())
}

#[test]
fn an_unrelated_event_kind_is_corrupt() -> TestResult {
    let fake = Fake::new([]);
    let Fixture {
        dir: _dir,
        path,
        store,
    } = fixture()?;
    let mut writer = Store::open(&path)?;
    writer.append(
        "hand-1",
        "run/7",
        0,
        &[hand("junk", "x"), hand("requested", "what now")],
    )?;
    let mut runner = Runner::new(fake.clone(), store);

    corrupt(runner.history(DELIVERY))?;
    corrupt(runner.record("record-1", DELIVERY, &request("what now")))?;
    assert_eq!(runner.run(DELIVERY), Outcome::Retry);
    assert_eq!(events(&path, DELIVERY)?.len(), 2);
    assert_eq!(fake.calls(), 0);
    Ok(())
}

#[test]
fn an_unparsable_attempt_number_is_corrupt() -> TestResult {
    let fake = Fake::new([]);
    let Fixture {
        dir: _dir,
        path,
        store,
    } = fixture()?;
    let mut writer = Store::open(&path)?;
    writer.append(
        "hand-1",
        "run/7",
        0,
        &[hand("requested", "what now"), hand("started", "x")],
    )?;
    let mut runner = Runner::new(fake.clone(), store);

    corrupt(runner.history(DELIVERY))?;
    corrupt(runner.record("record-1", DELIVERY, &request("what now")))?;
    assert_eq!(runner.run(DELIVERY), Outcome::Retry);
    assert_eq!(events(&path, DELIVERY)?.len(), 2);
    assert_eq!(fake.calls(), 0);
    Ok(())
}

#[test]
fn the_runner_answers_for_its_model() -> TestResult {
    let fake = Fake::new([]);
    let (_dir, _path, runner) = runner(&fake)?;

    assert_eq!(runner.model().calls(), 0);
    Ok(())
}

#[test]
fn a_failure_shows_its_reason() -> TestResult {
    let failure = Failure {
        reason: "model is down".to_owned(),
    };
    assert_eq!(failure.to_string(), "model is down");
    let boxed: Box<dyn StdError> = Box::new(Failure {
        reason: "model is down".to_owned(),
    });
    assert_eq!(boxed.to_string(), "model is down");
    Ok(())
}

#[test]
fn the_errors_show_what_went_wrong() -> TestResult {
    assert_eq!(
        Error::NotRecorded.to_string(),
        "this run was never recorded"
    );
    assert_eq!(Error::Corrupt.to_string(), "this run stream cannot be read");

    let inner = eventstore::Error::Append(AppendError::CommandReused);
    let shown = inner.to_string();
    let error = Error::from(inner);
    assert_eq!(error.to_string(), format!("store error: {shown}"));
    assert!(error.source().is_some(), "a store error keeps its cause");
    assert!(Error::Corrupt.source().is_none(), "corruption has no cause");
    Ok(())
}
