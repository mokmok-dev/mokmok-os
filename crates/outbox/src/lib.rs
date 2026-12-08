//! A leased outbox over the append-only event store.
//!
//! One worker holds a session through a [`Lease`]: a wall-clock deadline. A worker may
//! start or finish only while its own lease is valid, and any worker may [`reap`] an
//! expired lease. Every command is reduced by [`decide`], a pure function shared with the
//! model checker, and persisted as [`Event`] rows in one stream per delivery.
//!
//! A delivery that has never been enqueued is represented by `None`, because
//! [`session::Session`] already starts in [`Pending`](session::SessionPhase::Pending).
//! Enqueuing turns `None` into [`Slot::new`]; nothing else does.
//!
//! [`reap`]: Outbox::reap
//!
//! ```no_run
//! use outbox::{Outbox, Policy};
//!
//! # fn main() -> Result<(), outbox::Error> {
//! let mut outbox = Outbox::open_in_memory(Policy { max_attempts: 3, ttl: 30 })?;
//! outbox.enqueue("command-1", 7)?;
//! let lease = outbox.claim("command-2", 7, 1, 100)?;
//! assert_eq!(lease.deadline, 130);
//! # Ok(())
//! # }
//! ```

use std::fmt;
use std::path::Path;

use eventstore::{NewEvent, Store, StoredEvent};
use session::{Session, SessionEvent};

/// Prefix of the stream that holds one delivery, followed by its identifier.
const STREAM_PREFIX: &str = "delivery/";

/// A worker's time-bounded hold on one delivery.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Lease {
    /// The worker holding the lease.
    pub worker: u64,
    /// The wall-clock value at which the lease stops being valid.
    pub deadline: u64,
}

/// How long a lease lasts and how often a delivery may be retried.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Policy {
    /// Starts a delivery may make before an expiry fails it.
    pub max_attempts: u8,
    /// Length of a lease, added to the time of the claim.
    pub ttl: u64,
}

/// One command a caller may run against a delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Command {
    /// Queue a new delivery.
    Enqueue,
    /// Take a pending delivery for `worker`.
    Claim {
        /// The worker taking the delivery.
        worker: u64,
        /// The wall-clock value of the claim.
        now: u64,
    },
    /// Begin executing a claimed delivery.
    Start {
        /// The worker that holds the lease.
        worker: u64,
        /// The wall-clock value of the start.
        now: u64,
    },
    /// Finish a running delivery successfully.
    Succeed {
        /// The worker that holds the lease.
        worker: u64,
        /// The wall-clock value of the success.
        now: u64,
    },
    /// Finish a running delivery with an error.
    Fail {
        /// The worker that holds the lease.
        worker: u64,
        /// The wall-clock value of the failure.
        now: u64,
    },
    /// Give up a held delivery: expire it, then retry or fail.
    Abandon {
        /// The worker that holds the lease.
        worker: u64,
        /// The wall-clock value of the abandon.
        now: u64,
    },
    /// Expire a lease that ran out, then retry or fail.
    Reap {
        /// The wall-clock value of the reap.
        now: u64,
    },
    /// Call the delivery off.
    Cancel,
}

/// An event the outbox persists for a delivery.
///
/// This is the stored vocabulary: [`Event::Enqueue`] creates the session, and the rest map
/// one-to-one onto [`SessionEvent`]s. Keeping the enqueue marker here means the stream can
/// tell an enqueued delivery from one that never existed.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Event {
    /// Queue a new delivery.
    Enqueue,
    /// Take a pending delivery.
    Claim,
    /// Begin executing a claimed delivery.
    Start,
    /// Time out a claim or an execution.
    Expire,
    /// Queue an expired delivery again.
    Retry,
    /// Finish successfully.
    Succeed,
    /// Finish with an error.
    Fail,
    /// Call the delivery off.
    Cancel,
}

impl Event {
    /// Every event, in declaration order.
    pub const ALL: [Self; 8] = [
        Self::Enqueue,
        Self::Claim,
        Self::Start,
        Self::Expire,
        Self::Retry,
        Self::Succeed,
        Self::Fail,
        Self::Cancel,
    ];

