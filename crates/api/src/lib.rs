//! A hand-written HTTP entry point over the leased outbox.
//!
//! Three layers, each testable on its own: [`parse`] turns one raw request into a
//! [`Request`], [`render`] turns a [`Response`] back into bytes, and [`Api::handle`] answers a
//! request against the outbox and the run store. [`serve`] only moves bytes between a socket
//! and those three, so a test drives the whole entry point over a real `TcpStream` without
//! mocking anything.
//!
//! # One api, more than one caller
//!
//! [`Shared`] is the handle a caller holds: one [`Api`] behind one lock. The http loop answers
//! a request through it, and a caller outside the loop, such as a sweeper thread, runs a sweep
//! through it. Both go through the same lock, so an answer and a sweep never interleave, and
//! one process stays the only writer to the database.
//!
//! # The protocol on purpose
//!
//! One request per connection: the server reads one request, writes one response and closes,
//! and says `Connection: close`. There is no keep-alive, no chunked encoding, and no
//! `Content-Type` check on the way in. A request is a `\r\n`-terminated head of at most
//! [`MAX_HEAD`] bytes, followed by the body `Content-Length` declares; bytes past the body are
//! ignored, so a prompt round-trips byte for byte.
//!
//! # Order when a delivery is created
//!
//! `POST /deliveries` records the prompt in `run/<id>` and only then enqueues the delivery. A
//! crash between the two leaves a run stream nobody executes and nobody pays for. The reverse
//! order would execute a delivery whose prompt was never recorded, which the runner can only
//! fail.
//!
//! # Routes
//!
//! | route | answer |
//! | --- | --- |
//! | `GET /health` | `{"status":"ok"}` |
//! | `POST /deliveries` | `201` and `{"delivery":<id>}` |
//! | `GET /deliveries` | `{"deliveries":[...]}`, ascending |
//! | `GET /deliveries/<id>` | the phase, the attempts and the run history |
//! | `POST /deliveries/<id>/cancel` | the same state, or `409` when the outbox refuses |
//! | `POST /work` | `worker.sweep(now)`, one step per delivery |
//!
//! A route called with the wrong method answers `405` and names the method it takes. Any other
//! path is `404`. Every string that reaches a body is escaped by [`quoted`], and every store
//! failure becomes `500` with the error's own words, so no half-written answer is ever sent.

use std::fmt;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;

use eventstore::StoredEvent;
use outbox::Slot;
use runner::{Model, Request as ModelRequest, Runner};
use session::SessionPhase;
use worker::{Step, Worker};

/// Largest head a request may carry, and largest request the server buffers.
pub const MAX_HEAD: usize = 16 * 1024;

/// Bytes one read of a connection takes, so a request is read in at most
/// [`MAX_HEAD`] of them.
const READ_CHUNK: usize = 1024;

/// The blank line that ends a head.
const HEAD_END: &str = "\r\n\r\n";

/// The only protocol version this server speaks.
const VERSION: &str = "HTTP/1.1";

/// The header that declares a body length.
const CONTENT_LENGTH: &str = "content-length";

/// The body of the health route.
const HEALTH_BODY: &str = "{\"status\":\"ok\"}";

/// The path of the health route.
const HEALTH: &str = "/health";

/// The path that lists and creates deliveries.
const DELIVERIES: &str = "/deliveries";

/// The path that runs one sweep.
const WORK: &str = "/work";

/// Prefix of a path that names one delivery.
const DELIVERY_PREFIX: &str = "/deliveries/";

/// Suffix of the path that cancels one delivery.
const CANCEL: &str = "/cancel";

/// How a request names what it wants done.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Method {
    /// Read something.
    Get,
    /// Write something.
    Post,
}

impl Method {
    /// The method as a request line and an `Allow` body spell it.
    const fn name(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
        }
    }
}

/// Why a request could not be read.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ParseError {
    /// The head is missing, so more bytes may still finish it.
    Incomplete,
    /// The head is larger than [`MAX_HEAD`].
    HeadTooLarge,
    /// The request line is not `METHOD SP PATH SP HTTP/1.1`.
    RequestLine,
    /// The method is neither `GET` nor `POST`.
    Method,
    /// A header line is malformed, or `Content-Length` is declared twice.
    Header,
}

