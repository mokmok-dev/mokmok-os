//! One chat completion over plain HTTP/1.1, behind [`runner::Model`].
//!
//! [`Provider`] is a [`Model`], so it takes the place of a scripted answer in a
//! [`runner::Runner`] without the runner knowing anything changed. Three layers, each testable
//! on its own, mirroring `api` on the other side of the wire:
//!
//! | layer | what it owns |
//! | --- | --- |
//! | [`Config`] | the target, the model name, the key, and the [`Wire`] one prompt becomes |
//! | [`Transport`] | bytes on a socket: [`Tcp`] is the only one in this crate |
//! | [`Provider`] | the [`Model`] call: send the wire, read the reply text out, map the error |
//!
//! Everything above the transport is pure, so a test drives the whole provider over a
//! recorded wire and a canned body, and the socket layer is exercised separately against a
//! [`std::net::TcpListener`] the test owns.
//!
//! # The shape it speaks
//!
//! The OpenAI-compatible chat completion that local servers (llama.cpp, ollama, vLLM) and most
//! gateways speak:
//!
//! ```text
//! POST <path>
//! {"model":<model>,"messages":[{"role":"user","content":<prompt>}]}
//!
//! {"choices":[{"message":{"content":<reply>}}], ...}
//! ```
//!
//! The prompt goes in as one `user` message, verbatim, so a newline or a quote in it reaches
//! the model as the same byte it was in [`runner::Request::prompt`]. Only
//! `choices[0].message.content` is read; every other key, before or after it, is skipped
//! structurally.
//!
//! **Non-streaming only.** No `"stream": true` is sent and no server-sent events are read: the
//! answer is one JSON body, so a caller that turns streaming on at the provider gets the whole
//! body at once or [`Error::Json`], never a token stream.
//!
//! # What a caller supplies
//!
//! Wiring this into the binary is a separate task; nothing here reads the environment, opens a
//! file or starts a thread. A caller has to hand over four things:
//!
//! - a url, `http://host[:port][/path]`, where the path is the completion route and defaults
//!   to `/`. `http://127.0.0.1:8080/v1/chat/completions` is a whole one;
//! - the model name, as the server spells it, which goes into the body untouched;
//! - an optional bearer key, which becomes the `Authorization` header and appears nowhere else;
//! - a [`Duration`], which [`Tcp::new`] applies to connecting and to every read.
//!
//! The intended wiring is `MOKMOK_MODEL_URL` for the url, `MOKMOK_MODEL` for the name and
//! `MOKMOK_MODEL_KEY` for the key, read by `crates/mokmok` and passed to [`Config::new`]. The
//! key is never logged and never recorded: a [`runner::Failure`] carries the reason of an
//! [`Error`], and no [`Error`] holds a key.
//!
//! # No dependency on purpose
//!
//! The workspace carries no external crate at runtime, and this crate keeps it that way: the
//! JSON here is written and read by hand, the way [`std`] only, the way `api` writes its HTTP.
//! [`std::net::TcpStream`], [`std::fmt`] and a hand-written escape function are enough for one
//! request and one answer, and a JSON library would be the first crate to bring its own
//! transitive tree, its own advisories and its own opinion about how numbers parse.
//!
//! # Plain HTTP only, and why it is refused rather than downgraded
//!
//! [`Tcp`] speaks `http`, and an `https` url is [`Error::Https`]: this crate holds no TLS
//! implementation and will not pretend that an `https` url is served by a plain connection,
//! because that would send the key and the prompt in the clear while the caller believes they
//! are sealed. TLS terminates at a proxy (a local gateway, a sidecar, a load balancer) and the
//! url names the proxy: `https://models.example/v1` from the caller becomes
//! `http://127.0.0.1:8081/v1` here.
//!
//! # The timeout is not optional
//!
//! [`Tcp::new`] takes a [`Duration`] and applies it to the connect and to every read. A call
//! that hangs holds the api mutex, and the api mutex is the whole process: no request is
//! answered while a provider sits on a socket that never answers back. A timeout turns that
//! into one failed run with a reason, which is a delivery that comes back and a process that
//! keeps serving.
//!
//! # Two decisions the protocol left open
//!
//! - **A response without `Content-Length` is read to the end of the body**: the server says
//!   nothing about the length, so the close is the end of the answer. `Connection: close` is
//!   what this crate sends, so a well-behaved server closes, and a response that neither
//!   declares a length nor closes is stopped by the read timeout.
//! - **A reply that appears twice is the first one**: the walker keeps the value of the first
//!   `content` it finds and goes on parsing to the end of the body, so a duplicate is ignored
//!   rather than becoming a last-writer-wins surprise, and a body that is broken after the
//!   reply is still refused.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

