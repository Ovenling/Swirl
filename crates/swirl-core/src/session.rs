//! Invocation-aware session state transitions.
//!
//! The state machine in this module deliberately does not perform platform
//! work. Instead, it emits effects for the composition root to show or hide the
//! overlay and, only after the overlay confirms it is hidden, execute a leaf.

use std::sync::Arc;

/// A monotonically increasing identifier assigned by a shortcut backend.
pub type InvocationId = u64;

/// The selectable target currently under the pointer.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Selection {
    /// The pointer is in a neutral area, so release must not execute anything.
    #[default]
    Neutral,
    /// A branch is highlighted but has not resolved to an executable leaf.
    Branch { item_id: String },
    /// An executable leaf is highlighted.
    Leaf { item_id: String },
}

/// A typed source for an explicit cancellation request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExplicitCancellationReason {
    /// The user pressed Escape.
    Escape,
    /// The user pressed the primary pointer button in the neutral center.
    NeutralPrimaryButton,
    /// The user pressed the secondary pointer button.
    SecondaryPointerButton,
    /// The overlay lost pointer focus to content it does not own.
    PointerFocusLost,
    /// The shortcut backend cancelled the active invocation.
    ShortcutBackend,
    /// The global-shortcut portal disconnected.
    PortalDisconnected,
    /// The compositor connection was lost.
    CompositorDisconnected,
    /// The output containing the overlay disappeared.
    OutputRemoved,
    /// The desktop session became locked.
    SessionLocked,
}

/// Why an invocation is being hidden without executing an action.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CancellationReason {
    /// A platform adapter or explicit user input requested cancellation.
    Explicit(ExplicitCancellationReason),
    /// The shortcut was released before a visible frame was presented.
    ReleasedBeforeFirstFrame,
    /// The shortcut was released with no item selected.
    ReleasedOnNeutral,
    /// The shortcut was released while an unresolved branch was selected.
    ReleasedOnBranch { item_id: String },
    /// Pointer focus was lost during the gesture.
    PointerFocusLost,
}

/// The externally observable phase of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionPhase {
    Idle,
    Opening,
    Tracking,
    Hiding,
}

/// An input event translated from a platform adapter.
#[derive(Debug)]
pub enum SessionEvent<C> {
    /// Begin an invocation with the configuration that was current at press time.
    Pressed {
        invocation_id: InvocationId,
        config_snapshot: Arc<C>,
    },
    /// Presentation feedback for the invocation's first visible frame.
    FirstFramePresented { invocation_id: InvocationId },
    /// A geometry engine produced a new logical selection.
    SelectionChanged {
        invocation_id: InvocationId,
        selection: Selection,
    },
    /// The overlay lost pointer focus. Selection freezes from this point onward.
    PointerFocusLost { invocation_id: InvocationId },
    /// The invocation's shortcut was released.
    Released { invocation_id: InvocationId },
    /// Explicitly cancel an invocation.
    Cancelled {
        invocation_id: InvocationId,
        reason: ExplicitCancellationReason,
    },
    /// The overlay no longer intercepts pointer input.
    ///
    /// An overlay backend must also send this acknowledgement when a surface
    /// has already disappeared because its output or compositor disconnected.
    OverlayHidden { invocation_id: InvocationId },
}

/// Platform work requested by a session transition.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionEffect<C> {
    /// Reveal the overlay using the invocation's immutable configuration.
    Show {
        invocation_id: InvocationId,
        config_snapshot: Arc<C>,
    },
    /// Hide the overlay and release its input region.
    ///
    /// The backend must acknowledge this with [`SessionEvent::OverlayHidden`],
    /// including when there is no surviving surface left to hide.
    Hide { invocation_id: InvocationId },
    /// Execute a leaf after the matching overlay has confirmed it is hidden.
    Execute {
        invocation_id: InvocationId,
        config_snapshot: Arc<C>,
        leaf_id: String,
    },
}

/// Deterministic state for at most one active swirl invocation.
pub struct Session<C> {
    state: State<C>,
    last_seen_press: Option<InvocationId>,
}