    /// The session event for everything but [`Event::Enqueue`], which has none.
    #[must_use]
    pub const fn session(self) -> Option<SessionEvent> {
        match self {
            Self::Enqueue => None,
            Self::Claim => Some(SessionEvent::Claim),
            Self::Start => Some(SessionEvent::Start),
            Self::Expire => Some(SessionEvent::Expire),
            Self::Retry => Some(SessionEvent::Retry),
            Self::Succeed => Some(SessionEvent::Succeed),
            Self::Fail => Some(SessionEvent::Fail),
            Self::Cancel => Some(SessionEvent::Cancel),
        }
    }
}

/// The state of one delivery: its session plus the lease held on it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Slot {
    session: Session,
    lease: Option<Lease>,
}

impl Slot {
    /// A fresh slot: a new session and no lease.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            session: Session::pending(),
            lease: None,
        }
    }

    /// The lifecycle state of the delivery.
    #[must_use]
    pub const fn session(self) -> Session {
        self.session
    }

    /// The lease held on the delivery, if any.
    #[must_use]
    pub const fn lease(self) -> Option<Lease> {
        self.lease
    }

    /// Whether the delivery reached a terminal phase.
    #[must_use]
    pub const fn is_finished(self) -> bool {
        self.session.phase().is_terminal()
    }
}

impl Default for Slot {
    fn default() -> Self {
        Self::new()
    }
}

/// Everything the outbox can fail with.
#[derive(Debug)]
pub enum Error {
    /// The event store refused the operation.
    Store(eventstore::Error),
    /// The delivery has no events yet.
    UnknownDelivery,
    /// The command does not apply to the current state; nothing was written.
    NotAllowed,
    /// A stored event cannot be folded into a state.
    Corrupt,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(f, "store error: {error}"),
            Self::UnknownDelivery => f.write_str("delivery has no events"),
            Self::NotAllowed => f.write_str("command is not allowed in this state"),
            Self::Corrupt => f.write_str("stored event is malformed"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::UnknownDelivery | Self::NotAllowed | Self::Corrupt => None,
        }
    }
}

impl From<eventstore::Error> for Error {
    fn from(error: eventstore::Error) -> Self {
        Self::Store(error)
    }
}

/// The lease of `slot` when it belongs to `worker` and `now` is before its deadline.
const fn valid_lease(slot: Slot, worker: u64, now: u64) -> Option<Lease> {
    match slot.lease {
        Some(lease) if lease.worker == worker && now < lease.deadline => Some(lease),
        Some(_) | None => None,
    }
}

/// The events one command emits, each with the lease payload a claim needs.
pub type Emitted = Vec<(Event, Option<Lease>)>;

/// The next slot and the events to append for one accepted command.
pub type Reduction = (Slot, Emitted);

