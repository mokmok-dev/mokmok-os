//! The loop that pulls deliveries through the leased outbox.
//!
//! [`Outbox`] owns every lifecycle rule: who may claim, when a lease runs out, what a reap
//! writes. This crate only decides which command to run next and hands the work to a
//! [`Job`]: a [`Worker`] reaps a lease that ran out, otherwise claims, starts, runs and
//! finishes one delivery, and reports what happened as a [`Step`].
//!
//! Nothing here owns a clock or a thread. `now` is always a parameter, so the same inputs
//! produce the same steps, and a worker is as testable as the outbox underneath it.
//!
//! ```rust
//! use outbox::{Outbox, Policy};
//! use worker::{Job, Outcome, Step, Worker};
//!
//! struct Print;
//!
//! impl Job for Print {
//!     fn run(&mut self, delivery: u64) -> Outcome {
//!         println!("delivery {delivery}");
//!         Outcome::Done
//!     }
//! }
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut outbox = Outbox::open_in_memory(Policy {
//!     max_attempts: 3,
//!     ttl: 30,
//! })?;
//! outbox.enqueue("command-1", 7)?;
//!
//! let mut worker = Worker::new(1, outbox, Print);
//! assert_eq!(worker.run_once(7, 100)?, Step::Succeeded);
//! assert_eq!(worker.sweep(100)?, vec![(7, Step::Idle)]);
//! # Ok(())
//! # }
//! ```

use outbox::{Error, Outbox, Slot};

/// The unit of work a worker runs for one delivery.
pub trait Job {
    /// Run the work for `delivery` and say how it ended.
    #[must_use]
    fn run(&mut self, delivery: u64) -> Outcome;
}

/// How a job says its delivery ended.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Outcome {
    /// The work finished; the delivery may be finished too.
    Done,
    /// The work failed for good.
    Fail,
    /// The work should be attempted again while attempts remain.
    Retry,
}

impl Outcome {
    /// The action a command that records this outcome is named after.
    const fn action(self) -> &'static str {
        match self {
            Self::Done => "succeed",
            Self::Fail => "fail",
            Self::Retry => "abandon",
        }
    }
}

/// What one [`Worker::run_once`] call did, or failed to do.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Step {
    /// The job ran and the delivery succeeded.
    Succeeded,
    /// The delivery is finished with a failure.
    Failed,
    /// The delivery is queued again for another attempt.
    Retried,
    /// Nothing to do: the delivery already finished, or there was nothing to take.
    Idle,
    /// Another actor moved the delivery first, so nothing was written.
    Lost,
    /// The delivery has no events, so it was never enqueued.
    Unknown,
}

/// The identifier of one command: the worker, the delivery, the version it read and the
/// action it is about to take.
///
/// One attempt writes a command per action, and the version it read is unique to that
/// attempt, so a restart cannot replay an older attempt into a newer delivery, and no
/// counter or identifier generator is needed.
fn command_id(worker: u64, delivery: u64, version: u64, action: &str) -> String {
    format!("{worker}/{delivery}/{version}/{action}")
}

/// A command result, reduced to what the caller cares about.
///
/// `Some` means the command was written. `None` means another actor moved the delivery
/// first: either the command does not apply to the state it found, or the store refused the
/// append because the stream was already past it.
fn accepted<T>(result: Result<T, Error>) -> Result<Option<T>, Error> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(Error::NotAllowed) => Ok(None),
        Err(Error::Store(error)) => match error.append() {
            Some(_) => Ok(None),
            None => Err(Error::Store(error)),
        },
        Err(error) => Err(error),
    }
}

/// Whether `slot` holds a lease that ran out at `now`.
const fn is_due(slot: Slot, now: u64) -> bool {
    matches!(slot.lease(), Some(lease) if lease.deadline <= now)
}

/// One worker pulling deliveries out of one outbox.
#[derive(Debug)]
pub struct Worker<J> {
    id: u64,
    outbox: Outbox,
    job: J,
}

impl<J: Job> Worker<J> {
    /// A worker with `id` pulling from `outbox` and running `job`.
    #[must_use]
    pub const fn new(id: u64, outbox: Outbox, job: J) -> Self {
        Self { id, outbox, job }
    }

    /// The identifier this worker signs its commands with.
    #[must_use]
    pub const fn id(&self) -> u64 {
        self.id
    }

