//! Follows where the input of one batch moves the keyboard focus, so that
//! text sent after it goes where that input led.
//!
//! An application handles input when it comes to it, and until then goes on
//! showing the focus the input is about to move. One rule covers every kind
//! of input. Text that follows input is sent as keyboard input itself, which
//! the application handles after the input before it, and only once the
//! window has shown that it handled that input: focus moved to another
//! element, or the focused element's text, caret or selection changed. Where
//! it shows nothing the text is refused, since the input may yet move focus
//! to another field or open another window. A window that does not show its
//! focus at all leaves the order of the input to rely on.

use std::{
    thread,
    time::{Duration, Instant},
};

use waldo_accessibility::{FocusView, FocusedElement};
use waldo_action::{ActionExecution, ActionExecutionFailure};
use waldo_controller::ExecutionToken;
use waldo_protocol::{
    AccessibilityOperation, Action, ActionRoute, ElementHandle, ErrorCode, InputState,
    LogicalPoint, ProtocolError,
};

/// How long a window may show nothing new before the input sent to it counts
/// as not seen to be handled. Text after it is then refused, so an application
/// slower than this has nothing entered in the wrong place.
const SHOWN_DEADLINE: Duration = Duration::from_secs(2);
/// How long a window that goes on changing is watched at most.
const WATCH_LIMIT: Duration = Duration::from_secs(10);
/// How long an effect that may not be the whole of an input's has to stay as
/// it is before the batch goes on from it.
const STEADY: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(20);

/// The window a batch sends its input to, as the trail looks at it.
pub(crate) trait FocusSight {
    fn view(&self, known: Option<&ElementHandle>) -> Result<FocusView, ProtocolError>;
    /// Whether `element` is shown to lie under `point`.
    fn under(&self, element: &ElementHandle, point: LogicalPoint) -> Result<bool, ProtocolError>;
    /// Refuses where the window no longer has the keyboard focus.
    fn held(&self) -> Result<(), ActionExecutionFailure>;
}

/// What the batch knows of the focus after the actions it has run.
#[derive(Debug)]
pub(crate) struct FocusTrail {
    /// How many text actions the batch has yet to run.
    texts: usize,
    standing: Standing,
    /// Whether input was sent that text has to stay behind.
    input_sent: bool,
}

#[derive(Debug)]
enum Standing {
    /// Every input sent has been seen to be handled, and left the focus in
    /// `view`, where that was read.
    Seen {
        view: Option<FocusView>,
        /// Whether some of the input's effect may still be to come, so that
        /// only focus on another element shows the next one's.
        partial: bool,
    },
    Sent(Sent),
    /// The window does not show its focus.
    Unseen,
    /// Input was sent that was never seen to be handled, as the error says.
    Lost(ProtocolError),
}

/// An input sent, and the focus just before it.
#[derive(Debug)]
struct Sent {
    before: FocusView,
    partial: bool,
    input: Input,
    /// The element a wait of the batch has since seen focused.
    awaited: Option<ElementHandle>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Input {
    /// Text typed, of so many characters.
    Text(i32),
    /// A pointer button pressed, at this point where it is known.
    Press(Option<LogicalPoint>),
    Other,
}

/// What the focus shows of an input.
enum Effect {
    None,
    /// Some effect, or a place the input leaves the focus in whenever it is
    /// handled, but not that all of it has been.
    Partial,
    Whole,
}

impl Input {
    /// The input `action` is, where it can move the focus or change what
    /// the focused element holds. A press does what its release completes,
    /// so the release is no input of its own; nor is a modifier, which does
    /// nothing until another key is pressed with it.
    fn of(action: &Action, pointer: Option<LogicalPoint>) -> Option<Self> {
        match action {
            Action::PointerClick { position, .. } => Some(Self::Press(Some(*position))),
            Action::PointerDrag { .. } => Some(Self::Other),
            Action::PointerButton {
                state: InputState::Pressed,
                ..
            } => Some(Self::Press(pointer)),
            Action::Key {
                key,
                state: InputState::Pressed,
            } => (!waldo_virtual_keyboard::is_modifier(key)).then_some(Self::Other),
            Action::KeyChord { .. } => Some(Self::Other),
            Action::Text { text, .. } => Some(Self::Text(
                i32::try_from(text.chars().count()).unwrap_or(i32::MAX),
            )),
            Action::Accessibility { .. } => Some(Self::Other),
            _ => None,
        }
    }
}

impl FocusTrail {
    /// The trail of a batch that sends text `texts` times. Without text to
    /// come the focus is not looked at.
    pub(crate) fn new(texts: usize) -> Self {
        Self {
            texts,
            standing: Standing::Seen {
                view: None,
                partial: false,
            },
            input_sent: false,
        }
    }

