//! Behaviour of the worker through its public API.

mod support;

use std::cell::Cell;
use std::rc::Rc;

use eventstore::{NewEvent, Store};
use outbox::{Outbox, Policy};
use session::SessionPhase;
use support::{Fixture, POLICY, Probe, TestResult, WORKER, count, fixture, kinds, phase, queued};
use worker::{Outcome, Step, Worker};

#[test]
fn the_worker_answers_for_its_id_and_its_outbox() -> TestResult {
    let mut outbox = Outbox::open_in_memory(POLICY)?;
    outbox.enqueue("enqueue", 7)?;
    let probe = Probe::new(Outcome::Done);
    let worker = Worker::new(5, outbox, probe.job());
    assert_eq!(worker.id(), 5);
    assert_eq!(worker.outbox().version(7)?, 1);
    assert_eq!(worker.outbox().version(8)?, 0);
    Ok(())
}

#[test]
fn the_job_accessor_reaches_the_live_job() -> TestResult {
    struct Count(Rc<Cell<u32>>);

    impl worker::Job for Count {
        fn run(&mut self, _delivery: u64) -> Outcome {
            self.0.set(self.0.get() + 1);
            Outcome::Done
        }
    }

    let mut outbox = Outbox::open_in_memory(POLICY)?;
    outbox.enqueue("enqueue", 7)?;
    let calls = Rc::new(Cell::new(0));
    let mut worker = Worker::new(WORKER, outbox, Count(Rc::clone(&calls)));

    // State written through the accessor is the state the worker's own run observes.
    worker.job_mut().0.set(41);
    assert_eq!(worker.run_once(7, 0)?, Step::Succeeded);
    assert_eq!(calls.get(), 42, "the live job counted the attempt");
    Ok(())
}

#[test]
fn a_done_job_succeeds() -> TestResult {
    let (mut worker, probe) = queued(7, Outcome::Done)?;
    assert_eq!(worker.run_once(7, 0)?, Step::Succeeded);
    assert_eq!(probe.calls(), 1);
    assert_eq!(probe.seen(), vec![7]);

    let slot = worker.outbox().slot(7)?;
    assert_eq!(slot.session().phase(), SessionPhase::Succeed);
    assert_eq!(slot.session().attempts(), 1);
    assert_eq!(slot.lease(), None);
    Ok(())
}

#[test]
fn a_fail_job_fails() -> TestResult {
    let (mut worker, probe) = queued(7, Outcome::Fail)?;
    assert_eq!(worker.run_once(7, 0)?, Step::Failed);
    assert_eq!(probe.calls(), 1);

    let slot = worker.outbox().slot(7)?;
    assert_eq!(slot.session().phase(), SessionPhase::Failed);
    assert!(slot.is_finished());
    assert_eq!(slot.lease(), None);
    Ok(())
}

#[test]
fn a_retry_job_queues_the_delivery_again() -> TestResult {
    let (mut worker, probe) = queued(7, Outcome::Retry)?;
    assert_eq!(worker.run_once(7, 0)?, Step::Retried);
    assert_eq!(probe.calls(), 1);

    let slot = worker.outbox().slot(7)?;
    assert_eq!(slot.session().phase(), SessionPhase::Pending);
    assert_eq!(slot.session().attempts(), 1);
    assert_eq!(slot.lease(), None);
    Ok(())
}

#[test]
fn retrying_spends_attempts_until_the_delivery_fails() -> TestResult {
    let (mut worker, probe) = queued(7, Outcome::Retry)?;

    assert_eq!(worker.run_once(7, 0)?, Step::Retried, "the first attempt");
    assert_eq!(phase(worker.outbox(), 7)?, SessionPhase::Pending);
    assert_eq!(worker.outbox().slot(7)?.session().attempts(), 1);

    assert_eq!(worker.run_once(7, 0)?, Step::Failed, "the last attempt");
    assert_eq!(phase(worker.outbox(), 7)?, SessionPhase::Failed);
    assert_eq!(worker.outbox().slot(7)?.session().attempts(), 2);

    assert_eq!(worker.run_once(7, 0)?, Step::Idle, "nothing left to retry");
    assert_eq!(probe.calls(), 2);
    Ok(())
}

