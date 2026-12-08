#![allow(clippy::unnecessary_wraps)]
//! What the environment turns into: defaults, overrides, and every way a value is refused.

use std::collections::HashMap;
use std::error::Error as StdError;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

use mokmok::{Config, ConfigError, parse};

/// What every test returns, so no test needs to unwrap anything.
type TestResult = Result<(), Box<dyn StdError>>;

/// A lookup over `entries`, and `None` for anything not there.
fn environment(entries: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let entries: HashMap<String, String> = entries
        .iter()
        .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
        .collect();
    move |name| entries.get(name).cloned()
}

/// The `Config` an environment reads as.
fn read(entries: &[(&str, &str)]) -> Result<Config, Box<dyn StdError>> {
    Ok(parse(environment(entries))?)
}

#[test]
fn nothing_set_gives_the_defaults() -> TestResult {
    assert_eq!(
        read(&[])?,
        Config {
            db: PathBuf::from("mokmok.db"),
            addr: SocketAddr::from(([127, 0, 0, 1], 8080)),
            worker: 1,
            sweep: Some(Duration::from_millis(5000)),
        }
    );
    Ok(())
}

#[test]
fn a_database_path_overrides_the_default() -> TestResult {
    let config = read(&[("MOKMOK_DB", "/var/lib/mokmok/production.db")])?;
    assert_eq!(config.db, PathBuf::from("/var/lib/mokmok/production.db"));
    assert_eq!(config.addr, SocketAddr::from(([127, 0, 0, 1], 8080)));
    assert_eq!(config.worker, 1);
    Ok(())
}

#[test]
fn an_address_overrides_the_default() -> TestResult {
    let config = read(&[("MOKMOK_ADDR", "0.0.0.0:9000")])?;
    assert_eq!(config.db, PathBuf::from("mokmok.db"));
    assert_eq!(config.addr, SocketAddr::from(([0, 0, 0, 0], 9000)));
    assert_eq!(config.worker, 1);
    Ok(())
}

#[test]
fn port_zero_is_accepted_and_kept_as_zero() -> TestResult {
    assert_eq!(read(&[("MOKMOK_ADDR", "127.0.0.1:0")])?.addr.port(), 0);
    Ok(())
}

#[test]
fn an_ipv6_address_is_accepted() -> TestResult {
    assert_eq!(
        read(&[("MOKMOK_ADDR", "[::1]:7000")])?.addr,
        SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 7000))
    );
    Ok(())
}

#[test]
fn a_worker_id_overrides_the_default() -> TestResult {
    let config = read(&[("MOKMOK_WORKER", "42")])?;
    assert_eq!(config.db, PathBuf::from("mokmok.db"));
    assert_eq!(config.addr, SocketAddr::from(([127, 0, 0, 1], 8080)));
    assert_eq!(config.worker, 42);
    Ok(())
}

#[test]
fn worker_zero_is_a_worker_id() -> TestResult {
    assert_eq!(read(&[("MOKMOK_WORKER", "0")])?.worker, 0);
    Ok(())
}

#[test]
fn a_sweeper_interval_overrides_the_default() -> TestResult {
    let config = read(&[("MOKMOK_SWEEP_MS", "250")])?;
    assert_eq!(config.sweep, Some(Duration::from_millis(250)));
    assert_eq!(config.db, PathBuf::from("mokmok.db"));
    assert_eq!(config.addr, SocketAddr::from(([127, 0, 0, 1], 8080)));
    assert_eq!(config.worker, 1);
    Ok(())
}

#[test]
fn a_sweeper_interval_of_zero_turns_the_sweeper_off() -> TestResult {
    assert_eq!(read(&[("MOKMOK_SWEEP_MS", "0")])?.sweep, None);
    Ok(())
}

#[test]
fn every_variable_together_overrides_every_default() -> TestResult {
    assert_eq!(
        read(&[
            ("MOKMOK_DB", "elsewhere.db"),
            ("MOKMOK_ADDR", "10.1.2.3:4444"),
            ("MOKMOK_WORKER", "9"),
            ("MOKMOK_SWEEP_MS", "100"),
        ])?,
        Config {
            db: PathBuf::from("elsewhere.db"),
            addr: SocketAddr::from(([10, 1, 2, 3], 4444)),
            worker: 9,
            sweep: Some(Duration::from_millis(100)),
        }
    );
    Ok(())
}

#[test]
fn an_empty_database_path_is_an_error() -> TestResult {
    assert_eq!(
        parse(environment(&[("MOKMOK_DB", "")])),
        Err(ConfigError::Empty("MOKMOK_DB"))
    );
    Ok(())
}

#[test]
fn an_empty_address_is_an_error() -> TestResult {
    assert_eq!(
        parse(environment(&[("MOKMOK_ADDR", "")])),
        Err(ConfigError::Empty("MOKMOK_ADDR"))
    );
    Ok(())
}

#[test]
fn an_empty_worker_id_is_an_error() -> TestResult {
    assert_eq!(
        parse(environment(&[("MOKMOK_WORKER", "")])),
        Err(ConfigError::Empty("MOKMOK_WORKER"))
    );
    Ok(())
}

#[test]
fn an_empty_sweeper_interval_is_an_error() -> TestResult {
    assert_eq!(
        parse(environment(&[("MOKMOK_SWEEP_MS", "")])),
        Err(ConfigError::Empty("MOKMOK_SWEEP_MS"))
    );
    Ok(())
}

#[test]
fn an_address_that_does_not_parse_is_an_error() -> TestResult {
    assert_eq!(
        parse(environment(&[("MOKMOK_ADDR", "localhost")])),
        Err(ConfigError::Addr("localhost".to_owned()))
    );
    assert_eq!(
        parse(environment(&[("MOKMOK_ADDR", "127.0.0.1:99999")])),
        Err(ConfigError::Addr("127.0.0.1:99999".to_owned()))
    );
    Ok(())
}

#[test]
fn a_worker_id_that_is_not_a_number_is_an_error() -> TestResult {
    assert_eq!(
        parse(environment(&[("MOKMOK_WORKER", "one")])),
        Err(ConfigError::Worker("one".to_owned()))
    );
    assert_eq!(
        parse(environment(&[("MOKMOK_WORKER", "-1")])),
        Err(ConfigError::Worker("-1".to_owned()))
    );
    Ok(())
}

#[test]
fn a_sweeper_interval_that_is_not_a_number_is_an_error() -> TestResult {
    for value in ["soon", "-1", "1.5", "5000ms"] {
        assert_eq!(
            parse(environment(&[("MOKMOK_SWEEP_MS", value)])),
            Err(ConfigError::Sweep(value.to_owned())),
            "the value {value}"
        );
    }
    Ok(())
}

#[test]
fn one_bad_value_refuses_the_whole_config() -> TestResult {
    assert_eq!(
        parse(environment(&[
            ("MOKMOK_DB", "fine.db"),
            ("MOKMOK_ADDR", "127.0.0.1:1234"),
            ("MOKMOK_WORKER", "nope"),
        ])),
        Err(ConfigError::Worker("nope".to_owned()))
    );
    Ok(())
}
