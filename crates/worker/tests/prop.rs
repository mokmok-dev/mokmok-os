//! Random worker scripts compared with the hand-written reference fold.

mod support;

use std::error::Error as StdError;

use proptest::prelude::*;
use session::SessionPhase;
use support::{Fixture, OUTCOMES, POLICY, Probe, Reference, WORKER, count, fixture};
use worker::{Outcome, Step, Worker};

fn outcome_strategy() -> impl Strategy<Value = Outcome> {
    proptest::sample::select(&OUTCOMES[..])
}

/// Run one script and check every step against the reference.
///
/// # Errors
///
/// Fails on the first step that disagrees, or when the store cannot be read.
fn check(steps: &[(usize, u64, Outcome)]) -> Result<(), Box<dyn StdError>> {
    let Fixture {
        dir: _dir,
        path,
        outbox,
    } = fixture(POLICY)?;
    let mut outbox = outbox;
    for delivery in 1..=4 {
        outbox.enqueue(&format!("enqueue-{delivery}"), delivery)?;
    }
    let probe = Probe::new(Outcome::Done);
    let mut worker = Worker::new(WORKER, outbox, probe.job());
    let mut model = [Reference::pending(); 4];

    for (index, (slot, now, outcome)) in steps.iter().copied().enumerate() {
        let delivery = slot as u64;
        let reference = &mut model[slot - 1];
        let terminal_before = reference.phase().is_terminal();
        probe.set(outcome);

        let wanted = reference.step(now, outcome);
        let step = worker.run_once(delivery, now)?;
        if step != wanted {
            return Err(format!(
                "step {index}: run_once({delivery}, {now}) with {outcome:?} was {step:?}, wanted {wanted:?}"
            )
            .into());
        }
        if terminal_before && step != Step::Idle {
            return Err(format!(
                "step {index}: delivery {delivery} already finished but answered {step:?}"
            )
            .into());
        }

        let stored = worker.outbox().slot(delivery)?.session().phase();
        if stored != reference.phase() {
            return Err(format!(
                "step {index}: delivery {delivery} is {stored:?}, wanted {:?}",
                reference.phase()
            )
            .into());
        }
        let starts = count(&path, delivery, "start")?;
        if starts != reference.starts() as usize {
            return Err(format!(
                "step {index}: delivery {delivery} has {starts} start events, wanted {}",
                reference.starts()
            )
            .into());
        }
        // A delivery succeeds at most once, and only after a start of its own. The brief's
        // "one more start than succeed" cannot hold for a delivery that reached Succeed:
        // every attempt starts once, and the succeed closes exactly one of those starts.
        let succeeds = count(&path, delivery, "succeed")?;
        let wanted_succeeds = usize::from(stored == SessionPhase::Succeed);
        if succeeds != wanted_succeeds {
            return Err(format!(
                "step {index}: delivery {delivery} is {stored:?} with {succeeds} succeed events"
            )
            .into());
        }
        if stored == SessionPhase::Succeed && starts < 1 {
            return Err(
                format!("step {index}: a succeeded delivery {delivery} never started").into(),
            );
        }
    }
    Ok(())
}

proptest! {
    #[test]
    fn a_random_script_matches_the_reference(
        steps in proptest::collection::vec((1_usize..=4, 0_u64..=12, outcome_strategy()), 1..=12),
    ) {
        if let Err(reason) = check(&steps) {
            prop_assert!(false, "script failed: {reason}");
        }
    }
}
