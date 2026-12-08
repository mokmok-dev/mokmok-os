//! Every route, and the rules that matter more than the routes.

mod support;

use api::{Response, Status};
use eventstore::NewEvent;
use outbox::Outbox;
use session::SessionPhase;
use support::{Down, Echo, POLICY, TestResult, fixture, get, post};

#[test]
fn health_answers_ok() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    let response = api.handle(get("/health"), 0);
    assert_eq!(
        response,
        Response {
            status: Status::Ok,
            body: "{\"status\":\"ok\"}".to_owned(),
        }
    );
    Ok(())
}

#[test]
fn creating_a_delivery_records_the_prompt_then_enqueues_it() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    let response = api.handle(post("/deliveries", "hello"), 0);
    assert_eq!(
        response,
        Response {
            status: Status::Created,
            body: "{\"delivery\":1}".to_owned(),
        }
    );

    let events = fixture.events("run/1")?;
    assert_eq!(events.len(), 1, "one recorded request");
    assert_eq!(events[0].kind, "requested");
    assert_eq!(events[0].payload, "hello", "the prompt, verbatim");
    assert_eq!(fixture.deliveries()?, vec![1], "the delivery is queued");

    let store = fixture.store()?;
    assert_eq!(store.receipt("api/1/requested")?, Some(1), "the record");
    assert_eq!(store.receipt("api/1/queued")?, Some(1), "the enqueue");
    Ok(())
}

#[test]
fn two_creates_count_up_and_a_restart_does_not_reuse_an_id() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    assert_eq!(
        api.handle(post("/deliveries", "one"), 0).body,
        "{\"delivery\":1}"
    );
    assert_eq!(
        api.handle(post("/deliveries", "two"), 0).body,
        "{\"delivery\":2}"
    );
    drop(api);

    let mut restarted = fixture.api(Echo)?;
    assert_eq!(
        restarted.handle(post("/deliveries", "three"), 0).body,
        "{\"delivery\":3}",
        "past the highest id the outbox holds"
    );
    assert_eq!(fixture.deliveries()?, vec![1, 2, 3]);
    assert_eq!(
        restarted.handle(get("/deliveries/2"), 0).body,
        "{\"delivery\":2,\"phase\":\"pending\",\"attempts\":0,\"run\":[{\"version\":1,\"kind\":\"requested\",\"payload\":\"two\"}]}",
        "the id in the path is the id that is shown"
    );
    Ok(())
}

#[test]
fn listing_deliveries_is_ascending() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    assert_eq!(
        api.handle(get("/deliveries"), 0).body,
        "{\"deliveries\":[]}",
        "an empty outbox"
    );
    for prompt in ["one", "two"] {
        assert_eq!(
            api.handle(post("/deliveries", prompt), 0).status,
            Status::Created
        );
    }
    assert_eq!(
        api.handle(get("/deliveries"), 0).body,
        "{\"deliveries\":[1,2]}"
    );
    Ok(())
}

#[test]
fn showing_a_delivery_reports_its_phase_attempts_and_run() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    assert_eq!(
        api.handle(post("/deliveries", "hello"), 0).status,
        Status::Created
    );
    let response = api.handle(get("/deliveries/1"), 0);
    assert_eq!(
        response,
        Response {
            status: Status::Ok,
            body: "{\"delivery\":1,\"phase\":\"pending\",\"attempts\":0,\"run\":[{\"version\":1,\"kind\":\"requested\",\"payload\":\"hello\"}]}".to_owned(),
        }
    );
    Ok(())
}

#[test]
fn an_unknown_delivery_is_not_found() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    assert_eq!(
        api.handle(get("/deliveries/9"), 0),
        Response {
            status: Status::NotFound,
            body: "{\"error\":\"no such delivery\"}".to_owned(),
        }
    );
    Ok(())
}

#[test]
fn an_id_that_is_not_a_number_is_not_found() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    assert_eq!(
        api.handle(get("/deliveries/abc"), 0),
        Response {
            status: Status::NotFound,
            body: "{\"error\":\"no such delivery\"}".to_owned(),
        }
    );
    Ok(())
}

