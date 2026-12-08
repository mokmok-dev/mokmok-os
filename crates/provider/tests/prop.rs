//! Random prompts: for any of them the wire is one well-formed request, and the reply text the
//! transport brings back is the prompt it was made from.

mod support;

use proptest::prelude::*;

use provider::{Config, Error, Provider, Transport, Wire};
use runner::Model;
use support::MODEL;

/// A transport that answers with one canned body, whatever it is sent.
struct Canned(String);

impl Transport for Canned {
    fn send(&mut self, _wire: &Wire) -> Result<String, Error> {
        Ok(self.0.clone())
    }
}

/// The head of a request body, up to the opening quote of the prompt.
const PREFIX: &str = "{\"model\":\"qwen\",\"messages\":[{\"role\":\"user\",\"content\":\"";

/// The tail of a request body, after the closing quote of the prompt.
const SUFFIX: &str = "\"}]}";

/// Text built from the pieces a prompt is made of, so a fair share of it needs escaping.
fn promptish() -> impl Strategy<Value = String> {
    prop::collection::vec(
        prop_oneof![
            Just("\"".to_owned()),
            Just("\\".to_owned()),
            Just("\n".to_owned()),
            Just("\t".to_owned()),
            Just("\r".to_owned()),
            Just("\u{0}".to_owned()),
            Just("\u{1f}".to_owned()),
            Just("é".to_owned()),
            Just("😀".to_owned()),
            Just("a".to_owned()),
            Just(" ".to_owned()),
            any::<char>().prop_map(String::from),
        ],
        0..24,
    )
    .prop_map(|pieces| pieces.concat())
}

/// The config the property asks, or the reason this test cannot run.
fn config() -> Result<Config, TestCaseError> {
    Config::new(support::URL, MODEL, None)
        .map_err(|error| TestCaseError::fail(format!("the test url does not parse: {error}")))
}

proptest! {
    #[test]
    fn a_wire_is_one_request_for_any_prompt(text in promptish()) {
        let config = config()?;
        let wire = config.wire(&text);
        let request = wire.write();
        prop_assert_eq!(
            request.lines().next(),
            Some("POST /v1/chat/completions HTTP/1.1"),
            "the request line names the method and the path",
        );
        prop_assert!(wire.body.starts_with(PREFIX), "the body opens the way it should");
        prop_assert!(wire.body.ends_with(SUFFIX), "the body closes the way it should");
        prop_assert_eq!(
            wire.body.matches("\"role\":\"user\"").count(),
            1,
            "a prompt is one user message",
        );
        prop_assert!(
            !wire.body.chars().any(|character| character < ' '),
            "the body carries no raw character below space",
        );
        prop_assert!(
            request.contains(&format!("Content-Length: {}\r\n", wire.body.len())),
            "the length is the body's byte length",
        );
        prop_assert!(request.ends_with(&wire.body), "the body is the rest of the request");
        prop_assert_eq!(
            request.len() - wire.body.len(),
            request.find("\r\n\r\n").map_or(0, |at| at + 4),
            "the head is exactly what precedes the body",
        );

        let Some(content) = wire
            .body
            .strip_prefix(PREFIX)
            .and_then(|rest| rest.strip_suffix(SUFFIX))
        else {
            return Err(TestCaseError::fail("the body is not the shape it promises"));
        };
        let answer =
            format!("{{\"choices\":[{{\"message\":{{\"content\":\"{content}\"}}}}]}}");
        let mut provider = Provider::new(Canned(answer), config);
        let reply = match provider.complete(&support::prompt(&text)) {
            Ok(reply) => reply,
            Err(failure) => {
                return Err(TestCaseError::fail(format!(
                    "the answer was not read: {}",
                    failure.reason
                )));
            }
        };
        prop_assert_eq!(reply.text, text, "what went in is what comes back");
    }
}
