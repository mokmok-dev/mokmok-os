//! The process that runs the whole pipeline: configuration, one `SQLite` file, the outbox, a
//! worker, a runner and the HTTP entry point.
//!
//! Each library owns one layer, and none of them starts anything: [`api::serve_listener`]
//! needs an [`api::Api`], and someone has to open the database and build the stack. That is
//! this crate, and it holds no rules of its own. [`parse`] reads three variables, [`clock`]
//! is the only wall-clock read in the crate, [`Echo`] stands in for a model, and [`run`] puts
//! the pieces together.
//!
//! # Configuration
//!
//! | variable | default | meaning |
//! | --- | --- | --- |
//! | `MOKMOK_DB` | `mokmok.db` | the `SQLite` file; its directory must already exist |
//! | `MOKMOK_ADDR` | `127.0.0.1:8080` | the address to serve on; port `0` picks a free one |
//! | `MOKMOK_WORKER` | `1` | the worker id that signs every command |
//!
//! An empty value is a [`ConfigError`] for all three: it is a mistake, not a request for the
//! default.
//!
//! # Routes
//!
//! | route | answer |
//! | --- | --- |
//! | `GET /health` | `{"status":"ok"}` |
//! | `POST /deliveries` | `201` and `{"delivery":<id>}`; the body is the prompt |
//! | `GET /deliveries` | `{"deliveries":[...]}`, ascending |
//! | `GET /deliveries/<id>` | the phase, the attempts and the run history |
//! | `POST /deliveries/<id>/cancel` | the same state, or `409` when the outbox refuses |
//! | `POST /work` | one sweep: one step per delivery |
//!
//! # Two things a reader must know
//!
//! [`Echo`] is a stand-in, not a model. It replies with the prompt it was given and never
//! fails, which is enough to watch a delivery go from queued to succeeded through the real
//! store, runner and outbox. A real provider replaces it later, behind the same
//! [`runner::Model`] trait.
//!
//! Work runs only when `POST /work` arrives. There is no sweeper thread and no timer: the
//! process blocks in `accept` until a request comes in, and every step of every delivery
//! happens inside the sweep that request triggers. A worker that runs on its own schedule is
//! a later step, and it needs [`api::Api`] to hand out its shared worker first.
//!
//! ```no_run
//! use std::net::SocketAddr;
//! use std::path::PathBuf;
//!
//! use mokmok::{Config, run};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let config = Config {
//!     db: PathBuf::from("mokmok.db"),
//!     addr: "127.0.0.1:8080".parse::<SocketAddr>()?,
//!     worker: 1,
//! };
//! run(&config)?;
//! # Ok(())
//! # }
//! ```

use std::fmt;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use runner::{Failure, Model, Reply, Request, Runner};

/// The variable that names the database file.
const DB: &str = "MOKMOK_DB";

/// The database file used when `MOKMOK_DB` is not set.
const DB_DEFAULT: &str = "mokmok.db";

/// The variable that names the address to serve on.
const ADDR: &str = "MOKMOK_ADDR";

/// The address served when `MOKMOK_ADDR` is not set.
const ADDR_DEFAULT: &str = "127.0.0.1:8080";

/// The variable that names the worker id.
const WORKER: &str = "MOKMOK_WORKER";

/// The worker id used when `MOKMOK_WORKER` is not set.
const WORKER_DEFAULT: &str = "1";

/// How many attempts a delivery may make and how long one lease lasts.
///
/// `outbox` ships no default policy, so the process names one here: the values the `outbox`
/// and `worker` docs use, three attempts with a thirty-second lease.
const POLICY: outbox::Policy = outbox::Policy {
    max_attempts: 3,
    ttl: 30,
};

/// Everything the process needs to start.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Config {
    /// The `SQLite` file both the store and the outbox open.
    pub db: PathBuf,
    /// The address the HTTP entry point binds.
    pub addr: SocketAddr,
    /// The worker id every command is signed with.
    pub worker: u64,
}

/// Why the environment could not be read as a [`Config`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ConfigError {
    /// A variable was set to the empty string.
    Empty(&'static str),
    /// `MOKMOK_ADDR` is not a socket address.
    Addr(String),
    /// `MOKMOK_WORKER` is not a worker id.
    Worker(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty(name) => write!(f, "{name} is set but empty"),
            Self::Addr(value) => write!(f, "{ADDR} is not a socket address: {value}"),
            Self::Worker(value) => write!(f, "{WORKER} is not a worker id: {value}"),
        }
    }
}

impl std::error::Error for ConfigError {}

/// The value of `name`, the default when it is unset, or [`ConfigError::Empty`] when it is
/// set to the empty string.
fn value(
    lookup: &impl Fn(&str) -> Option<String>,
    name: &'static str,
    default: &str,
) -> Result<String, ConfigError> {
    match lookup(name) {
        None => Ok(default.to_owned()),
        Some(text) if text.is_empty() => Err(ConfigError::Empty(name)),
        Some(text) => Ok(text),
    }
}

/// Read a [`Config`] through `lookup`, which returns the value of a variable or `None`.
///
/// The lookup is a parameter so a test never touches the process environment. Unset variables
/// take their defaults; a variable set to the empty string is an error for all three.
///
/// # Errors
///
/// Fails when a variable is empty, or when `MOKMOK_ADDR` or `MOKMOK_WORKER` does not parse.
pub fn parse(lookup: impl Fn(&str) -> Option<String>) -> Result<Config, ConfigError> {
    let db = value(&lookup, DB, DB_DEFAULT)?;
    let addr = value(&lookup, ADDR, ADDR_DEFAULT)?;
    let worker = value(&lookup, WORKER, WORKER_DEFAULT)?;
    let addr = addr.parse().map_err(|_| ConfigError::Addr(addr))?;
    let worker = worker.parse().map_err(|_| ConfigError::Worker(worker))?;
    Ok(Config {
        db: PathBuf::from(db),
        addr,
        worker,
    })
}