/// One parsed request: what to do, where, and the body it carried.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Request {
    /// The method the client asked with.
    pub method: Method,
    /// The path, with any query string removed.
    pub path: String,
    /// The body, exactly as it arrived.
    pub body: String,
}

/// Parse one whole request: the head and the body it declares.
///
/// The head ends at the first blank line and is capped at [`MAX_HEAD`] bytes. Only `GET` and
/// `POST` parse; any other method is [`ParseError::Method`]. A `Content-Length` header, matched
/// without regard to case, sets the body length, and a body shorter than that is
/// [`ParseError::Incomplete`], which is also the answer while the head is still arriving. Bytes
/// past the declared body are ignored. The query string is dropped from [`Request::path`], so
/// routing never sees it.
///
/// # Errors
///
/// Any input that is not one whole, well-formed request is a [`ParseError`]. No input, however
/// broken, panics.
pub fn parse(raw: &str) -> Result<Request, ParseError> {
    let Some((head, rest)) = raw.split_once(HEAD_END) else {
        return Err(if raw.len() > MAX_HEAD {
            ParseError::HeadTooLarge
        } else {
            ParseError::Incomplete
        });
    };
    if head.len() > MAX_HEAD {
        return Err(ParseError::HeadTooLarge);
    }
    let mut lines = head.split("\r\n");
    let line = lines.next().ok_or(ParseError::RequestLine)?;
    let (method, path) = request_line(line)?;
    let length = content_length(lines)?;
    let body = rest.get(..length).ok_or(ParseError::Incomplete)?;
    Ok(Request {
        method,
        path,
        body: body.to_owned(),
    })
}

/// The method and path of a request line.
fn request_line(line: &str) -> Result<(Method, String), ParseError> {
    let mut parts = line.split(' ');
    let method = parts.next().ok_or(ParseError::RequestLine)?;
    let path = parts.next().ok_or(ParseError::RequestLine)?;
    let version = parts.next().ok_or(ParseError::RequestLine)?;
    if parts.next().is_some() || version != VERSION {
        return Err(ParseError::RequestLine);
    }
    let method = match method {
        "GET" => Method::Get,
        "POST" => Method::Post,
        _ => return Err(ParseError::Method),
    };
    Ok((method, path_of(path)?))
}

/// The routing path of a request target, without its query string.
fn path_of(target: &str) -> Result<String, ParseError> {
    let path = match target.split_once('?') {
        Some((path, _query)) => path,
        None => target,
    };
    if path.is_empty() {
        return Err(ParseError::RequestLine);
    }
    Ok(path.to_owned())
}

/// The body length the headers declare, if they declare one.
fn content_length<'a>(headers: impl Iterator<Item = &'a str>) -> Result<usize, ParseError> {
    let mut length: Option<usize> = None;
    for line in headers {
        let (name, value) = line.split_once(':').ok_or(ParseError::Header)?;
        if !name.eq_ignore_ascii_case(CONTENT_LENGTH) {
            continue;
        }
        if length.is_some() {
            return Err(ParseError::Header);
        }
        length = Some(value.trim().parse().map_err(|_| ParseError::Header)?);
    }
    Ok(length.unwrap_or(0))
}

/// How a response starts and how a client reads it.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum Status {
    /// `200 OK`.
    Ok,
    /// `201 Created`.
    Created,
    /// `400 Bad Request`.
    BadRequest,
    /// `404 Not Found`.
    NotFound,
    /// `405 Method Not Allowed`.
    MethodNotAllowed,
    /// `409 Conflict`.
    Conflict,
    /// `500 Internal Server Error`.
    Internal,
}

impl Status {
    /// The status line's text.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "200 OK",
            Self::Created => "201 Created",
            Self::BadRequest => "400 Bad Request",
            Self::NotFound => "404 Not Found",
            Self::MethodNotAllowed => "405 Method Not Allowed",
            Self::Conflict => "409 Conflict",
            Self::Internal => "500 Internal Server Error",
        }
    }
}