use runner::{Failure, Model, Reply, Request};

/// Largest body this crate reads from a provider, in bytes.
///
/// One MiB is far more than a chat completion needs and far less than a process can afford to
/// buffer for a server that answers with a file by mistake. A declared `Content-Length` over
/// the cap is refused before a byte of the body is read, so the answer is quick.
pub const MAX_BODY: usize = 1024 * 1024;

/// Largest response head this crate reads, in bytes.
///
/// The same order as `api::MAX_HEAD`: a head that grows past it is a
/// server that is not answering, not a head this crate should buffer.
pub const MAX_HEAD: usize = 16 * 1024;

/// Bytes one read of a socket takes.
const READ_CHUNK: usize = 1024;

/// The blank line that ends a head.
const HEAD_END: &str = "\r\n\r\n";

/// The only protocol version this crate sends, and the prefix it accepts back.
const VERSION: &str = "HTTP/1.1";

/// The prefix every status line of a version this crate speaks starts with.
const VERSION_PREFIX: &str = "HTTP/1.";

/// The url scheme this crate speaks.
const HTTP: &str = "http://";

/// The url scheme this crate refuses, rather than serving it in the clear.
const HTTPS: &str = "https://";

/// The port a url without one names.
const DEFAULT_PORT: u16 = 80;

/// The path a url without one names.
const DEFAULT_PATH: &str = "/";

/// The header that declares a body length.
const CONTENT_LENGTH: &str = "content-length";

/// The header that declares the body's type.
const CONTENT_TYPE: &str = "Content-Type";

/// The value [`CONTENT_TYPE`] carries.
const JSON_TYPE: &str = "application/json";

/// The header that carries the key.
const AUTHORIZATION: &str = "Authorization";

/// What a redacted header value says instead of the value.
const REDACTED: &str = "<redacted>";

/// How much of a failed body a reason shows, in characters.
const SHOWN_BODY: usize = 200;

/// How deep a body may nest before it is refused.
///
/// The reader is recursive, and a body of nothing but `[` would otherwise recurse once per
/// byte. Sixty-four levels is more than any chat completion uses and shallow enough that no
/// answer can exhaust a thread's stack.
const MAX_DEPTH: usize = 64;

/// The lowercase hex digits a control character is spelled with.
const HEX: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
];

/// Where one completion goes and which model answers it.
///
/// The key lives here and nowhere else, so this is the one type whose [`fmt::Debug`] is written
/// by hand: it says `key: some` or `key: none` and never the key itself.
///
/// ```
/// use provider::Config;
///
/// # fn main() -> Result<(), Box<dyn std::error::Error>> {
/// let url = "http://127.0.0.1:8080/v1/chat/completions";
/// let config = Config::new(url, "qwen", Some("sk-secret".to_owned()))?;
/// let printed = format!("{config:?}");
/// assert!(printed.contains("key: some"));
/// assert!(!printed.contains("sk-secret"));
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct Config {
    /// The host the connection goes to.
    host: String,
    /// The port the connection goes to.
    port: u16,
    /// The path the request line names.
    path: String,
    /// The model name the body asks for.
    model: String,
    /// The bearer key, if the provider wants one.
    key: Option<String>,
}

impl fmt::Debug for Config {
    /// The target, the model and whether a key is set, and never the key.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let key = if self.key.is_some() { "some" } else { "none" };
        write!(
            f,
            "Config {{ host: {:?}, port: {}, path: {:?}, model: {:?}, key: {} }}",
            self.host, self.port, self.path, self.model, key
        )
    }
}

impl Config {
    /// A config that asks `model` at `url`, with `key` as the bearer token when it is `Some`.
    ///
    /// The url is `http://host[:port][/path]`: the port defaults to 80 and the path to `/`.
    /// An `https` url is refused; see the crate docs for why.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Https`] for an `https` url and [`Error::Url`] for anything else that
    /// is not `http://<host>[:<port>][/<path>]`.
    pub fn new(url: &str, model: &str, key: Option<String>) -> Result<Self, Error> {
        let Endpoint { host, port, path } = endpoint(url)?;
        Ok(Self {
            host,
            port,
            path,
            model: model.to_owned(),
            key,
        })
    }