/// Whole seconds since the Unix epoch, and `0` when the system clock is before the epoch.
///
/// This is the only wall-clock read in the crate: everything below takes `now` as a value.
fn clock() -> u64 {
    whole_seconds(SystemTime::now().duration_since(UNIX_EPOCH))
}

/// The whole seconds of `elapsed`, and `0` when the clock is before the epoch.
fn whole_seconds(elapsed: Result<Duration, SystemTimeError>) -> u64 {
    elapsed.map_or(0, |duration| duration.as_secs())
}

/// A stand-in for a model: it replies with the prompt it was given, verbatim, and never fails.
///
/// This is a placeholder that makes the loop observable end to end until a real provider is
/// wired in, not a model. It is deliberately not a plugin: a real caller implements
/// [`runner::Model`] itself and [`Runner::new`] takes it.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct Echo;

impl Model for Echo {
    fn complete(&mut self, request: &Request) -> Result<Reply, Failure> {
        Ok(Reply {
            text: request.prompt.clone(),
        })
    }
}

/// Everything starting the process can fail with.
#[derive(Debug)]
pub enum Error {
    /// The event store could not be opened.
    Store(eventstore::Error),
    /// The outbox could not be opened.
    Outbox(outbox::Error),
    /// The address could not be bound, stdout could not be written, or the listener stopped
    /// accepting.
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(f, "event store: {error}"),
            Self::Outbox(error) => write!(f, "outbox: {error}"),
            Self::Io(error) => write!(f, "io: {error}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Store(error) => Some(error),
            Self::Outbox(error) => Some(error),
            Self::Io(error) => Some(error),
        }
    }
}

impl From<eventstore::Error> for Error {
    fn from(error: eventstore::Error) -> Self {
        Self::Store(error)
    }
}

impl From<outbox::Error> for Error {
    fn from(error: outbox::Error) -> Self {
        Self::Outbox(error)
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

/// Open the database, build the stack, and serve until the listener stops accepting.
///
/// The store and the outbox are two connections to the same file, which `eventstore` supports:
/// both run `WAL` with a `busy_timeout` of five seconds.
///
/// The listener is bound here rather than inside [`api::serve_listener`], so the port is known
/// before the first request and one line saying where the process listens is printed and
/// flushed. A caller that asked for port `0` learns the port it got from that line.
///
/// # Errors
///
/// Fails when either connection cannot be opened, when the address cannot be bound, when the
/// line cannot be written, or when the listener stops accepting.
pub fn run(config: &Config) -> Result<(), Error> {
    let store = eventstore::Store::open(&config.db)?;
    let outbox = outbox::Outbox::open(&config.db, POLICY)?;
    let runner = Runner::new(Echo, store);
    let worker = worker::Worker::new(config.worker, outbox, runner);
    let api = api::Api::new(worker);
    let listener = TcpListener::bind(config.addr)?;
    println!("mokmok listening on {}", listener.local_addr()?);
    io::stdout().flush()?;
    api::serve_listener(api, &listener, clock)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    //! The two pieces a request cannot reach: a clock before the epoch, and the errors'
    //! words.

    use std::io;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::{ConfigError, Error, clock, whole_seconds};

    #[test]
    fn a_clock_before_the_epoch_is_zero() {
        let elapsed = UNIX_EPOCH.duration_since(SystemTime::now());
        assert!(elapsed.is_err(), "now is after the epoch");
        assert_eq!(whole_seconds(elapsed), 0);
    }

    #[test]
    fn a_clock_after_the_epoch_counts_whole_seconds() {
        let elapsed = SystemTime::now().duration_since(UNIX_EPOCH);
        assert!(elapsed.is_ok(), "now is after the epoch");
        assert!(
            whole_seconds(elapsed) > 1_700_000_000,
            "seconds, not millis"
        );
    }

    #[test]
    fn the_clock_agrees_with_the_system_clock() {
        let before = SystemTime::now();
        let now = clock();
        let after = SystemTime::now();
        let floor = whole_seconds(before.duration_since(UNIX_EPOCH));
        let ceiling = whole_seconds(after.duration_since(UNIX_EPOCH));
        assert!(
            (floor..=ceiling).contains(&now),
            "{now} is between {floor} and {ceiling}"
        );
    }

    #[test]
    fn every_config_error_names_what_is_wrong() {
        assert_eq!(
            ConfigError::Empty("MOKMOK_WORKER").to_string(),
            "MOKMOK_WORKER is set but empty"
        );
        assert_eq!(
            ConfigError::Addr("nope".to_owned()).to_string(),
            "MOKMOK_ADDR is not a socket address: nope"
        );
        assert_eq!(
            ConfigError::Worker("x".to_owned()).to_string(),
            "MOKMOK_WORKER is not a worker id: x"
        );
    }

    #[test]
    fn every_error_says_which_layer_failed() {
        let cases = [
            (
                Error::from(eventstore::Error::Append(
                    eventstore::AppendError::CommandReused,
                )),
                "event store: command id was already applied to a different stream",
            ),
            (
                Error::from(outbox::Error::NotAllowed),
                "outbox: command is not allowed in this state",
            ),
            (Error::from(io::Error::other("boom")), "io: boom"),
        ];
        for (error, text) in cases {
            assert_eq!(error.to_string(), text, "the words of {error:?}");
            assert!(
                std::error::Error::source(&error).is_some(),
                "{error:?} keeps its cause"
            );
        }
    }
}
