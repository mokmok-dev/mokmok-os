#![allow(dead_code)]
//! Shared test helpers: the jobs, a file-backed fixture, and a hand-written reference fold.

use std::cell::{Cell, RefCell};
use std::error::Error as StdError;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use eventstore::Store;
use outbox::{Lease, Outbox, Policy};
use session::SessionPhase;
use tempfile::TempDir;
use worker::{Job, Outcome, Step, Worker};

/// What every test returns, so no test needs to unwrap anything.
pub type TestResult = Result<(), Box<dyn StdError>>;

/// Two attempts and a short lease: one retry, then the failure after it.
pub const POLICY: Policy = Policy {
    max_attempts: 2,
    ttl: 3,
};

/// The worker the tests run as.
pub const WORKER: u64 = 1;

/// Every outcome, so a strategy can pick one.
pub const OUTCOMES: [Outcome; 3] = [Outcome::Done, Outcome::Fail, Outcome::Retry];

/// A file-backed outbox plus what is needed to read the same file back.
pub struct Fixture {
    pub dir: TempDir,
    pub path: PathBuf,
    pub outbox: Outbox,
}

/// An empty store in a fresh temporary directory.
///
/// # Errors
///
/// Fails when the directory or the store cannot be created.
pub fn fixture(policy: Policy) -> Result<Fixture, Box<dyn StdError>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("outbox.db");
    let outbox = Outbox::open(&path, policy)?;
    Ok(Fixture { dir, path, outbox })
}

/// The lifecycle phase of `delivery`.
///
/// # Errors
///
/// Fails when the delivery cannot be read.
pub fn phase(outbox: &Outbox, delivery: u64) -> Result<SessionPhase, Box<dyn StdError>> {
    Ok(outbox.slot(delivery)?.session().phase())
}

/// The kinds of every event stored for `delivery`, oldest first.
///
/// # Errors
///
/// Fails when the file cannot be opened or the stream cannot be read.
pub fn kinds(path: &Path, delivery: u64) -> Result<Vec<String>, Box<dyn StdError>> {
    let store = Store::open(path)?;
    let events = store.load(&format!("delivery/{delivery}"))?;
    Ok(events.into_iter().map(|event| event.kind).collect())
}

/// How many events of `kind` are stored for `delivery`.
///
/// # Errors
///
/// Fails when the file cannot be opened or the stream cannot be read.
pub fn count(path: &Path, delivery: u64, kind: &str) -> Result<usize, Box<dyn StdError>> {
    let stored = kinds(path, delivery)?;
    Ok(stored.iter().filter(|kind_| kind_.as_str() == kind).count())
}

/// What a test can read about its job while the worker owns it.
#[derive(Clone)]
pub struct Probe {
    outcome: Rc<Cell<Outcome>>,
    calls: Rc<Cell<u32>>,
    seen: Rc<RefCell<Vec<u64>>>,
}

impl Probe {
    /// A probe whose job answers `outcome`.
    #[must_use]
    pub fn new(outcome: Outcome) -> Self {
        Self {
            outcome: Rc::new(Cell::new(outcome)),
            calls: Rc::new(Cell::new(0)),
            seen: Rc::new(RefCell::new(Vec::new())),
        }
    }

    /// The job this probe watches.
    #[must_use]
    pub fn job(&self) -> Script {
        Script {
            probe: self.clone(),
        }
    }

    /// Change the outcome the job answers from now on.
    pub fn set(&self, outcome: Outcome) {
        self.outcome.set(outcome);
    }

    /// How many times the job ran.
    #[must_use]
    pub fn calls(&self) -> u32 {
        self.calls.get()
    }

    /// The deliveries the job ran for, in order.
    #[must_use]
    pub fn seen(&self) -> Vec<u64> {
        self.seen.borrow().clone()
    }
}

/// A job that answers with the outcome its probe holds and records what it saw.
pub struct Script {
    probe: Probe,
}

impl Job for Script {
    fn run(&mut self, delivery: u64) -> Outcome {
        self.probe.calls.set(self.probe.calls.get() + 1);
        self.probe.seen.borrow_mut().push(delivery);
        self.probe.outcome.get()
    }
}

/// A worker over a fresh in-memory outbox with `delivery` already enqueued.
///
/// # Errors
///
/// Fails when the outbox cannot be opened or the delivery cannot be queued.
pub fn queued(
    delivery: u64,
    outcome: Outcome,
) -> Result<(Worker<Script>, Probe), Box<dyn StdError>> {
    let mut outbox = Outbox::open_in_memory(POLICY)?;
    outbox.enqueue("enqueue", delivery)?;
    let probe = Probe::new(outcome);
    let worker = Worker::new(WORKER, outbox, probe.job());
    Ok((worker, probe))
}

/// One delivery as the rules say it should be, folded by hand and not by the outbox.
#[derive(Clone, Copy, Debug)]
pub struct Reference {
    phase: SessionPhase,
    attempts: u8,
    lease: Option<Lease>,
    starts: u32,
}

impl Reference {
    /// A freshly enqueued delivery.
    #[must_use]
    pub const fn pending() -> Self {
        Self {
            phase: SessionPhase::Pending,
            attempts: 0,
            lease: None,
            starts: 0,
        }
    }

    /// The phase the delivery should be in.
    #[must_use]
    pub const fn phase(self) -> SessionPhase {
        self.phase
    }

    /// How many times work should have started.
    #[must_use]
    pub const fn starts(self) -> u32 {
        self.starts
    }

    /// The step `run_once` must report for `now` and `outcome`, then the state it leaves.
    pub fn step(&mut self, now: u64, outcome: Outcome) -> Step {
        if self.phase.is_terminal() {
            return Step::Idle;
        }
        if self.lease.is_some_and(|lease| lease.deadline <= now) {
            return self.expire();
        }
        if self.phase != SessionPhase::Pending {
            return Step::Lost;
        }
        self.lease = Some(Lease {
            worker: WORKER,
            deadline: now + POLICY.ttl,
        });
        self.phase = SessionPhase::Running;
        self.attempts += 1;
        self.starts += 1;
        match outcome {
            Outcome::Done => {
                self.phase = SessionPhase::Succeed;
                self.lease = None;
                Step::Succeeded
            }
            Outcome::Fail => {
                self.phase = SessionPhase::Failed;
                self.lease = None;
                Step::Failed
            }
            Outcome::Retry => self.expire(),
        }
    }

    /// Drop the lease and either queue the delivery again or fail it for good.
    const fn expire(&mut self) -> Step {
        self.lease = None;
        if self.attempts < POLICY.max_attempts {
            self.phase = SessionPhase::Pending;
            Step::Retried
        } else {
            self.phase = SessionPhase::Failed;
            Step::Failed
        }
    }
}