    /// One request that asks this model to answer `prompt`.
    ///
    /// The prompt becomes the content of one `user` message, escaped by the only function in
    /// this crate that knows the JSON string rules. A key, when there is one, becomes the
    /// `Authorization` header; a caller that prints the wire gets [`REDACTED`] in its place,
    /// because [`Wire`] writes its own [`fmt::Debug`] too.
    #[must_use]
    pub fn wire(&self, prompt: &str) -> Wire {
        let mut headers = vec![(CONTENT_TYPE.to_owned(), JSON_TYPE.to_owned())];
        if let Some(key) = &self.key {
            headers.push((AUTHORIZATION.to_owned(), format!("Bearer {key}")));
        }
        Wire {
            host: self.host.clone(),
            port: self.port,
            path: self.path.clone(),
            headers,
            body: request_body(&self.model, prompt),
        }
    }
}

/// The host, the port and the path one url names.
struct Endpoint {
    /// The host, a name or an IPv4 address, without brackets.
    host: String,
    /// The port, or [`DEFAULT_PORT`].
    port: u16,
    /// The path, or [`DEFAULT_PATH`].
    path: String,
}

/// Split one url into the three things a request needs.
///
/// `https` is its own refusal rather than a downgrade, and a url that is neither scheme, has no
/// host, or has a port that is not a number, is [`Error::Url`]. An IPv6 literal is not
/// supported: the authority is split on its last colon, so `[::1]` would be read as a host.
fn endpoint(url: &str) -> Result<Endpoint, Error> {
    if url.starts_with(HTTPS) {
        return Err(Error::Https);
    }
    let rest = url.strip_prefix(HTTP).ok_or(Error::Url)?;
    let (authority, path) = match rest.split_once('/') {
        Some((authority, path)) => (authority, format!("/{path}")),
        None => (rest, DEFAULT_PATH.to_owned()),
    };
    let (host, port) = match authority.rsplit_once(':') {
        Some((host, port)) => (host, port.parse().map_err(|_| Error::Url)?),
        None => (authority, DEFAULT_PORT),
    };
    if host.is_empty() {
        return Err(Error::Url);
    }
    Ok(Endpoint {
        host: host.to_owned(),
        port,
        path,
    })
}

/// One request, as the bytes a socket carries.
///
/// The body is already JSON: [`Config::wire`] built it, and [`Wire::write`] frames it with the
/// head. Nothing here holds a key except the `Authorization` header, which is why [`fmt::Debug`]
/// is written by hand.
#[derive(Clone)]
pub struct Wire {
    /// The host the `Host` header names and the socket connects to.
    pub host: String,
    /// The port the `Host` header names and the socket connects to.
    pub port: u16,
    /// The path the request line names.
    pub path: String,
    /// The headers between `Host` and `Content-Length`.
    pub headers: Vec<(String, String)>,
    /// The request body, escaped JSON.
    pub body: String,
}

impl Wire {
    /// The bytes one request takes: the head, then the body, byte for byte.
    ///
    /// The head is `POST <path> HTTP/1.1`, the `Host` header with the port, the headers this
    /// wire carries, `Content-Length` in the body's byte length, `Connection: close`, and the
    /// blank line before the body. The body is [`Wire::body`], so the length always agrees with
    /// what follows it.
    #[must_use]
    pub fn write(&self) -> String {
        let mut request = format!(
            "POST {} {VERSION}\r\nHost: {}:{}\r\n",
            self.path, self.host, self.port
        );
        for (name, value) in &self.headers {
            request.push_str(name);
            request.push_str(": ");
            request.push_str(value);
            request.push_str("\r\n");
        }
        request.push_str("Content-Length: ");
        request.push_str(&self.body.len().to_string());
        request.push_str("\r\nConnection: close\r\n\r\n");
        request.push_str(&self.body);
        request
    }
}

impl fmt::Debug for Wire {
    /// The request, with every `Authorization` value redacted.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let headers: Vec<(&String, &str)> = self
            .headers
            .iter()
            .map(|(name, value)| (name, shown(name, value)))
            .collect();
        write!(
            f,
            "Wire {{ host: {:?}, port: {}, path: {:?}, headers: {headers:?}, body: {:?} }}",
            self.host, self.port, self.path, self.body
        )
    }
}

/// `value` when `name` is a header that may be printed, and [`REDACTED`] when it may not.
const fn shown<'a>(name: &str, value: &'a str) -> &'a str {
    if name.eq_ignore_ascii_case(AUTHORIZATION) {
        REDACTED
    } else {
        value
    }
}

/// The body of one request: the model, and the prompt as one `user` message.
fn request_body(model: &str, prompt: &str) -> String {
    format!(
        "{{\"model\":{},\"messages\":[{{\"role\":\"user\",\"content\":{}}}]}}",
        quoted(model),
        quoted(prompt)
    )
}

