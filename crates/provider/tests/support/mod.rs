#![allow(dead_code)]
//! Shared test helpers: the config every test asks and the shapes a runner hands over.

use std::error::Error as StdError;

use provider::Config;
use runner::{Failure, Reply, Request};

/// What every test returns, so no test needs to unwrap anything.
pub type TestResult<T = ()> = Result<T, Box<dyn StdError>>;

/// The url every test asks.
pub const URL: &str = "http://127.0.0.1:8080/v1/chat/completions";

/// The model every test asks.
pub const MODEL: &str = "qwen";

/// A config for [`URL`] and [`MODEL`], with `key` when there is one.
///
/// # Errors
///
/// Fails when the url does not parse, which is a bug in this file rather than a test case.
pub fn config(key: Option<&str>) -> TestResult<Config> {
    Ok(Config::new(URL, MODEL, key.map(str::to_owned))?)
}

/// The request a runner hands to a model.
pub fn prompt(text: &str) -> Request {
    Request {
        prompt: text.to_owned(),
    }
}

/// The reply one call answered with, and a test failure when it did not answer.
///
/// # Errors
///
/// Fails when the call failed, with the reason it failed for.
pub fn into_reply(outcome: Result<Reply, Failure>) -> TestResult<Reply> {
    outcome.map_err(|failure| failure.reason.into())
}

/// The failure one call ended with, and a test failure when it did not end with one.
///
/// # Errors
///
/// Fails when the call answered, because the test expected it to fail.
pub fn into_failure(outcome: Result<Reply, Failure>) -> TestResult<Failure> {
    match outcome {
        Ok(reply) => Err(format!(
            "the call answered {} where it should have failed",
            reply.text
        )
        .into()),
        Err(failure) => Ok(failure),
    }
}