    /// Whether text sent now has to stay behind input sent before it.
    pub(crate) fn input_sent(&self) -> bool {
        self.input_sent
    }

    /// Waits for the window to show what the input before `action` did, and
    /// notes the focus as it is before `action`. Text is refused where the
    /// input before it was not seen to be handled, or left the focus on
    /// something that takes no text.
    pub(crate) fn before(
        &mut self,
        action: &Action,
        sight: &dyn FocusSight,
        cancellation: &ExecutionToken,
    ) -> Result<(), ActionExecutionFailure> {
        let is_text = matches!(action, Action::Text { .. });
        if Input::of(action, None).is_none() || self.texts == 0 {
            return Ok(());
        }
        self.texts -= usize::from(is_text);
        let text_follows = self.texts > 0;
        if let Standing::Sent(sent) = &self.standing {
            self.standing = match settle(sent, is_text, sight, cancellation) {
                Ok(standing) => standing,
                Err(failure) if failure.error().code == ErrorCode::Cancelled => {
                    return Err(failure);
                }
                Err(failure) => Standing::Lost(failure.error().clone()),
            };
        }
        if is_text && let Standing::Lost(error) = &self.standing {
            return Err(ActionExecutionFailure::not_executed(error.clone()));
        }
        if text_follows && matches!(self.standing, Standing::Seen { view: None, .. }) {
            self.standing = match sight.view(None) {
                Ok(FocusView::Unseen(_)) => Standing::Unseen,
                Ok(view) => Standing::Seen {
                    view: Some(view),
                    partial: false,
                },
                Err(error) if error.code == ErrorCode::Cancelled => {
                    return Err(ActionExecutionFailure::not_executed(error));
                }
                Err(error) => Standing::Lost(unanswered(&error)),
            };
        }
        Ok(())
    }

    /// Records that `action` was carried out as `execution` says, with the
    /// pointer then at `pointer`.
    pub(crate) fn after(
        &mut self,
        action: &Action,
        execution: &ActionExecution,
        pointer: Option<LogicalPoint>,
    ) {
        if let Action::Wait {
            predicate:
                waldo_protocol::Predicate::ElementState {
                    element,
                    state,
                    present: true,
                },
            ..
        } = action
            && state == "focused"
        {
            if let Standing::Sent(sent) = &mut self.standing {
                sent.awaited = Some(element.clone());
            }
            return;
        }
        let Some(input) = Input::of(action, pointer) else {
            return;
        };
        // The receipt of these says that the application was seen to do it.
        let confirmed = matches!(
            action,
            Action::Accessibility {
                operation: AccessibilityOperation::Focus {}
                    | AccessibilityOperation::SetText { .. },
                ..
            }
        ) || matches!(action, Action::Text { .. })
            && execution.route != ActionRoute::VirtualKeyboard;
        if !confirmed {
            self.input_sent = true;
        }
        if let Standing::Seen { view, partial } = &mut self.standing {
            let before = view.take();
            let partial = std::mem::take(partial);
            if !confirmed && let Some(before) = before {
                self.standing = Standing::Sent(Sent {
                    before,
                    partial,
                    input,
                    awaited: None,
                });
            }
        }
    }
}

/// Watches the window until it shows that `sent` was handled and, where text
/// comes next, that the focus takes it.
fn settle(
    sent: &Sent,
    for_text: bool,
    sight: &dyn FocusSight,
    cancellation: &ExecutionToken,
) -> Result<Standing, ActionExecutionFailure> {
    let limit = Instant::now() + WATCH_LIMIT;
    let mut last = (sent.before.clone(), Instant::now());
    let mut known = match &sent.before {
        FocusView::On(element) => Some(element.handle.clone()),
        _ => None,
    };
    loop {
        if cancellation.is_cancelled() {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::cancelled(
                    "the action batch was cancelled while the application had yet to handle the input before this action",
                ),
            ));
        }
        // Focus that has gone to another window settles where text goes.
        sight.held()?;
        let view = sight.view(known.as_ref()).map_err(|error| {
            ActionExecutionFailure::not_executed(if error.code == ErrorCode::Cancelled {
                error
            } else {
                unanswered(&error)
            })
        })?;
        if matches!(view, FocusView::Unseen(_)) {
            return Ok(Standing::Unseen);
        }
        let now = Instant::now();
        if last.0 != view {
            last = (view.clone(), now);
        }
        let unchanged = now.duration_since(last.1);
        let out_of_time = unchanged >= SHOWN_DEADLINE || now >= limit;
        let effect = sent.effect(&view, sight)?;
        let usable = !for_text || sent.takes_text(&view);
        let partial = match effect {
            Effect::Whole => false,
            Effect::Partial => true,
            Effect::None if out_of_time => return Err(not_shown(NOT_SHOWN)),
            Effect::None => {
                thread::sleep(POLL);
                continue;
            }
        };
        if usable && (!partial || unchanged >= STEADY || out_of_time) {
            return Ok(Standing::Seen {
                view: Some(view),
                partial,
            });
        }
        if out_of_time {
            return Err(not_shown(TAKES_NO_TEXT));
        }
        known = match &view {
            FocusView::On(element) => Some(element.handle.clone()),
            _ => None,
        };
        thread::sleep(POLL);
    }
}

