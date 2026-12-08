#![allow(dead_code)]
//! Shared test helpers: two models, a file-backed api, and the shapes a client sends.

use std::error::Error as StdError;
use std::path::PathBuf;

use api::{Api, Method, Request, Shared};
use eventstore::{Store, StoredEvent};
use outbox::{Outbox, Policy};
use runner::{Failure, Model, Reply, Request as ModelRequest, Runner};
use tempfile::TempDir;
use worker::Worker;

/// What every test returns, so no test needs to unwrap anything.
pub type TestResult = Result<(), Box<dyn StdError>>;

/// Two attempts and a short lease: one retry, then the failure after it.
pub const POLICY: Policy = Policy {
    max_attempts: 2,
    ttl: 3,
};

/// The worker the api runs as.
pub const WORKER: u64 = 1;

/// A model that answers with what it was asked, so a prompt is visible downstream.
pub struct Echo;

impl Model for Echo {
    fn complete(&mut self, request: &ModelRequest) -> Result<Reply, Failure> {
        Ok(Reply {
            text: request.prompt.clone(),
        })
    }
}

/// A model that is down.
pub struct Down;

impl Model for Down {
    fn complete(&mut self, _request: &ModelRequest) -> Result<Reply, Failure> {
        Err(Failure {
            reason: "the model is down".to_owned(),
        })
    }
}

/// A file-backed store that several api instances can be built over.
pub struct Fixture {
    pub dir: TempDir,
    pub path: PathBuf,
}

/// An empty database in a fresh temporary directory.
///
/// # Errors
///
/// Fails when the directory cannot be created.
pub fn fixture() -> Result<Fixture, Box<dyn StdError>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("api.db");
    Ok(Fixture { dir, path })
}

impl Fixture {
    /// An api over this fixture's file, running `model`.
    ///
    /// # Errors
    ///
    /// Fails when the store or the outbox cannot be opened.
    pub fn api<M: Model>(&self, model: M) -> Result<Api<M>, Box<dyn StdError>> {
        let store = Store::open(&self.path)?;
        let outbox = Outbox::open(&self.path, POLICY)?;
        Ok(Api::new(Worker::new(
            WORKER,
            outbox,
            Runner::new(model, store),
        )))
    }

    /// A shared api over this fixture's file, running `model`: the handle the http loop and a
    /// sweeper would both hold.
    ///
    /// # Errors
    ///
    /// Fails when the store or the outbox cannot be opened.
    pub fn shared<M: Model>(&self, model: M) -> Result<Shared<M>, Box<dyn StdError>> {
        Ok(Shared::new(self.api(model)?))
    }

    /// Every event of `stream`, oldest first.
    ///
    /// # Errors
    ///
    /// Fails when the database cannot be read.
    pub fn events(&self, stream: &str) -> Result<Vec<StoredEvent>, Box<dyn StdError>> {
        Ok(self.store()?.load(stream)?)
    }

    /// A store on this fixture's file.
    ///
    /// # Errors
    ///
    /// Fails when the database cannot be opened.
    pub fn store(&self) -> Result<Store, Box<dyn StdError>> {
        Ok(Store::open(&self.path)?)
    }

    /// The deliveries the outbox holds, ascending.
    ///
    /// # Errors
    ///
    /// Fails when the outbox cannot be read.
    pub fn deliveries(&self) -> Result<Vec<u64>, Box<dyn StdError>> {
        Ok(Outbox::open(&self.path, POLICY)?.deliveries()?)
    }
}

/// A `GET` request.
pub fn get(path: &str) -> Request {
    Request {
        method: Method::Get,
        path: path.to_owned(),
        body: String::new(),
    }
}

/// A `POST` request with `body`.
pub fn post(path: &str, body: &str) -> Request {
    Request {
        method: Method::Post,
        path: path.to_owned(),
        body: body.to_owned(),
    }
}

/// Parse `raw`, as an error a test can pass on.
///
/// # Errors
///
/// Fails with the parse error when the request is not well formed.
pub fn parsed(raw: &str) -> Result<Request, Box<dyn StdError>> {
    match api::parse(raw) {
        Ok(request) => Ok(request),
        Err(error) => Err(format!("the request did not parse: {error:?}").into()),
    }
}

/// One request as a client writes it: the head, the declared length, then the body.
pub fn raw(request: &Request) -> String {
    let method = match request.method {
        Method::Get => "GET",
        Method::Post => "POST",
    };
    format!(
        "{method} {} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{}",
        request.path,
        request.body.len(),
        request.body
    )
}
