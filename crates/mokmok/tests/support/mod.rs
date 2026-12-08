#![allow(dead_code)]
//! Shared helpers for the end-to-end test: the process, its announcement, and raw HTTP.

use std::error::Error as StdError;
use std::io;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use tempfile::TempDir;

/// What every test returns, so no test needs to unwrap anything.
pub type TestResult = Result<(), Box<dyn StdError>>;

/// The line the process prints once it listens, followed by the address it got.
pub const PREFIX: &str = "mokmok listening on ";

/// How long the process has to announce itself before the test calls it broken.
const ANNOUNCEMENT: Duration = Duration::from_secs(5);

/// The process under test, killed and reaped however the test ends.
pub struct Running {
    child: Child,
    stderr: Option<thread::JoinHandle<String>>,
}

impl Running {
    /// Whatever the process wrote to stderr, once it has exited.
    fn complaints(&mut self) -> String {
        let Some(handle) = self.stderr.take() else {
            return String::new();
        };
        let _ = self.child.kill();
        let _ = self.child.wait();
        handle.join().unwrap_or_default()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn the real binary over a database in `dir`, and wait for it to say where it listens.
///
/// The sweeper is off, so a test that drives `POST /work` owns every step of a delivery.
/// [`start_with`] is the way to turn it back on.
///
/// # Errors
///
/// Fails when the process cannot be spawned, or never announces its address.
pub fn start(dir: &TempDir) -> Result<(Running, SocketAddr), Box<dyn StdError>> {
    start_with(dir, &[("MOKMOK_SWEEP_MS", "0")])
}

/// Spawn the real binary over a database in `dir` with `extra` set, and wait for it to say
/// where it listens.
///
/// The address is taken from the announcement, so the process may be told to bind port `0`.
///
/// # Errors
///
/// Fails when the process cannot be spawned, or never announces its address.
pub fn start_with(
    dir: &TempDir,
    extra: &[(&str, &str)],
) -> Result<(Running, SocketAddr), Box<dyn StdError>> {
    let mut command = Command::new(env!("CARGO_BIN_EXE_mokmok"));
    command
        .env("MOKMOK_DB", dir.path().join("mokmok.db"))
        .env("MOKMOK_ADDR", "127.0.0.1:0")
        .env("MOKMOK_WORKER", "1");
    for (name, value) in extra {
        command.env(name, value);
    }
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let Some(stdout) = child.stdout.take() else {
        return Err(io::Error::other("the process has no stdout").into());
    };
    let Some(stderr) = child.stderr.take() else {
        return Err(io::Error::other("the process has no stderr").into());
    };
    let complaints = thread::spawn(move || {
        let mut text = String::new();
        let _ = BufReader::new(stderr).read_to_string(&mut text);
        text
    });
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else {
                return;
            };
            if sender.send(line).is_err() {
                return;
            }
        }
    });
    let mut running = Running {
        child,
        stderr: Some(complaints),
    };
    let Ok(line) = receiver.recv_timeout(ANNOUNCEMENT) else {
        return Err(io::Error::other(format!(
            "the process never said where it listens: {}",
            running.complaints()
        ))
        .into());
    };
    let Some(address) = line.strip_prefix(PREFIX) else {
        return Err(io::Error::other(format!("unexpected first line: {line}")).into());
    };
    Ok((running, address.parse()?))
}

/// Send `request` on a fresh connection, half-close the write side, and read the whole answer.
pub fn exchange(addr: SocketAddr, request: &str) -> Result<String, Box<dyn StdError>> {
    let mut stream = TcpStream::connect(addr)?;
    stream.write_all(request.as_bytes())?;
    stream.shutdown(Shutdown::Write)?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer)
}

/// A `GET` for `path`.
pub fn get(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: mokmok\r\n\r\n")
}

/// A `POST` for `path`, whose body is `body` byte for byte.
pub fn post(path: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: mokmok\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// The status code and the body of one response.
pub fn split(response: &str) -> Result<(u16, &str), Box<dyn StdError>> {
    let Some((head, body)) = response.split_once("\r\n\r\n") else {
        return Err(io::Error::other(format!("no blank line in {response:?}")).into());
    };
    let Some(code) = head.split(' ').nth(1) else {
        return Err(io::Error::other(format!("no status code in {head:?}")).into());
    };
    Ok((code.parse()?, body))
}

/// The status code and body of `request` sent to `addr`.
pub fn call(addr: SocketAddr, request: &str) -> Result<(u16, String), Box<dyn StdError>> {
    let response = exchange(addr, request)?;
    let (code, body) = split(&response)?;
    Ok((code, body.to_owned()))
}