fn not_shown(message: &str) -> ActionExecutionFailure {
    ActionExecutionFailure::not_executed(ProtocolError {
        code: ErrorCode::WaitFailed,
        message: message.into(),
        retryable: true,
    })
}

const NOT_SHOWN: &str = "the window did not show within two seconds that it had handled the input before this text: the focus did not move, and what the focused element holds, its caret and its selection did not change. The text was not entered, since that input may still move the focus. It may also have had nothing to change, as a click in a field that had the focus already. See in the picture where the focus is, then send the text as the first action of the next batch";
const TAKES_NO_TEXT: &str = "the input before this text left the focus on something that takes no text, or on nothing, so the text was not entered. That input may still open a window or move the focus. See in the picture where the focus is, then send the text as the first action of the next batch";

fn unanswered(error: &ProtocolError) -> ProtocolError {
    ProtocolError {
        code: error.code,
        message: format!(
            "whether the application had handled the input before this text could not be read, so the text was not entered: {}",
            error.message
        ),
        retryable: error.retryable,
    }
}

impl Sent {
    fn takes_text(&self, view: &FocusView) -> bool {
        let FocusView::On(element) = view else {
            return false;
        };
        element.takes_text || self.awaited.as_ref() == Some(&element.handle)
    }

    /// What `view`, read since, shows of the input.
    fn effect(
        &self,
        view: &FocusView,
        sight: &dyn FocusSight,
    ) -> Result<Effect, ActionExecutionFailure> {
        let (FocusView::On(before), FocusView::On(now)) = (&self.before, view) else {
            return Ok(if self.before == *view {
                Effect::None
            } else {
                Effect::Whole
            });
        };
        // The agent named the element its text is for, and it has the focus.
        if before.handle != now.handle || self.awaited.as_ref() == Some(&now.handle) {
            return Ok(Effect::Whole);
        }
        let changed = before.place != now.place;
        Ok(match self.input {
            Input::Text(characters) if self.holds_typed(before, now, characters) => Effect::Whole,
            Input::Text(_) if changed => Effect::Partial,
            _ if changed && !self.partial => Effect::Whole,
            Input::Press(Some(point)) => {
                let under = sight
                    .under(&now.handle, point)
                    .map_err(ActionExecutionFailure::not_executed)?;
                match now.place {
                    // Nothing in an empty field shows a press there, which
                    // leaves the focus where it is whenever it is handled.
                    Some(place) if under && place.characters == 0 => Effect::Whole,
                    _ if under => Effect::Partial,
                    _ => Effect::None,
                }
            }
            _ => Effect::None,
        })
    }