impl<C> Session<C> {
    /// Construct an idle session.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            state: State::Idle,
            last_seen_press: None,
        }
    }

    /// Apply one event and return the platform effects caused by the transition.
    ///
    /// Each current transition emits at most one effect. A vector keeps the API
    /// ready for future transitions that may need an ordered effect sequence.
    pub fn handle(&mut self, event: SessionEvent<C>) -> Vec<SessionEffect<C>> {
        if let SessionEvent::Pressed { invocation_id, .. } = &event {
            if self
                .last_seen_press
                .is_some_and(|last_seen| *invocation_id <= last_seen)
            {
                return Vec::new();
            }

            // Record every new press, including an overlapping press that the
            // active state will ignore. A delayed duplicate of that ignored
            // invocation must not reopen the menu after the current hide.
            self.last_seen_press = Some(*invocation_id);
        }

        let current = std::mem::replace(&mut self.state, State::Idle);
        let (next, effect) = transition(current, event);
        self.state = next;
        effect.into_iter().collect()
    }

    /// Return the current coarse-grained state-machine phase.
    #[must_use]
    pub fn phase(&self) -> SessionPhase {
        match self.state {
            State::Idle => SessionPhase::Idle,
            State::Opening { .. } => SessionPhase::Opening,
            State::Tracking { .. } => SessionPhase::Tracking,
            State::Hiding { .. } => SessionPhase::Hiding,
        }
    }

    /// Return the active invocation, if there is one.
    #[must_use]
    pub fn invocation_id(&self) -> Option<InvocationId> {
        match &self.state {
            State::Idle => None,
            State::Opening { active, .. }
            | State::Tracking { active, .. }
            | State::Hiding { active, .. } => Some(active.invocation_id),
        }
    }

    /// Borrow the immutable configuration retained for the active invocation.
    #[must_use]
    pub fn config_snapshot(&self) -> Option<&Arc<C>> {
        match &self.state {
            State::Idle => None,
            State::Opening { active, .. }
            | State::Tracking { active, .. }
            | State::Hiding { active, .. } => Some(&active.config_snapshot),
        }
    }

    /// Replace the current wheel before presentation or during the same gesture.
    /// Reset selection so the previous wheel cannot authorize a release.
    pub fn replace_snapshot(
        &mut self,
        invocation_id: InvocationId,
        config_snapshot: Arc<C>,
    ) -> bool {
        match &mut self.state {
            State::Opening {
                active,
                pointer_focus: PointerFocus::Active,
            } if active.invocation_id == invocation_id => {
                active.config_snapshot = config_snapshot;
                true
            }
            State::Tracking {
                active,
                selection,
                pointer_focus: PointerFocus::Active,
            } if active.invocation_id == invocation_id => {
                active.config_snapshot = config_snapshot;
                *selection = Selection::Neutral;
                true
            }
            _ => false,
        }
    }

    /// Borrow the selection while pointer tracking is active.
    #[must_use]
    pub fn selection(&self) -> Option<&Selection> {
        match &self.state {
            State::Tracking { selection, .. } => Some(selection),
            State::Idle | State::Opening { .. } | State::Hiding { .. } => None,
        }
    }

    /// Report whether selection has been frozen by pointer focus loss.
    #[must_use]
    pub fn pointer_focus_lost(&self) -> bool {
        matches!(
            self.state,
            State::Opening {
                pointer_focus: PointerFocus::Lost,
                ..
            } | State::Tracking {
                pointer_focus: PointerFocus::Lost,
                ..
            }
        )
    }

    /// Borrow the cancellation reason while a cancelled invocation is hiding.
    #[must_use]
    pub fn cancellation_reason(&self) -> Option<&CancellationReason> {
        match &self.state {
            State::Hiding {
                outcome: HideOutcome::Cancelled(reason),
                ..
            } => Some(reason),
            State::Idle
            | State::Opening { .. }
            | State::Tracking { .. }
            | State::Hiding {
                outcome: HideOutcome::Commit { .. },
                ..
            } => None,
        }
    }

    /// Return the greatest invocation ID observed in a press event.
    #[must_use]
    pub const fn last_seen_press(&self) -> Option<InvocationId> {
        self.last_seen_press
    }
}

