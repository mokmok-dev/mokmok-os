//! The server end to end, over a real socket.

mod support;

use std::error::Error as StdError;
use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::thread;
use std::time::Duration;

use api::{MAX_HEAD, Response, Status, render, serve, serve_listener};
use runner::Model;
use support::{Echo, Fixture, TestResult, fixture};

/// An api served on a free port, with the fixture it reads, and the address to call.
///
/// There is no shutdown route: the accepting thread runs until the test process ends, blocked
/// in `accept`. Each test therefore leaks one thread on purpose, and asks it only for the
/// answers it needs.
fn served<M: Model + Send + 'static>(model: M) -> Result<(Fixture, SocketAddr), Box<dyn StdError>> {
    let home = fixture()?;
    let shared = home.shared(model)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let _accepting = thread::spawn(move || serve_listener(&shared, &listener, || 0));
    Ok((home, addr))
}

/// Send `request` on a fresh connection, then read the whole answer.
fn exchange(
    addr: SocketAddr,
    request: &str,
    half_close: bool,
) -> Result<String, Box<dyn StdError>> {
    let mut stream = TcpStream::connect(addr)?;
    stream.write_all(request.as_bytes())?;
    if half_close {
        stream.shutdown(Shutdown::Write)?;
    }
    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    Ok(answer)
}

#[test]
fn two_connections_are_answered_one_after_the_other() -> TestResult {
    let (_home, addr) = served(Echo)?;
    let health = exchange(
        addr,
        "GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n",
        false,
    )?;
    assert_eq!(
        health,
        "HTTP/1.1 200 OK\r\nContent-Length: 15\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"status\":\"ok\"}"
    );

    let created = exchange(
        addr,
        "POST /deliveries HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello",
        false,
    )?;
    assert_eq!(
        created,
        "HTTP/1.1 201 Created\r\nContent-Length: 14\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"delivery\":1}"
    );

    let listed = exchange(addr, "GET /deliveries HTTP/1.1\r\n\r\n", false)?;
    assert_eq!(
        listed,
        "HTTP/1.1 200 OK\r\nContent-Length: 18\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"deliveries\":[1]}"
    );
    Ok(())
}

#[test]
fn a_malformed_request_is_refused() -> TestResult {
    let (_home, addr) = served(Echo)?;
    let answer = exchange(addr, "GET /health\r\n\r\n", false)?;
    assert_eq!(
        answer,
        render(&Response {
            status: Status::BadRequest,
            body: "{\"error\":\"malformed request\"}".to_owned(),
        })
    );
    Ok(())
}

#[test]
fn a_request_that_stops_half_way_is_refused() -> TestResult {
    let (_home, addr) = served(Echo)?;
    let answer = exchange(addr, "GET /health HTTP/1.1\r\n", true)?;
    assert_eq!(
        answer,
        render(&Response {
            status: Status::BadRequest,
            body: "{\"error\":\"malformed request\"}".to_owned(),
        })
    );
    Ok(())
}

#[test]
fn a_body_that_spans_several_reads_is_still_one_request() -> TestResult {
    let (_home, addr) = served(Echo)?;
    let body = "x".repeat(4000);
    let answer = exchange(
        addr,
        &format!("POST /deliveries HTTP/1.1\r\nContent-Length: 4000\r\n\r\n{body}"),
        false,
    )?;
    assert_eq!(
        answer,
        "HTTP/1.1 201 Created\r\nContent-Length: 14\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"delivery\":1}"
    );
    Ok(())
}

#[test]
fn a_body_that_never_arrives_is_refused() -> TestResult {
    let (_home, addr) = served(Echo)?;
    let body = "x".repeat(16000);
    let answer = exchange(
        addr,
        &format!("POST /deliveries HTTP/1.1\r\nContent-Length: 20000\r\n\r\n{body}"),
        true,
    )?;
    assert_eq!(
        answer,
        render(&Response {
            status: Status::BadRequest,
            body: "{\"error\":\"malformed request\"}".to_owned(),
        })
    );
    Ok(())
}

#[test]
fn a_body_beyond_the_read_budget_is_refused() -> TestResult {
    let (_home, addr) = served(Echo)?;
    let head = "POST /deliveries HTTP/1.1\r\nContent-Length: 20000\r\n\r\n";
    let body = "x".repeat(MAX_HEAD - head.len());
    let mut stream = TcpStream::connect(addr)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    stream.write_all(format!("{head}{body}").as_bytes())?;
    // The whole request is in the socket buffer, so the server reads full chunks and leaves
    // nothing behind: closing a socket with unread bytes resets the connection and loses the
    // answer.
    thread::sleep(Duration::from_millis(50));

    let mut answer = String::new();
    stream.read_to_string(&mut answer)?;
    assert_eq!(
        answer,
        render(&Response {
            status: Status::BadRequest,
            body: "{\"error\":\"malformed request\"}".to_owned(),
        })
    );
    Ok(())
}

#[test]
fn an_address_that_is_taken_cannot_be_served() -> TestResult {
    let home = fixture()?;
    let shared = home.shared(Echo)?;
    let taken = TcpListener::bind("127.0.0.1:0")?;
    let addr = taken.local_addr()?;
    let result = serve(&shared, addr, || 0);
    assert!(result.is_err(), "the port is already bound");
    Ok(())
}
