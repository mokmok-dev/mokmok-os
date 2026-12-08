//! Stateright model checking of the history rules: three histories, bounded appends.

// stateright's `Property` demands `fn(&Model, &State) -> bool`, and a state is not `Copy`
// here, so the state goes by reference.
#![allow(clippy::trivially_copy_pass_by_ref)]

use std::collections::{HashSet, VecDeque};

use history::{Command, Decision, Event, Head, Parent, Prefix, Recorded, decide};
use stateright::{Checker, Expectation, Model, Property};

/// The histories the model may write to: one parent and two children, so two of them can
/// share a fork point and be compared.
const HISTORIES: usize = 3;

/// How many events a history may hold before the model stops appending, which keeps the
/// state space finite.
const EVENT_LIMIT: usize = 3;

/// The number of reachable states the independent walk must find at least.
const STATE_FLOOR: usize = 2407;

/// The prefixes the model may hand to a command. They differ in one field only.
fn prefix_alpha() -> Prefix {
    Prefix::new(b"model", b"tools", b"alpha", b"head")
}

fn prefix_beta() -> Prefix {
    Prefix::new(b"model", b"tools", b"beta", b"head")
}

/// The identifier of the history at `index`.
fn name(index: usize) -> String {
    format!("h{index}")
}

/// The index of the history an identifier names.
fn index_of(id: &str) -> Option<usize> {
    id.strip_prefix('h')?.parse().ok()
}

/// One history: the head it ends at and the events it wrote, oldest first.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct Slot {
    /// The head, `None` before the history has events.
    head: Option<Head>,
    /// Every event written, in version order.
    events: Vec<Event>,
}

/// The whole model state: one slot per history.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct State {
    slots: [Slot; HISTORIES],
}

impl State {
    /// Nothing written anywhere.
    fn initial() -> Self {
        Self {
            slots: std::array::from_fn(|_| Slot {
                head: None,
                events: Vec::new(),
            }),
        }
    }
}

/// One history plus the command to run against it.
#[derive(Clone, Debug, Eq, PartialEq)]
struct Action {
    history: usize,
    command: Command,
}

/// Every action: each command against each history.
fn all_actions() -> Vec<Action> {
    let mut actions = Vec::new();
    for history in 0..HISTORIES {
        for prefix in [prefix_alpha(), prefix_beta()] {
            actions.push(Action {
                history,
                command: Command::Create { prefix },
            });
        }
        actions.push(Action {
            history,
            command: Command::Append {
                bytes: b"x".to_vec(),
            },
        });
        for parent in 0..HISTORIES {
            for at in 0_u64..=u64::try_from(EVENT_LIMIT).unwrap_or(u64::MAX) {
                for prefix in [prefix_alpha(), prefix_beta()] {
                    actions.push(Action {
                        history,
                        command: Command::Fork {
                            child: name(history),
                            parent: name(parent),
                            at,
                            prefix,
                        },
                    });
                }
            }
        }
    }
    actions
}

/// The length a stream had after each of its events, read without asking the crate.
///
/// A head event records no length of its own: the length is the one the stream carried
/// before it, or the bytes of the head when it is the first event of all.
fn written_lengths(events: &[Event]) -> Vec<u64> {
    let mut lengths: Vec<u64> = Vec::new();
    for event in events {
        let length = match event {
            Event::Prefix { prefix, .. } => lengths
                .last()
                .copied()
                .unwrap_or_else(|| u64::try_from(prefix.history.len()).unwrap_or(u64::MAX)),
            Event::Forked { length, .. } | Event::Appended { length, .. } => *length,
        };
        lengths.push(length);
    }
    lengths
}

/// The parent a fork names, as the model's own slots describe it.
fn parent_of(state: &State, command: &Command) -> Option<Parent> {
    let Command::Fork { parent, .. } = command else {
        return None;
    };
    let slot = state.slots.get(index_of(parent)?)?;
    Some(Parent {
        head: slot.head.clone()?,
        lengths: written_lengths(&slot.events),
    })
}

/// The one transition function: `decide` plus the model's own bookkeeping.
fn step(last: &State, action: &Action) -> Option<State> {
    let slot = &last.slots[action.history];
    if matches!(action.command, Command::Append { .. }) && slot.events.len() >= EVENT_LIMIT {
        return None;
    }
    let recorded = Recorded {
        target: slot.head.clone(),
        parent: parent_of(last, &action.command),
    };
    let Decision::Accept { head, events } = decide(&recorded, action.command.clone()) else {
        return None;
    };

    let mut state = last.clone();
    let target = &mut state.slots[action.history];
    target.events.extend(events);
    target.head = Some(head);
    Some(state)
}

struct HistoryModel;

fn prefixes_never_change(_model: &HistoryModel, state: &State) -> bool {
    state.slots.iter().all(|slot| {
        let Some(head) = &slot.head else {
            return true;
        };
        slot.events.iter().all(|event| match event {
            Event::Prefix { prefix, .. } => prefix == &head.prefix,
            Event::Forked { .. } | Event::Appended { .. } => true,
        })
    })
}

