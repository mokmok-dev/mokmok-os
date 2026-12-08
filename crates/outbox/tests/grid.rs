//! Exhaustive grid: every reachable slot crossed with every command.

#![allow(clippy::unnecessary_wraps)]

mod support;

use std::collections::HashSet;
use std::error::Error;

use outbox::{Command, Event, Lease, Slot, decide};
use session::{Session, SessionPhase};
use support::reference::{Emissions, POLICY, Reduction, commands, reference};

type TestResult = Result<(), Box<dyn Error>>;

/// Run [`decide`] and keep only what a caller can observe.
fn reduced(slot: Option<Slot>, command: Command) -> Option<Reduction> {
    decide(slot, command, POLICY).map(|(next, events)| (next.session(), next.lease(), events))
}

/// The same reduction, from the hand-written rules.
fn expected(slot: Option<Slot>, command: Command) -> Option<Reduction> {
    reference(
        slot.map(Slot::session),
        slot.and_then(Slot::lease),
        command,
        POLICY,
    )
}

/// Apply one command that must be allowed.
fn step(slot: Option<Slot>, command: Command) -> Result<Slot, Box<dyn Error>> {
    decide(slot, command, POLICY)
        .map(|(next, _)| next)
        .ok_or_else(|| format!("{slot:?} refused {command:?}").into())
}

/// The events one allowed command emits.
fn emitted(slot: Option<Slot>, command: Command) -> Result<Emissions, Box<dyn Error>> {
    decide(slot, command, POLICY)
        .map(|(_, events)| events)
        .ok_or_else(|| format!("{slot:?} refused {command:?}").into())
}

fn pending() -> Result<Slot, Box<dyn Error>> {
    step(None, Command::Enqueue)
}

fn claimed(worker: u64, now: u64) -> Result<Slot, Box<dyn Error>> {
    step(Some(pending()?), Command::Claim { worker, now })
}

fn running(worker: u64, now: u64) -> Result<Slot, Box<dyn Error>> {
    step(Some(claimed(worker, 0)?), Command::Start { worker, now })
}

/// Every slot reachable from the not-yet-enqueued state under the grid's commands.
fn reachable() -> Vec<Option<Slot>> {
    let mut seen = HashSet::from([None]);
    let mut pending = vec![None];
    let all_commands = commands();
    while let Some(slot) = pending.pop() {
        for command in &all_commands {
            if let Some((next, _)) = decide(slot, *command, POLICY)
                && seen.insert(Some(next))
            {
                pending.push(Some(next));
            }
        }
    }
    let mut reachable: Vec<Option<Slot>> = seen.into_iter().collect();
    reachable.sort_by_key(|slot| format!("{slot:?}"));
    reachable
}

#[test]
fn grid_matches_the_reference_for_every_slot_and_command() -> TestResult {
    let slots = reachable();
    let all_commands = commands();
    assert!(slots.len() > 20, "only {} reachable slots", slots.len());
    assert_eq!(all_commands.len(), 46);

    let mut allowed = 0;
    let mut refused = 0;
    for slot in &slots {
        for command in &all_commands {
            let got = reduced(*slot, *command);
            assert_eq!(got, expected(*slot, *command), "{slot:?} + {command:?}");
            if let Some((_, _, events)) = got {
                allowed += 1;
                assert!(!events.is_empty(), "accepted command wrote nothing");
                for (event, payload) in &events {
                    // Only a claim carries a lease; everything else is empty.
                    assert_eq!(payload.is_some(), *event == Event::Claim);
                }
            } else {
                refused += 1;
            }
        }
    }
    assert!(allowed > 100, "only {allowed} allowed cases");
    assert!(refused > 100, "only {refused} refused cases");
    Ok(())
}

#[test]
fn every_resting_phase_is_reachable() -> TestResult {
    let phases: HashSet<SessionPhase> = reachable()
        .iter()
        .filter_map(|slot| slot.map(|held| held.session().phase()))
        .collect();
    // Expiring is always atomic with a retry or a fail, so `Expired` never rests.
    assert_eq!(phases.len(), SessionPhase::ALL.len() - 1);
    assert!(!phases.contains(&SessionPhase::Expired));
    for phase in SessionPhase::ALL {
        if phase != SessionPhase::Expired {
            assert!(phases.contains(&phase), "{phase:?} unreachable");
        }
    }
    Ok(())
}

