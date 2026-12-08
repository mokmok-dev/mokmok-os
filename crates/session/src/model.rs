use stateright::{Model, Property};

use crate::session::{Session, SessionEvent, SessionPhase};

/// Exhaustive model of the session state space.
pub struct SessionModel;

impl Model for SessionModel {
    type State = Session;
    type Action = SessionEvent;

    fn init_states(&self) -> Vec<Self::State> {
        vec![Session::pending()]
    }

    fn actions(&self, _state: &Self::State, actions: &mut Vec<Self::Action>) {
        actions.extend(SessionEvent::ALL);
    }

    fn next_state(&self, last_state: &Self::State, action: Self::Action) -> Option<Self::State> {
        last_state.apply(action)
    }

    fn properties(&self) -> Vec<Property<Self>> {
        vec![
            Property::always(
                "a session that finished stays finished",
                |_: &Self, session: &Session| {
                    !session.ever_terminal() || session.phase().is_terminal()
                },
            ),
            Property::always(
                "a finished session accepts no event",
                |_: &Self, session: &Session| {
                    !session.phase().is_terminal()
                        || SessionEvent::ALL
                            .iter()
                            .all(|event| session.apply(*event).is_none())
                },
            ),
            Property::always("success needs a start", |_: &Self, session: &Session| {
                session.phase() != SessionPhase::Succeed || session.attempts() >= 1
            }),
            Property::always(
                "a pending session that never lapsed has no attempts",
                |_: &Self, session: &Session| {
                    session.phase() != SessionPhase::Pending
                        || session.was_expired()
                        || session.attempts() == 0
                },
            ),
            Property::sometimes("a session can expire", |_: &Self, session: &Session| {
                session.phase() == SessionPhase::Expired
            }),
            Property::sometimes("a session can succeed", |_: &Self, session: &Session| {
                session.phase() == SessionPhase::Succeed
            }),
            Property::sometimes("a session can fail", |_: &Self, session: &Session| {
                session.phase() == SessionPhase::Failed
            }),
            Property::sometimes(
                "a session can be cancelled",
                |_: &Self, session: &Session| session.phase() == SessionPhase::Cancelled,
            ),
            Property::sometimes(
                "an expired session can return to pending",
                |_: &Self, session: &Session| {
                    session.was_expired() && session.phase() == SessionPhase::Pending
                },
            ),
        ]
    }
}