/// Reduce `command` against `slot`, returning the next slot and the events to append.
///
/// `slot` is `None` when the delivery has no events yet, which is the only state where
/// [`Command::Enqueue`] is allowed. Returns `None` when the command is not allowed, in
/// which case nothing must be written. This function holds every lifecycle rule: the
/// store layer and the model checker both call it.
#[must_use]
pub fn decide(slot: Option<Slot>, command: Command, policy: Policy) -> Option<Reduction> {
    if let Command::Enqueue = command {
        if slot.is_some() {
            return None;
        }
        return Some((Slot::new(), vec![(Event::Enqueue, None)]));
    }

    let slot = slot?;
    match command {
        Command::Enqueue => None,
        Command::Claim { worker, now } => {
            let session = slot.session.apply(SessionEvent::Claim)?;
            let lease = Lease {
                worker,
                deadline: now + policy.ttl,
            };
            Some((
                Slot {
                    session,
                    lease: Some(lease),
                },
                vec![(Event::Claim, Some(lease))],
            ))
        }
        Command::Start { worker, now } => {
            let lease = valid_lease(slot, worker, now)?;
            let session = slot.session.apply(SessionEvent::Start)?;
            Some((
                Slot {
                    session,
                    lease: Some(lease),
                },
                vec![(Event::Start, None)],
            ))
        }
        Command::Succeed { worker, now } => {
            valid_lease(slot, worker, now)?;
            let session = slot.session.apply(SessionEvent::Succeed)?;
            Some((
                Slot {
                    session,
                    lease: None,
                },
                vec![(Event::Succeed, None)],
            ))
        }
        Command::Fail { worker, now } => {
            valid_lease(slot, worker, now)?;
            let session = slot.session.apply(SessionEvent::Fail)?;
            Some((
                Slot {
                    session,
                    lease: None,
                },
                vec![(Event::Fail, None)],
            ))
        }
        Command::Abandon { worker, now } => {
            valid_lease(slot, worker, now)?;
            expire(slot.session, policy)
        }
        Command::Reap { now } => {
            let lease = slot.lease?;
            if now < lease.deadline {
                return None;
            }
            expire(slot.session, policy)
        }
        Command::Cancel => {
            let session = slot.session.apply(SessionEvent::Cancel)?;
            Some((
                Slot {
                    session,
                    lease: None,
                },
                vec![(Event::Cancel, None)],
            ))
        }
    }
}

/// Expire a claimed or running session, then retry it or fail it for good.
fn expire(session: Session, policy: Policy) -> Option<Reduction> {
    let expired = session.apply(SessionEvent::Expire)?;
    let (session, second) = if session.attempts() < policy.max_attempts {
        (expired.apply(SessionEvent::Retry)?, Event::Retry)
    } else {
        (expired.apply(SessionEvent::Fail)?, Event::Fail)
    };
    Some((
        Slot {
            session,
            lease: None,
        },
        vec![(Event::Expire, None), (second, None)],
    ))
}

/// The event name written for `event`.
const fn kind(event: Event) -> &'static str {
    match event {
        Event::Enqueue => "enqueue",
        Event::Claim => "claim",
        Event::Start => "start",
        Event::Expire => "expire",
        Event::Retry => "retry",
        Event::Succeed => "succeed",
        Event::Fail => "fail",
        Event::Cancel => "cancel",
    }
}

/// The event read back for `kind`.
fn parse_kind(kind: &str) -> Result<Event, Error> {
    match kind {
        "enqueue" => Ok(Event::Enqueue),
        "claim" => Ok(Event::Claim),
        "start" => Ok(Event::Start),
        "expire" => Ok(Event::Expire),
        "retry" => Ok(Event::Retry),
        "succeed" => Ok(Event::Succeed),
        "fail" => Ok(Event::Fail),
        "cancel" => Ok(Event::Cancel),
        _ => Err(Error::Corrupt),
    }
}

/// The payload written for `event`: a claim carries its lease, everything else is empty.
fn payload(event: Event, lease: Option<Lease>) -> String {
    match (event, lease) {
        (Event::Claim, Some(lease)) => format!("{} {}", lease.worker, lease.deadline),
        _ => String::new(),
    }
}

/// Parse the `<worker> <deadline>` payload of a claim.
fn parse_lease(payload: &str) -> Result<Lease, Error> {
    let (worker, deadline) = payload.split_once(' ').ok_or(Error::Corrupt)?;
    Ok(Lease {
        worker: worker.parse().map_err(|_| Error::Corrupt)?,
        deadline: deadline.parse().map_err(|_| Error::Corrupt)?,
    })
}

/// One stored event as a fresh event for the store.
fn encode(event: Event, lease: Option<Lease>) -> NewEvent {
    NewEvent {
        kind: kind(event).to_owned(),
        payload: payload(event, lease),
    }
}

