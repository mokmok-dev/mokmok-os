//! Random requests and rendered bodies, checked for round trips.

mod support;

use api::{Method, Request, Response, Status, parse, render};
use proptest::prelude::*;
use support::raw;

/// Text built from the pieces a request is made of, so a fair share of it parses.
fn requestish() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            Just("\r\n".to_owned()),
            Just("\r\n\r\n".to_owned()),
            Just(" ".to_owned()),
            Just(":".to_owned()),
            Just("GET".to_owned()),
            Just("POST".to_owned()),
            Just("HTTP/1.1".to_owned()),
            Just("content-length".to_owned()),
            Just("/deliveries".to_owned()),
            Just("1".to_owned()),
            "[^\r\n]{0,8}".prop_map(|piece| piece),
        ],
        0..24,
    )
    .prop_map(|pieces| pieces.concat())
}

proptest! {
    #[test]
    fn no_text_makes_the_parser_panic(text in any::<String>()) {
        if let Ok(request) = parse(&text) {
            prop_assert_eq!(parse(&raw(&request)), Ok(request));
        }
    }

    #[test]
    fn a_parsed_request_survives_being_written_again(text in requestish()) {
        if let Ok(request) = parse(&text) {
            prop_assert_eq!(parse(&raw(&request)), Ok(request));
        }
    }

    #[test]
    fn a_rendered_body_is_exactly_as_long_as_it_says(body in any::<String>()) {
        let response = Response {
            status: Status::Ok,
            body: body.clone(),
        };
        prop_assert_eq!(
            render(&response),
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
                body.len(),
                body
            )
        );

        let text = format!(
            "POST /deliveries HTTP/1.1\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        prop_assert_eq!(
            parse(&text),
            Ok(Request {
                method: Method::Post,
                path: "/deliveries".to_owned(),
                body,
            })
        );
    }
}