/// One response: how it starts and the JSON it carries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Response {
    /// The status the client reads first.
    pub status: Status,
    /// The body, already rendered as JSON.
    pub body: String,
}

/// Render one response as the bytes a client reads.
///
/// The status line comes first, then `Content-Length` in bytes, then the JSON content type,
/// then `Connection: close`, a blank line and the body.
#[must_use]
pub fn render(response: &Response) -> String {
    format!(
        "HTTP/1.1 {}\r\nContent-Length: {}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n{}",
        response.status.as_str(),
        response.body.len(),
        response.body
    )
}

/// `text` as a JSON string literal, every character that needs escaping escaped.
///
/// This is the only encoder: `"` and `\` take their short forms, a newline, a return and a tab
/// take theirs, and every other character below `0x20` becomes `\u00XX`.
fn quoted(text: &str) -> String {
    format!("\"{}\"", escape(text))
}

/// The lowercase hex digits a control character is spelled with.
const HEX: [char; 16] = [
    '0', '1', '2', '3', '4', '5', '6', '7', '8', '9', 'a', 'b', 'c', 'd', 'e', 'f',
];

/// Escape `text` for a JSON string body.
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

/// The wire name of a session phase.
const fn phase_name(phase: SessionPhase) -> &'static str {
    match phase {
        SessionPhase::Pending => "pending",
        SessionPhase::Claimed => "claimed",
        SessionPhase::Running => "running",
        SessionPhase::Expired => "expired",
        SessionPhase::Succeed => "succeed",
        SessionPhase::Failed => "failed",
        SessionPhase::Cancelled => "cancelled",
    }
}

/// The wire name of a step a sweep reports.
const fn step_name(step: Step) -> &'static str {
    match step {
        Step::Succeeded => "succeed",
        Step::Failed => "fail",
        Step::Retried => "retry",
        Step::Idle => "idle",
        Step::Lost => "lost",
        Step::Unknown => "unknown",
    }
}

/// The work one request asks for, once its method and path agree.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Target {
    /// `GET /health`.
    Health,
    /// `GET /deliveries`.
    List,
    /// `POST /deliveries`.
    Create,
    /// `GET /deliveries/<id>`.
    Delivery(u64),
    /// `POST /deliveries/<id>/cancel`.
    Cancel(u64),
    /// `POST /work`.
    Work,
}

/// The outbox and the run store behind one HTTP entry point.
#[derive(Debug)]
pub struct Api<M> {
    worker: Worker<Runner<M>>,
    next_delivery: Option<u64>,
}

/// One api shared by the http loop and the sweeper.
///
/// A handle, not an api: cloning it clones the reference, so every clone answers against the
/// same [`Api`] and the same database connection.
#[derive(Debug)]
pub struct Shared<M>(Arc<Mutex<Api<M>>>);

impl<M> Clone for Shared<M> {
    fn clone(&self) -> Self {
        Self(Arc::clone(&self.0))
    }
}

impl<M: Model> Shared<M> {
    /// Share `api`.
    #[must_use]
    pub fn new(api: Api<M>) -> Self {
        Self(Arc::new(Mutex::new(api)))
    }

    /// Answer `request`, taking the lock for the whole answer.
    ///
    /// A store failure is never a panic and never half an answer: it comes back as `500` with
    /// the error's own words, the same way [`Api::handle`] answers.
    #[must_use]
    pub fn handle(&self, request: Request, now: u64) -> Response {
        self.lock().handle(request, now)
    }

    /// Run one sweep at `now`, taking the lock while it runs.
    ///
    /// The steps are the ones `POST /work` reports for the same state, one per delivery,
    /// because both ask [`Api::steps`]: there is one sweep, not two that could drift.
    ///
    /// # Errors
    ///
    /// Propagates the outbox failure [`Worker::sweep`] reports.
    pub fn sweep(&self, now: u64) -> Result<Vec<(u64, Step)>, outbox::Error> {
        self.lock().steps(now)
    }

