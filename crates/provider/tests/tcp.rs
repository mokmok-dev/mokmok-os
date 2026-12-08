//! The socket layer: one `Tcp` against a listener this test owns, on localhost only.
//!
//! Every server here is a thread that accepts exactly one connection, so a test asserts the
//! answer the transport brings back and, when it matters, the request that reached it.

mod support;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use provider::{Config, Error, MAX_BODY, MAX_HEAD, Provider, Tcp};
use runner::{Failure, Model, Reply};
use support::{MODEL, TestResult, into_failure, into_reply, prompt};

/// How long every transport in these tests waits before it gives up.
///
/// Short on purpose: a test that reaches it has to finish in a fraction of a second, and the
/// one server that stalls sleeps far longer than this.
const TIMEOUT: Duration = Duration::from_millis(200);

/// The blank line that ends a request head.
const HEAD_END: &[u8] = b"\r\n\r\n";

/// A reply in the shape a provider answers with.
const ANSWER: &str = r#"{"choices":[{"message":{"content":"hello"}}]}"#;

/// One server that answers one connection with `handler`, and where it listens.
fn server(
    handler: impl FnOnce(TcpStream) + Send + 'static,
) -> TestResult<(SocketAddr, JoinHandle<()>)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    let handle = thread::spawn(move || {
        if let Ok((stream, _peer)) = listener.accept() {
            handler(stream);
        }
    });
    Ok((address, handle))
}

/// The response one server writes: a status, a declared length and a body.
fn response(status: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

/// The reply padded with spaces to `size` bytes, which is still one JSON value.
fn padded(size: usize) -> String {
    let mut body = String::from(ANSWER);
    body.push_str(&" ".repeat(size.saturating_sub(body.len())));
    body
}

/// A whole response head, blank line and all, that is exactly `size` bytes.
fn head_padded(size: usize) -> String {
    let base = "HTTP/1.1 200 OK\r\nX-Filler: ";
    let tail = "\r\n\r\n";
    format!(
        "{base}{}{tail}",
        "x".repeat(size.saturating_sub(base.len() + tail.len()))
    )
}

/// A head whose lines fill exactly `size` bytes, blank line not counted.
fn head_filled(size: usize) -> String {
    let base = format!(
        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nX-Filler: ",
        ANSWER.len()
    );
    format!("{base}{}", "x".repeat(size.saturating_sub(base.len())))
}

/// Read the whole request a provider sends: its head, then the body it declares.
fn read_request(stream: &mut TcpStream) -> String {
    let mut raw: Vec<u8> = Vec::new();
    let mut chunk = [0_u8; 1024];
    let end = loop {
        if let Some(at) = raw
            .windows(HEAD_END.len())
            .position(|window| window == HEAD_END)
        {
            break at + HEAD_END.len();
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break raw.len(),
            Ok(read) => raw.extend_from_slice(&chunk[..read]),
        }
    };
    let head = String::from_utf8_lossy(raw.get(..end).unwrap_or_default()).into_owned();
    let declared: usize = head
        .split("\r\n")
        .find_map(|line| line.strip_prefix("Content-Length: "))
        .and_then(|value| value.trim().parse().ok())
        .unwrap_or(0);
    let mut missing = declared.saturating_sub(raw.len().saturating_sub(end));
    while missing > 0 {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                raw.extend_from_slice(&chunk[..read]);
                missing = missing.saturating_sub(read);
            }
        }
    }
    String::from_utf8_lossy(&raw).into_owned()
}

/// A provider that asks `address` over a real socket.
fn asking(address: SocketAddr) -> TestResult<Provider<Tcp>> {
    let url = format!("http://{address}/v1/chat/completions");
    let config = Config::new(&url, MODEL, None)?;
    Ok(Provider::new(Tcp::new(&url, TIMEOUT)?, config))
}

/// One completion of `address`, as the model call ended.
fn answer(address: SocketAddr) -> TestResult<Result<Reply, Failure>> {
    Ok(asking(address)?.complete(&prompt("hi")))
}

#[test]
fn a_normal_answer_comes_back_as_the_reply_text() -> TestResult {
    let (address, handle) = server(|mut stream| {
        let _request = read_request(&mut stream);
        let _ = stream.write_all(response("200 OK", ANSWER).as_bytes());
    })?;
    assert_eq!(into_reply(answer(address)?)?.text, "hello");
    handle.join().map_err(|_| "the server thread panicked")?;
    Ok(())
}

