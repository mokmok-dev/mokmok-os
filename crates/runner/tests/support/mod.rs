//! Shared test helpers: a scripted model and a file-backed run store.

#![allow(dead_code)]

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::error::Error as StdError;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use eventstore::{Store, StoredEvent};
use runner::{Error, Failure, Model, Reply, Request};
use tempfile::TempDir;

/// What every test returns, so no test needs to unwrap anything.
pub type TestResult = Result<(), Box<dyn StdError>>;

/// The delivery every test runs.
pub const DELIVERY: u64 = 7;

/// What the next model call answers.
#[derive(Clone, Debug)]
pub enum Script {
    /// A reply with this text.
    Reply(&'static str),
    /// A failure with this reason.
    Fail(&'static str),
}

/// A model with a scripted outcome for each call, counting the calls it took.
#[derive(Clone)]
pub struct Fake {
    script: Rc<RefCell<VecDeque<Script>>>,
    calls: Rc<Cell<usize>>,
    seen: Rc<RefCell<Vec<String>>>,
}

impl Fake {
    /// A model that answers `script` in order, and replies to anything past its end.
    pub fn new(script: impl IntoIterator<Item = Script>) -> Self {
        Self {
            script: Rc::new(RefCell::new(script.into_iter().collect())),
            calls: Rc::new(Cell::new(0)),
            seen: Rc::new(RefCell::new(Vec::new())),
        }
    }

    /// How many calls the model has answered.
    pub fn calls(&self) -> usize {
        self.calls.get()
    }

    /// The prompt of every call, oldest first.
    pub fn seen(&self) -> Vec<String> {
        self.seen.borrow().clone()
    }
}

impl Model for Fake {
    fn complete(&mut self, request: &Request) -> Result<Reply, Failure> {
        let call = self.calls.get() + 1;
        self.calls.set(call);
        self.seen.borrow_mut().push(request.prompt.clone());
        let next = self.script.borrow_mut().pop_front();
        match next {
            Some(Script::Reply(text)) => Ok(Reply {
                text: text.to_owned(),
            }),
            Some(Script::Fail(reason)) => Err(Failure {
                reason: reason.to_owned(),
            }),
            None => Ok(Reply {
                text: format!("reply {call}"),
            }),
        }
    }
}

/// A file-backed store plus what is needed to read the same file back.
pub struct Fixture {
    /// The directory, kept alive for the test.
    pub dir: TempDir,
    /// The database file.
    pub path: PathBuf,
    /// The connection the runner writes through.
    pub store: Store,
}

/// An empty store in a fresh temporary directory.
///
/// # Errors
///
/// Fails when the directory or the store cannot be created.
pub fn fixture() -> Result<Fixture, Box<dyn StdError>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("runner.db");
    let store = Store::open(&path)?;
    Ok(Fixture { dir, path, store })
}

/// The events stored for `delivery`, oldest first, read through a second connection.
///
/// # Errors
///
/// Fails when the file cannot be opened or the stream cannot be read.
pub fn events(path: &Path, delivery: u64) -> Result<Vec<StoredEvent>, Box<dyn StdError>> {
    let store = Store::open(path)?;
    Ok(store.load(&format!("run/{delivery}"))?)
}

/// The kinds of every event stored for `delivery`, oldest first.
///
/// # Errors
///
/// Fails when the events cannot be read.
pub fn kinds(path: &Path, delivery: u64) -> Result<Vec<String>, Box<dyn StdError>> {
    Ok(events(path, delivery)?
        .into_iter()
        .map(|stored| stored.kind)
        .collect())
}

/// The payload of every event stored for `delivery`, oldest first.
///
/// # Errors
///
/// Fails when the events cannot be read.
pub fn payloads(path: &Path, delivery: u64) -> Result<Vec<String>, Box<dyn StdError>> {
    Ok(events(path, delivery)?
        .into_iter()
        .map(|stored| stored.payload)
        .collect())
}

/// How many events of `kind` are stored for `delivery`.
///
/// # Errors
///
/// Fails when the events cannot be read.
pub fn count(path: &Path, delivery: u64, kind: &str) -> Result<usize, Box<dyn StdError>> {
    let stored = kinds(path, delivery)?;
    Ok(stored.iter().filter(|stored| *stored == kind).count())
}

/// A prompt for `delivery`.
pub fn request(prompt: &str) -> Request {
    Request {
        prompt: prompt.to_owned(),
    }
}

/// Pass when `result` is [`Error::Corrupt`].
///
/// # Errors
///
/// Fails when the result is anything else.
pub fn corrupt<T>(result: Result<T, Error>) -> TestResult {
    match result {
        Err(Error::Corrupt) => Ok(()),
        Err(other) => Err(format!("expected Corrupt, got {other}").into()),
        Ok(_) => Err("expected Corrupt, got a value".into()),
    }
}

/// Pass when `result` is [`Error::NotRecorded`].
///
/// # Errors
///
/// Fails when the result is anything else.
pub fn not_recorded<T>(result: Result<T, Error>) -> TestResult {
    match result {
        Err(Error::NotRecorded) => Ok(()),
        Err(other) => Err(format!("expected NotRecorded, got {other}").into()),
        Ok(_) => Err("expected NotRecorded, got a value".into()),
    }
}