/// `text` as a JSON string literal.
fn quoted(text: &str) -> String {
    format!("\"{}\"", escape(text))
}

/// `text` escaped for a JSON string body.
///
/// This is the only place in the crate that knows how a JSON string is written: `"` and `\`
/// take their short forms, a newline, a return and a tab take theirs, and every other character
/// below `0x20` becomes `\u00XX`. Everything else is passed through, which keeps non-ASCII text
/// exactly as the caller wrote it.
fn escape(text: &str) -> String {
    let mut escaped = String::with_capacity(text.len());
    for character in text.chars() {
        match character {
            '"' => escaped.push_str("\\\""),
            '\\' => escaped.push_str("\\\\"),
            '\n' => escaped.push_str("\\n"),
            '\r' => escaped.push_str("\\r"),
            '\t' => escaped.push_str("\\t"),
            control if control < ' ' => {
                let code = control as usize;
                escaped.push_str("\\u00");
                escaped.push(HEX[code / HEX.len()]);
                escaped.push(HEX[code % HEX.len()]);
            }
            plain => escaped.push(plain),
        }
    }
    escaped
}

/// Where a request goes, as one function a caller can swap for a test.
pub trait Transport {
    /// Send one request and answer with the response body.
    ///
    /// The body is what the socket said after the head, not the head: the transport owns the
    /// exchange, and the reply text is [`Provider`]'s business.
    ///
    /// # Errors
    ///
    /// Every failure of the exchange, as one [`Error`]: a socket that cannot be reached, an
    /// exchange that stalls, a response that is not HTTP, or a status that is not `2xx`.
    fn send(&mut self, wire: &Wire) -> Result<String, Error>;
}

/// A [`Transport`] over one `TcpStream`, with a deadline on every wait.
///
/// The timeout covers connecting and reading. It is not optional: see the crate docs for what a
/// call that hangs costs the process.
#[derive(Debug)]
pub struct Tcp {
    /// The host to connect to.
    host: String,
    /// The port to connect to.
    port: u16,
    /// The deadline on connecting and on every read.
    timeout: Duration,
}

impl Tcp {
    /// A transport that reaches `url` and gives up after `timeout`.
    ///
    /// The url is `http://host[:port][/path]`; the path is read and set aside, because a path
    /// belongs to the [`Wire`] and not to the connection.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Https`] for an `https` url and [`Error::Url`] for anything else that
    /// is not `http://<host>[:<port>][/<path>]`.
    pub fn new(url: &str, timeout: Duration) -> Result<Self, Error> {
        let Endpoint { host, port, .. } = endpoint(url)?;
        Ok(Self {
            host,
            port,
            timeout,
        })
    }
}

impl Transport for Tcp {
    /// Open a connection, write the request, and read the response body.
    ///
    /// Both the connect and the read carry [`Tcp::timeout`], and a write carries it too, so no
    /// wait in this exchange is unbounded.
    fn send(&mut self, wire: &Wire) -> Result<String, Error> {
        let mut stream = self.open()?;
        stream
            .write_all(wire.write().as_bytes())
            .map_err(Error::Io)?;
        read_response(&mut stream)
    }
}

impl Tcp {
    /// A connection to this transport's host and port, with the timeout applied.
    fn open(&self) -> Result<TcpStream, Error> {
        let address = (self.host.as_str(), self.port)
            .to_socket_addrs()
            .map_err(Error::Connect)?
            .next()
            .ok_or(Error::Url)?;
        let stream = TcpStream::connect_timeout(&address, self.timeout).map_err(Error::Connect)?;
        stream
            .set_read_timeout(Some(self.timeout))
            .map_err(Error::Io)?;
        stream
            .set_write_timeout(Some(self.timeout))
            .map_err(Error::Io)?;
        Ok(stream)
    }
}

/// The body of the response one stream carries.
fn read_response(stream: &mut TcpStream) -> Result<String, Error> {
    let (head, rest) = read_head(stream)?;
    let code = status_code(&head)?;
    let body = read_body(stream, &head, rest)?;
    let text =
        String::from_utf8(body).map_err(|_| Error::Malformed("the response body is not utf-8"))?;
    if (200..300).contains(&code) {
        return Ok(text);
    }
    Err(Error::Status {
        code,
        body: shortened(&text),
    })
}