fn lengths_never_shrink(_model: &HistoryModel, state: &State) -> bool {
    state.slots.iter().all(|slot| {
        let lengths = written_lengths(&slot.events);
        lengths.windows(2).all(|pair| pair[1] >= pair[0])
    })
}

fn a_fork_is_written_once_at_version_one(_model: &HistoryModel, state: &State) -> bool {
    state.slots.iter().all(|slot| {
        let forked: Vec<usize> = slot
            .events
            .iter()
            .enumerate()
            .filter(|(_, event)| matches!(event, Event::Forked { .. }))
            .map(|(index, _)| index + 1)
            .collect();
        let has_fork = slot.head.as_ref().is_some_and(|head| head.fork.is_some());
        forked.len() <= 1
            && has_fork == (forked.len() == 1)
            && forked.iter().all(|version| *version == 1)
    })
}

fn a_shared_fork_point_shares_prefixes(_model: &HistoryModel, state: &State) -> bool {
    let heads: Vec<&Head> = state
        .slots
        .iter()
        .filter_map(|slot| slot.head.as_ref())
        .collect();
    for (index, left) in heads.iter().enumerate() {
        for right in &heads[index + 1..] {
            if let (Some(one), Some(two)) = (&left.fork, &right.fork)
                && one == two
                && left.prefix != right.prefix
            {
                return false;
            }
        }
    }
    true
}

fn some_fork_happened(_model: &HistoryModel, state: &State) -> bool {
    state.slots.iter().any(|slot| {
        slot.events
            .iter()
            .any(|event| matches!(event, Event::Forked { .. }))
    })
}

fn some_append_happened(_model: &HistoryModel, state: &State) -> bool {
    state.slots.iter().any(|slot| {
        slot.events
            .iter()
            .any(|event| matches!(event, Event::Appended { .. }))
    })
}

const ALWAYS: [&str; 4] = [
    "prefixes_never_change",
    "lengths_never_shrink",
    "a_fork_is_written_once_at_version_one",
    "a_shared_fork_point_shares_prefixes",
];

const SOMETIMES: [&str; 2] = ["some_fork_happened", "some_append_happened"];

impl Model for HistoryModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<Self::State> {
        vec![State::initial()]
    }

    fn actions(&self, _state: &Self::State, actions: &mut Vec<Self::Action>) {
        actions.extend(all_actions());
    }

    fn next_state(&self, last_state: &Self::State, action: Self::Action) -> Option<Self::State> {
        step(last_state, &action)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("prefixes_never_change", prefixes_never_change),
            Property::always("lengths_never_shrink", lengths_never_shrink),
            Property::always(
                "a_fork_is_written_once_at_version_one",
                a_fork_is_written_once_at_version_one,
            ),
            Property::always(
                "a_shared_fork_point_shares_prefixes",
                a_shared_fork_point_shares_prefixes,
            ),
            Property::sometimes("some_fork_happened", some_fork_happened),
            Property::sometimes("some_append_happened", some_append_happened),
        ]
    }
}

/// Every state reachable from [`State::initial`], used as an independent cross-check.
fn reachable() -> HashSet<State> {
    let start = State::initial();
    let mut seen = HashSet::from([start.clone()]);
    let mut queue = VecDeque::from([start]);
    let actions = all_actions();
    while let Some(state) = queue.pop_front() {
        for action in &actions {
            if let Some(next) = step(&state, action)
                && seen.insert(next.clone())
            {
                queue.push_back(next);
            }
        }
    }
    seen
}

#[test]
fn checker_explores_every_state_and_finds_every_property() {
    let checker = HistoryModel.checker().spawn_dfs().join();

    assert!(
        checker.is_done(),
        "checker did not finish: states={}, unique={}, depth={}",
        checker.state_count(),
        checker.unique_state_count(),
        checker.max_depth()
    );

    let discoveries = checker.discoveries();
    for name in ALWAYS {
        assert!(
            !discoveries.contains_key(name),
            "counterexample for {name}: {:?}",
            discoveries.get(name)
        );
    }
    for name in SOMETIMES {
        assert!(
            discoveries.contains_key(name),
            "no example found for {name}"
        );
    }

    let states = reachable();
    // The floor: an independent walk finds 2407 states here. A search that collapsed would
    // land under it, so the bound is what catches an over-eager state comparison, not a
    // claim that the rules have exactly this many states.
    assert!(
        states.len() >= STATE_FLOOR,
        "only {} reachable states, floor is {STATE_FLOOR}",
        states.len()
    );
    assert_eq!(states.len(), checker.unique_state_count());
}

#[test]
fn every_reachable_state_satisfies_the_always_properties() {
    let states = reachable();
    let model = HistoryModel;
    for state in &states {
        for property in model.properties() {
            if property.expectation == Expectation::Always {
                assert!(
                    (property.condition)(&model, state),
                    "{} failed for {state:?}",
                    property.name
                );
            }
        }
    }
}
