//! The visibility rule: guest input reaches the host's agent only after the
//! host person saw it, on a surface of their own (a terminal bar, an approval
//! pane, their harness's own dialog). When nothing on the host can show it,
//! guests can read but not send.
//!
//! [`Mode::decide`](crate::Mode::decide) says whether input needs the
//! supervisor's answer; [`gate`] then says what must happen on the host's
//! surfaces before it is delivered. Both are pure, so the whole policy is
//! tested here.

use crate::Decision;

/// What the host's surfaces can do right now, all of them together.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Reach {
    /// Something shows a note the person will see, without asking them.
    pub shows: bool,
    /// Something asks the person and waits for their answer.
    pub asks: bool,
}

/// What must happen before guest input is delivered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Gate {
    /// The mode refuses it.
    NotAllowed,
    /// Nothing can show it: refused, never delivered unseen.
    NoSurface,
    /// Show it, then deliver it.
    Show,
    /// Ask the person; deliver it only on a yes.
    Ask,
}

/// The single place where the visibility rule is decided.
///
/// Input the mode allows outright is shown when a surface can show without
/// asking, else asked; input that needs the supervisor is always asked.
/// Bypass is no exception: it skips the question, never the showing.
#[must_use]
pub fn gate(decision: Decision, reach: Reach) -> Gate {
    match decision {
        Decision::Deny => Gate::NotAllowed,
        Decision::Allow if reach.shows => Gate::Show,
        Decision::Allow | Decision::AskSupervisor if reach.asks => Gate::Ask,
        Decision::Allow | Decision::AskSupervisor => Gate::NoSurface,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Action, Input, Key, Mode};

    const NONE: Reach = Reach {
        shows: false,
        asks: false,
    };
    const SHOWS: Reach = Reach {
        shows: true,
        asks: false,
    };
    const ASKS: Reach = Reach {
        shows: false,
        asks: true,
    };
    const BOTH: Reach = Reach {
        shows: true,
        asks: true,
    };

    fn send(input: Input) -> Action {
        Action::SendInput { input }
    }

    fn plain() -> Action {
        send(Input::Prompt {
            text: "run the tests".into(),
        })
    }

    fn critical() -> Vec<Action> {
        vec![
            send(Input::Prompt {
                text: "/permissions".into(),
            }),
            send(Input::Interrupt),
            send(Input::Keys {
                keys: vec![Key::Char('1'), Key::Enter],
            }),
        ]
    }

    /// Mode, then what each reach (none, shows, asks, both) leads to.
    fn table() -> Vec<(Mode, [Gate; 4], [Gate; 4])> {
        use Gate::{Ask, NoSurface, NotAllowed, Show};
        vec![
            //               plain prompt                     critical input
            (
                Mode::ReadOnly,
                [NotAllowed, NotAllowed, NotAllowed, NotAllowed],
                [NotAllowed, NotAllowed, NotAllowed, NotAllowed],
            ),
            (
                Mode::Ask,
                [NoSurface, NoSurface, Ask, Ask],
                [NoSurface, NoSurface, Ask, Ask],
            ),
            (
                Mode::Auto,
                [NoSurface, Show, Ask, Show],
                [NoSurface, NoSurface, Ask, Ask],
            ),
            (
                Mode::Bypass,
                [NoSurface, Show, Ask, Show],
                [NoSurface, Show, Ask, Show],
            ),
        ]
    }

    #[test]
    fn every_mode_and_surface() {
        for (mode, plain_gates, critical_gates) in table() {
            for (reach, want) in [NONE, SHOWS, ASKS, BOTH].into_iter().zip(plain_gates) {
                let got = gate(mode.decide(&plain()), reach);
                assert_eq!(got, want, "{mode} plain prompt with {reach:?}");
            }
            for action in critical() {
                for (reach, want) in [NONE, SHOWS, ASKS, BOTH].into_iter().zip(critical_gates) {
                    let got = gate(mode.decide(&action), reach);
                    assert_eq!(got, want, "{mode} {action:?} with {reach:?}");
                }
            }
        }
    }

    #[test]
    fn nothing_is_delivered_unseen() {
        for mode in [Mode::ReadOnly, Mode::Ask, Mode::Auto, Mode::Bypass] {
            for action in critical().into_iter().chain([plain()]) {
                let got = gate(mode.decide(&action), NONE);
                assert!(
                    matches!(got, Gate::NoSurface | Gate::NotAllowed),
                    "{mode} {action:?} went through with no surface: {got:?}"
                );
            }
        }
    }
}
