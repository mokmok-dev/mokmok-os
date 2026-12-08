//! One api behind one lock: what several threads see, and the one sweep both callers ask.

mod support;

use std::thread;

use api::{Response, Shared, Status};
use support::{Echo, TestResult, fixture, get, post};
use worker::Step;

/// How many rounds each thread drives: one list, one create and one show per round.
const ROUNDS: u64 = 8;

/// The thread that creates the first delivery, so the other one has something to show.
const DELIVERY: u64 = 1;

/// Which request an answer answered.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Kind {
    /// `GET /deliveries`.
    List,
    /// `POST /deliveries`.
    Create,
    /// `GET /deliveries/<id>`.
    Show,
}

#[test]
fn two_threads_never_see_a_partial_answer() -> TestResult {
    let home = fixture()?;
    let shared = home.shared(Echo)?;
    let queued = shared.handle(post("/deliveries", "first"), 0);
    assert_eq!(queued.status, Status::Created, "delivery 1 exists");
    assert_eq!(queued.body, "{\"delivery\":1}", "and it is delivery 1");

    let mut threads = Vec::new();
    for _ in 0..2 {
        let shared = shared.clone();
        threads.push(thread::spawn(move || rounds(&shared)));
    }
    let mut answers = Vec::new();
    for thread in threads {
        let driven = thread.join().map_err(|_| "a thread panicked".to_owned())?;
        answers.extend(driven?);
    }

    let mut created = vec![DELIVERY];
    for (kind, body) in answers {
        match kind {
            Kind::Create => created.push(created_id(&body)?),
            Kind::List => {
                let listed = listed(&body)?;
                assert!(
                    listed.windows(2).all(|pair| pair[0] < pair[1]),
                    "every list answer is ascending: {body}"
                );
            }
            Kind::Show => state_of(&body, DELIVERY)?,
        }
    }
    created.sort_unstable();
    created.dedup();
    assert_eq!(
        created,
        (DELIVERY..=1 + 2 * ROUNDS).collect::<Vec<u64>>(),
        "each delivery id is handed out exactly once"
    );
    assert_eq!(
        home.deliveries()?,
        (DELIVERY..=1 + 2 * ROUNDS).collect::<Vec<u64>>(),
        "and every one of them is queued"
    );
    Ok(())
}

#[test]
fn a_sweep_reports_the_steps_post_work_reports() -> TestResult {
    let swept = fixture()?;
    let posted = fixture()?;
    let first = swept.shared(Echo)?;
    let second = posted.shared(Echo)?;
    for shared in [&first, &second] {
        for prompt in ["one", "two"] {
            assert_eq!(
                shared.handle(post("/deliveries", prompt), 0).status,
                Status::Created,
                "the delivery for {prompt}"
            );
        }
    }

    assert_eq!(
        first.sweep(7)?,
        worked(&second.handle(post("/work", ""), 7).body)?,
        "one sweep, reported the same way by both callers"
    );
    assert_eq!(
        first.sweep(7)?,
        vec![(1, Step::Idle), (2, Step::Idle)],
        "and a finished delivery is idle, not an error"
    );
    assert_eq!(
        second.handle(post("/work", ""), 7),
        Response {
            status: Status::Ok,
            body: "{\"steps\":[{\"delivery\":1,\"step\":\"idle\"},{\"delivery\":2,\"step\":\"idle\"}]}".to_owned(),
        },
        "the route renders the same steps after the first sweep"
    );
    Ok(())
}

/// One thread's share of the work: `ROUNDS` times round the list, create and show routes.
fn rounds(shared: &Shared<Echo>) -> Result<Vec<(Kind, String)>, String> {
    let mut answers = Vec::new();
    for _ in 0..ROUNDS {
        for (kind, request, expected) in [
            (Kind::List, get("/deliveries"), Status::Ok),
            (Kind::Create, post("/deliveries", "hello"), Status::Created),
            (Kind::Show, get("/deliveries/1"), Status::Ok),
        ] {
            let response = shared.handle(request, 0);
            if response.status != expected {
                return Err(format!(
                    "{kind:?} answered {:?}: {}",
                    response.status, response.body
                ));
            }
            answers.push((kind, response.body));
        }
    }
    Ok(answers)
}

/// The delivery id a `POST /deliveries` body names.
fn created_id(body: &str) -> Result<u64, String> {
    body.strip_prefix("{\"delivery\":")
        .and_then(|rest| rest.strip_suffix('}'))
        .and_then(|id| id.parse().ok())
        .ok_or_else(|| format!("a create answer is not one delivery id: {body}"))
}

/// The ids a `GET /deliveries` body lists.
fn listed(body: &str) -> Result<Vec<u64>, String> {
    let inside = body
        .strip_prefix("{\"deliveries\":[")
        .and_then(|rest| rest.strip_suffix("]}"))
        .ok_or_else(|| format!("a list answer is not one list of deliveries: {body}"))?;
    if inside.is_empty() {
        return Ok(Vec::new());
    }
    inside
        .split(',')
        .map(|id| {
            id.parse()
                .map_err(|_| format!("a list answer holds something that is not an id: {body}"))
        })
        .collect()
}

/// Whether `body` is one whole state of `delivery`, and not a piece of one.
fn state_of(body: &str, delivery: u64) -> Result<(), String> {
    let head = format!("{{\"delivery\":{delivery},\"phase\":\"");
    let whole =
        body.contains("\"attempts\":") && body.contains("\"run\":[") && body.ends_with("]}");
    if body.starts_with(&head) && whole {
        return Ok(());
    }
    Err(format!("a show answer is not one delivery state: {body}"))
}

/// The steps a `POST /work` body reports, as the values `Shared::sweep` returns.
fn worked(body: &str) -> Result<Vec<(u64, Step)>, String> {
    let inside = body
        .strip_prefix("{\"steps\":[")
        .and_then(|rest| rest.strip_suffix("]}"))
        .ok_or_else(|| format!("a work answer is not one list of steps: {body}"))?;
    if inside.is_empty() {
        return Ok(Vec::new());
    }
    inside
        .split("},{")
        .map(|entry| {
            let entry = entry.trim_matches(|character| character == '{' || character == '}');
            let (delivery, step) = entry
                .strip_prefix("\"delivery\":")
                .and_then(|rest| rest.split_once(",\"step\":\""))
                .ok_or_else(|| format!("a step is not one delivery and one step: {entry}"))?;
            let delivery = delivery
                .parse()
                .map_err(|_| format!("a step names its delivery badly: {entry}"))?;
            let step = step
                .strip_suffix('"')
                .and_then(step_of)
                .ok_or_else(|| format!("a step names itself badly: {entry}"))?;
            Ok((delivery, step))
        })
        .collect()
}

/// The step a wire name means.
fn step_of(name: &str) -> Option<Step> {
    match name {
        "succeed" => Some(Step::Succeeded),
        "fail" => Some(Step::Failed),
        "retry" => Some(Step::Retried),
        "idle" => Some(Step::Idle),
        "lost" => Some(Step::Lost),
        "unknown" => Some(Step::Unknown),
        _ => None,
    }
}
