//! A hand-written transcription of the outbox rules, independent of `outbox::decide`.

use outbox::{Command, Event, Lease, Policy};
use session::{Session, SessionPhase};

/// One event with the lease payload a claim needs.
pub type Emission = (Event, Option<Lease>);

/// The events one accepted command emits.
pub type Emissions = Vec<Emission>;

/// The next session, the next lease and the events to append.
pub type Reduction = (Session, Option<Lease>, Emissions);

/// Every command the grid exercises, with two workers and a bounded clock.
pub const POLICY: Policy = Policy {
    max_attempts: 2,
    ttl: 2,
};

/// The workers used by the grid.
pub const WORKERS: [u64; 2] = [0, 1];

/// The clock values used by the grid.
pub const NOWS: [u64; 4] = [0, 1, 2, 3];

/// Every command in the grid: each variant, each worker, each clock value.
#[must_use]
pub fn commands() -> Vec<Command> {
    let mut commands = vec![Command::Enqueue, Command::Cancel];
    for now in NOWS {
        commands.push(Command::Reap { now });
    }
    for worker in WORKERS {
        for now in NOWS {
            commands.push(Command::Claim { worker, now });
            commands.push(Command::Start { worker, now });
            commands.push(Command::Succeed { worker, now });
            commands.push(Command::Fail { worker, now });
            commands.push(Command::Abandon { worker, now });
        }
    }
    commands
}

/// The lease of `lease` when it belongs to `worker` and `now` is before the deadline.
const fn valid(lease: Option<Lease>, worker: u64, now: u64) -> Option<Lease> {
    match lease {
        Some(lease) if lease.worker == worker && now < lease.deadline => Some(lease),
        Some(_) | None => None,
    }
}

/// Fold `events` into `session` and `lease`, the way the store would read them back.
fn fold(
    session: Option<Session>,
    lease: Option<Lease>,
    events: &[Emission],
) -> Option<(Session, Option<Lease>)> {
    let mut session = session;
    let mut lease = lease;
    for (event, payload) in events {
        if let Event::Enqueue = event {
            if session.is_some() {
                return None;
            }
            session = Some(Session::pending());
            lease = None;
            continue;
        }
        let session_event = event.session()?;
        session = Some(session?.apply(session_event)?);
        lease = match event {
            Event::Claim => *payload,
            Event::Start => lease,
            _ => None,
        };
    }
    Some((session?, lease))
}

/// Reduce `events`, rejecting them when they do not fold.
fn reduce(
    session: Option<Session>,
    lease: Option<Lease>,
    events: &[Emission],
) -> Option<Reduction> {
    let (session, lease) = fold(session, lease, events)?;
    Some((session, lease, events.to_vec()))
}

/// Expire a claimed or running session, retrying it while attempts remain.
fn expire(session: Session, policy: Policy) -> Option<Reduction> {
    if session.attempts() < policy.max_attempts {
        reduce(
            Some(session),
            None,
            &[(Event::Expire, None), (Event::Retry, None)],
        )
    } else {
        reduce(
            Some(session),
            None,
            &[(Event::Expire, None), (Event::Fail, None)],
        )
    }
}

/// The outbox rules, written out by hand: the same contract as `outbox::decide`.
#[must_use]
pub fn reference(
    session: Option<Session>,
    lease: Option<Lease>,
    command: Command,
    policy: Policy,
) -> Option<Reduction> {
    if let Command::Enqueue = command {
        if session.is_some() {
            return None;
        }
        return reduce(None, None, &[(Event::Enqueue, None)]);
    }

    let session = session?;
    let phase = session.phase();
    match command {
        Command::Enqueue => None,
        Command::Claim { worker, now } => {
            if phase != SessionPhase::Pending {
                return None;
            }
            let taken = Lease {
                worker,
                deadline: now + policy.ttl,
            };
            reduce(Some(session), None, &[(Event::Claim, Some(taken))])
        }
        Command::Start { worker, now } => {
            if phase != SessionPhase::Claimed {
                return None;
            }
            valid(lease, worker, now)?;
            reduce(Some(session), lease, &[(Event::Start, None)])
        }
        Command::Succeed { worker, now } => {
            if phase != SessionPhase::Running {
                return None;
            }
            valid(lease, worker, now)?;
            reduce(Some(session), lease, &[(Event::Succeed, None)])
        }
        Command::Fail { worker, now } => {
            if phase != SessionPhase::Running {
                return None;
            }
            valid(lease, worker, now)?;
            reduce(Some(session), lease, &[(Event::Fail, None)])
        }
        Command::Abandon { worker, now } => {
            if !matches!(phase, SessionPhase::Claimed | SessionPhase::Running) {
                return None;
            }
            valid(lease, worker, now)?;
            expire(session, policy)
        }
        Command::Reap { now } => {
            if !matches!(phase, SessionPhase::Claimed | SessionPhase::Running) {
                return None;
            }
            let held = lease?;
            if now < held.deadline {
                return None;
            }
            expire(session, policy)
        }
        Command::Cancel => {
            if !matches!(
                phase,
                SessionPhase::Pending
                    | SessionPhase::Claimed
                    | SessionPhase::Running
                    | SessionPhase::Expired
            ) {
                return None;
            }
            reduce(Some(session), lease, &[(Event::Cancel, None)])
        }
    }
}
