//! One `Provider` over a recorded transport: the wire it asks for and the reply it reads back.
//!
//! Nothing here touches a socket. The fake keeps every [`Wire`] it was handed, so a test can
//! assert the exact bytes of the request as well as the text of the answer.

mod support;

use std::cell::RefCell;
use std::error::Error as StdError;
use std::io;
use std::rc::Rc;

use provider::{Config, Error, MAX_BODY, Provider, Transport, Wire};
use runner::{Failure, Model, Reply};
use support::{MODEL, TestResult, into_failure, into_reply, prompt};

/// Every request a fake was asked to send, shared with the test that built it.
type Sent = Rc<RefCell<Vec<Wire>>>;

/// A transport that keeps every wire it was sent and answers with one canned result.
struct Fake {
    /// Every request this transport was asked to send.
    sent: Sent,
    /// The answer to the one call, taken by the call.
    answer: Option<Result<String, Error>>,
}

impl Fake {
    /// A fake that answers `body`.
    fn answering(body: &str) -> (Self, Sent) {
        Self::new(Ok(body.to_owned()))
    }

    /// A fake that fails the exchange with `error`.
    fn failing(error: Error) -> (Self, Sent) {
        Self::new(Err(error))
    }

    /// A fake with one canned result.
    fn new(answer: Result<String, Error>) -> (Self, Sent) {
        let sent = Sent::default();
        (
            Self {
                sent: Rc::clone(&sent),
                answer: Some(answer),
            },
            sent,
        )
    }
}

impl Transport for Fake {
    fn send(&mut self, wire: &Wire) -> Result<String, Error> {
        self.sent.borrow_mut().push(wire.clone());
        self.answer
            .take()
            .unwrap_or(Err(Error::Malformed("the fake was asked twice")))
    }
}

/// A provider over a fake answering `body`, and the record of what it was sent.
fn asking(body: &str) -> TestResult<(Provider<Fake>, Sent)> {
    let (fake, sent) = Fake::answering(body);
    Ok((Provider::new(fake, support::config(None)?), sent))
}

/// One completion of `body`, as the model call ended.
fn answer(body: &str) -> TestResult<Result<Reply, Failure>> {
    let (mut provider, _sent) = asking(body)?;
    Ok(provider.complete(&prompt("hi")))
}

/// One completion of `body` that has to succeed.
fn complete(body: &str) -> TestResult<String> {
    Ok(into_reply(answer(body)?)?.text)
}

/// One completion of `body` that has to fail.
fn refused(body: &str) -> TestResult<Failure> {
    into_failure(answer(body)?)
}

#[test]
fn a_normal_answer_comes_back_as_the_reply_text() -> TestResult {
    let body = r#"{"choices":[{"message":{"content":"hello"}}]}"#;
    assert_eq!(complete(body)?, "hello");
    Ok(())
}

#[test]
fn the_body_is_the_model_and_one_user_message() -> TestResult {
    let body = r#"{"choices":[{"message":{"content":"hello"}}]}"#;
    let (mut provider, sent) = asking(body)?;
    provider.complete(&prompt("say \"hi\"\nto Zoë \\ ok\tand byé"))?;
    let sent = sent.borrow();
    let wire = sent.first().ok_or("the fake was sent nothing")?;
    assert_eq!(
        wire.body,
        r#"{"model":"qwen","messages":[{"role":"user","content":"say \"hi\"\nto Zoë \\ ok\tand byé"}]}"#
    );
    assert_eq!(sent.len(), 1, "one call is one request");
    Ok(())
}

#[test]
fn every_control_character_is_escaped_and_nothing_else_is() -> TestResult {
    let config = support::config(None)?;
    for code in 0_u32..0x20 {
        let Some(control) = char::from_u32(code) else {
            continue;
        };
        let expected = match control {
            '\n' => "\\n".to_owned(),
            '\r' => "\\r".to_owned(),
            '\t' => "\\t".to_owned(),
            _ => format!("\\u{code:04x}"),
        };
        let body = config.wire(&control.to_string()).body;
        assert_eq!(
            body,
            format!(
                "{{\"model\":\"{MODEL}\",\"messages\":[{{\"role\":\"user\",\"content\":\"{expected}\"}}]}}"
            ),
            "the escape of {code:#04x}"
        );
    }
    let printable = config.wire("a b~\u{7f}é").body;
    assert!(
        printable.contains("a b~\u{7f}é"),
        "printable text is left alone: {printable}"
    );
    Ok(())
}