/// The head of a response and the body bytes that arrived with it.
///
/// The head ends at the first blank line and is capped at [`MAX_HEAD`]; anything the same read
/// brought past the blank line is handed back with it, so a body is never dropped.
fn read_head(stream: &mut TcpStream) -> Result<(String, Vec<u8>), Error> {
    let mut raw: Vec<u8> = Vec::with_capacity(READ_CHUNK);
    let mut chunk = [0_u8; READ_CHUNK];
    let end = loop {
        if let Some(end) = find(&raw, HEAD_END.as_bytes()) {
            break end;
        }
        if raw.len() > MAX_HEAD {
            return Err(Error::TooLarge { cap: MAX_HEAD });
        }
        let read = stream.read(&mut chunk).map_err(Error::Io)?;
        if read == 0 {
            return Err(Error::Malformed(
                "the response ends before its head is complete",
            ));
        }
        raw.extend_from_slice(&chunk[..read]);
    };
    let head = std::str::from_utf8(raw.get(..end).unwrap_or_default())
        .map_err(|_| Error::Malformed("the response head is not utf-8"))?;
    let rest = raw.get(end + HEAD_END.len()..).unwrap_or_default().to_vec();
    Ok((head.to_owned(), rest))
}

/// The status code of a response head.
///
/// Version, code and reason are read as three space-separated words: only the code is used, and
/// a head that is not `HTTP/1.x <code> ...` is refused.
fn status_code(head: &str) -> Result<u16, Error> {
    let line = head.split("\r\n").next().unwrap_or_default();
    let mut parts = line.split(' ');
    let version = parts.next().unwrap_or_default();
    if !version.starts_with(VERSION_PREFIX) {
        return Err(Error::Malformed(
            "the status line does not start with HTTP/1.x",
        ));
    }
    let code = parts
        .next()
        .ok_or(Error::Malformed("the status line carries no code"))?;
    code.parse()
        .map_err(|_| Error::Malformed("the status line code is not a number"))
}

/// The body length the head declares, if it declares one.
///
/// A header name is matched without regard to case. Two `Content-Length` headers are not
/// refused: the first one wins, which is the same rule a duplicate reply field follows.
fn content_length(head: &str) -> Result<Option<usize>, Error> {
    for line in head.split("\r\n").skip(1) {
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case(CONTENT_LENGTH) {
            continue;
        }
        let length = value
            .trim()
            .parse()
            .map_err(|_| Error::Malformed("the Content-Length is not a number"))?;
        return Ok(Some(length));
    }
    Ok(None)
}

/// The body of a response, read to the length the head declares or, without one, to the close.
///
/// A declared length is read exactly: the bytes that arrived with the head count, a body that
/// ends before its length is [`Error::Malformed`], and anything the server sends past it is
/// dropped. Without a length the close is the end of the body. Either way the body is capped at
/// [`MAX_BODY`], and a declared length over the cap is refused before it is read.
fn read_body(stream: &mut TcpStream, head: &str, mut body: Vec<u8>) -> Result<Vec<u8>, Error> {
    if let Some(length) = content_length(head)? {
        if length > MAX_BODY {
            return Err(Error::TooLarge { cap: MAX_BODY });
        }
        let arrived = body.len().min(length);
        body.truncate(arrived);
        body.resize(length, 0);
        stream.read_exact(&mut body[arrived..]).map_err(ended)?;
    } else {
        let budget = (MAX_BODY + 1).saturating_sub(body.len());
        let mut rest = Read::by_ref(stream).take(budget as u64);
        rest.read_to_end(&mut body).map_err(Error::Io)?;
        if body.len() > MAX_BODY {
            return Err(Error::TooLarge { cap: MAX_BODY });
        }
    }
    Ok(body)
}

/// What a socket that stops in the middle of a body reads as.
fn ended(error: io::Error) -> Error {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        Error::Malformed("the response body ends before its Content-Length")
    } else {
        Error::Io(error)
    }
}

/// Where `needle` first appears in `haystack`.
fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// The first [`SHOWN_BODY`] characters of a failed body.
///
/// A provider that answers `500` with a stack trace would otherwise put the whole trace in a
/// [`runner::Failure`], and from there in an event.
fn shortened(body: &str) -> String {
    body.chars().take(SHOWN_BODY).collect()
}

/// A [`Model`] over one [`Transport`].
///
/// It builds the request from [`Config`], hands it to the transport, and reads the reply text
/// out of the body, so the only thing a runner sees is [`Reply`] or [`Failure`].
#[derive(Debug)]
pub struct Provider<T> {
    /// Where the bytes go.
    transport: T,
    /// What the request asks, and with which key.
    config: Config,
}