#[test]
fn cancelling_a_pending_delivery_answers_its_state() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    assert_eq!(
        api.handle(post("/deliveries", "hello"), 0).status,
        Status::Created
    );
    let response = api.handle(post("/deliveries/1/cancel", ""), 0);
    assert_eq!(
        response,
        Response {
            status: Status::Ok,
            body: "{\"delivery\":1,\"phase\":\"cancelled\",\"attempts\":0,\"run\":[{\"version\":1,\"kind\":\"requested\",\"payload\":\"hello\"}]}".to_owned(),
        }
    );
    assert_eq!(
        fixture.store()?.receipt("api/1/cancel")?,
        Some(2),
        "the cancel"
    );
    Ok(())
}

#[test]
fn cancelling_an_unknown_delivery_is_not_found() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    assert_eq!(
        api.handle(post("/deliveries/4/cancel", ""), 0),
        Response {
            status: Status::NotFound,
            body: "{\"error\":\"no such delivery\"}".to_owned(),
        }
    );
    Ok(())
}

#[test]
fn cancelling_a_finished_delivery_is_a_conflict() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    assert_eq!(
        api.handle(post("/deliveries", "hello"), 0).status,
        Status::Created
    );
    assert_eq!(api.handle(post("/work", ""), 0).status, Status::Ok);
    let response = api.handle(post("/deliveries/1/cancel", ""), 0);
    assert_eq!(
        response,
        Response {
            status: Status::Conflict,
            body: "{\"error\":\"command is not allowed in this state\"}".to_owned(),
        }
    );
    Ok(())
}

#[test]
fn work_runs_every_delivery_and_reports_one_step_each() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    assert_eq!(
        api.handle(post("/deliveries", "one"), 0).status,
        Status::Created
    );
    assert_eq!(
        api.handle(post("/deliveries", "two"), 0).status,
        Status::Created
    );
    let response = api.handle(post("/work", ""), 0);
    assert_eq!(
        response,
        Response {
            status: Status::Ok,
            body: "{\"steps\":[{\"delivery\":1,\"step\":\"succeed\"},{\"delivery\":2,\"step\":\"succeed\"}]}".to_owned(),
        }
    );

    let outbox = Outbox::open(&fixture.path, POLICY)?;
    for delivery in [1, 2] {
        assert_eq!(
            outbox.slot(delivery)?.session().phase(),
            SessionPhase::Succeed,
            "delivery {delivery}"
        );
        assert_eq!(
            api.handle(get(&format!("/deliveries/{delivery}")), 0)
                .status,
            Status::Ok
        );
    }
    assert_eq!(
        api.handle(get("/deliveries/1"), 0).body,
        "{\"delivery\":1,\"phase\":\"succeed\",\"attempts\":1,\"run\":[{\"version\":1,\"kind\":\"requested\",\"payload\":\"one\"},{\"version\":2,\"kind\":\"started\",\"payload\":\"1\"},{\"version\":3,\"kind\":\"completed\",\"payload\":\"one\"}]}"
    );
    Ok(())
}

#[test]
fn a_second_sweep_finds_nothing_to_do() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    assert_eq!(
        api.handle(post("/deliveries", "one"), 0).status,
        Status::Created
    );
    assert_eq!(api.handle(post("/work", ""), 0).status, Status::Ok);
    assert_eq!(
        api.handle(post("/work", ""), 0).body,
        "{\"steps\":[{\"delivery\":1,\"step\":\"idle\"}]}"
    );
    Ok(())
}

