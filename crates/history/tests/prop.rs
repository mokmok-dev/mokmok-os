//! Random command sequences compared with the hand-written reference fold.

mod support;

use history::{Command, Error, Head, History, Prefix, Refusal};
use proptest::prelude::*;
use support::reference::Reference;

/// The histories a sequence may write to.
const IDS: [&str; 3] = ["a", "b", "c"];

/// One step: the history it names and the command to run against it.
#[derive(Clone, Debug)]
struct Step {
    /// Index into [`IDS`] of the history the step writes to.
    id: usize,
    /// The command itself.
    command: Command,
}

/// A head made of small byte fields, so the strategies stay close to each other.
fn prefix_strategy() -> impl Strategy<Value = Prefix> {
    (
        prop::collection::vec(0_u8..3, 0..3),
        prop::collection::vec(0_u8..3, 0..3),
        prop::collection::vec(0_u8..3, 0..3),
        prop::collection::vec(0_u8..3, 0..3),
    )
        .prop_map(|(model, tools, system, history)| Prefix::new(model, tools, system, history))
}

/// One random step: a create, a fork or an append.
fn step_strategy() -> impl Strategy<Value = Step> {
    let create = (0_usize..IDS.len(), prefix_strategy()).prop_map(|(id, prefix)| Step {
        id,
        command: Command::Create { prefix },
    });
    let fork = (
        0_usize..IDS.len(),
        0_usize..IDS.len(),
        0_u64..4,
        prefix_strategy(),
    )
        .prop_map(|(id, parent, at, prefix)| Step {
            id,
            command: Command::Fork {
                child: IDS[id].to_owned(),
                parent: IDS[parent].to_owned(),
                at,
                prefix,
            },
        });
    let append =
        (0_usize..IDS.len(), prop::collection::vec(0_u8..3, 0..3)).prop_map(|(id, bytes)| Step {
            id,
            command: Command::Append { bytes },
        });
    prop_oneof![create, fork, append]
}

/// Run one step through the public API.
fn run(history: &mut History, command_id: &str, step: &Step) -> Result<Head, Error> {
    match &step.command {
        Command::Create { prefix } => history.create(command_id, IDS[step.id], prefix.clone()),
        Command::Fork {
            child,
            parent,
            at,
            prefix,
        } => history.fork(command_id, child, parent, *at, prefix.clone()),
        Command::Append { bytes } => history.append(command_id, IDS[step.id], bytes),
    }
}

/// The head of every history, so a test can see whether a command changed one.
fn heads(history: &History) -> Vec<Option<Head>> {
    IDS.iter().map(|id| history.head(id).ok()).collect()
}

/// The refusal an error carries, `None` when the failure was not a refusal.
const fn refusal(error: &Error) -> Option<Refusal> {
    match error {
        Error::Refused(reason) => Some(*reason),
        Error::Store(_) | Error::Missing | Error::Corrupt => None,
    }
}

proptest! {
    #[test]
    fn the_history_matches_the_reference_fold(steps in proptest::collection::vec(step_strategy(), 0..=12)) {
        let Ok(mut history) = History::open_in_memory() else {
            prop_assert!(false, "open_in_memory failed");
            return Ok(());
        };
        let mut reference = Reference::default();

        for (index, step) in steps.iter().enumerate() {
            let command_id = format!("command-{index}");
            let before = heads(&history);
            let wanted = match &step.command {
                Command::Create { prefix } => reference.create(IDS[step.id], prefix.clone()),
                Command::Fork { child, parent, at, prefix } => {
                    reference.fork(child, parent, *at, prefix.clone())
                }
                Command::Append { bytes } => reference.append(IDS[step.id], bytes),
            };
            let outcome = run(&mut history, &command_id, step);

            match wanted {
                Ok(head) => {
                    let actual = match outcome {
                        Ok(head) => head,
                        Err(error) => {
                            prop_assert!(false, "{error:?} refused a command the rules allow");
                            return Ok(());
                        }
                    };
                    prop_assert_eq!(&actual, &head, "head of {:?}", step.command);
                    let recorded = history.head(IDS[step.id]).ok();
                    prop_assert_eq!(
                        recorded.as_ref(),
                        Some(&head),
                        "recorded head after {:?}",
                        step.command
                    );
                    let recorded = history.prefix(IDS[step.id]).ok();
                    prop_assert_eq!(
                        recorded.as_ref(),
                        Some(&head.prefix),
                        "recorded prefix after {:?}",
                        step.command
                    );
                }
                Err(reason) => {
                    prop_assert_eq!(
                        outcome.err().as_ref().and_then(refusal),
                        Some(reason),
                        "refusal of {:?}",
                        step.command
                    );
                    prop_assert_eq!(heads(&history), before, "a refusal wrote something");
                }
            }

            // Every history, not just the one the step named: nothing may move another
            // history's head, and a fork may not rewrite its parent.
            let expected: Vec<Option<Head>> = IDS.iter().map(|id| reference.head(id)).collect();
            prop_assert_eq!(heads(&history), expected, "after {:?}", step.command);
        }
    }
}