#[test]
fn a_new_slot_is_open_and_unleased() -> TestResult {
    let slot = Slot::new();
    assert_eq!(slot, Slot::default());
    assert_eq!(slot.session(), Session::pending());
    assert_eq!(slot.session().phase(), SessionPhase::Pending);
    assert_eq!(slot.lease(), None);
    assert!(!slot.is_finished());
    assert_eq!(slot.session().attempts(), 0);
    // Nothing exists until an enqueue turns `None` into a fresh slot.
    assert_eq!(step(None, Command::Enqueue)?, slot);
    Ok(())
}

#[test]
fn claim_takes_the_deadline_from_the_policy() -> TestResult {
    let slot = claimed(5, 7)?;
    assert_eq!(slot.session().phase(), SessionPhase::Claimed);
    assert_eq!(
        slot.lease(),
        Some(Lease {
            worker: 5,
            deadline: 9
        })
    );
    assert_eq!(
        emitted(Some(pending()?), Command::Claim { worker: 5, now: 7 })?,
        vec![(
            Event::Claim,
            Some(Lease {
                worker: 5,
                deadline: 9
            })
        )]
    );
    // A second claim is refused: the delivery is no longer pending.
    assert_eq!(
        reduced(Some(slot), Command::Claim { worker: 6, now: 7 }),
        None
    );
    Ok(())
}

#[test]
fn another_worker_cannot_use_the_lease() -> TestResult {
    let slot = claimed(0, 0)?;
    for command in [
        Command::Start { worker: 1, now: 0 },
        Command::Succeed { worker: 1, now: 0 },
        Command::Fail { worker: 1, now: 0 },
        Command::Abandon { worker: 1, now: 0 },
        Command::Claim { worker: 1, now: 0 },
    ] {
        assert_eq!(reduced(Some(slot), command), None, "{command:?}");
    }
    // The owner may do all of it.
    let running = step(Some(slot), Command::Start { worker: 0, now: 1 })?;
    assert_eq!(running.session().phase(), SessionPhase::Running);
    let succeeded = step(Some(running), Command::Succeed { worker: 0, now: 1 })?;
    assert_eq!(succeeded.session().phase(), SessionPhase::Succeed);
    Ok(())
}

#[test]
fn lease_ends_at_its_deadline() -> TestResult {
    // Claimed at 1 with ttl 2, so the lease is valid for now in 1..3.
    let slot = claimed(0, 1)?;
    assert_eq!(slot.lease().map(|lease| lease.deadline), Some(3));

    assert_eq!(
        reduced(Some(slot), Command::Start { worker: 0, now: 3 }),
        None
    );
    let running = step(Some(slot), Command::Start { worker: 0, now: 2 })?;
    assert_eq!(
        reduced(Some(running), Command::Succeed { worker: 0, now: 3 }),
        None
    );
    assert_eq!(
        reduced(Some(running), Command::Fail { worker: 0, now: 3 }),
        None
    );
    assert_eq!(
        reduced(Some(running), Command::Abandon { worker: 0, now: 3 }),
        None
    );

    // A reap is refused one tick early and allowed exactly at the deadline.
    assert_eq!(reduced(Some(slot), Command::Reap { now: 2 }), None);
    let reaped = step(Some(slot), Command::Reap { now: 3 })?;
    assert_eq!(reaped.session().phase(), SessionPhase::Pending);
    assert_eq!(reaped.lease(), None);
    Ok(())
}

#[test]
fn reap_retries_a_claimed_delivery() -> TestResult {
    let slot = claimed(0, 0)?;
    assert_eq!(
        emitted(Some(slot), Command::Reap { now: 2 })?,
        vec![(Event::Expire, None), (Event::Retry, None)]
    );
    assert_eq!(
        reduced(Some(slot), Command::Reap { now: 2 }).map(|reduction| reduction.1),
        Some(None)
    );
    assert_eq!(reduced(Some(slot), Command::Reap { now: 1 }), None);
    Ok(())
}

#[test]
fn attempts_limit_turns_retry_into_fail() -> TestResult {
    assert_eq!(POLICY.max_attempts, 2);
    let first = running(0, 0)?;
    assert_eq!(first.session().attempts(), 1);

    let retried = step(Some(first), Command::Abandon { worker: 0, now: 1 })?;
    assert_eq!(retried.session().phase(), SessionPhase::Pending);
    assert_eq!(retried.session().attempts(), 1);
    assert_eq!(retried.lease(), None);

    let second = step(Some(retried), Command::Claim { worker: 0, now: 2 })?;
    let second = step(Some(second), Command::Start { worker: 0, now: 2 })?;
    assert_eq!(second.session().attempts(), 2);
    assert_eq!(
        emitted(Some(second), Command::Abandon { worker: 0, now: 2 })?,
        vec![(Event::Expire, None), (Event::Fail, None)]
    );
    let failed = step(Some(second), Command::Abandon { worker: 0, now: 2 })?;
    assert_eq!(failed.session().phase(), SessionPhase::Failed);
    assert_eq!(failed.lease(), None);
    assert!(failed.is_finished());
    Ok(())
}