    /// The api, held for as long as the caller keeps the guard.
    fn lock(&self) -> MutexGuard<'_, Api<M>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<M: Model> Api<M> {
    /// An api over `worker`. The first delivery id is read from the outbox, so a new api over an
    /// old database keeps counting where the old one stopped.
    #[must_use]
    pub const fn new(worker: Worker<Runner<M>>) -> Self {
        Self {
            worker,
            next_delivery: None,
        }
    }

    /// Answer `request`, running the outbox at `now`.
    ///
    /// A store failure is never a panic and never half an answer: it comes back as `500` with
    /// the error's own words.
    #[must_use]
    pub fn handle(&mut self, request: Request, now: u64) -> Response {
        let target = match target(request.method, &request.path) {
            Ok(target) => target,
            Err(response) => return response,
        };
        match target {
            Target::Health => Response {
                status: Status::Ok,
                body: HEALTH_BODY.to_owned(),
            },
            Target::List => match self.list() {
                Ok(body) => Response {
                    status: Status::Ok,
                    body,
                },
                Err(error) => failed(error),
            },
            Target::Create => self.create(request.body),
            Target::Delivery(delivery) => self.show(delivery),
            Target::Cancel(delivery) => self.cancel(delivery),
            Target::Work => match self.steps(now) {
                Ok(steps) => Response {
                    status: Status::Ok,
                    body: steps_body(&steps),
                },
                Err(error) => failed(error),
            },
        }
    }

    /// The id the next delivery gets: past every id the outbox already holds.
    fn allocate(&mut self) -> Result<u64, outbox::Error> {
        let delivery = match self.next_delivery {
            Some(next) => next,
            None => self
                .worker
                .outbox()
                .deliveries()?
                .last()
                .map_or(1, |highest| highest + 1),
        };
        self.next_delivery = Some(delivery + 1);
        Ok(delivery)
    }

    /// Record the prompt of a new delivery, then queue the delivery.
    fn create(&mut self, prompt: String) -> Response {
        let delivery = match self.allocate() {
            Ok(delivery) => delivery,
            Err(error) => return failed(error),
        };
        let request = ModelRequest { prompt };
        let record = format!("api/{delivery}/requested");
        if let Err(error) = self.worker.job_mut().record(&record, delivery, &request) {
            return failed(error);
        }
        let enqueue = format!("api/{delivery}/queued");
        if let Err(error) = self.worker.outbox_mut().enqueue(&enqueue, delivery) {
            return failed(error);
        }
        Response {
            status: Status::Created,
            body: format!("{{\"delivery\":{delivery}}}"),
        }
    }

    /// Every delivery the outbox holds, ascending, as a JSON array.
    fn list(&self) -> Result<String, outbox::Error> {
        let deliveries: Vec<String> = self
            .worker
            .outbox()
            .deliveries()?
            .iter()
            .map(u64::to_string)
            .collect();
        Ok(format!("{{\"deliveries\":[{}]}}", deliveries.join(",")))
    }

    /// The state and the run history of one delivery.
    fn show(&mut self, delivery: u64) -> Response {
        let slot = match self.worker.outbox().slot(delivery) {
            Ok(slot) => slot,
            Err(outbox::Error::UnknownDelivery) => return missing(),
            Err(error) => return failed(error),
        };
        let history = match self.worker.job_mut().history(delivery) {
            Ok(history) => history,
            Err(error) => return failed(error),
        };
        Response {
            status: Status::Ok,
            body: state(delivery, slot, &history),
        }
    }

    /// Call one delivery off, then answer with its state.
    fn cancel(&mut self, delivery: u64) -> Response {
        let command = format!("api/{delivery}/cancel");
        match self.worker.outbox_mut().cancel(&command, delivery) {
            Ok(()) => self.show(delivery),
            Err(outbox::Error::UnknownDelivery) => missing(),
            Err(outbox::Error::NotAllowed) => refused(outbox::Error::NotAllowed),
            Err(error) => failed(error),
        }
    }

    /// Run one sweep at `now`, and report the step each delivery took.
    ///
    /// This is the only sweep: `POST /work` renders what it returns, and [`Shared::sweep`]
    /// hands the same values to a caller outside the http loop.
    fn steps(&mut self, now: u64) -> Result<Vec<(u64, Step)>, outbox::Error> {
        self.worker.sweep(now)
    }
}