/// Fold the stored events of one delivery into a [`Slot`].
fn fold(events: &[StoredEvent]) -> Result<Slot, Error> {
    let mut state: Option<Slot> = None;
    for stored in events {
        let event = parse_kind(&stored.kind)?;
        if let Event::Enqueue = event {
            if state.is_some() {
                return Err(Error::Corrupt);
            }
            state = Some(Slot::new());
            continue;
        }
        let current = state.ok_or(Error::Corrupt)?;
        let session_event = event.session().ok_or(Error::Corrupt)?;
        let session = current.session.apply(session_event).ok_or(Error::Corrupt)?;
        let lease = match event {
            Event::Claim => Some(parse_lease(&stored.payload)?),
            Event::Start => current.lease,
            Event::Enqueue
            | Event::Expire
            | Event::Retry
            | Event::Succeed
            | Event::Fail
            | Event::Cancel => None,
        };
        state = Some(Slot { session, lease });
    }
    state.ok_or(Error::UnknownDelivery)
}

/// The stream that holds one delivery.
fn stream_name(delivery: u64) -> String {
    format!("{STREAM_PREFIX}{delivery}")
}

/// A leased outbox backed by an [`eventstore::Store`].
#[derive(Debug)]
pub struct Outbox {
    store: Store,
    policy: Policy,
}

impl Outbox {
    /// Open an empty outbox that lives in memory and disappears on drop.
    ///
    /// # Errors
    ///
    /// Fails when the store cannot be opened.
    pub fn open_in_memory(policy: Policy) -> Result<Self, Error> {
        Ok(Self {
            store: Store::open_in_memory()?,
            policy,
        })
    }

    /// Open the outbox in the file at `path`, creating it when it is missing.
    ///
    /// # Errors
    ///
    /// Fails when the store cannot be opened.
    pub fn open(path: impl AsRef<Path>, policy: Policy) -> Result<Self, Error> {
        Ok(Self {
            store: Store::open(path)?,
            policy,
        })
    }

    /// Queue a new delivery.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::NotAllowed`] when the delivery is not new.
    pub fn enqueue(&mut self, command_id: &str, delivery: u64) -> Result<(), Error> {
        self.run(command_id, delivery, Command::Enqueue)?;
        Ok(())
    }

    /// Take a pending delivery and return the lease taken for `worker`.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::UnknownDelivery`] when the delivery was never enqueued, with
    /// [`Error::NotAllowed`] when it is not pending, and with [`Error::Store`] when a
    /// racing writer already advanced the stream.
    pub fn claim(
        &mut self,
        command_id: &str,
        delivery: u64,
        worker: u64,
        now: u64,
    ) -> Result<Lease, Error> {
        let slot = self.run(command_id, delivery, Command::Claim { worker, now })?;
        slot.lease().ok_or(Error::Corrupt)
    }

    /// Begin executing a claimed delivery.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::UnknownDelivery`] when the delivery was never enqueued, with
    /// [`Error::NotAllowed`] when it is not claimed by `worker` under a valid lease, and
    /// with [`Error::Store`] when a racing writer already advanced the stream.
    pub fn start(
        &mut self,
        command_id: &str,
        delivery: u64,
        worker: u64,
        now: u64,
    ) -> Result<(), Error> {
        self.run(command_id, delivery, Command::Start { worker, now })?;
        Ok(())
    }

    /// Finish a running delivery successfully.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::UnknownDelivery`] when the delivery was never enqueued, with
    /// [`Error::NotAllowed`] when it is not running under a valid lease of `worker`, and
    /// with [`Error::Store`] when a racing writer already advanced the stream.
    pub fn succeed(
        &mut self,
        command_id: &str,
        delivery: u64,
        worker: u64,
        now: u64,
    ) -> Result<(), Error> {
        self.run(command_id, delivery, Command::Succeed { worker, now })?;
        Ok(())
    }

    /// Finish a running delivery with an error.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::UnknownDelivery`] when the delivery was never enqueued, with
    /// [`Error::NotAllowed`] when it is not running under a valid lease of `worker`, and
    /// with [`Error::Store`] when a racing writer already advanced the stream.
    pub fn fail(
        &mut self,
        command_id: &str,
        delivery: u64,
        worker: u64,
        now: u64,
    ) -> Result<(), Error> {
        self.run(command_id, delivery, Command::Fail { worker, now })?;
        Ok(())
    }