#[test]
fn the_request_that_reaches_the_server_is_the_wire_byte_for_byte() -> TestResult {
    let (sent, received) = mpsc::channel();
    let (address, handle) = server(move |mut stream| {
        let _ = sent.send(read_request(&mut stream));
        let _ = stream.write_all(response("200 OK", ANSWER).as_bytes());
    })?;
    let mut provider = asking(address)?;
    into_reply(provider.complete(&prompt("hi")))?;
    let request = received.recv()?;
    let url = format!("http://{address}/v1/chat/completions");
    let wire = Config::new(&url, MODEL, None)?.wire("hi");
    assert_eq!(request, wire.write());
    assert!(
        request.contains(&format!("Content-Length: {}\r\n", wire.body.len())),
        "the length the head declares is the body's: {request}"
    );
    assert!(request.contains("Host: 127.0.0.1:"), "the host: {request}");
    assert!(
        request.contains("Connection: close"),
        "the close: {request}"
    );
    handle.join().map_err(|_| "the server thread panicked")?;
    Ok(())
}

#[test]
fn a_body_delivered_in_several_chunks_is_read_whole() -> TestResult {
    let (address, handle) = server(|mut stream| {
        let _request = read_request(&mut stream);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            ANSWER.len()
        );
        let _ = stream.write_all(head.as_bytes());
        for piece in ANSWER.as_bytes().chunks(5) {
            let _ = stream.write_all(piece);
            let _ = stream.flush();
            thread::sleep(Duration::from_millis(4));
        }
    })?;
    assert_eq!(into_reply(answer(address)?)?.text, "hello");
    handle.join().map_err(|_| "the server thread panicked")?;
    Ok(())
}

#[test]
fn a_body_shorter_than_its_content_length_fails_and_does_not_hang() -> TestResult {
    let (address, handle) = server(|mut stream| {
        let _request = read_request(&mut stream);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nshort");
    })?;
    let started = Instant::now();
    let failure = into_failure(answer(address)?)?;
    assert!(
        failure.reason.contains("ends before its Content-Length"),
        "the reason says what was short: {}",
        failure.reason
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "the close ended the read rather than a wait"
    );
    handle.join().map_err(|_| "the server thread panicked")?;
    Ok(())
}

#[test]
fn a_body_without_a_content_length_is_read_to_the_close() -> TestResult {
    let (address, handle) = server(|mut stream| {
        let _request = read_request(&mut stream);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\r\n");
        let _ = stream.write_all(ANSWER.as_bytes());
    })?;
    assert_eq!(into_reply(answer(address)?)?.text, "hello");
    handle.join().map_err(|_| "the server thread panicked")?;
    Ok(())
}

#[test]
fn a_status_that_is_not_ok_carries_its_code_and_its_body() -> TestResult {
    let (address, handle) = server(|mut stream| {
        let _request = read_request(&mut stream);
        let _ = stream
            .write_all(response("500 Internal Server Error", "{\"error\":\"boom\"}").as_bytes());
    })?;
    let failure = into_failure(answer(address)?)?;
    assert!(
        failure.reason.contains("500") && failure.reason.contains("boom"),
        "the reason carries the code and the body: {}",
        failure.reason
    );
    handle.join().map_err(|_| "the server thread panicked")?;
    Ok(())
}

#[test]
fn a_failed_body_is_shortened_to_what_a_reason_can_hold() -> TestResult {
    let long = "x".repeat(4096);
    let (address, handle) = server(move |mut stream| {
        let _request = read_request(&mut stream);
        let _ = stream.write_all(response("502 Bad Gateway", &long).as_bytes());
    })?;
    let failure = into_failure(answer(address)?)?;
    assert!(
        failure.reason.len() < 512,
        "the reason is not the whole body: {} bytes",
        failure.reason.len()
    );
    assert!(
        failure.reason.contains("502"),
        "the code: {}",
        failure.reason
    );
    handle.join().map_err(|_| "the server thread panicked")?;
    Ok(())
}

#[test]
fn a_declared_body_over_the_cap_is_refused_before_it_is_read() -> TestResult {
    let (address, handle) = server(|mut stream| {
        let _request = read_request(&mut stream);
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY + 1
        );
        let _ = stream.write_all(head.as_bytes());
    })?;
    let failure = into_failure(answer(address)?)?;
    assert!(
        failure.reason.contains(&MAX_BODY.to_string()),
        "the reason names the cap: {}",
        failure.reason
    );
    handle.join().map_err(|_| "the server thread panicked")?;
    Ok(())
}

#[test]
fn a_body_over_the_cap_without_a_length_is_refused_while_it_is_read() -> TestResult {
    let (address, handle) = server(|mut stream| {
        let _request = read_request(&mut stream);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
        let chunk = vec![b'x'; 64 * 1024];
        for _ in 0..=MAX_BODY / chunk.len() {
            if stream.write_all(&chunk).is_err() {
                break;
            }
        }
    })?;
    let failure = into_failure(answer(address)?)?;
    assert!(
        failure.reason.contains("larger than"),
        "the reason says the body is too large: {}",
        failure.reason
    );
    let _ = handle.join();
    Ok(())
}