impl<T: Transport> Provider<T> {
    /// A provider that sends through `transport` and asks the model `config` names.
    #[must_use]
    pub const fn new(transport: T, config: Config) -> Self {
        Self { transport, config }
    }
}

impl<T: Transport> Model for Provider<T> {
    /// Ask the model once and answer with the reply text.
    ///
    /// The failure reason is the [`Error`]'s [`fmt::Display`], which names the code, the detail
    /// or the reason the exchange failed, and which never carries the key: the key lives in the
    /// `Authorization` header, and no [`Error`] is built from a header.
    fn complete(&mut self, request: &Request) -> Result<Reply, Failure> {
        let wire = self.config.wire(&request.prompt);
        let body = self
            .transport
            .send(&wire)
            .map_err(|error| failure(&error))?;
        let text = reply(&body).map_err(|error| failure(&error))?;
        Ok(Reply { text })
    }
}

/// One error as the reason of a failed run.
fn failure(error: &Error) -> Failure {
    Failure {
        reason: error.to_string(),
    }
}

/// The reply text of one completion body.
///
/// The walker looks for `choices[0].message.content` and keeps parsing after it, so the whole
/// body has to be one well-formed JSON value. The first `content` wins: see the crate docs.
fn reply(body: &str) -> Result<String, Error> {
    let mut reader = Reader::new(body);
    let found = reader.walk(&REPLY, 0)?;
    reader.skip_space();
    if reader.peek().is_some() {
        return Err(Error::Json("the body carries text after its value"));
    }
    found.ok_or(Error::NoReply)
}

/// The path from the root of a completion body to its reply text.
const REPLY: [Step<'_>; 4] = [
    Step::Key("choices"),
    Step::Index(0),
    Step::Key("message"),
    Step::Key("content"),
];

/// One step of the way down a body.
#[derive(Clone, Copy)]
enum Step<'a> {
    /// A member of an object, by name.
    Key(&'a str),
    /// An element of an array, by position from zero.
    Index(usize),
}

/// A position in a body, and the handful of moves a completion needs.
struct Reader<'a> {
    /// The whole body.
    text: &'a str,
    /// How far into it, in bytes, the reader stands.
    at: usize,
}

impl<'a> Reader<'a> {
    /// A reader at the start of `text`.
    const fn new(text: &'a str) -> Self {
        Self { text, at: 0 }
    }

