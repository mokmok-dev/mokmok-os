//! The process that runs the whole pipeline: configuration, one `SQLite` file, the outbox, a
//! worker, a runner and the HTTP entry point.
//!
//! Each library owns one layer, and none of them starts anything: [`api::serve_listener`]
//! needs an [`api::Shared`], and someone has to open the database and build the stack. That is
//! this crate, and it holds no rules of its own. [`parse`] reads four variables, [`clock`]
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
//! | `MOKMOK_SWEEP_MS` | `5000` | how often the sweeper runs, in milliseconds; `0` turns it off |
//!
//! An empty value is a [`ConfigError`] for all four: it is a mistake, not a request for the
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
//! Work moves on its own. Unless `MOKMOK_SWEEP_MS` is `0`, [`run`] starts one sweeper thread
//! that sleeps for the interval and then sweeps [`api::Shared`] once, so a delivery queued by
//! `POST /deliveries` reaches `succeed` without anyone posting `POST /work`. `POST /work`
//! still runs one sweep on demand, on the connection's own thread, and takes the same lock, so
//! the two never run at once. A failing sweep is written to stderr and the thread carries on.
//!
//! The sweeper is a plain interval, not a scheduler: it does not know when a delivery is due,
//! so a delivery waits at most one interval plus the time a sweep takes, and the ticks drift
//! by the work they do.
//!
//! ```no_run
//! use std::net::SocketAddr;
//! use std::path::PathBuf;
//! use std::time::Duration;
//!
//! use mokmok::{Config, run};
//!
//! # fn main() -> Result<(), Box<dyn std::error::Error>> {
//! let config = Config {
//!     db: PathBuf::from("mokmok.db"),
//!     addr: "127.0.0.1:8080".parse::<SocketAddr>()?,
//!     worker: 1,
//!     sweep: Some(Duration::from_millis(5000)),
//! };
//! run(&config)?;
//! # Ok(())
//! # }
//! ```

use std::fmt;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, SystemTime, SystemTimeError, UNIX_EPOCH};

use api::Shared;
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

/// The variable that names how often the sweeper runs, in milliseconds.
const SWEEP: &str = "MOKMOK_SWEEP_MS";

/// The sweeper interval used when `MOKMOK_SWEEP_MS` is not set.
const SWEEP_DEFAULT: &str = "5000";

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
    /// How often the sweeper runs, or `None` when `MOKMOK_SWEEP_MS` is `0` and only
    /// `POST /work` moves work.
    pub sweep: Option<Duration>,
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
    /// `MOKMOK_SWEEP_MS` is not a whole number of milliseconds.
    Sweep(String),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty(name) => write!(f, "{name} is set but empty"),
            Self::Addr(value) => write!(f, "{ADDR} is not a socket address: {value}"),
            Self::Worker(value) => write!(f, "{WORKER} is not a worker id: {value}"),
            Self::Sweep(value) => {
                write!(f, "{SWEEP} is not a number of milliseconds: {value}")
            }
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

/// How often to sweep, from a value in milliseconds: `0` turns the sweeper off.
fn interval(text: &str) -> Result<Option<Duration>, ConfigError> {
    let millis: u64 = text
        .parse()
        .map_err(|_| ConfigError::Sweep(text.to_owned()))?;
    Ok((millis != 0).then_some(Duration::from_millis(millis)))
}