/// The JSON body for the steps one sweep reported.
fn steps_body(steps: &[(u64, Step)]) -> String {
    let steps: Vec<String> = steps
        .iter()
        .map(|&(delivery, step)| {
            format!(
                "{{\"delivery\":{delivery},\"step\":{}}}",
                quoted(step_name(step))
            )
        })
        .collect();
    format!("{{\"steps\":[{}]}}", steps.join(","))
}

/// The JSON body for one delivery's state and run history.
fn state(delivery: u64, slot: Slot, history: &[StoredEvent]) -> String {
    let session = slot.session();
    let events: Vec<String> = history.iter().map(event_body).collect();
    format!(
        "{{\"delivery\":{delivery},\"phase\":{},\"attempts\":{},\"run\":[{}]}}",
        quoted(phase_name(session.phase())),
        session.attempts(),
        events.join(",")
    )
}

/// The JSON body for one event of a run.
fn event_body(stored: &StoredEvent) -> String {
    format!(
        "{{\"version\":{},\"kind\":{},\"payload\":{}}}",
        stored.version,
        quoted(&stored.kind),
        quoted(&stored.payload)
    )
}

/// The work a method and a path ask for, or the response that refuses them.
fn target(method: Method, path: &str) -> Result<Target, Response> {
    if path == HEALTH {
        return only(method, Method::Get, Target::Health);
    }
    if path == DELIVERIES {
        return match method {
            Method::Get => Ok(Target::List),
            Method::Post => Ok(Target::Create),
        };
    }
    if path == WORK {
        return only(method, Method::Post, Target::Work);
    }
    let Some(rest) = path.strip_prefix(DELIVERY_PREFIX) else {
        return Err(not_found());
    };
    if let Some(id) = rest.strip_suffix(CANCEL) {
        return only(method, Method::Post, Target::Cancel(delivery_id(id)?));
    }
    only(method, Method::Get, Target::Delivery(delivery_id(rest)?))
}

/// `target` when `method` is the one the route takes, and a `405` naming it otherwise.
fn only(method: Method, wanted: Method, target: Target) -> Result<Target, Response> {
    if method == wanted {
        return Ok(target);
    }
    Err(Response {
        status: Status::MethodNotAllowed,
        body: format!("{{\"allowed\":{}}}", quoted(wanted.name())),
    })
}

/// The delivery id one path segment names.
fn delivery_id(text: &str) -> Result<u64, Response> {
    text.parse().map_err(|_| missing())
}

/// The response for a path no route matches.
fn not_found() -> Response {
    Response {
        status: Status::NotFound,
        body: "{\"error\":\"no such route\"}".to_owned(),
    }
}

/// The response for a delivery the outbox does not hold.
fn missing() -> Response {
    Response {
        status: Status::NotFound,
        body: "{\"error\":\"no such delivery\"}".to_owned(),
    }
}

/// A store failure as a `500`, with its reason escaped.
fn failed(error: impl fmt::Display) -> Response {
    Response {
        status: Status::Internal,
        body: format!("{{\"error\":{}}}", quoted(&error.to_string())),
    }
}

/// A refused command as a `409`, with its reason escaped.
fn refused(error: impl fmt::Display) -> Response {
    Response {
        status: Status::Conflict,
        body: format!("{{\"error\":{}}}", quoted(&error.to_string())),
    }
}

/// The response for a request that cannot be read.
fn malformed() -> Response {
    Response {
        status: Status::BadRequest,
        body: "{\"error\":\"malformed request\"}".to_owned(),
    }
}

/// Serve the api `shared` reaches on `addr` until accepting a connection fails.
///
/// Every connection is answered on its own thread and then closed, and `clock` stamps the
/// request with the value it has when the connection is accepted. The handle is borrowed, not
/// taken: the caller keeps it, and the loop clones it once per connection.
///
/// # Errors
///
/// Fails when the address cannot be bound, or when the listener stops accepting.
pub fn serve<M: Model + Send + 'static>(
    shared: &Shared<M>,
    addr: SocketAddr,
    clock: impl Fn() -> u64,
) -> std::io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    serve_listener(shared, &listener, clock)
}

