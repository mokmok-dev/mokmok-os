//! Random command sequences compared with the hand-written reference fold.

mod support;

use outbox::{Command, Error, Lease, Outbox};
use proptest::prelude::*;
use session::Session;
use support::reference::{POLICY, reference};

/// One delivery and its reference state: the session plus the lease, `None` before enqueue.
type Reference = [(Option<Session>, Option<Lease>); 2];

fn command_strategy() -> impl Strategy<Value = Command> {
    prop_oneof![
        Just(Command::Enqueue),
        Just(Command::Cancel),
        (0_u64..2, 0_u64..7).prop_map(|(worker, now)| Command::Claim { worker, now }),
        (0_u64..2, 0_u64..7).prop_map(|(worker, now)| Command::Start { worker, now }),
        (0_u64..2, 0_u64..7).prop_map(|(worker, now)| Command::Succeed { worker, now }),
        (0_u64..2, 0_u64..7).prop_map(|(worker, now)| Command::Fail { worker, now }),
        (0_u64..2, 0_u64..7).prop_map(|(worker, now)| Command::Abandon { worker, now }),
        (0_u64..7).prop_map(|now| Command::Reap { now }),
    ]
}

/// The delivery identifier of an index the strategy can produce.
fn delivery_id(index: usize) -> u64 {
    u64::from(index != 0)
}

/// Run one command through the public API, keeping only its lease result.
fn run(
    outbox: &mut Outbox,
    command_id: &str,
    delivery: u64,
    command: Command,
) -> Result<Option<Lease>, Error> {
    match command {
        Command::Enqueue => outbox.enqueue(command_id, delivery).map(|()| None),
        Command::Claim { worker, now } => outbox.claim(command_id, delivery, worker, now).map(Some),
        Command::Start { worker, now } => outbox
            .start(command_id, delivery, worker, now)
            .map(|()| None),
        Command::Succeed { worker, now } => outbox
            .succeed(command_id, delivery, worker, now)
            .map(|()| None),
        Command::Fail { worker, now } => outbox
            .fail(command_id, delivery, worker, now)
            .map(|()| None),
        Command::Abandon { worker, now } => outbox
            .abandon(command_id, delivery, worker, now)
            .map(|()| None),
        Command::Reap { now } => outbox.reap(command_id, delivery, now).map(|()| None),
        Command::Cancel => outbox.cancel(command_id, delivery).map(|()| None),
    }
}

proptest! {
    #[test]
    fn the_outbox_matches_the_reference_fold(steps in proptest::collection::vec((0_usize..2, command_strategy()), 0..=24)) {
        let Ok(mut outbox) = Outbox::open_in_memory(POLICY) else {
            prop_assert!(false, "open_in_memory failed");
            return Ok(());
        };
        let mut state: Reference = [(None, None), (None, None)];

        for (index, (delivery_index, command)) in steps.iter().enumerate() {
            let command = *command;
            let delivery = delivery_id(*delivery_index);
            let before = outbox.slot(delivery).ok();
            let wanted = reference(state[*delivery_index].0, state[*delivery_index].1, command, POLICY);
            let command_id = format!("c{index}");
            let outcome = run(&mut outbox, &command_id, delivery, command);

            if let Some((next_session, next_lease, _events)) = wanted {
                let lease = match outcome {
                    Ok(lease) => lease,
                    Err(error) => {
                        prop_assert!(false, "command {command:?} was refused: {error:?}");
                        return Ok(());
                    }
                };
                // Only a claim returns the lease it took.
                let returned = if matches!(command, Command::Claim { .. }) {
                    next_lease
                } else {
                    None
                };
                prop_assert_eq!(lease, returned, "lease returned by {:?}", command);
                state[*delivery_index] = (Some(next_session), next_lease);
                let slot = outbox.slot(delivery).ok();
                prop_assert_eq!(
                    slot.map(|slot| (slot.session(), slot.lease())),
                    Some((next_session, next_lease)),
                    "state after command {:?}",
                    command
                );
            } else {
                let refused = match &outcome {
                    Err(Error::NotAllowed) => true,
                    Err(Error::UnknownDelivery) => state[*delivery_index].0.is_none(),
                    Ok(_) | Err(_) => false,
                };
                prop_assert!(refused, "command {command:?} should be refused: {outcome:?}");
                // A refused command leaves the delivery exactly as it was.
                prop_assert_eq!(outbox.slot(delivery).ok(), before, "refusal changed state");
            }
        }
    }
}