    /// What is left to read.
    fn rest(&self) -> &'a str {
        self.text.get(self.at..).unwrap_or_default()
    }

    /// The character the reader stands on.
    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    /// Move past the character the reader stands on.
    fn bump(&mut self) {
        if let Some(character) = self.peek() {
            self.at += character.len_utf8();
        }
    }

    /// Move past `wanted`, and say whether it was there.
    fn take(&mut self, wanted: char) -> bool {
        if self.peek() != Some(wanted) {
            return false;
        }
        self.bump();
        true
    }

    /// Move past `wanted`, or say why it was not there.
    fn expect(&mut self, wanted: char, why: &'static str) -> Result<(), Error> {
        if self.take(wanted) {
            return Ok(());
        }
        Err(Error::Json(why))
    }

    /// Move past the whitespace JSON allows between values.
    fn skip_space(&mut self) {
        while let Some(character) = self.peek() {
            if !matches!(character, ' ' | '\t' | '\n' | '\r') {
                return;
            }
            self.bump();
        }
    }

    /// Walk `path` from where the reader stands, and answer with the text it leads to.
    ///
    /// Every value the path does not name is skipped structurally, so unknown keys before the
    /// answer cost nothing but time. A path that leads nowhere answers `None`; a path that
    /// leads to a value that is not a string is [`Error::NotText`].
    fn walk(&mut self, path: &[Step<'_>], depth: usize) -> Result<Option<String>, Error> {
        let Some((step, rest)) = path.split_first() else {
            return self.text_value().map(Some);
        };
        match *step {
            Step::Key(name) => {
                self.skip_space();
                self.expect('{', "a value is not an object where an object is needed")?;
                let mut found: Option<String> = None;
                let mut first = true;
                loop {
                    self.skip_space();
                    if self.take('}') {
                        return Ok(found);
                    }
                    if !first {
                        self.expect(',', "two members are not separated by a comma")?;
                        self.skip_space();
                    }
                    first = false;
                    let key = self.text()?;
                    self.skip_space();
                    self.expect(':', "a member name is not followed by a colon")?;
                    if key == *name {
                        let value = self.walk(rest, depth)?;
                        found = found.or(value);
                    } else {
                        self.skip_value(depth)?;
                    }
                }
            }
            Step::Index(index) => {
                self.skip_space();
                self.expect('[', "a value is not an array where an array is needed")?;
                let mut found: Option<String> = None;
                let mut at = 0;
                loop {
                    self.skip_space();
                    if self.take(']') {
                        return Ok(found);
                    }
                    if at > 0 {
                        self.expect(',', "two elements are not separated by a comma")?;
                    }
                    let value = if at == index {
                        self.walk(rest, depth)?
                    } else {
                        self.skip_value(depth)?;
                        None
                    };
                    found = found.or(value);
                    at += 1;
                }
            }
        }
    }

    /// The string the reader stands on, which is what a reply is.
    fn text_value(&mut self) -> Result<String, Error> {
        self.skip_space();
        let Some(character) = self.peek() else {
            return Err(Error::Json("the body ends where the reply should be"));
        };
        if character == '"' {
            return self.text();
        }
        Err(Error::NotText(kind(character)))
    }

    /// One string literal, starting at its opening quote.
    ///
    /// An unescaped character below `0x20` is refused rather than copied: a control character
    /// in a string is not JSON, and a reader that passed it through would hide a broken body.
    fn text(&mut self) -> Result<String, Error> {
        self.expect('"', "a string does not start with a quote")?;
        let mut text = String::new();
        loop {
            let Some(character) = self.peek() else {
                return Err(Error::Json("a string is not closed"));
            };
            self.bump();
            match character {
                '"' => return Ok(text),
                '\\' => text.push(self.escaped()?),
                control if control < ' ' => {
                    return Err(Error::Json(
                        "a string carries an unescaped control character",
                    ));
                }
                plain => text.push(plain),
            }
        }
    }

    /// The character one backslash escape stands for, the backslash already read.
    fn escaped(&mut self) -> Result<char, Error> {
        let Some(character) = self.peek() else {
            return Err(Error::Json("a string ends in the middle of an escape"));
        };
        self.bump();
        let plain = match character {
            '"' => '"',
            '\\' => '\\',
            '/' => '/',
            'b' => '\u{8}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            'u' => return self.unicode(),
            _ => return Err(Error::Json("a backslash escapes what JSON does not")),
        };
        Ok(plain)
    }

    /// The character one `\u` escape stands for, the `u` already read.
    ///
    /// A high surrogate is only complete with the low surrogate that follows it as another
    /// escape, and a lone low surrogate is not a character at all, so both are refused.
    fn unicode(&mut self) -> Result<char, Error> {
        let high = self.hex4()?;
        let code = if (0xD800..=0xDBFF).contains(&high) {
            self.expect('\\', "a surrogate pair is not followed by its second half")?;
            self.expect('u', "a surrogate pair is not followed by its second half")?;
            let low = self.hex4()?;
            if !(0xDC00..=0xDFFF).contains(&low) {
                return Err(Error::Json("a surrogate pair has no second half"));
            }
            ((high - 0xD800) << 10) + (low - 0xDC00) + 0x10000
        } else {
            high
        };
        char::from_u32(code).ok_or(Error::Json("an escape is not a character"))
    }

    /// The four hexadecimal digits of one escape.
    fn hex4(&mut self) -> Result<u32, Error> {
        let mut code = 0;
        for _ in 0..4 {
            let Some(character) = self.peek() else {
                return Err(Error::Json("an escape is too short"));
            };
            let Some(digit) = character.to_digit(16) else {
                return Err(Error::Json("an escape carries a digit that is not hex"));
            };
            code = code * 16 + digit;
            self.bump();
        }
        Ok(code)
    }

    /// Step over one whole value, whatever it is.
    ///
    /// The containers are walked member by member so a wrong `{`, `[`, `]` or `}` is an error
    /// where it happens rather than a panic, and so nesting deeper than [`MAX_DEPTH`] is
    /// refused before it reaches the stack.
    fn skip_value(&mut self, depth: usize) -> Result<(), Error> {
        self.skip_space();
        let Some(character) = self.peek() else {
            return Err(Error::Json("the body ends where a value should start"));
        };
        let inner = depth + 1;
        if inner > MAX_DEPTH {
            return Err(Error::Json("the body nests too deeply"));
        }
        match character {
            '"' => self.text().map(|_| ()),
            '{' => self.skip_object(inner),
            '[' => self.skip_array(inner),
            't' => self.literal("true"),
            'f' => self.literal("false"),
            'n' => self.literal("null"),
            '-' | '0'..='9' => self.number(),
            _ => Err(Error::Json("a value starts with what JSON does not use")),
        }
    }

    /// Step over one whole object.
    fn skip_object(&mut self, depth: usize) -> Result<(), Error> {
        self.expect('{', "a value is not an object where an object is needed")?;
        let mut first = true;
        loop {
            self.skip_space();
            if self.take('}') {
                return Ok(());
            }
            if !first {
                self.expect(',', "two members are not separated by a comma")?;
                self.skip_space();
            }
            first = false;
            self.text()?;
            self.skip_space();
            self.expect(':', "a member name is not followed by a colon")?;
            self.skip_value(depth)?;
        }
    }

    /// Step over one whole array.
    fn skip_array(&mut self, depth: usize) -> Result<(), Error> {
        self.expect('[', "a value is not an array where an array is needed")?;
        let mut first = true;
        loop {
            self.skip_space();
            if self.take(']') {
                return Ok(());
            }
            if !first {
                self.expect(',', "two elements are not separated by a comma")?;
            }
            first = false;
            self.skip_value(depth)?;
        }
    }

    /// Step over one whole word: `true`, `false` or `null`.
    fn literal(&mut self, word: &'static str) -> Result<(), Error> {
        if !self.rest().starts_with(word) {
            return Err(Error::Json("a value starts with a word JSON does not use"));
        }
        self.at += word.len();
        Ok(())
    }

    /// Step over one whole number.
    ///
    /// The digits are taken as they come rather than validated against the grammar: a body that
    /// spells a number oddly is still a number to skip, and a body that spells something else
    /// fails at the character after it.
    fn number(&mut self) -> Result<(), Error> {
        let start = self.at;
        while let Some(character) = self.peek() {
            if !matches!(character, '-' | '+' | '.' | 'e' | 'E' | '0'..='9') {
                break;
            }
            self.bump();
        }
        if self.at == start {
            return Err(Error::Json("a number carries no digits"));
        }
        Ok(())
    }
}

