//! One model call, recorded as events in a run stream.
//!
//! This is the [`Job`] a worker runs for a delivery that asks a model something. The model
//! lives behind the [`Model`] trait, so nothing here touches the network: a real caller
//! plugs in an HTTP client, a test plugs in a script, and every path is exercised either
//! way.
//!
//! One run is one stream, `run/<delivery>`, with one event per line of its history, and the
//! payload is plain text. There is no serialisation format to migrate:
//!
//! | kind | payload |
//! | --- | --- |
//! | `requested` | the prompt, verbatim |
//! | `started` | the attempt number, as decimal |
//! | `completed` | the reply text |
//! | `failed` | the failure reason |
//!
//! The first request a delivery is given is the one it runs: [`Runner::record`] writes
//! nothing once a `requested` event exists, so a run has one prompt and can never go back
//! to being unrecorded.
//!
//! # At most once is not claimable
//!
//! A delivery may be run again after a crash, so [`Runner::run`] looks at the stream before
//! it does anything:
//!
//! - a run whose last event is `completed` returns [`Outcome::Done`] without calling the
//!   model, because the reply is already durable and a retry must not pay for it twice;
//! - a run whose `completed` append fails returns [`Outcome::Retry`], so the delivery comes
//!   back and the model is called again. The call may have reached the provider before the
//!   append failed, so the reply can be paid for twice, and only a provider that accepts an
//!   idempotency key can close that hole. The guard above covers the case where the append
//!   succeeded, and only that case.
//!
//! # Corrupt runs
//!
//! A stream is read as a run by one function, used by [`Runner::history`], [`Runner::record`]
//! and the run itself, so a stream that cannot be read is refused before anything is
//! written. It is [`Error::Corrupt`] when a `started` payload is not a decimal number or
//! when an event kind is not one of the four above. It is [`Error::NotRecorded`] when the
//! stream is empty, so a caller asking for the history of a run that never started gets an
//! answer instead of an empty list that looks like a run with no events.
//!
//! ```no_run
//! use eventstore::Store;
//! use runner::{Failure, Model, Reply, Request, Runner};
//! use worker::{Job, Outcome};
//!
//! struct Echo;
//!
//! impl Model for Echo {
//!     fn complete(&mut self, request: &Request) -> Result<Reply, Failure> {
//!         Ok(Reply {
//!             text: request.prompt.clone(),
//!         })
//!     }
//! }
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let mut runner = Runner::new(Echo, Store::open_in_memory()?);
//! let request = Request {
//!     prompt: "hello".to_owned(),
//! };
//! runner.record("command-1", 7, &request)?;
//! assert_eq!(runner.run(7), Outcome::Done);
//! # Ok(())
//! # }
//! ```

use std::fmt;

use eventstore::{NewEvent, Store, StoredEvent};
use worker::{Job, Outcome};

/// Prefix of the stream that holds one run, followed by its delivery.
const STREAM_PREFIX: &str = "run/";

/// The prompt a run was recorded with.
const REQUESTED: &str = "requested";

/// The attempt number of a start, as decimal.
const STARTED: &str = "started";

/// The reply text of a finished attempt.
const COMPLETED: &str = "completed";

/// The reason an attempt failed.
const FAILED: &str = "failed";

/// What a run that was never recorded writes as its evidence.
const NO_REQUEST: &str = "no request recorded";

/// One call out to a model.
pub trait Model {
    /// Answer `request`, or say why the call failed.
    ///
    /// The runner calls this only after it has written a `started` event, and only for a run
    /// whose reply is not already recorded.
    ///
    /// # Errors
    ///
    /// Any [`Failure`] is recorded as a `failed` event and ends the attempt.
    fn complete(&mut self, request: &Request) -> Result<Reply, Failure>;
}

/// What a caller asks a model.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    /// The prompt, passed to the model and recorded verbatim.
    pub prompt: String,
}

/// What a model answered.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reply {
    /// The reply text, recorded as the `completed` payload.
    pub text: String,
}

/// Why a model call failed.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Failure {
    /// The reason, recorded as the `failed` payload.
    pub reason: String,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for Failure {}

/// Everything a runner can fail with.
#[derive(Debug)]
pub enum Error {
    /// The store refused the operation.
    Store(eventstore::Error),
    /// The run has no events, so nothing was recorded for it.
    NotRecorded,
    /// The run stream cannot be read as a run.
    Corrupt,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(f, "store error: {error}"),
            Self::NotRecorded => f.write_str("this run was never recorded"),
            Self::Corrupt => f.write_str("this run stream cannot be read"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::NotRecorded | Self::Corrupt => None,
        }
    }
}

impl From<eventstore::Error> for Error {
    fn from(error: eventstore::Error) -> Self {
        Self::Store(error)
    }
}

/// What the events of one run say about it.
#[derive(Debug)]
enum Reading {
    /// The stream holds no events.
    Empty,
    /// The stream holds events, none of them a request.
    Unrecorded,
    /// The stream holds a request, so the run can be attempted.
    Recorded(Recorded),
}

/// A run that can be attempted.
#[derive(Debug)]
struct Recorded {
    /// The prompt of the first `requested` event.
    prompt: String,
    /// How many `started` events the stream holds.
    attempts: u64,
    /// Whether the last event is `completed`.
    finished: bool,
}

/// The stream that holds one run.
fn stream_name(delivery: u64) -> String {
    format!("{STREAM_PREFIX}{delivery}")
}

/// The identifier one append signs itself with: the delivery, the version it read and the
/// kind of event it writes.
///
/// Two appends of one delivery can only share a version by writing at the same point in the
/// stream, so no counter or identifier generator is needed.
fn command_id(delivery: u64, version: u64, kind: &str) -> String {
    format!("{STREAM_PREFIX}{delivery}/{version}/{kind}")
}

