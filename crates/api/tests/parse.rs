//! One raw request in, one rendered response out, byte for byte.

#![allow(clippy::unnecessary_wraps)]

mod support;

use api::{MAX_HEAD, Method, ParseError, Request, Response, Status, parse, render};
use support::{TestResult, parsed};

/// The head of an empty `GET`, so a test can pad it.
const GET_HEAD: &str = "GET /health HTTP/1.1\r\n";

#[test]
fn a_plain_get_carries_no_body() -> TestResult {
    let request = parsed("GET /health HTTP/1.1\r\nHost: localhost\r\n\r\n")?;
    assert_eq!(
        request,
        Request {
            method: Method::Get,
            path: "/health".to_owned(),
            body: String::new(),
        }
    );
    Ok(())
}

#[test]
fn a_post_body_is_as_long_as_its_content_length() -> TestResult {
    let request = parsed("POST /deliveries HTTP/1.1\r\nContent-Length: 5\r\n\r\nhello")?;
    assert_eq!(request.method, Method::Post);
    assert_eq!(request.path, "/deliveries");
    assert_eq!(request.body, "hello");
    Ok(())
}

#[test]
fn a_lowercase_header_name_declares_the_body_too() -> TestResult {
    let request = parsed("POST /deliveries HTTP/1.1\r\ncontent-length: 3\r\n\r\nabc")?;
    assert_eq!(request.body, "abc");
    Ok(())
}

#[test]
fn a_body_shorter_than_its_content_length_wants_more() {
    assert_eq!(
        parse("POST /deliveries HTTP/1.1\r\nContent-Length: 9\r\n\r\nhello"),
        Err(ParseError::Incomplete)
    );
}

#[test]
fn an_empty_request_is_incomplete() {
    assert_eq!(parse(""), Err(ParseError::Incomplete));
}

#[test]
fn a_head_without_a_blank_line_is_incomplete() {
    assert_eq!(parse(GET_HEAD), Err(ParseError::Incomplete));
}

#[test]
fn an_unknown_method_is_refused() {
    assert_eq!(
        parse("PUT /health HTTP/1.1\r\n\r\n"),
        Err(ParseError::Method)
    );
}

#[test]
fn a_request_line_without_a_version_is_refused() {
    assert_eq!(parse("GET /health\r\n\r\n"), Err(ParseError::RequestLine));
}

#[test]
fn an_http_1_0_request_is_refused() {
    assert_eq!(
        parse("GET /health HTTP/1.0\r\n\r\n"),
        Err(ParseError::RequestLine)
    );
}

#[test]
fn a_request_line_with_four_parts_is_refused() {
    assert_eq!(
        parse("GET /health HTTP/1.1 extra\r\n\r\n"),
        Err(ParseError::RequestLine)
    );
}

#[test]
fn a_missing_path_is_refused() {
    assert_eq!(parse("GET  HTTP/1.1\r\n\r\n"), Err(ParseError::RequestLine));
}

#[test]
fn a_path_that_is_only_a_query_is_refused() {
    assert_eq!(
        parse("GET ?a=1 HTTP/1.1\r\n\r\n"),
        Err(ParseError::RequestLine)
    );
}

#[test]
fn a_query_string_stays_out_of_the_path() -> TestResult {
    let request = parsed("GET /deliveries?limit=2&x=1 HTTP/1.1\r\n\r\n")?;
    assert_eq!(request.path, "/deliveries");
    Ok(())
}

#[test]
fn bytes_past_the_declared_body_are_ignored() -> TestResult {
    let request = parsed("POST /deliveries HTTP/1.1\r\nContent-Length: 2\r\n\r\nhiIGNORED")?;
    assert_eq!(request.body, "hi");
    Ok(())
}

#[test]
fn a_repeated_content_length_is_refused() {
    assert_eq!(
        parse("POST /deliveries HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 1\r\n\r\nx"),
        Err(ParseError::Header)
    );
}

#[test]
fn a_content_length_that_is_not_a_number_is_refused() {
    assert_eq!(
        parse("POST /deliveries HTTP/1.1\r\nContent-Length: many\r\n\r\nx"),
        Err(ParseError::Header)
    );
}

#[test]
fn a_header_without_a_colon_is_refused() {
    assert_eq!(
        parse("GET /health HTTP/1.1\r\nnonsense\r\n\r\n"),
        Err(ParseError::Header)
    );
}