#[test]
fn the_wire_frames_the_body_with_the_head_it_declares() -> TestResult {
    let body = r#"{"choices":[{"message":{"content":"hello"}}]}"#;
    let (mut provider, sent) = asking(body)?;
    provider.complete(&prompt("hi"))?;
    let sent = sent.borrow();
    let wire = sent.first().ok_or("the fake was sent nothing")?;
    let request = wire.write();
    assert_eq!(
        request,
        format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: 127.0.0.1:8080\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            wire.body.len(),
            wire.body
        )
    );
    Ok(())
}

#[test]
fn a_key_becomes_one_authorization_header_and_only_when_it_is_there() -> TestResult {
    let keyless = support::config(None)?.wire("hi");
    assert!(
        !keyless
            .headers
            .iter()
            .any(|(name, _)| name == "Authorization"),
        "a keyless wire carries no Authorization: {:?}",
        keyless.headers
    );
    let keyed = support::config(Some("sk-secret"))?.wire("hi");
    let values: Vec<&str> = keyed
        .headers
        .iter()
        .map(|(_, value)| value.as_str())
        .collect();
    assert_eq!(values, ["application/json", "Bearer sk-secret"]);
    Ok(())
}

#[test]
fn a_config_prints_whether_it_holds_a_key_and_never_the_key() -> TestResult {
    let keyed = format!("{:?}", support::config(Some("sk-secret"))?);
    assert!(keyed.contains("key: some"), "the key state: {keyed}");
    assert!(!keyed.contains("sk-secret"), "the key leaked: {keyed}");
    assert!(
        keyed.contains(MODEL) && keyed.contains("127.0.0.1") && keyed.contains("8080"),
        "the target is printed: {keyed}"
    );
    assert!(keyed.contains("/v1/chat/completions"), "the path: {keyed}");
    let keyless = format!("{:?}", support::config(None)?);
    assert!(keyless.contains("key: none"), "the key state: {keyless}");
    Ok(())
}

#[test]
fn a_wire_prints_its_key_redacted_and_nothing_else() -> TestResult {
    let wire = support::config(Some("sk-secret"))?.wire("hi");
    let printed = format!("{wire:?}");
    assert!(!printed.contains("sk-secret"), "the key leaked: {printed}");
    assert!(
        printed.contains("<redacted>"),
        "the key is marked: {printed}"
    );
    assert!(
        printed.contains("application/json"),
        "an ordinary header is printed: {printed}"
    );
    assert!(
        printed.contains("127.0.0.1"),
        "the host is printed: {printed}"
    );
    Ok(())
}

#[test]
fn an_escape_is_read_as_the_character_it_names() -> TestResult {
    let body = r#"{"choices":[{"message":{"content":"\"\\\/\b\f\n\r\t\u00e9\u00E9"}}]}"#;
    assert_eq!(complete(body)?, "\"\\/\u{8}\u{c}\n\r\téé");
    let pair = r#"{"choices":[{"message":{"content":"a\ud83d\ude00b"}}]}"#;
    assert_eq!(complete(pair)?, "a\u{1f600}b");
    Ok(())
}

#[test]
fn a_usage_object_between_the_choices_is_skipped_structurally() -> TestResult {
    let body = r#"{"id":"x","usage":{"prompt":12,"ratio":-0.5e3,"tokens":[1,2.5,true,false,null],
        "nested":{"a":{"b":[]}},"empty":{}},"choices":[{"index":0,"message":{"role":"assistant",
        "content":"ok"},"finish_reason":"stop"}],"extra":{"deep":{"er":[[[{}]]]}}}"#;
    assert_eq!(complete(body)?, "ok");
    Ok(())
}

#[test]
fn a_body_without_a_reply_says_where_the_reply_should_have_been() -> TestResult {
    for body in [
        "{}",
        "{\"choices\":[]}",
        "{\"choices\":[{\"message\":{}}]}",
        "{\"choices\":[{}]}",
    ] {
        let failure = refused(body)?;
        assert!(
            failure.reason.contains("choices[0].message.content"),
            "the reason names the path: {} for {body}",
            failure.reason
        );
    }
    Ok(())
}