#[test]
fn a_head_of_eight_kibibytes_is_read() -> TestResult {
    let (address, handle) = server(|mut stream| {
        let _request = read_request(&mut stream);
        let _ = stream.write_all(head_padded(8 * 1024).as_bytes());
        let _ = stream.write_all(ANSWER.as_bytes());
    })?;
    assert_eq!(into_reply(answer(address)?)?.text, "hello");
    handle.join().map_err(|_| "the server thread panicked")?;
    Ok(())
}

#[test]
fn a_head_past_the_cap_is_refused_while_it_is_read() -> TestResult {
    let (address, handle) = server(|mut stream| {
        let _request = read_request(&mut stream);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nX-Filler: ");
        let piece = "x".repeat(1000);
        for _ in 0..32 {
            let _ = stream.write_all(piece.as_bytes());
            let _ = stream.flush();
            thread::sleep(Duration::from_millis(1));
        }
        thread::sleep(Duration::from_secs(1));
    })?;
    let failure = into_failure(answer(address)?)?;
    assert!(
        failure.reason.contains(&MAX_HEAD.to_string()),
        "the reason names the cap: {}",
        failure.reason
    );
    let _ = handle.join();
    Ok(())
}

#[test]
fn a_head_of_exactly_the_cap_is_read() -> TestResult {
    let (address, handle) = server(|mut stream| {
        let _request = read_request(&mut stream);
        let _ = stream.write_all(head_filled(MAX_HEAD).as_bytes());
        let _ = stream.write_all(b"\r\n\r\n");
        let _ = stream.write_all(ANSWER.as_bytes());
    })?;
    assert_eq!(into_reply(answer(address)?)?.text, "hello");
    handle.join().map_err(|_| "the server thread panicked")?;
    Ok(())
}

#[test]
fn a_declared_body_of_exactly_the_cap_is_read() -> TestResult {
    let body = padded(MAX_BODY);
    let (address, handle) = server(move |mut stream| {
        let _request = read_request(&mut stream);
        let _ = stream.write_all(response("200 OK", &body).as_bytes());
    })?;
    assert_eq!(into_reply(answer(address)?)?.text, "hello");
    handle.join().map_err(|_| "the server thread panicked")?;
    Ok(())
}

#[test]
fn a_body_of_exactly_the_cap_without_a_length_is_read() -> TestResult {
    let body = padded(MAX_BODY);
    let (address, handle) = server(move |mut stream| {
        let _request = read_request(&mut stream);
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n");
        let _ = stream.write_all(body.as_bytes());
    })?;
    assert_eq!(into_reply(answer(address)?)?.text, "hello");
    handle.join().map_err(|_| "the server thread panicked")?;
    Ok(())
}

#[test]
fn a_body_past_its_content_length_is_dropped() -> TestResult {
    let declared = ANSWER.len();
    let (address, handle) = server(move |mut stream| {
        let _request = read_request(&mut stream);
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {declared}\r\n\r\n");
        let _ = stream.write_all(head.as_bytes());
        let _ = stream.write_all(ANSWER.as_bytes());
        let _ = stream.write_all(b"xxxx");
        thread::sleep(Duration::from_secs(1));
    })?;
    assert_eq!(into_reply(answer(address)?)?.text, "hello");
    let _ = handle.join();
    Ok(())
}

#[test]
fn a_connection_nobody_listens_on_is_a_connection_failure() -> TestResult {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let address = listener.local_addr()?;
    drop(listener);
    let failure = into_failure(answer(address)?)?;
    assert!(
        failure.reason.contains("the connection failed"),
        "the reason says the connection failed: {}",
        failure.reason
    );
    Ok(())
}

#[test]
fn a_server_that_accepts_and_never_answers_hits_the_read_timeout() -> TestResult {
    let (address, handle) = server(|_stream| {
        thread::sleep(Duration::from_secs(2));
    })?;
    let started = Instant::now();
    let failure = into_failure(answer(address)?)?;
    let waited = started.elapsed();
    assert!(
        failure.reason.contains("the exchange failed"),
        "the reason says the exchange failed: {}",
        failure.reason
    );
    assert!(
        waited < Duration::from_secs(1),
        "the read gave up on its own timeout, not on the server: waited {waited:?}"
    );
    let _ = handle.join();
    Ok(())
}

#[test]
fn https_is_refused_rather_than_served_in_the_clear() {
    let refused = Tcp::new("https://models.example/v1/chat/completions", TIMEOUT);
    assert!(
        matches!(refused, Err(Error::Https)),
        "https is its own refusal"
    );
    let said = Error::Https.to_string();
    assert!(said.contains("plain http only"), "the message: {said}");
    assert!(said.contains("tls"), "the message names tls: {said}");
    assert!(
        said.contains("proxy"),
        "the message names the proxy: {said}"
    );
}

#[test]
fn a_url_that_is_not_plain_http_is_refused() {
    for url in ["ftp://models.example", "models.example", "http://"] {
        assert!(
            matches!(Tcp::new(url, TIMEOUT), Err(Error::Url)),
            "{url:?} is not a url"
        );
    }
}