    /// Give up a held delivery, retrying it while attempts remain.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::UnknownDelivery`] when the delivery was never enqueued, with
    /// [`Error::NotAllowed`] when it is not claimed or running under a valid lease of
    /// `worker`, and with [`Error::Store`] when a racing writer already advanced the
    /// stream.
    pub fn abandon(
        &mut self,
        command_id: &str,
        delivery: u64,
        worker: u64,
        now: u64,
    ) -> Result<(), Error> {
        self.run(command_id, delivery, Command::Abandon { worker, now })?;
        Ok(())
    }

    /// Expire a lease that ran out, retrying the delivery while attempts remain.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::UnknownDelivery`] when the delivery was never enqueued, with
    /// [`Error::NotAllowed`] when no lease of the delivery is due at `now`, and with
    /// [`Error::Store`] when a racing writer already advanced the stream.
    pub fn reap(&mut self, command_id: &str, delivery: u64, now: u64) -> Result<(), Error> {
        self.run(command_id, delivery, Command::Reap { now })?;
        Ok(())
    }

    /// Call off a pending, claimed or running delivery.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::UnknownDelivery`] when the delivery was never enqueued, with
    /// [`Error::NotAllowed`] when it already finished, and with [`Error::Store`] when a
    /// racing writer already advanced the stream.
    pub fn cancel(&mut self, command_id: &str, delivery: u64) -> Result<(), Error> {
        self.run(command_id, delivery, Command::Cancel)?;
        Ok(())
    }

    /// The current state of a delivery.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::UnknownDelivery`] when the delivery was never enqueued, with
    /// [`Error::Corrupt`] when its events cannot be folded, and with [`Error::Store`]
    /// when the events cannot be read.
    pub fn slot(&self, delivery: u64) -> Result<Slot, Error> {
        let events = self.store.load(&stream_name(delivery))?;
        if events.is_empty() {
            return Err(Error::UnknownDelivery);
        }
        fold(&events)
    }

    /// Every delivery the outbox knows about, in ascending id order.
    ///
    /// The store answers in stream-name order, which puts `delivery/10` before
    /// `delivery/2`, so the ids are sorted numerically afterwards.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Store`] when the streams cannot be read, and with
    /// [`Error::Corrupt`] when a delivery stream carries a name that is not an id.
    pub fn deliveries(&self) -> Result<Vec<u64>, Error> {
        let mut deliveries = Vec::new();
        for stream in self.store.streams()? {
            let Some(name) = stream.strip_prefix(STREAM_PREFIX) else {
                continue;
            };
            deliveries.push(name.parse().map_err(|_| Error::Corrupt)?);
        }
        deliveries.sort_unstable();
        Ok(deliveries)
    }

    /// Version of the stream that holds `delivery`, `0` when it was never enqueued.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Store`] when the version cannot be read.
    pub fn version(&self, delivery: u64) -> Result<u64, Error> {
        Ok(self.store.version(&stream_name(delivery))?)
    }

    /// Run one command: load the stream, decide, append.
    fn run(&mut self, command_id: &str, delivery: u64, command: Command) -> Result<Slot, Error> {
        let stream = stream_name(delivery);
        let events = self.store.load(&stream)?;
        let expected = events.last().map_or(0, |event| event.version);
        let current = if events.is_empty() {
            None
        } else {
            Some(fold(&events)?)
        };

        if self.store.receipt(command_id)?.is_some() {
            self.store.append(command_id, &stream, expected, &[])?;
            return current.ok_or(Error::UnknownDelivery);
        }

        if current.is_none() && !matches!(command, Command::Enqueue) {
            return Err(Error::UnknownDelivery);
        }

        let Some((next, produced)) = decide(current, command, self.policy) else {
            return Err(Error::NotAllowed);
        };
        let new_events: Vec<NewEvent> = produced
            .iter()
            .map(|&(event, lease)| encode(event, lease))
            .collect();
        self.store
            .append(command_id, &stream, expected, &new_events)?;
        Ok(next)
    }
}