#[test]
fn an_expired_lease_is_reaped_before_the_job_runs() -> TestResult {
    let mut outbox = Outbox::open_in_memory(POLICY)?;
    outbox.enqueue("enqueue", 1)?;
    outbox.claim("claim", 1, 9, 10)?;
    let deadline = 13;
    assert_eq!(
        outbox.slot(1)?.lease().map(|lease| lease.deadline),
        Some(deadline)
    );

    let probe = Probe::new(Outcome::Done);
    let mut worker = Worker::new(WORKER, outbox, probe.job());

    assert_eq!(worker.run_once(1, deadline)?, Step::Retried);
    let slot = worker.outbox().slot(1)?;
    assert_eq!(slot.session().phase(), SessionPhase::Pending);
    assert_eq!(slot.session().attempts(), 0, "a reap runs no work");
    assert_eq!(slot.lease(), None);
    assert_eq!(probe.calls(), 0, "the job never ran");

    assert_eq!(worker.run_once(1, deadline)?, Step::Succeeded);
    assert_eq!(worker.outbox().slot(1)?.session().attempts(), 1);
    assert_eq!(probe.calls(), 1);
    Ok(())
}

#[test]
fn the_last_attempt_reaps_into_a_failure() -> TestResult {
    let mut outbox = Outbox::open_in_memory(POLICY)?;
    outbox.enqueue("enqueue", 1)?;
    outbox.claim("claim-1", 1, 9, 0)?;
    outbox.start("start-1", 1, 9, 0)?;
    outbox.abandon("abandon", 1, 9, 0)?;
    outbox.claim("claim-2", 1, 9, 0)?;
    outbox.start("start-2", 1, 9, 0)?;
    assert_eq!(outbox.slot(1)?.session().attempts(), 2);

    let probe = Probe::new(Outcome::Done);
    let mut worker = Worker::new(WORKER, outbox, probe.job());
    assert_eq!(worker.run_once(1, 3)?, Step::Failed);
    assert_eq!(phase(worker.outbox(), 1)?, SessionPhase::Failed);
    assert_eq!(probe.calls(), 0, "a reap runs no work");
    Ok(())
}

#[test]
fn an_unknown_delivery_is_unknown_and_writes_nothing() -> TestResult {
    let Fixture {
        dir: _dir,
        path,
        outbox,
    } = fixture(POLICY)?;
    let probe = Probe::new(Outcome::Done);
    let mut worker = Worker::new(WORKER, outbox, probe.job());

    assert_eq!(worker.run_once(42, 0)?, Step::Unknown);
    let store = Store::open(&path)?;
    assert_eq!(
        store.streams()?,
        Vec::<String>::new(),
        "nothing was written"
    );
    assert_eq!(kinds(&path, 42)?.len(), 0, "nothing was written");
    assert_eq!(probe.calls(), 0);
    Ok(())
}

#[test]
fn a_finished_delivery_is_idle_and_writes_nothing() -> TestResult {
    let Fixture {
        dir: _dir,
        path,
        outbox,
    } = fixture(POLICY)?;
    let mut outbox = outbox;
    outbox.enqueue("enqueue", 1)?;

    let probe = Probe::new(Outcome::Done);
    let mut worker = Worker::new(WORKER, outbox, probe.job());
    assert_eq!(worker.run_once(1, 0)?, Step::Succeeded);
    let before = kinds(&path, 1)?;
    let version = worker.outbox().version(1)?;

    assert_eq!(worker.run_once(1, 0)?, Step::Idle);
    assert_eq!(worker.outbox().version(1)?, version, "no new rows");
    assert_eq!(kinds(&path, 1)?, before);
    assert_eq!(probe.calls(), 1, "the job did not run again");
    Ok(())
}

#[test]
fn two_workers_never_start_the_same_delivery_twice() -> TestResult {
    let Fixture {
        dir: _dir,
        path,
        outbox,
    } = fixture(POLICY)?;
    let mut first = outbox;
    first.enqueue("enqueue", 1)?;
    first.claim("claim", 1, 9, 0)?;
    first.start("start", 1, 9, 0)?;

    let probe = Probe::new(Outcome::Done);
    let mut second = Worker::new(WORKER, Outbox::open(&path, POLICY)?, probe.job());

    assert_eq!(
        second.run_once(1, 1)?,
        Step::Lost,
        "the lease is still valid"
    );
    assert_eq!(phase(second.outbox(), 1)?, SessionPhase::Running);
    assert_eq!(count(&path, 1, "start").ok(), Some(1));

    first.succeed("succeed", 1, 9, 1)?;
    assert_eq!(
        second.run_once(1, 1)?,
        Step::Idle,
        "the first worker finished"
    );
    assert_eq!(count(&path, 1, "start").ok(), Some(1), "exactly one start");
    assert_eq!(probe.calls(), 0);
    Ok(())
}