#[test]
fn a_reply_that_is_not_a_string_names_what_it_found() -> TestResult {
    for (value, what) in [
        ("5", "a number"),
        ("-1.5e2", "a number"),
        ("null", "null"),
        ("{}", "an object"),
        ("[]", "an array"),
        ("true", "a boolean"),
        ("false", "a boolean"),
        ("@", "unreadable"),
    ] {
        let body = format!("{{\"choices\":[{{\"message\":{{\"content\":{value}}}}}]}}");
        let failure = refused(&body)?;
        assert!(
            failure.reason.contains(what),
            "the reason names {what}: {} for {value}",
            failure.reason
        );
        assert!(
            failure.reason.contains("not a string"),
            "the reason says what it wanted: {}",
            failure.reason
        );
    }
    Ok(())
}

#[test]
fn the_first_of_two_replies_wins() -> TestResult {
    let later = r#"{"choices":[{"message":{"content":"first"}},{"message":{"content":"second"}}]}"#;
    assert_eq!(complete(later)?, "first");
    let twice = r#"{"choices":[{"message":{"content":"first"}}],
        "choices":[{"message":{"content":"second"}}]}"#;
    assert_eq!(complete(twice)?, "first");
    let field = r#"{"choices":[{"message":{"content":"a","content":"b"}}]}"#;
    assert_eq!(complete(field)?, "a");
    Ok(())
}

#[test]
fn an_unescaped_control_character_is_refused() -> TestResult {
    let body = "{\"choices\":[{\"message\":{\"content\":\"a\tb\"}}]}";
    let failure = refused(body)?;
    assert!(
        failure.reason.contains("control character"),
        "the reason says what broke: {}",
        failure.reason
    );
    Ok(())
}

