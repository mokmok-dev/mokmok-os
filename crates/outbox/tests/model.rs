//! Stateright model checking of the leased outbox: two workers, two deliveries.

// stateright's `Property` demands `fn(&Model, &State) -> bool`, so the state goes by
// reference even though it is a small `Copy` value.
#![allow(clippy::trivially_copy_pass_by_ref)]

use std::collections::{HashSet, VecDeque};

use outbox::{Command, Policy, Slot, decide};
use session::SessionPhase;
use stateright::{Checker, Expectation, Model, Property};

/// Two deliveries, a clock bounded by [`LAST_NOW`].
const DELIVERIES: usize = 2;
/// How many workers may race.
const WORKERS: [u64; 2] = [0, 1];
/// The clock stops here, which keeps the state space finite.
const LAST_NOW: u64 = 3;
/// One retry, so the expiry path can flip from retry to fail.
const POLICY: Policy = Policy {
    max_attempts: 2,
    ttl: 1,
};

/// A bounded, `Copy` state: two slots, a clock, per-worker holds and success counts.
///
/// `None` is a delivery that has never been enqueued; `Some` is a live session.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct State {
    slots: [Option<Slot>; DELIVERIES],
    now: u64,
    holds: [[bool; DELIVERIES]; 2],
    successes: [u8; DELIVERIES],
}

impl State {
    /// The initial state: two unknown deliveries, nothing held, nothing finished.
    const fn initial() -> Self {
        Self {
            slots: [None; DELIVERIES],
            now: 0,
            holds: [[false; DELIVERIES]; 2],
            successes: [0; DELIVERIES],
        }
    }
}

/// One delivery plus the command to run against it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Action {
    delivery: usize,
    command: Command,
}

/// The clock value a command runs at, if it carries one.
const fn command_now(command: Command) -> Option<u64> {
    match command {
        Command::Enqueue | Command::Cancel => None,
        Command::Claim { now, .. }
        | Command::Start { now, .. }
        | Command::Succeed { now, .. }
        | Command::Fail { now, .. }
        | Command::Abandon { now, .. }
        | Command::Reap { now } => Some(now),
    }
}

/// The index of a worker the model knows about.
const fn worker_index(worker: u64) -> usize {
    if worker == 0 { 0 } else { 1 }
}

/// Every command the model may run, for one delivery.
fn commands() -> Vec<Command> {
    let mut commands = vec![Command::Enqueue, Command::Cancel];
    for now in 0..=LAST_NOW {
        commands.push(Command::Reap { now });
    }
    for worker in WORKERS {
        for now in 0..=LAST_NOW {
            commands.push(Command::Claim { worker, now });
            commands.push(Command::Start { worker, now });
            commands.push(Command::Succeed { worker, now });
            commands.push(Command::Fail { worker, now });
            commands.push(Command::Abandon { worker, now });
        }
    }
    commands
}

/// Every action: each command against each delivery.
fn all_actions() -> Vec<Action> {
    let all_commands = commands();
    let mut actions = Vec::new();
    for delivery in 0..DELIVERIES {
        for command in &all_commands {
            actions.push(Action {
                delivery,
                command: *command,
            });
        }
    }
    actions
}

/// The one transition function: `decide` plus the model's own bookkeeping.
fn step(last: &State, action: Action) -> Option<State> {
    let now = command_now(action.command).unwrap_or(last.now);
    if now < last.now {
        return None;
    }
    let index = action.delivery;
    let slot = last.slots[index];
    let (next_slot, _events) = decide(slot, action.command, POLICY)?;

    let mut state = *last;
    state.now = now;
    state.slots[index] = Some(next_slot);
    match action.command {
        Command::Claim { worker, .. } => state.holds[worker_index(worker)][index] = true,
        Command::Succeed { .. }
        | Command::Fail { .. }
        | Command::Abandon { .. }
        | Command::Reap { .. }
        | Command::Cancel => {
            // Releasing a lease clears the previous owner's hold. Forgetting this in a
            // reap would leave two workers holding the same delivery.
            if let Some(lease) = slot.and_then(Slot::lease) {
                state.holds[worker_index(lease.worker)][index] = false;
            }
        }
        Command::Enqueue | Command::Start { .. } => {}
    }
    let before = slot.map(|held| held.session().phase());
    if next_slot.session().phase() == SessionPhase::Succeed && before != Some(SessionPhase::Succeed)
    {
        state.successes[index] = state.successes[index].saturating_add(1);
    }
    Some(state)
}

struct OutboxModel;

fn completed_at_most_once(_model: &OutboxModel, state: &State) -> bool {
    state.successes.iter().all(|count| *count <= 1)
}