/// Serve the api `shared` reaches on a listener the caller made, until accepting a connection
/// fails.
///
/// There is no shutdown command: the loop ends only when `accept` fails. A test that drives
/// this runs it on a thread of its own, asserts the answers it gets, and lets the process end
/// with the accepting thread still blocked.
///
/// The lock lives behind the handle, so `accept` never holds it: a sweep from another thread
/// that is running while this loop waits for a connection is not a stall, and a connection
/// that arrives mid-sweep waits for the sweep to finish rather than splitting it.
///
/// # Errors
///
/// Fails when the listener stops accepting.
pub fn serve_listener<M: Model + Send + 'static>(
    shared: &Shared<M>,
    listener: &TcpListener,
    clock: impl Fn() -> u64,
) -> std::io::Result<()> {
    loop {
        let (stream, _peer) = listener.accept()?;
        let shared = shared.clone();
        let now = clock();
        if let Err(error) = thread::Builder::new().spawn(move || answer(&shared, stream, now)) {
            eprintln!("a connection thread could not start: {error}");
        }
    }
}

/// Read one request from a connection, answer it, and close the connection.
fn answer<M: Model>(shared: &Shared<M>, mut stream: TcpStream, now: u64) {
    let response = match read_request(&mut stream) {
        Ok(request) => shared.handle(request, now),
        Err(response) => response,
    };
    if let Err(error) = stream.write_all(render(&response).as_bytes()) {
        eprintln!("a response could not be written: {error}");
    }
}

/// Read one request of at most [`MAX_HEAD`] bytes, or the response that refuses it.
///
/// The buffer is filled a chunk at a time and parsed after every chunk, so a request is
/// answered as soon as its declared body has arrived and nothing is read past that.
fn read_request(stream: &mut TcpStream) -> Result<Request, Response> {
    let mut raw: Vec<u8> = Vec::with_capacity(READ_CHUNK);
    for _ in 0..(MAX_HEAD / READ_CHUNK) {
        let mut chunk = [0_u8; READ_CHUNK];
        let read = stream.read(&mut chunk).map_err(|_| malformed())?;
        if read == 0 {
            return Err(malformed());
        }
        raw.extend_from_slice(&chunk[..read]);
        if let Ok(text) = std::str::from_utf8(&raw) {
            match parse(text) {
                Ok(request) => return Ok(request),
                Err(ParseError::Incomplete) => {}
                Err(_) => return Err(malformed()),
            }
        }
    }
    Err(malformed())
}

#[cfg(test)]
mod tests {
    //! The two wire vocabularies, which no route can reach in every variant.

    use session::SessionPhase;
    use worker::Step;

    use super::{escape, phase_name, step_name};

    #[test]
    fn every_phase_and_step_has_one_name() {
        for (phase, name) in [
            (SessionPhase::Pending, "pending"),
            (SessionPhase::Claimed, "claimed"),
            (SessionPhase::Running, "running"),
            (SessionPhase::Expired, "expired"),
            (SessionPhase::Succeed, "succeed"),
            (SessionPhase::Failed, "failed"),
            (SessionPhase::Cancelled, "cancelled"),
        ] {
            assert_eq!(phase_name(phase), name, "the name of {phase:?}");
        }
        for (step, name) in [
            (Step::Succeeded, "succeed"),
            (Step::Failed, "fail"),
            (Step::Retried, "retry"),
            (Step::Idle, "idle"),
            (Step::Lost, "lost"),
            (Step::Unknown, "unknown"),
        ] {
            assert_eq!(step_name(step), name, "the name of {step:?}");
        }
    }

    #[test]
    fn every_control_character_is_escaped_and_nothing_else_is() {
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
            assert_eq!(
                escape(&control.to_string()),
                expected,
                "the escape of {code:#04x}"
            );
        }
        assert_eq!(
            escape("a b~\u{7f}"),
            "a b~\u{7f}",
            "printable text is left alone"
        );
    }
}