/// Read a [`Config`] through `lookup`, which returns the value of a variable or `None`.
///
/// The lookup is a parameter so a test never touches the process environment. Unset variables
/// take their defaults; a variable set to the empty string is an error for all four.
///
/// # Errors
///
/// Fails when a variable is empty, or when `MOKMOK_ADDR`, `MOKMOK_WORKER` or
/// `MOKMOK_SWEEP_MS` does not parse.
pub fn parse(lookup: impl Fn(&str) -> Option<String>) -> Result<Config, ConfigError> {
    let db = value(&lookup, DB, DB_DEFAULT)?;
    let addr = value(&lookup, ADDR, ADDR_DEFAULT)?;
    let worker = value(&lookup, WORKER, WORKER_DEFAULT)?;
    let sweep = interval(&value(&lookup, SWEEP, SWEEP_DEFAULT)?)?;
    let addr = addr.parse().map_err(|_| ConfigError::Addr(addr))?;
    let worker = worker.parse().map_err(|_| ConfigError::Worker(worker))?;
    Ok(Config {
        db: PathBuf::from(db),
        addr,
        worker,
        sweep,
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

/// Start the sweeper: a thread of its own, so serving never waits for it.
fn start<M: Model + Send + 'static>(
    interval: Duration,
    shared: Shared<M>,
    clock: impl Fn() -> u64 + Send + 'static,
) {
    let spawned = thread::Builder::new().spawn(move || sweep(interval, &shared, &clock));
    if let Err(error) = spawned {
        eprintln!("the sweeper thread could not start: {error}");
    }
}

/// Sweep once every `interval`, forever: one lost tick is better than a stopped sweeper.
fn sweep<M: Model + Send + 'static>(
    interval: Duration,
    shared: &Shared<M>,
    clock: &impl Fn() -> u64,
) {
    loop {
        tick(interval, shared, clock);
    }
}

/// One tick of the sweeper: wait `interval`, then sweep once at the clock's value.
///
/// A failure is reported and nothing else: the caller decides whether to tick again.
fn tick<M: Model + Send + 'static>(
    interval: Duration,
    shared: &Shared<M>,
    clock: &impl Fn() -> u64,
) {
    thread::sleep(interval);
    if let Err(error) = shared.sweep(clock()) {
        eprintln!("a sweep failed: {error}");
    }
}

/// Open the database, build the stack, and serve until the listener stops accepting.
///
/// The store and the outbox are two connections to the same file, which `eventstore` supports:
/// both run `WAL` with a `busy_timeout` of five seconds.
///
/// One process stays the only writer to that file, sweeper included: the sweeper holds an
/// [`api::Shared`], so its sweep takes the same lock a request answer takes.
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
    let shared = Shared::new(api::Api::new(worker));
    if let Some(interval) = config.sweep {
        start(interval, shared.clone(), clock);
    }
    let listener = TcpListener::bind(config.addr)?;
    println!("mokmok listening on {}", listener.local_addr()?);
    io::stdout().flush()?;
    api::serve_listener(&shared, &listener, clock)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    //! The two pieces a request cannot reach: a clock before the epoch, and the errors'
    //! words.

    use std::io;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use runner::Runner;

    use super::{ConfigError, Echo, Error, POLICY, Shared, clock, tick, whole_seconds};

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
        assert_eq!(
            ConfigError::Sweep("soon".to_owned()).to_string(),
            "MOKMOK_SWEEP_MS is not a number of milliseconds: soon"
        );
    }

    #[test]
    fn a_tick_sweeps_once_the_interval_is_over() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("mokmok.db");
        let store = eventstore::Store::open(&path)?;
        let outbox = outbox::Outbox::open(&path, POLICY)?;
        let worker = worker::Worker::new(1, outbox, Runner::new(Echo, store));
        let shared = Shared::new(api::Api::new(worker));
        let queued = shared.handle(
            api::Request {
                method: api::Method::Post,
                path: "/deliveries".to_owned(),
                body: "hello".to_owned(),
            },
            0,
        );
        assert_eq!(
            queued.status,
            api::Status::Created,
            "the delivery is queued"
        );

        tick(Duration::from_millis(1), &shared, &|| 0);

        let shown = shared.handle(
            api::Request {
                method: api::Method::Get,
                path: "/deliveries/1".to_owned(),
                body: String::new(),
            },
            0,
        );
        assert!(
            shown.body.contains("\"phase\":\"succeed\""),
            "one tick ran the delivery: {}",
            shown.body
        );
        Ok(())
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