fn claimed_or_running_has_a_lease(_model: &OutboxModel, state: &State) -> bool {
    state.slots.iter().all(|slot| {
        slot.is_none_or(|held| {
            !matches!(
                held.session().phase(),
                SessionPhase::Claimed | SessionPhase::Running
            ) || held.lease().is_some()
        })
    })
}

fn finished_has_no_lease(_model: &OutboxModel, state: &State) -> bool {
    state
        .slots
        .iter()
        .all(|slot| slot.is_none_or(|held| !held.is_finished() || held.lease().is_none()))
}

fn a_lease_means_a_hold(_model: &OutboxModel, state: &State) -> bool {
    state.slots.iter().all(|slot| {
        slot.is_none_or(|held| {
            held.lease().is_none()
                || matches!(
                    held.session().phase(),
                    SessionPhase::Claimed | SessionPhase::Running
                )
        })
    })
}

fn one_worker_per_delivery(_model: &OutboxModel, state: &State) -> bool {
    (0..DELIVERIES).all(|delivery| state.holds.iter().filter(|held| held[delivery]).count() <= 1)
}

fn attempts_stay_bounded(_model: &OutboxModel, state: &State) -> bool {
    state
        .slots
        .iter()
        .all(|slot| slot.is_none_or(|held| held.session().attempts() <= POLICY.max_attempts))
}

fn reached(state: &State, delivery: usize, phase: SessionPhase) -> bool {
    state.slots[delivery].is_some_and(|held| held.session().phase() == phase)
}

fn first_delivery_succeeds(_model: &OutboxModel, state: &State) -> bool {
    reached(state, 0, SessionPhase::Succeed)
}

fn first_delivery_fails(_model: &OutboxModel, state: &State) -> bool {
    reached(state, 0, SessionPhase::Failed)
}

fn second_delivery_succeeds(_model: &OutboxModel, state: &State) -> bool {
    reached(state, 1, SessionPhase::Succeed)
}

fn second_delivery_fails(_model: &OutboxModel, state: &State) -> bool {
    reached(state, 1, SessionPhase::Failed)
}

const ALWAYS: [&str; 6] = [
    "completed_at_most_once",
    "claimed_or_running_has_a_lease",
    "finished_has_no_lease",
    "a_lease_means_a_hold",
    "one_worker_per_delivery",
    "attempts_stay_bounded",
];

const SOMETIMES: [&str; 4] = [
    "first_delivery_succeeds",
    "first_delivery_fails",
    "second_delivery_succeeds",
    "second_delivery_fails",
];

impl Model for OutboxModel {
    type State = State;
    type Action = Action;

    fn init_states(&self) -> Vec<Self::State> {
        vec![State::initial()]
    }

    fn actions(&self, _state: &Self::State, actions: &mut Vec<Self::Action>) {
        actions.extend(all_actions());
    }

    fn next_state(&self, last_state: &Self::State, action: Self::Action) -> Option<Self::State> {
        step(last_state, action)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always("completed_at_most_once", completed_at_most_once),
            Property::always(
                "claimed_or_running_has_a_lease",
                claimed_or_running_has_a_lease,
            ),
            Property::always("finished_has_no_lease", finished_has_no_lease),
            Property::always("a_lease_means_a_hold", a_lease_means_a_hold),
            Property::always("one_worker_per_delivery", one_worker_per_delivery),
            Property::always("attempts_stay_bounded", attempts_stay_bounded),
            Property::sometimes("first_delivery_succeeds", first_delivery_succeeds),
            Property::sometimes("first_delivery_fails", first_delivery_fails),
            Property::sometimes("second_delivery_succeeds", second_delivery_succeeds),
            Property::sometimes("second_delivery_fails", second_delivery_fails),
        ]
    }
}

/// Every state reachable from [`State::initial`], used as an independent cross-check.
fn reachable() -> HashSet<State> {
    let start = State::initial();
    let mut seen = HashSet::from([start]);
    let mut queue = VecDeque::from([start]);
    let actions = all_actions();
    while let Some(state) = queue.pop_front() {
        for action in &actions {
            if let Some(next) = step(&state, *action)
                && seen.insert(next)
            {
                queue.push_back(next);
            }
        }
    }
    seen
}

#[test]
fn checker_explores_every_state_and_finds_every_property() {
    let checker = OutboxModel.checker().spawn_dfs().join();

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
    // Floor computed from the model: six resting phases times the attempt counts, times
    // four clock values and the hold patterns, for each of two deliveries, plus the
    // not-yet-enqueued states. The walk finds well over that, so the bound only catches a
    // collapsed search.
    assert!(
        states.len() > 4096,
        "only {} reachable states",
        states.len()
    );
    assert_eq!(states.len(), checker.unique_state_count());
}

#[test]
fn every_reachable_state_satisfies_the_always_properties() {
    let states = reachable();
    let model = OutboxModel;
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