#[test]
fn an_escape_that_is_not_a_character_is_refused() -> TestResult {
    for (body, detail) in [
        (
            r#"{"choices":[{"message":{"content":"\ud800"}}]}"#,
            "second half",
        ),
        (
            r#"{"choices":[{"message":{"content":"\udc00"}}]}"#,
            "not a character",
        ),
        (
            r#"{"choices":[{"message":{"content":"\ud83dx"}}]}"#,
            "second half",
        ),
        (r#"{"choices":[{"message":{"content":"\u00"}}]}"#, "not hex"),
        (
            r#"{"choices":[{"message":{"content":"\uzzzz"}}]}"#,
            "not hex",
        ),
        (
            r#"{"choices":[{"message":{"content":"\x"}}]}"#,
            "escapes what",
        ),
        (
            r#"{"choices":[{"message":{"content":"\#}"}}]}"#,
            "escapes what",
        ),
    ] {
        let failure = refused(body)?;
        assert!(
            failure.reason.contains(detail),
            "the reason says {detail}: {} for {body}",
            failure.reason
        );
    }
    Ok(())
}

#[test]
fn a_wrong_depth_is_an_error_and_not_a_panic() -> TestResult {
    for (body, detail) in [
        ("notjson", "an object is needed"),
        ("", "an object is needed"),
        ("[{\"choices\":[]}]", "an object is needed"),
        ("{\"choices\":{\"message\":{}}}", "an array is needed"),
        ("{\"a\" 1}", "colon"),
        ("{\"a\":1 \"b\":2}", "comma"),
        ("{\"choices\":[{\"message\":{\"content\":\"a\"}}]", "comma"),
        (
            "{\"choices\":[{\"message\":{\"content\":\"a\"}}]]}",
            "comma",
        ),
        ("{\"choices\":[{\"message\":{\"content\":\"a\"}}}", "comma"),
        (
            "{\"choices\":[{\"message\":{\"content\":\"a\"}}]} x",
            "after its value",
        ),
        ("{\"a\":@}", "does not use"),
        ("{\"a\":tru}", "does not use"),
        ("{\"a\":{\"b\"}}", "colon"),
        ("{\"a\":[1 2]}", "comma"),
    ] {
        let failure = refused(body)?;
        assert!(
            failure.reason.contains(detail),
            "the reason says {detail}: {} for {body:?}",
            failure.reason
        );
    }
    Ok(())
}

#[test]
fn a_body_that_nests_too_deeply_is_refused() -> TestResult {
    // The limit is written out rather than taken from the crate, so a change to it is a test
    // failure and not a silent change of contract.
    const DEPTH: usize = 64;
    let deepest = format!(
        "{{\"a\":{}{},\"choices\":[{{\"message\":{{\"content\":\"ok\"}}}}]}}",
        "[".repeat(DEPTH),
        "]".repeat(DEPTH)
    );
    assert_eq!(complete(&deepest)?, "ok", "the limit itself is allowed");
    let too_deep = format!(
        "{{\"a\":{}{},\"choices\":[{{\"message\":{{\"content\":\"ok\"}}}}]}}",
        "[".repeat(DEPTH + 1),
        "]".repeat(DEPTH + 1)
    );
    let body = format!("{{\"a\":{}{},\"b\":1}}", "[".repeat(200), "]".repeat(200));
    for body in [too_deep, body] {
        let failure = refused(&body)?;
        assert!(
            failure.reason.contains("nests too deeply"),
            "the reason says why: {}",
            failure.reason
        );
    }
    Ok(())
}

#[test]
fn every_error_kind_becomes_a_failure_that_says_what_happened() -> TestResult {
    let missing = io::Error::new(io::ErrorKind::NotFound, "no such address");
    let stalled = io::Error::new(io::ErrorKind::TimedOut, "the read timed out");
    for (error, said) in [
        (Error::Url, "not http://host"),
        (Error::Https, "plain http only"),
        (Error::Connect(missing), "no such address"),
        (Error::Io(stalled), "the read timed out"),
        (Error::Malformed("the head is short"), "the head is short"),
        (
            Error::Status {
                code: 500,
                body: "boom".to_owned(),
            },
            "500: boom",
        ),
        (Error::TooLarge { cap: MAX_BODY }, "1048576"),
        (Error::Json("a token is bare"), "a token is bare"),
        (Error::NoReply, "no choices[0].message.content"),
        (Error::NotText("a number"), "a number, not a string"),
    ] {
        let reason = error.to_string();
        assert!(
            reason.contains(said),
            "the reason says {said}: {reason} for {error:?}"
        );
        assert!(!reason.contains("sk-secret"), "no key in a reason");
        let (fake, _sent) = Fake::failing(error);
        let mut provider = Provider::new(fake, support::config(None)?);
        let failure = into_failure(provider.complete(&prompt("hi")))?;
        assert_eq!(failure.reason, reason, "the failure carries the reason");
    }
    Ok(())
}

#[test]
fn only_the_io_errors_carry_a_source() {
    let refused_here = io::Error::new(io::ErrorKind::ConnectionRefused, "refused");
    assert!(StdError::source(&Error::Connect(refused_here)).is_some());
    let stalled = io::Error::new(io::ErrorKind::TimedOut, "late");
    assert!(StdError::source(&Error::Io(stalled)).is_some());
    let status = Error::Status {
        code: 500,
        body: "boom".to_owned(),
    };
    for error in [
        Error::Url,
        Error::Https,
        Error::Malformed("detail"),
        Error::TooLarge { cap: MAX_BODY },
        Error::Json("detail"),
        Error::NoReply,
        Error::NotText("a number"),
        status,
    ] {
        assert!(
            StdError::source(&error).is_none(),
            "no source for {error:?}"
        );
    }
}

#[test]
fn a_url_names_a_default_port_and_path_or_its_own() -> TestResult {
    let plain = Config::new("http://models.example", MODEL, None)?;
    let wire = plain.wire("hi");
    assert_eq!((wire.host.as_str(), wire.port), ("models.example", 80));
    assert_eq!(wire.path, "/");
    let routed = Config::new("http://127.0.0.1:8080/v1/chat/completions", MODEL, None)?;
    let wire = routed.wire("hi");
    assert_eq!((wire.host.as_str(), wire.port), ("127.0.0.1", 8080));
    assert_eq!(wire.path, "/v1/chat/completions");
    let deeper = Config::new("http://h:1/a/b", MODEL, None)?;
    assert_eq!(deeper.wire("hi").path, "/a/b");
    Ok(())
}

#[test]
fn a_url_that_is_not_plain_http_is_refused() {
    for url in [
        "ftp://models.example",
        "models.example",
        "http://",
        "http://:8080/x",
        "http://models.example:notaport/x",
        "",
    ] {
        assert!(
            matches!(Config::new(url, MODEL, None), Err(Error::Url)),
            "{url:?} is not a url"
        );
    }
    assert!(
        matches!(
            Config::new("https://models.example/v1", MODEL, None),
            Err(Error::Https)
        ),
        "https is its own refusal"
    );
}
