//! The binary end to end: a real process, a real `SQLite` file, and raw HTTP over a socket.
//!
//! Nothing here is mocked. The test starts `mokmok` the way a person would, learns the port it
//! bound from the line it prints, and then queues a delivery, runs it, and reads the run back.
//!
//! Two ways of moving work are covered: `POST /work`, which the tests drive by hand with the
//! sweeper off, and the sweeper itself, which is the only thing that runs in
//! [`the_sweeper_runs_a_delivery_without_a_work_request`].

mod support;

use std::error::Error as StdError;
use std::net::SocketAddr;
use std::thread;
use std::time::{Duration, Instant};

use support::{TestResult, call, get, post, start, start_with};
use tempfile::TempDir;

/// How often the sweeper runs in the test that relies on it: often enough to be quick, slow
/// enough that one sweep is not competing with the next while the test polls.
const SWEEP_MS: &str = "20";

/// How long a poll waits for a phase before it calls the process broken.
const DEADLINE: Duration = Duration::from_secs(5);

/// How long one poll waits before it asks again.
const POLL: Duration = Duration::from_millis(20);

/// A prompt with a quote and a newline inside it: the wire must carry it byte for byte.
const PROMPT: &str = "say \"hi\"\nand then stop";

/// How a JSON body spells [`PROMPT`].
const ESCAPED: &str = "say \\\"hi\\\"\\nand then stop";

/// The status code every request here expects, with the body it answers.
macro_rules! answered {
    ($addr:expr, $request:expr, $code:expr) => {{
        let (code, body) = call($addr, &$request)?;
        assert_eq!(code, $code, "the status of {:?}", $request);
        body
    }};
}

#[test]
fn a_delivery_is_created_run_and_read_back() -> TestResult {
    let dir = TempDir::new()?;
    let (_running, addr) = start(&dir)?;

    let created = answered!(addr, post("/deliveries", PROMPT), 201);
    assert_eq!(created, "{\"delivery\":1}", "the body names the delivery");

    let listed = answered!(addr, get("/deliveries"), 200);
    assert_eq!(listed, "{\"deliveries\":[1]}", "the delivery is listed");

    let swept = answered!(addr, post("/work", ""), 200);
    assert_eq!(
        swept, "{\"steps\":[{\"delivery\":1,\"step\":\"succeed\"}]}",
        "one sweep runs the delivery to success"
    );

    let shown = answered!(addr, get("/deliveries/1"), 200);
    assert!(
        shown.contains("\"phase\":\"succeed\""),
        "the delivery succeeded: {shown}"
    );
    assert!(
        shown.contains("\"attempts\":1"),
        "it took one attempt: {shown}"
    );
    assert!(
        shown.contains(&format!(
            "{{\"version\":1,\"kind\":\"requested\",\"payload\":\"{ESCAPED}\"}}"
        )),
        "the prompt is recorded exactly as sent: {shown}"
    );
    assert!(
        shown.contains(&format!(
            "{{\"version\":3,\"kind\":\"completed\",\"payload\":\"{ESCAPED}\"}}"
        )),
        "the echo answered with the prompt: {shown}"
    );

    assert_eq!(
        answered!(addr, get("/health"), 200),
        "{\"status\":\"ok\"}",
        "the process is healthy after the run"
    );
    Ok(())
}

#[test]
fn a_second_sweep_leaves_a_finished_delivery_alone() -> TestResult {
    let dir = TempDir::new()?;
    let (_running, addr) = start(&dir)?;

    answered!(addr, post("/deliveries", "hello"), 201);
    answered!(addr, post("/work", ""), 200);
    let swept = answered!(addr, post("/work", ""), 200);
    assert_eq!(
        swept, "{\"steps\":[{\"delivery\":1,\"step\":\"idle\"}]}",
        "a finished delivery is not run twice"
    );
    Ok(())
}

#[test]
fn the_database_survives_the_process() -> TestResult {
    let dir = TempDir::new()?;
    {
        let (_running, addr) = start(&dir)?;
        answered!(addr, post("/deliveries", "first"), 201);
        answered!(addr, post("/work", ""), 200);
    }
    let (_second, addr) = start(&dir)?;
    assert_eq!(
        answered!(addr, get("/deliveries"), 200),
        "{\"deliveries\":[1]}",
        "the delivery is still there after a restart"
    );
    assert!(
        answered!(addr, get("/deliveries/1"), 200).contains("\"phase\":\"succeed\""),
        "and it is still succeeded"
    );
    Ok(())
}

#[test]
fn the_sweeper_runs_a_delivery_without_a_work_request() -> TestResult {
    let dir = TempDir::new()?;
    let (_running, addr) = start_with(&dir, &[("MOKMOK_SWEEP_MS", SWEEP_MS)])?;

    answered!(addr, post("/deliveries", PROMPT), 201);

    let shown = wait_for_phase(addr, 1, "succeed")?;
    assert!(
        shown.contains("\"attempts\":1"),
        "one attempt was enough: {shown}"
    );
    assert!(
        shown.contains(&format!(
            "{{\"version\":3,\"kind\":\"completed\",\"payload\":\"{ESCAPED}\"}}"
        )),
        "the echo answered with the prompt: {shown}"
    );
    Ok(())
}

/// Poll `GET /deliveries/<id>` until its phase is `phase`, and hand back the last body.
///
/// The wait is bounded: a process that never gets there fails the test with the state it was
/// last seen in, instead of hanging.
fn wait_for_phase(
    addr: SocketAddr,
    delivery: u64,
    phase: &str,
) -> Result<String, Box<dyn StdError>> {
    let waited = format!("\"phase\":\"{phase}\"");
    let deadline = Instant::now() + DEADLINE;
    loop {
        let (code, body) = call(addr, &get(&format!("/deliveries/{delivery}")))?;
        assert_eq!(code, 200, "the status of the delivery: {body}");
        if body.contains(&waited) {
            return Ok(body);
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "delivery {delivery} never reached {phase} within {DEADLINE:?}: last body {body}"
            )
            .into());
        }
        thread::sleep(POLL);
    }
}