#[test]
fn a_model_that_is_down_fails_the_delivery() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Down)?;
    assert_eq!(
        api.handle(post("/deliveries", "one"), 0).status,
        Status::Created
    );
    assert_eq!(
        api.handle(post("/work", ""), 0).body,
        "{\"steps\":[{\"delivery\":1,\"step\":\"fail\"}]}"
    );
    assert_eq!(
        api.handle(get("/deliveries/1"), 0).body,
        "{\"delivery\":1,\"phase\":\"failed\",\"attempts\":1,\"run\":[{\"version\":1,\"kind\":\"requested\",\"payload\":\"one\"},{\"version\":2,\"kind\":\"started\",\"payload\":\"1\"},{\"version\":3,\"kind\":\"failed\",\"payload\":\"the model is down\"}]}"
    );
    Ok(())
}

#[test]
fn a_claim_another_writer_already_spent_is_reported_as_lost() -> TestResult {
    let fixture = fixture()?;
    {
        let mut api = fixture.api(Echo)?;
        assert_eq!(
            api.handle(post("/deliveries", "one"), 0).status,
            Status::Created
        );
    }
    // The command the worker will use for its claim already belongs to another stream.
    let mut store = fixture.store()?;
    store.append(
        "1/1/1/claim",
        "elsewhere",
        0,
        &[NewEvent {
            kind: "seed".to_owned(),
            payload: String::new(),
        }],
    )?;
    drop(store);

    let mut api = fixture.api(Echo)?;
    assert_eq!(
        api.handle(post("/work", ""), 0).body,
        "{\"steps\":[{\"delivery\":1,\"step\":\"lost\"}]}"
    );
    Ok(())
}

#[test]
fn a_run_stream_that_cannot_be_read_is_a_store_failure() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    assert_eq!(
        api.handle(post("/deliveries", "one"), 0).status,
        Status::Created
    );
    let mut store = fixture.store()?;
    store.append(
        "hand/1/started",
        "run/1",
        1,
        &[NewEvent {
            kind: "started".to_owned(),
            payload: "not a number".to_owned(),
        }],
    )?;
    drop(store);

    assert_eq!(
        api.handle(get("/deliveries/1"), 0),
        Response {
            status: Status::Internal,
            body: "{\"error\":\"this run stream cannot be read\"}".to_owned(),
        }
    );
    Ok(())
}

#[test]
fn an_unknown_path_is_not_found() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    for path in ["/", "/nope", "/delivery/1"] {
        assert_eq!(
            api.handle(get(path), 0),
            Response {
                status: Status::NotFound,
                body: "{\"error\":\"no such route\"}".to_owned(),
            },
            "the path {path}"
        );
    }
    Ok(())
}

#[test]
fn a_known_path_with_the_wrong_method_names_the_right_one() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    for (request, allowed) in [
        (post("/health", ""), "GET"),
        (get("/deliveries/1/cancel"), "POST"),
    ] {
        let response = api.handle(request, 0);
        assert_eq!(
            response,
            Response {
                status: Status::MethodNotAllowed,
                body: format!("{{\"allowed\":\"{allowed}\"}}"),
            }
        );
    }
    assert_eq!(
        api.handle(post("/deliveries/1", ""), 0),
        Response {
            status: Status::MethodNotAllowed,
            body: "{\"allowed\":\"GET\"}".to_owned(),
        }
    );
    assert_eq!(
        api.handle(get("/work"), 0),
        Response {
            status: Status::MethodNotAllowed,
            body: "{\"allowed\":\"POST\"}".to_owned(),
        }
    );
    Ok(())
}

#[test]
fn a_prompt_with_quotes_and_control_bytes_is_escaped() -> TestResult {
    let fixture = fixture()?;
    let mut api = fixture.api(Echo)?;
    let prompt = "a\"b\\c\nd\te\u{1}f";
    assert_eq!(
        api.handle(post("/deliveries", prompt), 0).status,
        Status::Created
    );
    assert_eq!(
        api.handle(get("/deliveries/1"), 0).body,
        "{\"delivery\":1,\"phase\":\"pending\",\"attempts\":0,\"run\":[{\"version\":1,\"kind\":\"requested\",\"payload\":\"a\\\"b\\\\c\\nd\\te\\u0001f\"}]}"
    );
    Ok(())
}