#[test]
fn reap_of_the_last_attempt_fails_the_delivery() -> TestResult {
    let first = running(0, 0)?;
    let retried = step(Some(first), Command::Abandon { worker: 0, now: 1 })?;
    let second = step(Some(retried), Command::Claim { worker: 1, now: 2 })?;
    let second = step(Some(second), Command::Start { worker: 1, now: 2 })?;
    assert_eq!(second.lease().map(|lease| lease.worker), Some(1));
    // A different worker may reap: the lease expired at 4.
    assert_eq!(reduced(Some(second), Command::Reap { now: 3 }), None);
    let reaped = step(Some(second), Command::Reap { now: 4 })?;
    assert_eq!(reaped.session().phase(), SessionPhase::Failed);
    assert!(reaped.is_finished());
    Ok(())
}

#[test]
fn cancel_is_allowed_from_three_phases() -> TestResult {
    assert_eq!(reduced(None, Command::Cancel), None);

    for slot in [pending()?, claimed(0, 0)?, running(0, 0)?] {
        let cancelled = step(Some(slot), Command::Cancel)?;
        assert_eq!(cancelled.session().phase(), SessionPhase::Cancelled);
        assert_eq!(cancelled.lease(), None);
        assert!(cancelled.is_finished());
    }

    let succeeded = step(Some(running(0, 0)?), Command::Succeed { worker: 0, now: 0 })?;
    let failed = step(Some(running(0, 0)?), Command::Fail { worker: 0, now: 0 })?;
    let cancelled = step(Some(running(0, 0)?), Command::Cancel)?;
    for terminal in [succeeded, failed, cancelled] {
        assert_eq!(reduced(Some(terminal), Command::Cancel), None);
    }
    Ok(())
}

#[test]
fn terminal_slots_refuse_everything() -> TestResult {
    let terminals = [
        step(Some(running(0, 0)?), Command::Succeed { worker: 0, now: 0 })?,
        step(Some(running(0, 0)?), Command::Fail { worker: 0, now: 0 })?,
        step(Some(pending()?), Command::Cancel)?,
    ];
    for slot in terminals {
        assert!(slot.is_finished());
        for command in commands() {
            assert_eq!(reduced(Some(slot), command), None, "{slot:?} + {command:?}");
        }
    }
    Ok(())
}

#[test]
fn a_new_slot_refuses_everything_but_enqueue() -> TestResult {
    for command in [
        Command::Start { worker: 0, now: 0 },
        Command::Succeed { worker: 0, now: 0 },
        Command::Fail { worker: 0, now: 0 },
        Command::Abandon { worker: 0, now: 0 },
        Command::Reap { now: 0 },
        Command::Claim { worker: 0, now: 0 },
        Command::Cancel,
    ] {
        assert_eq!(reduced(None, command), None, "{command:?}");
    }
    // Enqueue twice is refused as well.
    assert_eq!(reduced(Some(pending()?), Command::Enqueue), None);
    Ok(())
}

#[test]
fn emitted_events_always_fold_on_the_session_machine() -> TestResult {
    for slot in reachable() {
        for command in commands() {
            let Some((after, after_lease, events)) = reduced(slot, command) else {
                continue;
            };
            let mut session = slot.map(Slot::session);
            let mut lease = slot.and_then(Slot::lease);
            for (event, payload) in &events {
                if let Event::Enqueue = event {
                    assert!(session.is_none(), "enqueue on an existing delivery");
                    session = Some(Session::pending());
                    lease = None;
                    continue;
                }
                let session_event = event
                    .session()
                    .ok_or_else(|| format!("{event:?} is not a session event"))?;
                session = Some(
                    session
                        .ok_or("event before enqueue")?
                        .apply(session_event)
                        .ok_or_else(|| {
                            format!("{slot:?} + {command:?} emitted illegal {event:?}")
                        })?,
                );
                lease = match event {
                    Event::Claim => *payload,
                    Event::Start => lease,
                    _ => None,
                };
            }
            assert_eq!(
                (session, lease),
                (Some(after), after_lease),
                "{slot:?} + {command:?}"
            );
        }
    }
    Ok(())
}