#[test]
fn a_step_replayed_at_the_same_time_writes_nothing() -> TestResult {
    let Fixture {
        dir: _dir,
        path,
        outbox,
    } = fixture(POLICY)?;
    let mut outbox = outbox;
    outbox.enqueue("enqueue", 7)?;

    let probe = Probe::new(Outcome::Done);
    let mut worker = Worker::new(WORKER, outbox, probe.job());
    assert_eq!(worker.run_once(7, 4)?, Step::Succeeded);
    let before = kinds(&path, 7)?;

    assert_eq!(worker.run_once(7, 4)?, Step::Idle);
    assert_eq!(kinds(&path, 7)?, before, "a replay adds no rows");
    Ok(())
}

#[test]
fn every_command_is_named_after_the_worker_delivery_version_and_action() -> TestResult {
    let Fixture {
        dir: _dir,
        path,
        outbox,
    } = fixture(POLICY)?;
    let mut outbox = outbox;
    for delivery in [7, 8, 9] {
        outbox.enqueue(&format!("enqueue-{delivery}"), delivery)?;
    }
    outbox.claim("claim", 9, 4, 0)?;

    let done = Probe::new(Outcome::Done);
    let mut worker = Worker::new(WORKER, outbox, done.job());
    assert_eq!(worker.run_once(7, 0)?, Step::Succeeded);

    let retry = Probe::new(Outcome::Retry);
    let mut worker = Worker::new(WORKER, Outbox::open(&path, POLICY)?, retry.job());
    assert_eq!(worker.run_once(8, 0)?, Step::Retried);
    assert_eq!(worker.run_once(9, 3)?, Step::Retried, "a reap");

    let store = Store::open(&path)?;
    for (command, version) in [
        ("1/7/1/claim", Some(2)),
        ("1/7/1/start", Some(3)),
        ("1/7/1/succeed", Some(4)),
        ("1/8/1/claim", Some(2)),
        ("1/8/1/start", Some(3)),
        ("1/8/1/abandon", Some(5)),
        ("1/9/2/reap", Some(4)),
    ] {
        assert_eq!(store.receipt(command)?, version, "receipt of {command}");
    }
    Ok(())
}

#[test]
fn a_store_that_refuses_the_append_loses_the_race() -> TestResult {
    let Fixture {
        dir: _dir,
        path,
        outbox,
    } = fixture(POLICY)?;
    let mut outbox = outbox;
    outbox.enqueue("enqueue", 7)?;

    // The command id the worker will use for its claim is already spent on another stream.
    {
        let mut store = Store::open(&path)?;
        store.append(
            "1/7/1/claim",
            "elsewhere",
            0,
            &[NewEvent {
                kind: "seed".to_owned(),
                payload: String::new(),
            }],
        )?;
    }

    let probe = Probe::new(Outcome::Done);
    let mut worker = Worker::new(WORKER, outbox, probe.job());
    assert_eq!(worker.run_once(7, 0)?, Step::Lost);
    assert_eq!(phase(worker.outbox(), 7)?, SessionPhase::Pending);
    assert_eq!(worker.outbox().version(7)?, 1, "nothing was written");
    assert_eq!(probe.calls(), 0);
    Ok(())
}

#[test]
fn sweep_walks_every_delivery_in_ascending_order() -> TestResult {
    let Fixture {
        dir: _dir,
        path,
        outbox,
    } = fixture(POLICY)?;
    let mut outbox = outbox;
    for delivery in [10, 2, 33] {
        outbox.enqueue(&format!("enqueue-{delivery}"), delivery)?;
    }

    let probe = Probe::new(Outcome::Done);
    let mut worker = Worker::new(WORKER, outbox, probe.job());
    assert_eq!(
        worker.sweep(0)?,
        vec![
            (2, Step::Succeeded),
            (10, Step::Succeeded),
            (33, Step::Succeeded)
        ]
    );
    for delivery in [2, 10, 33] {
        assert_eq!(
            phase(worker.outbox(), delivery)?,
            SessionPhase::Succeed,
            "delivery {delivery}"
        );
    }
    assert_eq!(probe.seen(), vec![2, 10, 33]);
    assert_eq!(count(&path, 33, "start").ok(), Some(1));
    Ok(())
}

#[test]
fn a_sweep_that_finds_nothing_is_empty() -> TestResult {
    let outbox = Outbox::open_in_memory(Policy {
        max_attempts: 1,
        ttl: 1,
    })?;
    let probe = Probe::new(Outcome::Done);
    let mut worker = Worker::new(WORKER, outbox, probe.job());
    assert_eq!(worker.sweep(0)?, Vec::new());
    assert_eq!(probe.calls(), 0);
    Ok(())
}