/// What a value that starts with `character` is, in the words a failure reason uses.
const fn kind(character: char) -> &'static str {
    match character {
        '{' => "an object",
        '[' => "an array",
        'n' => "null",
        't' | 'f' => "a boolean",
        '-' | '0'..='9' => "a number",
        _ => "unreadable",
    }
}

/// Everything one completion can fail with.
///
/// Every variant is reachable from a real answer, and none of them carries a key: a reason built
/// from this is recorded as the payload of a `failed` event, so it is a value the database and
/// every later reader sees.
#[derive(Debug)]
pub enum Error {
    /// The url is not `http://host[:port][/path]`.
    Url,
    /// The url is `https`, which this crate does not speak and will not serve in the clear.
    Https,
    /// No connection could be made.
    Connect(std::io::Error),
    /// Reading or writing the exchange failed, including a wait that ran out of time.
    Io(std::io::Error),
    /// The response is not HTTP this crate can read, with the detail that says where.
    Malformed(&'static str),
    /// The provider answered a status that is not `2xx`, with the code and the start of its body.
    Status {
        /// The status code the provider answered.
        code: u16,
        /// The first [`SHOWN_BODY`] characters of what it said with it.
        body: String,
    },
    /// The response is larger than the cap, which is the number here.
    TooLarge {
        /// The cap that was passed, [`MAX_BODY`] or [`MAX_HEAD`].
        cap: usize,
    },
    /// The response body is not JSON, with the detail that says where.
    Json(&'static str),
    /// The body carries no `choices[0].message.content`.
    NoReply,
    /// The reply is there but is not a string, with the kind of value it is.
    NotText(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Url => f.write_str("the url is not http://host[:port][/path]"),
            Self::Https => f.write_str(
                "the url is https and this client speaks plain http only: terminate tls at a proxy and point the url at it",
            ),
            Self::Connect(error) => write!(f, "the connection failed: {error}"),
            Self::Io(error) => write!(f, "the exchange failed: {error}"),
            Self::Malformed(detail) => write!(f, "the response is malformed: {detail}"),
            Self::Status { code, body } => write!(f, "the provider answered {code}: {body}"),
            Self::TooLarge { cap } => write!(f, "the response is larger than {cap} bytes"),
            Self::Json(detail) => write!(f, "the body is not json: {detail}"),
            Self::NoReply => f.write_str("the body carries no choices[0].message.content"),
            Self::NotText(found) => write!(f, "the reply content is {found}, not a string"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Connect(error) | Self::Io(error) => Some(error),
            _ => None,
        }
    }
}