/// One event as the store takes it.
fn event(kind: &str, payload: &str) -> NewEvent {
    NewEvent {
        kind: kind.to_owned(),
        payload: payload.to_owned(),
    }
}

/// Read the events of one run, or say why they cannot be read as a run.
///
/// Every payload a run depends on is parsed here, so the run and the history refuse the same
/// streams for the same reason.
fn read(events: &[StoredEvent]) -> Result<Reading, Error> {
    if events.is_empty() {
        return Ok(Reading::Empty);
    }
    let mut prompt: Option<String> = None;
    let mut attempts = 0;
    for stored in events {
        match stored.kind.as_str() {
            REQUESTED => {
                if prompt.is_none() {
                    prompt = Some(stored.payload.clone());
                }
            }
            STARTED => {
                stored.payload.parse::<u64>().map_err(|_| Error::Corrupt)?;
                attempts += 1;
            }
            COMPLETED | FAILED => {}
            _ => return Err(Error::Corrupt),
        }
    }
    let Some(prompt) = prompt else {
        return Ok(Reading::Unrecorded);
    };
    let finished = events.last().is_some_and(|stored| stored.kind == COMPLETED);
    Ok(Reading::Recorded(Recorded {
        prompt,
        attempts,
        finished,
    }))
}

/// The [`Job`] that records and runs one model call.
#[derive(Debug)]
pub struct Runner<M> {
    model: M,
    store: Store,
}

impl<M: Model> Runner<M> {
    /// A runner that asks `model` and records the run in `store`.
    #[must_use]
    pub const fn new(model: M, store: Store) -> Self {
        Self { model, store }
    }

    /// The model this runner asks.
    #[must_use]
    pub const fn model(&self) -> &M {
        &self.model
    }

    /// Record `request` as the prompt of `delivery`, in stream `run/<delivery>`.
    ///
    /// A run keeps the first request it was given: once a `requested` event exists this
    /// writes nothing, so a repeat with any command identifier, and a repeat after the run
    /// finished, change nothing.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Store`] when the stream cannot be read or the append is refused,
    /// and with [`Error::Corrupt`] when the stream cannot be read as a run.
    pub fn record(
        &mut self,
        command_id: &str,
        delivery: u64,
        request: &Request,
    ) -> Result<(), Error> {
        let stream = stream_name(delivery);
        let events = self.store.load(&stream)?;
        if matches!(read(&events)?, Reading::Recorded(_)) {
            return Ok(());
        }
        let version = events.last().map_or(0, |stored| stored.version);
        self.store.append(
            command_id,
            &stream,
            version,
            &[event(REQUESTED, &request.prompt)],
        )?;
        Ok(())
    }

    /// The events of one run, oldest first.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Store`] when the stream cannot be read, with [`Error::NotRecorded`]
    /// when it holds no events, and with [`Error::Corrupt`] when it cannot be read as a run.
    pub fn history(&self, delivery: u64) -> Result<Vec<StoredEvent>, Error> {
        let events = self.store.load(&stream_name(delivery))?;
        match read(&events)? {
            Reading::Empty => Err(Error::NotRecorded),
            Reading::Unrecorded | Reading::Recorded(_) => Ok(events),
        }
    }

    /// Take `delivery` as far as it goes, and say how that ended.
    ///
    /// A store that cannot be read, a stream that cannot be read as a run, and an append the
    /// store refuses all leave the stream alone and return [`Outcome::Retry`]: the run cannot
    /// proceed, and writing more would only add noise to a stream it does not understand.
    fn attempt(&mut self, delivery: u64) -> Result<Outcome, Error> {
        let stream = stream_name(delivery);
        let events = self.store.load(&stream)?;
        let version = events.last().map_or(0, |stored| stored.version);
        match read(&events)? {
            Reading::Empty => {
                self.append(&stream, delivery, version, FAILED, NO_REQUEST)?;
                Ok(Outcome::Fail)
            }
            // The evidence is already in the stream, so a second attempt at an unrecorded run
            // writes nothing.
            Reading::Unrecorded => Ok(Outcome::Fail),
            Reading::Recorded(recorded) => self.call(&stream, delivery, version, recorded),
        }
    }

    /// Call the model once for a recorded run and record how the call ended.
    fn call(
        &mut self,
        stream: &str,
        delivery: u64,
        version: u64,
        recorded: Recorded,
    ) -> Result<Outcome, Error> {
        if recorded.finished {
            return Ok(Outcome::Done);
        }
        let attempt = recorded.attempts + 1;
        self.append(stream, delivery, version, STARTED, &attempt.to_string())?;
        let request = Request {
            prompt: recorded.prompt,
        };
        match self.model.complete(&request) {
            Ok(reply) => {
                self.append(stream, delivery, version + 1, COMPLETED, &reply.text)?;
                Ok(Outcome::Done)
            }
            Err(failure) => {
                self.append(stream, delivery, version + 1, FAILED, &failure.reason)?;
                Ok(Outcome::Fail)
            }
        }
    }

    /// Append one event to `stream`, which the caller found at `version`.
    fn append(
        &mut self,
        stream: &str,
        delivery: u64,
        version: u64,
        kind: &str,
        payload: &str,
    ) -> Result<(), Error> {
        let command = command_id(delivery, version, kind);
        self.store
            .append(&command, stream, version, &[event(kind, payload)])?;
        Ok(())
    }
}

impl<M: Model> Job for Runner<M> {
    fn run(&mut self, delivery: u64) -> Outcome {
        self.attempt(delivery).unwrap_or(Outcome::Retry)
    }
}