impl<C> Default for Session<C> {
    fn default() -> Self {
        Self::new()
    }
}

struct ActiveInvocation<C> {
    invocation_id: InvocationId,
    config_snapshot: Arc<C>,
}

enum State<C> {
    Idle,
    Opening {
        active: ActiveInvocation<C>,
        pointer_focus: PointerFocus,
    },
    Tracking {
        active: ActiveInvocation<C>,
        selection: Selection,
        pointer_focus: PointerFocus,
    },
    Hiding {
        active: ActiveInvocation<C>,
        outcome: HideOutcome,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PointerFocus {
    Active,
    Lost,
}

enum HideOutcome {
    Cancelled(CancellationReason),
    Commit { leaf_id: String },
}

fn transition<C>(state: State<C>, event: SessionEvent<C>) -> (State<C>, Option<SessionEffect<C>>) {
    match state {
        State::Idle => transition_idle(event),
        State::Opening {
            active,
            pointer_focus,
        } => transition_opening(active, pointer_focus, &event),
        State::Tracking {
            active,
            selection,
            pointer_focus,
        } => transition_tracking(active, selection, pointer_focus, event),
        State::Hiding { active, outcome } => transition_hiding(active, outcome, &event),
    }
}

fn transition_idle<C>(event: SessionEvent<C>) -> (State<C>, Option<SessionEffect<C>>) {
    match event {
        SessionEvent::Pressed {
            invocation_id,
            config_snapshot,
        } => {
            let effect = SessionEffect::Show {
                invocation_id,
                config_snapshot: Arc::clone(&config_snapshot),
            };
            let state = State::Opening {
                active: ActiveInvocation {
                    invocation_id,
                    config_snapshot,
                },
                pointer_focus: PointerFocus::Active,
            };
            (state, Some(effect))
        }
        SessionEvent::FirstFramePresented { .. }
        | SessionEvent::SelectionChanged { .. }
        | SessionEvent::PointerFocusLost { .. }
        | SessionEvent::Released { .. }
        | SessionEvent::Cancelled { .. }
        | SessionEvent::OverlayHidden { .. } => (State::Idle, None),
    }
}

fn transition_opening<C>(
    active: ActiveInvocation<C>,
    pointer_focus: PointerFocus,
    event: &SessionEvent<C>,
) -> (State<C>, Option<SessionEffect<C>>) {
    match event {
        SessionEvent::FirstFramePresented { invocation_id }
            if *invocation_id == active.invocation_id =>
        {
            (
                State::Tracking {
                    active,
                    selection: Selection::Neutral,
                    pointer_focus,
                },
                None,
            )
        }
        SessionEvent::PointerFocusLost { invocation_id }
            if *invocation_id == active.invocation_id =>
        {
            (
                State::Opening {
                    active,
                    pointer_focus: PointerFocus::Lost,
                },
                None,
            )
        }
        SessionEvent::Released { invocation_id } if *invocation_id == active.invocation_id => {
            begin_hiding(
                active,
                HideOutcome::Cancelled(CancellationReason::ReleasedBeforeFirstFrame),
            )
        }
        SessionEvent::Cancelled {
            invocation_id,
            reason,
        } if *invocation_id == active.invocation_id => begin_hiding(
            active,
            HideOutcome::Cancelled(CancellationReason::Explicit(*reason)),
        ),
        SessionEvent::Pressed { .. }
        | SessionEvent::FirstFramePresented { .. }
        | SessionEvent::SelectionChanged { .. }
        | SessionEvent::PointerFocusLost { .. }
        | SessionEvent::Released { .. }
        | SessionEvent::Cancelled { .. }
        | SessionEvent::OverlayHidden { .. } => (
            State::Opening {
                active,
                pointer_focus,
            },
            None,
        ),
    }
}

fn transition_tracking<C>(
    active: ActiveInvocation<C>,
    selection: Selection,
    pointer_focus: PointerFocus,
    event: SessionEvent<C>,
) -> (State<C>, Option<SessionEffect<C>>) {
    match event {
        SessionEvent::SelectionChanged {
            invocation_id,
            selection: updated,
        } if invocation_id == active.invocation_id && pointer_focus == PointerFocus::Active => (
            State::Tracking {
                active,
                selection: updated,
                pointer_focus,
            },
            None,
        ),
        SessionEvent::PointerFocusLost { invocation_id }
            if invocation_id == active.invocation_id =>
        {
            (
                State::Tracking {
                    active,
                    selection,
                    pointer_focus: PointerFocus::Lost,
                },
                None,
            )
        }
        SessionEvent::Released { invocation_id } if invocation_id == active.invocation_id => {
            let outcome = if pointer_focus == PointerFocus::Lost {
                HideOutcome::Cancelled(CancellationReason::PointerFocusLost)
            } else {
                match selection {
                    Selection::Neutral => {
                        HideOutcome::Cancelled(CancellationReason::ReleasedOnNeutral)
                    }
                    Selection::Branch { item_id } => {
                        HideOutcome::Cancelled(CancellationReason::ReleasedOnBranch { item_id })
                    }
                    Selection::Leaf { item_id } => HideOutcome::Commit { leaf_id: item_id },
                }
            };
            begin_hiding(active, outcome)
        }
        SessionEvent::Cancelled {
            invocation_id,
            reason,
        } if invocation_id == active.invocation_id => begin_hiding(
            active,
            HideOutcome::Cancelled(CancellationReason::Explicit(reason)),
        ),
        SessionEvent::Pressed { .. }
        | SessionEvent::FirstFramePresented { .. }
        | SessionEvent::SelectionChanged { .. }
        | SessionEvent::PointerFocusLost { .. }
        | SessionEvent::Released { .. }
        | SessionEvent::Cancelled { .. }
        | SessionEvent::OverlayHidden { .. } => (
            State::Tracking {
                active,
                selection,
                pointer_focus,
            },
            None,
        ),
    }
}

fn transition_hiding<C>(
    active: ActiveInvocation<C>,
    outcome: HideOutcome,
    event: &SessionEvent<C>,
) -> (State<C>, Option<SessionEffect<C>>) {
    match event {
        SessionEvent::Cancelled {
            invocation_id,
            reason,
        } if *invocation_id == active.invocation_id => {
            let outcome = match outcome {
                HideOutcome::Cancelled(existing) => HideOutcome::Cancelled(existing),
                HideOutcome::Commit { .. } => {
                    HideOutcome::Cancelled(CancellationReason::Explicit(*reason))
                }
            };
            (State::Hiding { active, outcome }, None)
        }
        SessionEvent::OverlayHidden { invocation_id } if *invocation_id == active.invocation_id => {
            let effect = match outcome {
                HideOutcome::Cancelled(_) => None,
                HideOutcome::Commit { leaf_id } => Some(SessionEffect::Execute {
                    invocation_id: *invocation_id,
                    config_snapshot: active.config_snapshot,
                    leaf_id,
                }),
            };
            (State::Idle, effect)
        }
        SessionEvent::Pressed { .. }
        | SessionEvent::FirstFramePresented { .. }
        | SessionEvent::SelectionChanged { .. }
        | SessionEvent::PointerFocusLost { .. }
        | SessionEvent::Released { .. }
        | SessionEvent::Cancelled { .. }
        | SessionEvent::OverlayHidden { .. } => (State::Hiding { active, outcome }, None),
    }
}

fn begin_hiding<C>(
    active: ActiveInvocation<C>,
    outcome: HideOutcome,
) -> (State<C>, Option<SessionEffect<C>>) {
    let invocation_id = active.invocation_id;
    (
        State::Hiding { active, outcome },
        Some(SessionEffect::Hide { invocation_id }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    struct Config {
        revision: u32,
    }

    fn config(revision: u32) -> Arc<Config> {
        Arc::new(Config { revision })
    }

    fn press(session: &mut Session<Config>, invocation_id: InvocationId, snapshot: &Arc<Config>) {
        let effects = session.handle(SessionEvent::Pressed {
            invocation_id,
            config_snapshot: Arc::clone(snapshot),
        });

        assert_eq!(effects.len(), 1);
        match &effects[0] {
            SessionEffect::Show {
                invocation_id: shown_id,
                config_snapshot,
            } => {
                assert_eq!(*shown_id, invocation_id);
                assert!(Arc::ptr_eq(config_snapshot, snapshot));
            }
            SessionEffect::Hide { .. } | SessionEffect::Execute { .. } => {
                panic!("press must only request showing the overlay");
            }
        }
        assert_eq!(session.phase(), SessionPhase::Opening);
    }

    fn present_first_frame(session: &mut Session<Config>, invocation_id: InvocationId) {
        assert!(
            session
                .handle(SessionEvent::FirstFramePresented { invocation_id })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Tracking);
        assert_eq!(session.selection(), Some(&Selection::Neutral));
    }

    fn change_selection(
        session: &mut Session<Config>,
        invocation_id: InvocationId,
        selection: Selection,
    ) {
        assert!(
            session
                .handle(SessionEvent::SelectionChanged {
                    invocation_id,
                    selection,
                })
                .is_empty()
        );
    }

    fn assert_hide(effects: &[SessionEffect<Config>], invocation_id: InvocationId) {
        assert_eq!(
            effects,
            &[SessionEffect::Hide { invocation_id }],
            "release or cancellation must hide before doing anything else"
        );
    }

    #[test]
    fn press_opens_with_the_exact_snapshot() {
        let mut session = Session::new();
        let snapshot = config(1);

        press(&mut session, 7, &snapshot);

        assert_eq!(session.invocation_id(), Some(7));
        assert!(Arc::ptr_eq(
            session.config_snapshot().expect("opening has a snapshot"),
            &snapshot
        ));
        assert_eq!(session.last_seen_press(), Some(7));
    }

    #[test]
    fn tracking_requires_matching_first_frame_feedback() {
        let mut session = Session::new();
        press(&mut session, 8, &config(1));

        assert!(
            session
                .handle(SessionEvent::FirstFramePresented { invocation_id: 7 })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Opening);

        present_first_frame(&mut session, 8);

        assert!(
            session
                .handle(SessionEvent::FirstFramePresented { invocation_id: 8 })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Tracking);
    }

    #[test]
    fn duplicate_and_overlapping_presses_are_ignored() {
        let mut session = Session::new();
        let original = config(1);
        press(&mut session, 10, &original);

        assert!(
            session
                .handle(SessionEvent::Pressed {
                    invocation_id: 10,
                    config_snapshot: config(2),
                })
                .is_empty()
        );
        assert!(
            session
                .handle(SessionEvent::Pressed {
                    invocation_id: 11,
                    config_snapshot: config(3),
                })
                .is_empty()
        );
        assert_eq!(session.invocation_id(), Some(10));
        assert_eq!(session.last_seen_press(), Some(11));
        assert!(Arc::ptr_eq(
            session.config_snapshot().expect("opening has a snapshot"),
            &original
        ));
    }

    #[test]
    fn duplicate_press_cannot_reopen_after_the_original_invocation() {
        let mut session = Session::new();
        press(&mut session, 12, &config(1));
        let effects = session.handle(SessionEvent::Released { invocation_id: 12 });
        assert_hide(&effects, 12);
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id: 12 })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Idle);

        assert!(
            session
                .handle(SessionEvent::Pressed {
                    invocation_id: 12,
                    config_snapshot: config(2),
                })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn release_before_first_frame_cancels() {
        let mut session = Session::new();
        press(&mut session, 20, &config(1));

        let effects = session.handle(SessionEvent::Released { invocation_id: 20 });

        assert_hide(&effects, 20);
        assert_eq!(session.phase(), SessionPhase::Hiding);
        assert_eq!(
            session.cancellation_reason(),
            Some(&CancellationReason::ReleasedBeforeFirstFrame)
        );
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id: 20 })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn selection_changes_only_during_matching_tracking() {
        let mut session = Session::new();
        press(&mut session, 30, &config(1));

        change_selection(
            &mut session,
            30,
            Selection::Leaf {
                item_id: "too-early".into(),
            },
        );
        assert_eq!(session.phase(), SessionPhase::Opening);
        assert_eq!(session.selection(), None);

        present_first_frame(&mut session, 30);
        change_selection(
            &mut session,
            29,
            Selection::Leaf {
                item_id: "stale".into(),
            },
        );
        assert_eq!(session.selection(), Some(&Selection::Neutral));

        change_selection(
            &mut session,
            30,
            Selection::Leaf {
                item_id: "current".into(),
            },
        );
        assert_eq!(
            session.selection(),
            Some(&Selection::Leaf {
                item_id: "current".into()
            })
        );
    }

    #[test]
    fn replacing_a_wheel_preserves_the_presentation_gate_and_clears_selection() {
        let mut session = Session::new();
        let original = config(1);
        let replacement = config(2);
        press(&mut session, 12, &original);
        assert!(!session.replace_snapshot(11, Arc::clone(&replacement)));
        assert!(session.replace_snapshot(12, Arc::clone(&replacement)));
        assert_eq!(session.phase(), SessionPhase::Opening);
        assert!(Arc::ptr_eq(
            session.config_snapshot().unwrap(),
            &replacement
        ));
        present_first_frame(&mut session, 12);
        change_selection(
            &mut session,
            12,
            Selection::Leaf {
                item_id: "old".into(),
            },
        );
        assert!(!session.replace_snapshot(11, Arc::clone(&replacement)));
        assert!(session.replace_snapshot(12, Arc::clone(&original)));
        assert!(Arc::ptr_eq(session.config_snapshot().unwrap(), &original));
        assert_eq!(session.selection(), Some(&Selection::Neutral));
        assert_hide(
            &session.handle(SessionEvent::Released { invocation_id: 12 }),
            12,
        );
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id: 12 })
                .is_empty()
        );
    }

    #[test]
    fn neutral_release_cancels_without_execution() {
        let mut session = Session::new();
        press(&mut session, 40, &config(1));
        present_first_frame(&mut session, 40);

        let effects = session.handle(SessionEvent::Released { invocation_id: 40 });
        assert_hide(&effects, 40);
        assert_eq!(
            session.cancellation_reason(),
            Some(&CancellationReason::ReleasedOnNeutral)
        );

        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id: 40 })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn unresolved_branch_release_cancels_without_execution() {
        let mut session = Session::new();
        press(&mut session, 41, &config(1));
        present_first_frame(&mut session, 41);
        change_selection(
            &mut session,
            41,
            Selection::Branch {
                item_id: "settings".into(),
            },
        );

        let effects = session.handle(SessionEvent::Released { invocation_id: 41 });
        assert_hide(&effects, 41);
        assert_eq!(
            session.cancellation_reason(),
            Some(&CancellationReason::ReleasedOnBranch {
                item_id: "settings".into()
            })
        );

        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id: 41 })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn leaf_release_hides_before_execute() {
        let mut session = Session::new();
        let snapshot = config(9);
        press(&mut session, 50, &snapshot);
        present_first_frame(&mut session, 50);
        change_selection(
            &mut session,
            50,
            Selection::Leaf {
                item_id: "terminal".into(),
            },
        );

        let release_effects = session.handle(SessionEvent::Released { invocation_id: 50 });
        assert_hide(&release_effects, 50);
        assert_eq!(session.phase(), SessionPhase::Hiding);
        assert_eq!(session.cancellation_reason(), None);

        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id: 49 })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Hiding);

        let hidden_effects = session.handle(SessionEvent::OverlayHidden { invocation_id: 50 });
        assert_eq!(hidden_effects.len(), 1);
        match &hidden_effects[0] {
            SessionEffect::Execute {
                invocation_id,
                config_snapshot,
                leaf_id,
            } => {
                assert_eq!(*invocation_id, 50);
                assert_eq!(leaf_id, "terminal");
                assert!(Arc::ptr_eq(config_snapshot, &snapshot));
            }
            SessionEffect::Show { .. } | SessionEffect::Hide { .. } => {
                panic!("matching hide feedback must execute the committed leaf");
            }
        }
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn overlay_hidden_before_leaf_release_does_not_authorize_execution() {
        let mut session = Session::new();
        press(&mut session, 51, &config(1));
        present_first_frame(&mut session, 51);
        change_selection(
            &mut session,
            51,
            Selection::Leaf {
                item_id: "terminal".into(),
            },
        );

        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id: 51 })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Tracking);

        let effects = session.handle(SessionEvent::Released { invocation_id: 51 });
        assert_hide(&effects, 51);
        assert_eq!(session.phase(), SessionPhase::Hiding);
    }

    #[test]
    fn explicit_cancel_hides_and_release_after_cancel_is_harmless() {
        let mut session = Session::new();
        press(&mut session, 60, &config(1));
        present_first_frame(&mut session, 60);
        change_selection(
            &mut session,
            60,
            Selection::Leaf {
                item_id: "must-not-run".into(),
            },
        );

        let effects = session.handle(SessionEvent::Cancelled {
            invocation_id: 60,
            reason: ExplicitCancellationReason::Escape,
        });
        assert_hide(&effects, 60);
        assert_eq!(
            session.cancellation_reason(),
            Some(&CancellationReason::Explicit(
                ExplicitCancellationReason::Escape
            ))
        );

        assert!(
            session
                .handle(SessionEvent::Released { invocation_id: 60 })
                .is_empty()
        );
        assert!(
            session
                .handle(SessionEvent::Cancelled {
                    invocation_id: 60,
                    reason: ExplicitCancellationReason::SessionLocked,
                })
                .is_empty()
        );
        assert_eq!(
            session.cancellation_reason(),
            Some(&CancellationReason::Explicit(
                ExplicitCancellationReason::Escape
            )),
            "the first cancellation reason is preserved while hiding"
        );
        assert_eq!(session.phase(), SessionPhase::Hiding);
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id: 60 })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn cancellation_after_leaf_release_revokes_the_pending_commit() {
        let mut session = Session::new();
        press(&mut session, 62, &config(1));
        present_first_frame(&mut session, 62);
        change_selection(
            &mut session,
            62,
            Selection::Leaf {
                item_id: "must-not-run-after-lock".into(),
            },
        );

        let effects = session.handle(SessionEvent::Released { invocation_id: 62 });
        assert_hide(&effects, 62);
        assert_eq!(session.phase(), SessionPhase::Hiding);
        assert_eq!(session.cancellation_reason(), None);

        assert!(
            session
                .handle(SessionEvent::Cancelled {
                    invocation_id: 62,
                    reason: ExplicitCancellationReason::SessionLocked,
                })
                .is_empty()
        );
        assert_eq!(
            session.cancellation_reason(),
            Some(&CancellationReason::Explicit(
                ExplicitCancellationReason::SessionLocked
            ))
        );

        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id: 62 })
                .is_empty(),
            "a cancellation received during hiding must suppress execution"
        );
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn explicit_cancel_while_opening_never_reaches_tracking() {
        let mut session = Session::new();
        press(&mut session, 61, &config(1));

        let effects = session.handle(SessionEvent::Cancelled {
            invocation_id: 61,
            reason: ExplicitCancellationReason::CompositorDisconnected,
        });
        assert_hide(&effects, 61);
        assert!(
            session
                .handle(SessionEvent::FirstFramePresented { invocation_id: 61 })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Hiding);
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id: 61 })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Idle);
    }

    #[test]
    fn pointer_focus_loss_freezes_selection_and_cancels_on_release() {
        let mut session = Session::new();
        press(&mut session, 70, &config(1));
        present_first_frame(&mut session, 70);
        let selected = Selection::Leaf {
            item_id: "selected-before-loss".into(),
        };
        change_selection(&mut session, 70, selected.clone());

        assert!(
            session
                .handle(SessionEvent::PointerFocusLost { invocation_id: 70 })
                .is_empty()
        );
        assert!(session.pointer_focus_lost());
        change_selection(
            &mut session,
            70,
            Selection::Leaf {
                item_id: "ignored-after-loss".into(),
            },
        );
        assert_eq!(session.selection(), Some(&selected));

        let effects = session.handle(SessionEvent::Released { invocation_id: 70 });
        assert_hide(&effects, 70);
        assert_eq!(
            session.cancellation_reason(),
            Some(&CancellationReason::PointerFocusLost)
        );
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id: 70 })
                .is_empty()
        );
    }

    #[test]
    fn focus_loss_during_opening_is_remembered() {
        let mut session = Session::new();
        press(&mut session, 71, &config(1));
        assert!(
            session
                .handle(SessionEvent::PointerFocusLost { invocation_id: 71 })
                .is_empty()
        );
        assert!(session.pointer_focus_lost());

        present_first_frame(&mut session, 71);
        change_selection(
            &mut session,
            71,
            Selection::Leaf {
                item_id: "never-selected".into(),
            },
        );
        assert_eq!(session.selection(), Some(&Selection::Neutral));

        let effects = session.handle(SessionEvent::Released { invocation_id: 71 });
        assert_hide(&effects, 71);
        assert_eq!(
            session.cancellation_reason(),
            Some(&CancellationReason::PointerFocusLost)
        );
    }

    #[test]
    fn stale_release_cannot_affect_a_newer_invocation() {
        let mut session = Session::new();
        press(&mut session, 80, &config(1));
        let effects = session.handle(SessionEvent::Released { invocation_id: 80 });
        assert_hide(&effects, 80);
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id: 80 })
                .is_empty()
        );

        press(&mut session, 81, &config(2));
        present_first_frame(&mut session, 81);
        change_selection(
            &mut session,
            81,
            Selection::Leaf {
                item_id: "new-leaf".into(),
            },
        );

        assert!(
            session
                .handle(SessionEvent::Released { invocation_id: 80 })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Tracking);
        assert_eq!(session.invocation_id(), Some(81));

        let effects = session.handle(SessionEvent::Released { invocation_id: 81 });
        assert_hide(&effects, 81);
    }

    #[test]
    fn active_invocation_retains_its_starting_snapshot_until_execute() {
        let mut session = Session::new();
        let starting_snapshot = config(100);
        let weak_snapshot = Arc::downgrade(&starting_snapshot);
        let show_effects = session.handle(SessionEvent::Pressed {
            invocation_id: 90,
            config_snapshot: Arc::clone(&starting_snapshot),
        });
        drop(show_effects);
        drop(starting_snapshot);

        let retained = weak_snapshot
            .upgrade()
            .expect("session must retain its starting configuration");
        assert_eq!(retained.revision, 100);
        assert!(Arc::ptr_eq(
            session.config_snapshot().expect("opening has a snapshot"),
            &retained
        ));

        // A newer configuration arriving with an overlapping press cannot
        // replace the active invocation's snapshot.
        assert!(
            session
                .handle(SessionEvent::Pressed {
                    invocation_id: 91,
                    config_snapshot: config(200),
                })
                .is_empty()
        );
        assert_eq!(
            session
                .config_snapshot()
                .expect("opening has a snapshot")
                .revision,
            100
        );

        present_first_frame(&mut session, 90);
        change_selection(
            &mut session,
            90,
            Selection::Leaf {
                item_id: "retained-leaf".into(),
            },
        );
        let effects = session.handle(SessionEvent::Released { invocation_id: 90 });
        assert_hide(&effects, 90);
        let effects = session.handle(SessionEvent::OverlayHidden { invocation_id: 90 });

        match &effects[0] {
            SessionEffect::Execute {
                config_snapshot, ..
            } => assert!(Arc::ptr_eq(config_snapshot, &retained)),
            SessionEffect::Show { .. } | SessionEffect::Hide { .. } => {
                panic!("the retained snapshot must accompany execution");
            }
        }
    }

    #[test]
    fn idle_ignores_stale_non_press_events() {
        let mut session = Session::<Config>::new();

        assert!(
            session
                .handle(SessionEvent::Released { invocation_id: 1 })
                .is_empty()
        );
        assert!(
            session
                .handle(SessionEvent::OverlayHidden { invocation_id: 1 })
                .is_empty()
        );
        assert!(
            session
                .handle(SessionEvent::Cancelled {
                    invocation_id: 1,
                    reason: ExplicitCancellationReason::ShortcutBackend,
                })
                .is_empty()
        );
        assert_eq!(session.phase(), SessionPhase::Idle);
    }
}