    /// The outbox this worker pulls from.
    #[must_use]
    pub const fn outbox(&self) -> &Outbox {
        &self.outbox
    }

    /// The outbox this worker pulls from, to enqueue into.
    #[must_use]
    pub const fn outbox_mut(&mut self) -> &mut Outbox {
        &mut self.outbox
    }

    /// The job this worker runs, to record a request before it is delivered.
    #[must_use]
    pub const fn job_mut(&mut self) -> &mut J {
        &mut self.job
    }

    /// Take `delivery` as far as it goes at `now`.
    ///
    /// A finished delivery is [`Step::Idle`]; a delivery whose lease ran out is reaped,
    /// which reports [`Step::Retried`] when it is queued again and [`Step::Failed`] once
    /// the attempts are spent; anything else is claimed, started, run and finished.
    ///
    /// # Errors
    ///
    /// Propagates an outbox failure that is neither a lost race nor an unknown delivery.
    pub fn run_once(&mut self, delivery: u64, now: u64) -> Result<Step, Error> {
        let version = self.outbox.version(delivery)?;
        let slot = match self.outbox.slot(delivery) {
            Ok(slot) => slot,
            Err(Error::UnknownDelivery) => return Ok(Step::Unknown),
            Err(error) => return Err(error),
        };
        if slot.is_finished() {
            return Ok(Step::Idle);
        }
        if is_due(slot, now) {
            return self.expire(delivery, version, now);
        }
        self.attempt(delivery, version, now)
    }

    /// Every delivery the outbox knows about, run in ascending order at `now`.
    ///
    /// One pass, no sleeping: the caller decides when to sweep again.
    ///
    /// # Errors
    ///
    /// Propagates the first outbox failure that is not a lost race or an unknown delivery.
    pub fn sweep(&mut self, now: u64) -> Result<Vec<(u64, Step)>, Error> {
        let deliveries = self.outbox.deliveries()?;
        let mut steps = Vec::with_capacity(deliveries.len());
        for delivery in deliveries {
            steps.push((delivery, self.run_once(delivery, now)?));
        }
        Ok(steps)
    }

    /// Expire a lease that ran out, then report where the delivery landed.
    fn expire(&mut self, delivery: u64, version: u64, now: u64) -> Result<Step, Error> {
        let command = command_id(self.id, delivery, version, "reap");
        if accepted(self.outbox.reap(&command, delivery, now))?.is_none() {
            return Ok(Step::Lost);
        }
        self.resumed(delivery)
    }

    /// Claim, start, run and finish one delivery.
    fn attempt(&mut self, delivery: u64, version: u64, now: u64) -> Result<Step, Error> {
        let claim = command_id(self.id, delivery, version, "claim");
        if accepted(self.outbox.claim(&claim, delivery, self.id, now))?.is_none() {
            return Ok(Step::Lost);
        }

        let start = command_id(self.id, delivery, version, "start");
        if accepted(self.outbox.start(&start, delivery, self.id, now))?.is_none() {
            return Ok(Step::Lost);
        }

        let outcome = self.job.run(delivery);
        let finish = command_id(self.id, delivery, version, outcome.action());
        let result = match outcome {
            Outcome::Done => self.outbox.succeed(&finish, delivery, self.id, now),
            Outcome::Fail => self.outbox.fail(&finish, delivery, self.id, now),
            Outcome::Retry => self.outbox.abandon(&finish, delivery, self.id, now),
        };
        if accepted(result)?.is_none() {
            return Ok(Step::Lost);
        }

        match outcome {
            Outcome::Done => Ok(Step::Succeeded),
            Outcome::Fail => Ok(Step::Failed),
            Outcome::Retry => self.resumed(delivery),
        }
    }

    /// Where a delivery a reap or an abandon just released landed.
    ///
    /// A retry that spends the last attempt fails the delivery, so the step follows the
    /// stored state, not the outcome the job asked for.
    fn resumed(&self, delivery: u64) -> Result<Step, Error> {
        match self.outbox.slot(delivery) {
            Ok(slot) if slot.is_finished() => Ok(Step::Failed),
            Ok(_) => Ok(Step::Retried),
            Err(Error::UnknownDelivery) => Ok(Step::Unknown),
            Err(error) => Err(error),
        }
    }
}