    /// Whether the element holds as many characters more as were typed, less
    /// those the typing replaced.
    fn holds_typed(&self, before: &FocusedElement, now: &FocusedElement, typed: i32) -> bool {
        let (Some(before), Some(now)) = (before.place, now.place) else {
            return false;
        };
        let (start, end) = before.selection;
        !self.partial && now.characters == before.characters - (end - start) + typed
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use waldo_accessibility::TextPlace;
    use waldo_controller::Controller;
    use waldo_protocol::{PointerButton, Predicate, TextRoutePreference};

    use super::*;

    /// A window that shows each view in turn, and the last one from then on.
    struct Shows {
        views: RefCell<Vec<FocusView>>,
        looks: Cell<usize>,
        /// The element that lies under every point.
        under: Option<&'static str>,
        /// How many looks the window keeps the focus for.
        held_for: usize,
    }

    impl Shows {
        fn new(views: impl IntoIterator<Item = FocusView>) -> Self {
            Self {
                views: RefCell::new(views.into_iter().collect()),
                looks: Cell::new(0),
                under: None,
                held_for: usize::MAX,
            }
        }
    }

    impl FocusSight for Shows {
        fn view(&self, _: Option<&ElementHandle>) -> Result<FocusView, ProtocolError> {
            self.looks.set(self.looks.get() + 1);
            let mut views = self.views.borrow_mut();
            Ok(if views.len() > 1 {
                views.remove(0)
            } else {
                views[0].clone()
            })
        }

        fn under(&self, element: &ElementHandle, _: LogicalPoint) -> Result<bool, ProtocolError> {
            Ok(self.under == Some(element.0.as_str()))
        }

        fn held(&self) -> Result<(), ActionExecutionFailure> {
            if self.looks.get() < self.held_for {
                return Ok(());
            }
            Err(ActionExecutionFailure::not_executed(
                ProtocolError::focus_changed("another window"),
            ))
        }
    }

    fn element(name: &str, takes_text: bool, characters: i32, selected: i32) -> FocusView {
        FocusView::On(FocusedElement {
            handle: ElementHandle(name.into()),
            takes_text,
            place: Some(TextPlace {
                characters,
                caret: characters,
                selection: (characters - selected, characters),
            }),
        })
    }

    fn field(name: &str, characters: i32) -> FocusView {
        element(name, true, characters, 0)
    }

    fn text(text: &str) -> Action {
        Action::Text {
            text: text.into(),
            route: TextRoutePreference::Automatic,
        }
    }

    fn chord(keys: &[&str]) -> Action {
        Action::KeyChord {
            keys: keys.iter().map(|key| (*key).to_owned()).collect(),
        }
    }

    fn click() -> Action {
        Action::PointerClick {
            position: LogicalPoint { x: 1.0, y: 1.0 },
            button: PointerButton::Primary,
            count: 1,
        }
    }

    fn wait_for_focus(name: &str) -> Action {
        Action::Wait {
            predicate: Predicate::ElementState {
                element: ElementHandle(name.into()),
                state: "focused".into(),
                present: true,
            },
            timeout_ms: 0,
        }
    }

    /// Runs `actions` as a batch sends them, by the keyboard or the pointer;
    /// the refusal that stopped it, with the place of the action refused.
    fn run(sight: &Shows, actions: &[Action]) -> Result<FocusTrail, (usize, ErrorCode)> {
        let mut controller = Controller::new(Duration::from_secs(30));
        let connection = controller.connect();
        let authority = controller
            .begin_execution(controller.live_desktop(), connection, Duration::ZERO)
            .unwrap();
        let texts = actions
            .iter()
            .filter(|action| matches!(action, Action::Text { .. }))
            .count();
        let mut trail = FocusTrail::new(texts);
        for (index, action) in actions.iter().enumerate() {
            trail
                .before(action, sight, authority.cancellation())
                .map_err(|failure| {
                    assert!(matches!(
                        failure,
                        ActionExecutionFailure::NotExecuted { .. }
                    ));
                    (index, failure.error().code)
                })?;
            trail.after(action, &ActionRoute::VirtualKeyboard.into(), None);
        }
        Ok(trail)
    }

    #[test]
    fn text_waits_for_the_focus_the_input_before_it_moves() {
        let sight = Shows::new([
            field("name", 5),
            field("name", 5),
            field("name", 5),
            field("password", 0),
        ]);
        let trail = run(&sight, &[chord(&["tab"]), text("secret")]).unwrap();
        assert!(trail.input_sent());
        assert_eq!(sight.looks.get(), 4);
    }

    #[test]
    fn text_is_refused_where_the_input_before_it_shows_no_effect() {
        for (actions, refused) in [
            (vec![chord(&["ctrl", "n"]), text("note")], 1),
            // A later input's effect does not stand in for an earlier one's.
            (vec![chord(&["ctrl", "n"]), chord(&["tab"]), text("x")], 2),
        ] {
            let sight = Shows::new([field("name", 5)]);
            assert_eq!(
                run(&sight, &actions).unwrap_err(),
                (refused, ErrorCode::WaitFailed)
            );
        }
    }

    #[test]
    fn text_is_refused_once_the_input_before_it_gave_another_window_the_focus() {
        let mut sight = Shows::new([field("name", 5)]);
        sight.held_for = 3;
        assert_eq!(
            run(&sight, &[chord(&["ctrl", "n"]), text("note")]).unwrap_err(),
            (1, ErrorCode::FocusChanged)
        );
    }

    #[test]
    fn a_press_on_the_empty_field_that_has_the_focus_needs_no_other_sign() {
        let mut sight = Shows::new([field("name", 0)]);
        sight.under = Some("name");
        run(&sight, &[click(), text("alice")]).unwrap();
        assert_eq!(sight.looks.get(), 2);

        let elsewhere = Shows::new([field("name", 0)]);
        assert_eq!(
            run(&elsewhere, &[click(), text("alice")]).unwrap_err(),
            (1, ErrorCode::WaitFailed)
        );
    }

    #[test]
    fn typing_still_to_arrive_is_not_taken_for_the_effect_of_a_key_after_it() {
        // The field stops short of the five characters, and only then shows
        // the rest: a Tab that nothing else shows has not been handled.
        let mut views = vec![field("name", 0), field("name", 3)];
        views.extend(vec![field("name", 3); 40]);
        views.push(field("name", 5));
        let actions = [text("alice"), chord(&["tab"]), text("secret")];
        assert_eq!(
            run(&Shows::new(views.clone()), &actions).unwrap_err(),
            (2, ErrorCode::WaitFailed)
        );
        views.push(field("password", 0));
        run(&Shows::new(views), &actions).unwrap();
    }

    #[test]
    fn text_goes_to_what_takes_none_only_where_the_batch_waited_for_it() {
        let shown = [field("name", 5), element("canvas", false, 0, 0)];
        assert_eq!(
            run(&Shows::new(shown.clone()), &[chord(&["tab"]), text("x")]).unwrap_err(),
            (1, ErrorCode::WaitFailed)
        );
        run(
            &Shows::new(shown),
            &[chord(&["tab"]), wait_for_focus("canvas"), text("x")],
        )
        .unwrap();
        // The element waited for may have had the focus all along.
        run(
            &Shows::new([field("name", 0)]),
            &[chord(&["ctrl", "a"]), wait_for_focus("name"), text("x")],
        )
        .unwrap();
    }

    #[test]
    fn a_selection_shows_the_chord_that_made_it() {
        let sight = Shows::new([
            field("name", 5),
            field("name", 5),
            element("name", true, 5, 5),
        ]);
        run(&sight, &[chord(&["ctrl", "a"]), text("bob")]).unwrap();
    }

    #[test]
    fn a_window_that_does_not_show_its_focus_is_sent_the_text_in_order() {
        let sight = Shows::new([FocusView::Unseen("no elements".into())]);
        let trail = run(
            &sight,
            &[click(), text("alice"), chord(&["tab"]), text("secret")],
        )
        .unwrap();
        assert!(trail.input_sent());
        assert_eq!(sight.looks.get(), 1);
    }

    #[test]
    fn nothing_is_looked_at_where_no_text_follows_input() {
        let sight = Shows::new([field("name", 5)]);
        run(&sight, &[click(), chord(&["tab"])]).unwrap();
        run(&sight, &[text("alice"), chord(&["tab"])]).unwrap();
        // Holding a modifier and letting a key go move nothing.
        let hold = Action::Key {
            key: "shift".into(),
            state: InputState::Pressed,
        };
        let trail = run(&sight, &[hold]).unwrap();
        assert!(!trail.input_sent());
        assert_eq!(sight.looks.get(), 0);
    }
}
