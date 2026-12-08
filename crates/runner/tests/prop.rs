//! Random scripts of `record` and `run` calls, checked against what a run may never do.

mod support;

use std::error::Error as StdError;

use proptest::prelude::*;
use runner::Runner;
use support::{DELIVERY, Fake, Fixture, Script, events, fixture, request};
use worker::Job;

/// One step of a script, with whether the model answers with a reply or a failure.
type Step = (bool, bool);

/// Run one script and check every step against the invariants of a run.
///
/// # Errors
///
/// Fails on the first step that breaks an invariant, or when the store cannot be read.
fn check(steps: &[Step]) -> Result<(), Box<dyn StdError>> {
    let Fixture {
        dir: _dir,
        path,
        store,
    } = fixture()?;
    let script = steps.iter().map(|&(_, ok)| {
        if ok {
            Script::Reply("a reply")
        } else {
            Script::Fail("model is down")
        }
    });
    let fake = Fake::new(script);
    let mut runner = Runner::new(fake.clone(), store);
    let mut stored_before = 0;
    let mut calls_at_completion: Option<usize> = None;

    for (index, &(record, _)) in steps.iter().enumerate() {
        let prompt = format!("prompt {index}");
        if record {
            runner.record(&format!("record-{index}"), DELIVERY, &request(&prompt))?;
        } else {
            let _ = runner.run(DELIVERY);
        }

        let stored = events(&path, DELIVERY)?;
        let kinds: Vec<&str> = stored.iter().map(|event| event.kind.as_str()).collect();
        let completed = kinds.iter().filter(|kind| **kind == "completed").count();
        let started = kinds.iter().filter(|kind| **kind == "started").count();
        let calls = fake.calls();

        if stored.len() < stored_before {
            return Err(format!("step {index}: the stream lost events").into());
        }
        stored_before = stored.len();
        if completed > 1 {
            return Err(format!("step {index}: {completed} completed events").into());
        }
        if calls > started {
            return Err(format!("step {index}: {calls} calls, {started} starts").into());
        }
        if completed == 1 {
            if kinds.last() != Some(&"completed") {
                return Err(
                    format!("step {index}: a completed run is followed by an event").into(),
                );
            }
            if calls == 0 {
                return Err(format!("step {index}: a completed run never called the model").into());
            }
            match calls_at_completion {
                Some(first) if calls > first => {
                    return Err(
                        format!("step {index}: a completed run called the model again").into(),
                    );
                }
                Some(_) => {}
                None => calls_at_completion = Some(calls),
            }
        }
    }
    Ok(())
}

proptest! {
    #[test]
    fn a_random_script_keeps_the_run_consistent(
        steps in proptest::collection::vec((any::<bool>(), any::<bool>()), 1..=14),
    ) {
        if let Err(reason) = check(&steps) {
            prop_assert!(false, "script failed: {reason}");
        }
    }
}