#[test]
fn control_bytes_in_a_body_parse_as_they_arrived() -> TestResult {
    let request =
        parsed("POST /deliveries HTTP/1.1\r\nContent-Length: 4\r\n\r\n\u{0}\u{1}\u{7f}\t")?;
    assert_eq!(request.body, "\u{0}\u{1}\u{7f}\t");
    Ok(())
}

#[test]
fn a_head_at_the_cap_parses_and_one_byte_more_does_not() -> TestResult {
    let pad = MAX_HEAD - GET_HEAD.len() - "X-Pad: ".len();
    let at_cap = format!("{GET_HEAD}X-Pad: {}\r\n\r\n", "x".repeat(pad));
    let request = parsed(&at_cap)?;
    assert_eq!(request.path, "/health");

    let over_cap = format!("{GET_HEAD}X-Pad: {}\r\n\r\n", "x".repeat(pad + 1));
    assert_eq!(parse(&over_cap), Err(ParseError::HeadTooLarge));
    Ok(())
}

#[test]
fn an_unfinished_head_is_only_too_large_past_the_cap() {
    assert_eq!(
        parse(&"x".repeat(MAX_HEAD)),
        Err(ParseError::Incomplete),
        "at the cap, the head may still be arriving"
    );
    assert_eq!(
        parse(&"x".repeat(MAX_HEAD + 1)),
        Err(ParseError::HeadTooLarge)
    );
}

#[test]
fn a_megabyte_of_headers_is_refused_without_panicking() {
    let raw = format!("GET /health HTTP/1.1\r\n{}: y\r\n\r\n", "x".repeat(1 << 20));
    assert_eq!(parse(&raw), Err(ParseError::HeadTooLarge));
}

#[test]
fn render_writes_a_status_line_a_byte_length_and_the_body() -> TestResult {
    let response = Response {
        status: Status::Created,
        body: "{\"delivery\":1}".to_owned(),
    };
    let rendered = render(&response);
    assert_eq!(
        rendered,
        "HTTP/1.1 201 Created\r\nContent-Length: 14\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{\"delivery\":1}"
    );
    Ok(())
}

#[test]
fn render_counts_bytes_not_characters() -> TestResult {
    let response = Response {
        status: Status::Ok,
        body: "héllo ✓".to_owned(),
    };
    let rendered = render(&response);
    let (_, rest) = rendered
        .split_once("\r\nContent-Length: ")
        .ok_or("the response has no length")?;
    let (digits, _) = rest.split_once("\r\n").ok_or("no line end")?;
    assert_eq!(digits, "10", "héllo ✓ is ten bytes");
    assert_eq!(digits.parse::<usize>()?, response.body.len());
    Ok(())
}

#[test]
fn a_rendered_body_comes_back_through_parse() -> TestResult {
    let body = "{\"delivery\":1,\"prompt\":\"hi ✓\"}";
    let response = Response {
        status: Status::Ok,
        body: body.to_owned(),
    };
    let rendered = render(&response);
    let (_, head) = rendered
        .split_once("\r\nContent-Length: ")
        .ok_or("the response has no length")?;
    let (digits, _) = head.split_once("\r\n").ok_or("no line end")?;
    let raw = format!("POST /deliveries HTTP/1.1\r\nContent-Length: {digits}\r\n\r\n{body}");
    let request = parsed(&raw)?;
    assert_eq!(request.path, "/deliveries");
    assert_eq!(request.body, body);
    Ok(())
}

#[test]
fn every_status_renders_its_own_line() {
    for (status, line) in [
        (Status::Ok, "200 OK"),
        (Status::Created, "201 Created"),
        (Status::BadRequest, "400 Bad Request"),
        (Status::NotFound, "404 Not Found"),
        (Status::MethodNotAllowed, "405 Method Not Allowed"),
        (Status::Conflict, "409 Conflict"),
        (Status::Internal, "500 Internal Server Error"),
    ] {
        assert_eq!(status.as_str(), line, "the line of {status:?}");
        let rendered = render(&Response {
            status,
            body: String::new(),
        });
        assert_eq!(
            rendered,
            format!(
                "HTTP/1.1 {line}\r\nContent-Length: 0\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n"
            ),
            "the response of {status:?}"
        );
    }
}
