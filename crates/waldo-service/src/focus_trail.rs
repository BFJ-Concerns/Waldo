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
//! to another field or open another window. The exceptions are a click that
//! can do no more than place the caret in the field that has the focus
//! already, the keys that select all a text field holds, and those that go to
//! a browser's address bar from the address bar.
//!
//! Such a click also makes up for input before it that showed nothing. The
//! application comes to that input first, then to the click, which puts the
//! focus in its field wherever the earlier input took it, and then to the
//! text. That holds only for text sent straight after the click.
//!
//! A window that does not show its focus at all leaves the order of the input
//! to rely on; one that has yet to show it does not.

use std::{
    cell::Cell,
    collections::BTreeSet,
    thread,
    time::{Duration, Instant},
};

use waldo_accessibility::{FocusView, FocusedElement, Patience, TextPlace, Unshown};
use waldo_action::{ActionExecution, ActionExecutionFailure};
use waldo_controller::ExecutionToken;
use waldo_protocol::{
    AccessibilityOperation, Action, ActionRoute, ElementHandle, ErrorCode, InputState,
    LogicalPoint, LogicalRect, PointerButton, ProtocolError,
};

/// How long a window may show nothing new before the input sent to it counts
/// as not seen to be handled, and longer where its application is slow to
/// answer. Text after it is then refused, so an application slower than this
/// has nothing entered in the wrong place.
const SHOWN_DEADLINE: Duration = Duration::from_secs(2);
/// How much longer it may show nothing new for each character typed, as a
/// page that is busy with every key may show none of them before the last.
const TYPED_KEY: Duration = Duration::from_millis(500);
/// How many characters more time is given for.
const PATIENT_CHARACTERS: i32 = 60;
/// How long a window that goes on changing is watched at most, on top of the
/// time given for what was typed.
const WATCH_LIMIT: Duration = Duration::from_secs(10);
/// How long an effect that may not be the whole of an input's has to stay as
/// it is before the batch goes on from it.
const STEADY: Duration = Duration::from_millis(500);
const POLL: Duration = Duration::from_millis(20);

/// The window a batch sends its input to, as the trail looks at it.
pub(crate) trait FocusSight {
    fn view(&self, known: Option<&ElementHandle>) -> Result<FocusView, ProtocolError>;
    /// Where the window is on the screen now, given a point of it, or `None`
    /// where nothing shows that.
    fn place(&self, point: LogicalPoint) -> Result<Option<LogicalRect>, ProtocolError>;
    /// Whether `element` is shown to lie under `point`, given where its
    /// window is.
    fn under(
        &self,
        element: &ElementHandle,
        window: LogicalRect,
        point: LogicalPoint,
    ) -> Result<bool, ProtocolError>;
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
    /// The keys the batch has pressed and not let go.
    held: BTreeSet<String>,
    /// Where the window was just before the click now sent, where that was
    /// looked for and shown.
    place: Option<LogicalRect>,
}

#[derive(Debug)]
enum Standing {
    /// Every input sent has been seen to be handled, and left the focus in
    /// `view`, where that was read.
    Seen {
        view: Option<FocusView>,
        owed: Owed,
    },
    Sent(Sent),
    /// The window does not show its focus.
    Unseen,
    /// Input was sent that was never seen to be handled, as the error says.
    /// A click that may show where the focus then is has a view from just
    /// before it.
    Lost(ProtocolError, Option<FocusView>),
}

/// What an input that was taken as handled may still do, which is then no
/// sign of the input after it.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Owed {
    Nothing,
    /// A click that may still place the caret.
    Caret,
    /// The keys to an address bar, or those to select all, which may still
    /// select what the element holds.
    Selection,
    /// A click and the keys to select all, which may still do either.
    CaretAndSelection,
    /// Typing of so many characters, the last of which may still arrive.
    Characters(i32),
}

/// An input sent, and the focus just before it.
#[derive(Debug)]
struct Sent {
    /// `None` where the input's own receipt says that it was handled, which
    /// leaves only where the focus then is to be seen.
    before: Option<FocusView>,
    owed: Owed,
    input: Input,
    /// The element a wait of the batch has since seen focused.
    awaited: Option<ElementHandle>,
    /// Whether this is a click that the keys to select all have followed.
    /// They leave the focus where the click puts it, so the two are looked
    /// for as one: a selection made in the element that had the focus shows
    /// that the click was handled and did not take the focus from it.
    then_select_all: bool,
    /// Where the window was just before this click, where that was shown.
    place: Option<LogicalRect>,
    /// Whether the window has been seen in that place since the click too.
    stayed: Cell<bool>,
    /// Why text was refused behind the input before this click, where that
    /// was never seen to be handled. Only that the focus is in the field
    /// clicked then lets text follow: whatever the earlier input does, the
    /// application does it before it comes to the click.
    behind_unseen: Option<ProtocolError>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Input {
    /// Text typed, of so many characters.
    Text(i32),
    /// A click of the primary button with no key held, which in a text field
    /// places the caret or selects, and does nothing else there.
    Click {
        at: Option<LogicalPoint>,
        count: u8,
    },
    /// The keys that go to a browser's address bar, where they do nothing
    /// else, or that open a new tab with the focus in its address bar.
    AddressBar {
        new_tab: bool,
    },
    /// The keys that select all a text field holds, which leave the focus
    /// where it is.
    SelectAll,
    Other,
}

/// What the focus shows of an input.
enum Effect {
    None,
    /// Some effect, or a place the input leaves the focus in whenever it is
    /// handled, with what it may still do.
    Partial(Owed),
    Whole,
}

impl Input {
    /// The input `action` is, where it can move the focus or change what
    /// the focused element holds. A press does what its release completes,
    /// so the release is no input of its own; nor are modifiers alone, which
    /// do nothing until another key is pressed with them.
    /// `held` are the keys then held down.
    fn of(action: &Action, pointer: Option<LogicalPoint>, held: &BTreeSet<String>) -> Option<Self> {
        let primary = |button: &PointerButton, at, count| {
            Some(if *button == PointerButton::Primary && held.is_empty() {
                Self::Click { at, count }
            } else {
                Self::Other
            })
        };
        let pressed = |keys: &[String]| {
            let is_chord = |chord| {
                let down = held.iter().chain(keys).map(String::as_str);
                waldo_virtual_keyboard::is_chord(down, chord)
            };
            if keys
                .iter()
                .all(|key| waldo_virtual_keyboard::is_modifier(key))
            {
                None
            } else if is_chord(&["ctrl", "l"]) || is_chord(&["alt", "d"]) {
                Some(Self::AddressBar { new_tab: false })
            } else if is_chord(&["ctrl", "t"]) {
                Some(Self::AddressBar { new_tab: true })
            } else if is_chord(&["ctrl", "a"]) {
                Some(Self::SelectAll)
            } else {
                Some(Self::Other)
            }
        };
        match action {
            Action::PointerClick {
                position,
                button,
                count,
            } => primary(button, Some(*position), *count),
            Action::PointerButton {
                button,
                state: InputState::Pressed,
            } => primary(button, pointer, 1),
            Action::PointerDrag { .. } => Some(Self::Other),
            Action::Key {
                key,
                state: InputState::Pressed,
            } => pressed(std::slice::from_ref(key)),
            Action::KeyChord { keys } => pressed(keys),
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
                owed: Owed::Nothing,
            },
            input_sent: false,
            held: BTreeSet::new(),
            place: None,
        }
    }

    /// Whether text sent now has to stay behind input sent before it.
    pub(crate) fn input_sent(&self) -> bool {
        self.input_sent
    }

    /// Waits for the window to show what the input before `action` did, and
    /// notes the focus as it is before `action`. Text is refused where the
    /// input before it was not seen to be handled, or left the focus on
    /// something that takes no text. The pointer is at `pointer`.
    pub(crate) fn before(
        &mut self,
        action: &Action,
        pointer: Option<LogicalPoint>,
        sight: &dyn FocusSight,
        cancellation: &ExecutionToken,
    ) -> Result<(), ActionExecutionFailure> {
        let is_text = matches!(action, Action::Text { .. });
        let input = Input::of(action, pointer, &self.held);
        if input.is_none() || self.texts == 0 || self.click_before(input).is_some() {
            return Ok(());
        }
        self.texts -= usize::from(is_text);
        let text_follows = self.texts > 0;
        if let Standing::Sent(sent) = &self.standing {
            self.standing = if let Some(error) = sent.behind_unseen.clone().filter(|_| !is_text) {
                Standing::Lost(error, None)
            } else {
                match settle(sent, is_text, sight, cancellation) {
                    Ok(standing) => standing,
                    Err(failure) if failure.error().code == ErrorCode::Cancelled => {
                        return Err(failure);
                    }
                    Err(failure) => Standing::Lost(failure.error().clone(), None),
                }
            };
        }
        if is_text && let Standing::Lost(error, _) = &self.standing {
            return Err(ActionExecutionFailure::not_executed(error.clone()));
        }
        if text_follows && matches!(self.standing, Standing::Seen { view: None, .. }) {
            self.standing = match first_view(sight) {
                Ok(FocusView::Unseen(_)) => Standing::Unseen,
                Ok(view) => Standing::Seen {
                    view: Some(view),
                    owed: Owed::Nothing,
                },
                Err(error) if error.code == ErrorCode::Cancelled => {
                    return Err(ActionExecutionFailure::not_executed(error));
                }
                Err(error) => Standing::Lost(unanswered(&error), None),
            };
        }
        if text_follows && let Some(Input::Click { at: Some(at), .. }) = input {
            self.before_click(at, sight)
                .or_else(|error| match error.code {
                    ErrorCode::Cancelled => Err(ActionExecutionFailure::not_executed(error)),
                    // The click is then judged by what the window shows of it.
                    _ => Ok(()),
                })?;
        }
        Ok(())
    }

    /// Notes what tells afterwards whether a click `at` this place was on the
    /// field that then has the focus.
    fn before_click(
        &mut self,
        at: LogicalPoint,
        sight: &dyn FocusSight,
    ) -> Result<(), ProtocolError> {
        self.place = None;
        match &mut self.standing {
            Standing::Seen { .. } => {}
            Standing::Lost(error, before) if error.code == ErrorCode::WaitFailed => {
                let view = first_view(sight)?;
                if !matches!(view, FocusView::On(_) | FocusView::Nowhere) {
                    return Ok(());
                }
                *before = Some(view);
            }
            Standing::Lost(..) | Standing::Sent(_) | Standing::Unseen => return Ok(()),
        }
        self.place = sight.place(at)?;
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
        if let Action::Key { key, state } = action {
            match state {
                InputState::Pressed => self.held.insert(key.clone()),
                InputState::Released => self.held.remove(key),
            };
        }
        let Some(input) = Input::of(action, pointer, &self.held) else {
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
        if let Some(click) = self.click_before(Some(input)) {
            click.then_select_all = true;
            return;
        }
        let (before, owed, behind_unseen) = match &mut self.standing {
            Standing::Seen { view, owed } => (view.take(), *owed, None),
            Standing::Lost(error, before @ Some(_)) => {
                (before.take(), Owed::Nothing, Some(error.clone()))
            }
            Standing::Lost(_, None) | Standing::Sent(_) | Standing::Unseen => return,
        };
        let before = if confirmed { None } else { before };
        self.standing = if before.is_some() || (confirmed && self.input_sent) {
            Standing::Sent(Sent {
                before,
                owed,
                input,
                awaited: None,
                then_select_all: false,
                place: self.place.take(),
                stayed: Cell::new(false),
                behind_unseen,
            })
        } else {
            Standing::Seen { view: None, owed }
        };
    }

    /// The click just sent, where `input` is the keys to select all.
    fn click_before(&mut self, input: Option<Input>) -> Option<&mut Sent> {
        match &mut self.standing {
            Standing::Sent(sent)
                if input == Some(Input::SelectAll) && matches!(sent.input, Input::Click { .. }) =>
            {
                Some(sent)
            }
            _ => None,
        }
    }
}

/// Where the focus is before the first input that text follows. A window that
/// has yet to show it is given time to, since it could show nothing of the
/// input otherwise. One that shows it nowhere may be moving it.
fn first_view(sight: &dyn FocusSight) -> Result<FocusView, ProtocolError> {
    let began = Instant::now();
    let mut nowhere_since = None;
    loop {
        let view = sight.view(None)?;
        let now = Instant::now();
        let shown = match view {
            FocusView::Pending(_) => now.duration_since(began) >= SHOWN_DEADLINE,
            FocusView::Nowhere => now.duration_since(*nowhere_since.get_or_insert(now)) >= STEADY,
            FocusView::On(_) | FocusView::Unseen(_) => true,
        };
        if shown {
            return Ok(view);
        }
        thread::sleep(POLL);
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
    let time = sent.time_to_show();
    let limit = Instant::now() + time + WATCH_LIMIT;
    let mut patience = Patience::new(time);
    let mut last = sent.before.clone();
    let mut known = sent.before.as_ref().and_then(focused_handle);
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
        let unseen = matches!(view, FocusView::Unseen(_));
        // The element last seen with the focus has lost it, so the input was
        // handled, and moved the focus to where the window does not show it.
        // Behind input that went unseen, that may be the earlier one's doing,
        // and nothing shows that the click was on a field.
        if unseen && known.is_some() && sent.behind_unseen.is_none() {
            return Ok(Standing::Unseen);
        }
        if unseen || last.as_ref() == Some(&view) {
            patience.answered();
        } else {
            last = Some(view.clone());
            patience.restart();
        }
        let unchanged = patience.waited();
        // A browser that has yet to list its page was asked many times over
        // for that one view.
        let asked_enough = matches!(view, FocusView::Pending(_)) && unchanged >= time;
        let out_of_time = patience.is_spent() || asked_enough || Instant::now() >= limit;
        let effect = sent.effect(&view, sight)?;
        let usable = !for_text || sent.takes_text(&view);
        let (steady, owed) = match effect {
            Effect::Whole => (true, sent.owed_after_all(&view)),
            Effect::Partial(owed) => (unchanged >= STEADY, owed),
            Effect::None if out_of_time => {
                return Err(not_shown(match &sent.before {
                    Some(FocusView::Pending(_)) => NOT_LISTED,
                    _ => NOT_SHOWN,
                }));
            }
            Effect::None => {
                thread::sleep(POLL);
                continue;
            }
        };
        // Where the focus is now is what shows the next input's effect.
        let settled = steady && !matches!(view, FocusView::Pending(_));
        if usable && (settled || out_of_time) {
            return Ok(Standing::Seen {
                view: Some(view),
                owed,
            });
        }
        if out_of_time {
            return Err(not_shown(TAKES_NO_TEXT));
        }
        known = focused_handle(&view);
        thread::sleep(POLL);
    }
}

/// Whether all that the focused element is seen to hold is selected, be it
/// nothing, so that the keys to select all have no more to show.
fn holds_only_selected(view: &FocusView) -> bool {
    matches!(view, FocusView::On(FocusedElement { place: Some(place), .. })
        if place.selection == (0, place.characters))
}

fn focused_handle(view: &FocusView) -> Option<ElementHandle> {
    match view {
        FocusView::On(element) => Some(element.handle.clone()),
        FocusView::Nowhere | FocusView::Pending(_) | FocusView::Unseen(_) => None,
    }
}

fn not_shown(message: &str) -> ActionExecutionFailure {
    ActionExecutionFailure::not_executed(ProtocolError {
        code: ErrorCode::WaitFailed,
        message: message.into(),
        retryable: true,
    })
}

const NOT_SHOWN: &str = "the window did not show in time that it had handled the input before this text: either the focus did not move, and what the focused element holds, its caret and its selection did not change, or the window no longer shows where its focus is. The text was not entered, since that input may still move the focus. It may also have had nothing to change, as a click in a field that had the focus already. See in the picture where the focus is, then send the text as the first action of the next batch";
const NOT_LISTED: &str = "the window did not show where its focus was when the input before this text was sent, as a page that is still loading may not, so nothing shows whether it has handled that input. The text was not entered. See in the picture where the focus is, then send the text as the first action of the next batch";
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

    /// How long the window may show nothing new before this input counts as
    /// not seen to be handled.
    fn time_to_show(&self) -> Duration {
        // A field that gives no text to read never shows what is typed.
        let typed = match (&self.before, self.input) {
            (Some(FocusView::On(FocusedElement { place: Some(_), .. })), Input::Text(typed)) => {
                typed
            }
            _ => 0,
        };
        let owed = match self.owed {
            Owed::Characters(owed) => owed,
            Owed::Nothing | Owed::Caret | Owed::Selection | Owed::CaretAndSelection => 0,
        };
        let characters = typed.saturating_add(owed).clamp(0, PATIENT_CHARACTERS);
        SHOWN_DEADLINE + TYPED_KEY * characters.unsigned_abs()
    }

    /// What may still come of the input before this one, once all of this
    /// one's effect was seen in `view`: nothing, as the application comes to
    /// them in order, unless this one went past it, by accessibility. The
    /// keys that followed a click may still select what the element holds.
    fn owed_after_all(&self, view: &FocusView) -> Owed {
        if self.before.is_none() {
            self.owed
        } else if self.then_select_all && !holds_only_selected(view) {
            Owed::Selection
        } else {
            Owed::Nothing
        }
    }

    /// What `view`, read since, shows of the input.
    fn effect(
        &self,
        view: &FocusView,
        sight: &dyn FocusSight,
    ) -> Result<Effect, ActionExecutionFailure> {
        if matches!(view, FocusView::Unseen(_)) {
            return Ok(Effect::None);
        }
        let Some(before) = &self.before else {
            return Ok(Effect::Whole);
        };
        if self.behind_unseen.is_some() {
            return self.effect_behind_unseen(view, sight);
        }
        let (before, now) = match (before, view) {
            (FocusView::On(before), FocusView::On(now)) => (before, now),
            // On its way from one element to another it is on neither.
            (FocusView::On(_), _) => return Ok(Effect::Partial(Owed::Nothing)),
            // Whatever else is seen first may have had the focus all along.
            (FocusView::Pending(Unshown::Page), FocusView::On(now)) if now.browser_control => {
                return Ok(Effect::Whole);
            }
            (FocusView::Pending(_), _) | (_, FocusView::Pending(_)) => return Ok(Effect::None),
            (before, view) if before == view => return Ok(Effect::None),
            _ => return Ok(Effect::Whole),
        };
        // The agent named the element its text is for, and it has the focus.
        if before.handle != now.handle || self.awaited.as_ref() == Some(&now.handle) {
            return Ok(Effect::Whole);
        }
        // Those keys show nothing in a field that gives no text to read.
        let selects_all = self.input == Input::SelectAll
            && now.takes_text
            && !matches!(self.owed, Owed::Characters(_));
        let (Some(from), Some(to)) = (before.place, now.place) else {
            return Ok(if before.place == now.place && !selects_all {
                Effect::None
            } else {
                Effect::Partial(Owed::Nothing)
            });
        };
        let own_change = from != to
            && match self.owed {
                Owed::Nothing => true,
                Owed::Caret => to.selection.0 != to.selection.1 || to.characters != from.characters,
                Owed::Selection => {
                    to.selection.0 == to.selection.1 || to.characters != from.characters
                }
                Owed::CaretAndSelection => to.characters != from.characters,
                // Typing only adds, once the first of it replaced what was
                // selected. It selects only what a field proposes to complete
                // it with, which begins after it and so ever further on.
                Owed::Characters(_) => {
                    let proposed = from.selection.1 - from.selection.0;
                    to.characters < from.characters - proposed
                        || to.selection.0 != to.selection.1 && to.selection.0 < from.selection.0
                }
            };
        Ok(match self.input {
            // What the input before it may still do is no sign of the typing
            // either: that would leave the rest of it to pass for the effect
            // of the input after the typing.
            Input::Text(typed) if own_change && self.holds_typed(from, to, typed) => Effect::Whole,
            Input::Text(typed)
                if own_change || from != to && matches!(self.owed, Owed::Characters(_)) =>
            {
                let owed = match self.owed {
                    Owed::Characters(owed) => owed,
                    Owed::Nothing | Owed::Caret | Owed::Selection | Owed::CaretAndSelection => 0,
                };
                Effect::Partial(Owed::Characters(owed.saturating_add(typed)))
            }
            Input::Text(_) => Effect::None,
            // The keys may have made the selection by themselves, after a
            // click that shows nothing, so what else it did is given time.
            Input::Click { at, .. }
                if own_change && self.then_select_all && to.selection.0 != to.selection.1 =>
            {
                if self.lands_on(&now.handle, at, sight)? {
                    Effect::Whole
                } else {
                    Effect::Partial(self.owed_after_all(view))
                }
            }
            _ if own_change => Effect::Whole,
            // There is nothing to select in an empty field, and nothing more
            // in one selected whole. Another may yet show its selection.
            Input::SelectAll if selects_all => match self.owed {
                Owed::Caret | Owed::CaretAndSelection if to.characters > 0 => {
                    Effect::Partial(Owed::CaretAndSelection)
                }
                _ if holds_only_selected(view) => Effect::Whole,
                _ => Effect::Partial(Owed::Selection),
            },
            // The browser comes to these keys and to the text after them in
            // order, by itself, so the text goes to an address bar that shows
            // nothing of them, being empty or already selected whole.
            Input::AddressBar { new_tab } if now.browser_control => {
                match (to.characters, new_tab) {
                    (0, _) => Effect::Whole,
                    (_, false) => Effect::Partial(Owed::Selection),
                    // A new tab shows an address bar with nothing in it.
                    (_, true) => Effect::None,
                }
            }
            Input::Click { at, count } if to.characters == 0 || count == 1 => {
                let under = self.lands_on(&now.handle, at, sight)?;
                // Such a click leaves the focus where it is whenever it is
                // handled, and may have shown all there is to show: nothing in
                // an empty field, and nothing where the caret was there before.
                match (under, to.characters) {
                    (false, _) => Effect::None,
                    (true, 0) => Effect::Whole,
                    (true, _) if self.then_select_all => Effect::Partial(Owed::CaretAndSelection),
                    (true, _) => Effect::Partial(Owed::Caret),
                }
            }
            _ => Effect::None,
        })
    }

    /// What `view` shows of a click behind input that was never seen to be
    /// handled. Focus that moved, or a caret, may be the earlier input's
    /// doing, so only where the click was tells: in the text field that has
    /// the focus, where it leaves the focus whenever it is handled.
    fn effect_behind_unseen(
        &self,
        view: &FocusView,
        sight: &dyn FocusSight,
    ) -> Result<Effect, ActionExecutionFailure> {
        let (FocusView::On(now), Input::Click { at, count }) = (view, self.input) else {
            return Ok(Effect::None);
        };
        let places_the_caret = now
            .place
            .is_some_and(|place| count == 1 || place.characters == 0);
        Ok(
            if places_the_caret && now.takes_text && self.lands_on(&now.handle, at, sight)? {
                Effect::Partial(if self.then_select_all {
                    Owed::CaretAndSelection
                } else {
                    Owed::Caret
                })
            } else {
                Effect::None
            },
        )
    }

    /// Whether a click `at` this place is shown to be on `element`: the
    /// window was in one place just before the click and has been seen there
    /// since, and `element` lies under the click there.
    fn lands_on(
        &self,
        element: &ElementHandle,
        at: Option<LogicalPoint>,
        sight: &dyn FocusSight,
    ) -> Result<bool, ActionExecutionFailure> {
        let (Some(at), Some(place)) = (at, self.place) else {
            return Ok(false);
        };
        if !self.stayed.get() {
            let now = sight
                .place(at)
                .map_err(ActionExecutionFailure::not_executed)?;
            if now != Some(place) {
                return Ok(false);
            }
            self.stayed.set(true);
        }
        sight
            .under(element, place, at)
            .map_err(ActionExecutionFailure::not_executed)
    }

    /// Whether the element holds as many characters more as were typed, less
    /// those the typing replaced. Where it replaced as many as it typed, only
    /// the selection's end tells the two apart.
    fn holds_typed(&self, before: TextPlace, now: TextPlace, typed: i32) -> bool {
        let (start, end) = before.selection;
        !matches!(self.owed, Owed::Characters(_))
            && now != before
            && now.selection.0 == now.selection.1
            && now.characters == before.characters - (end - start) + typed
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};

    use waldo_protocol::{Predicate, TextRoutePreference};

    use super::*;

    /// A window that shows each view in turn, and the last one from then on.
    struct Shows {
        views: RefCell<Vec<FocusView>>,
        looks: Cell<usize>,
        /// The element that lies under every point.
        under: Option<&'static str>,
        /// Where the window is at each look for its place, and the last of
        /// them from then on.
        places: RefCell<Vec<Option<LogicalRect>>>,
        /// How many looks the window keeps the focus for.
        held_for: usize,
        /// How long its application takes over each look.
        answers_in: Duration,
    }

    impl Shows {
        fn new(views: impl IntoIterator<Item = FocusView>) -> Self {
            Self {
                views: RefCell::new(views.into_iter().collect()),
                looks: Cell::new(0),
                under: None,
                places: RefCell::new(vec![Some(whole_screen())]),
                held_for: usize::MAX,
                answers_in: Duration::ZERO,
            }
        }
    }

    /// What is shown next: each in turn, and the last from then on.
    fn next<T: Clone>(shown: &RefCell<Vec<T>>) -> T {
        let mut shown = shown.borrow_mut();
        if shown.len() > 1 {
            shown.remove(0)
        } else {
            shown[0].clone()
        }
    }

    fn whole_screen() -> LogicalRect {
        LogicalRect {
            origin: LogicalPoint { x: 0.0, y: 0.0 },
            width: 800.0,
            height: 600.0,
        }
    }

    impl FocusSight for Shows {
        fn view(&self, _: Option<&ElementHandle>) -> Result<FocusView, ProtocolError> {
            self.looks.set(self.looks.get() + 1);
            thread::sleep(self.answers_in);
            Ok(next(&self.views))
        }

        fn place(&self, _: LogicalPoint) -> Result<Option<LogicalRect>, ProtocolError> {
            Ok(next(&self.places))
        }

        fn under(
            &self,
            element: &ElementHandle,
            _: LogicalRect,
            _: LogicalPoint,
        ) -> Result<bool, ProtocolError> {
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
            browser_control: false,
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
        let texts = actions
            .iter()
            .filter(|action| matches!(action, Action::Text { .. }))
            .count();
        let mut trail = FocusTrail::new(texts);
        for (index, action) in actions.iter().enumerate() {
            send(&mut trail, sight, action).map_err(|code| (index, code))?;
        }
        Ok(trail)
    }

    /// Sends `action` as the next of the batch `trail` follows, or says why
    /// it was refused.
    fn send(trail: &mut FocusTrail, sight: &Shows, action: &Action) -> Result<(), ErrorCode> {
        let token = waldo_controller::test_batch::token();
        trail
            .before(action, None, sight, &token)
            .map_err(|failure| {
                assert!(matches!(
                    failure,
                    ActionExecutionFailure::NotExecuted { .. }
                ));
                failure.error().code
            })?;
        trail.after(action, &ActionRoute::VirtualKeyboard.into(), None);
        Ok(())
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
        let sight = Shows::new([field("name", 5)]);
        assert_eq!(
            run(&sight, &[chord(&["ctrl", "n"]), text("note")]).unwrap_err(),
            (1, ErrorCode::WaitFailed)
        );
    }

    #[test]
    fn a_window_slow_to_answer_is_given_longer_to_show_where_the_focus_went() {
        // The key's effect shows only after the two seconds that a window
        // quick to answer has.
        let mut views = vec![field("name", 5); 10];
        views.push(field("password", 0));
        let mut sight = Shows::new(views);
        sight.answers_in = Duration::from_millis(250);
        run(&sight, &[chord(&["tab"]), text("secret")]).unwrap();
        assert_eq!(sight.looks.get(), 11);
    }

    #[test]
    fn a_later_inputs_effect_does_not_stand_in_for_an_earlier_ones() {
        let mut trail = FocusTrail::new(1);
        let unmoved = Shows::new([field("name", 5)]);
        send(&mut trail, &unmoved, &chord(&["ctrl", "n"])).unwrap();
        send(&mut trail, &unmoved, &chord(&["tab"])).unwrap();
        let moved = Shows::new([field("password", 0)]);
        assert_eq!(
            send(&mut trail, &moved, &text("x")).unwrap_err(),
            ErrorCode::WaitFailed
        );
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
    fn a_press_is_on_the_field_only_where_the_window_stayed_in_a_known_place() {
        let moved = LogicalRect {
            width: 400.0,
            ..whole_screen()
        };
        for (places, entered) in [
            (vec![Some(whole_screen())], true),
            (vec![None], false),
            (vec![Some(whole_screen()), None], false),
            (vec![Some(whole_screen()), Some(moved)], false),
            (vec![None, Some(whole_screen())], false),
            // It is over the window for a moment that something else lies.
            (vec![Some(moved), None, None, Some(moved)], true),
        ] {
            let mut sight = Shows::new([field("name", 0)]);
            sight.under = Some("name");
            sight.places = RefCell::new(places.clone());
            let result = run(&sight, &[click(), text("alice")]);
            assert_eq!(result.is_ok(), entered, "{places:?}");
        }
    }

    fn drag() -> Action {
        Action::PointerDrag {
            from: LogicalPoint { x: 5.0, y: 5.0 },
            to: LogicalPoint { x: 9.0, y: 9.0 },
            button: PointerButton::Primary,
            duration_ms: 1,
        }
    }

    #[test]
    fn a_click_in_a_field_takes_the_text_there_whatever_input_before_it_went_unseen() {
        let on_name = |views: Vec<FocusView>, actions: &[Action]| {
            let mut sight = Shows::new(views);
            sight.under = Some("name");
            run(&sight, actions).map(|_| ())
        };
        let clicked = [drag(), click(), text("alice")];
        for held in [field("name", 0), field("name", 5)] {
            on_name(vec![held], &clicked).unwrap();
        }
        // The click may be what moves the focus there, and the keys to select
        // all may follow it.
        let mut moved = vec![field("other", 3); 130];
        moved.push(field("name", 5));
        on_name(moved, &clicked).unwrap();
        let replaced = [drag(), click(), chord(&ALL), text("alice")];
        on_name(vec![field("name", 5)], &replaced).unwrap();
        // The text that then shows is behind all of it, so what follows is
        // judged as ever.
        let filled = [&clicked[..], &[chord(&["tab"]), text("secret")]].concat();
        let shown = |last| [vec![field("name", 0); 140], vec![field("name", 5); 5], last].concat();
        on_name(shown(vec![field("password", 0)]), &filled).unwrap();
        assert_eq!(
            on_name(shown(vec![]), &filled),
            Err((4, ErrorCode::WaitFailed))
        );
    }

    #[test]
    fn input_that_went_unseen_still_holds_text_back_without_a_click_in_a_field() {
        let refused = |under, focus: FocusView, actions: &[Action]| {
            let mut sight = Shows::new([focus]);
            sight.under = under;
            assert_eq!(
                run(&sight, actions).unwrap_err(),
                (actions.len() - 1, ErrorCode::WaitFailed),
                "{actions:?}"
            );
        };
        // Nothing shows that the click was on the field with the focus.
        refused(None, field("name", 0), &[drag(), click(), text("x")]);
        // What it was on takes no text.
        let button = element("open", false, 0, 0);
        refused(Some("open"), button, &[drag(), click(), text("x")]);
        // The input after it may still move the focus.
        let then_key = [drag(), click(), chord(&["F8"]), text("x")];
        refused(Some("name"), field("name", 0), &then_key);
        // The window stops showing its focus, which the input before the click
        // may have moved.
        for before in [field("name", 5), FocusView::Nowhere] {
            let mut trail = FocusTrail::new(1);
            let mut shown = Shows::new([before]);
            shown.under = Some("name");
            send(&mut trail, &shown, &drag()).unwrap();
            send(&mut trail, &shown, &click()).unwrap();
            shown.views = RefCell::new(vec![FocusView::Unseen("not searched whole".into())]);
            assert_eq!(
                send(&mut trail, &shown, &text("x")),
                Err(ErrorCode::WaitFailed)
            );
        }

        // A window that took the focus keeps it from the text.
        let mut left = Shows::new([field("name", 0)]);
        left.under = Some("name");
        left.held_for = 2;
        let token = waldo_controller::test_batch::token();
        let mut trail = FocusTrail::new(1);
        send(&mut trail, &left, &drag()).unwrap();
        send(&mut trail, &left, &click()).unwrap();
        left.held_for = usize::MAX;
        let refusal = trail.before(&text("x"), None, &left, &token).unwrap_err();
        assert_eq!(refusal.error().code, ErrorCode::FocusChanged);
    }

    #[test]
    fn only_a_click_that_can_do_no_more_than_place_the_caret_passes_unseen() {
        let click_with = |button, count| Action::PointerClick {
            position: LogicalPoint { x: 1.0, y: 1.0 },
            button,
            count,
        };
        let hold = Action::Key {
            key: "ctrl".into(),
            state: InputState::Pressed,
        };
        let plain = click_with(PointerButton::Primary, 1);
        let on_name = |actions: &[Action]| {
            let mut sight = Shows::new([field("name", 5)]);
            sight.under = Some("name");
            run(&sight, actions)
        };
        on_name(&[plain.clone(), text("x")]).unwrap();
        for actions in [
            vec![click_with(PointerButton::Secondary, 1), text("x")],
            vec![click_with(PointerButton::Primary, 2), text("x")],
            vec![hold, plain.clone(), text("x")],
        ] {
            let last = actions.len() - 1;
            assert_eq!(
                on_name(&actions).unwrap_err(),
                (last, ErrorCode::WaitFailed),
                "{actions:?}"
            );
        }

        // The caret the click may still place is no sign of a key after it,
        // and a selection is.
        let unmoved = vec![field("name", 5); 30];
        for (after, handled) in [
            (element("name", true, 5, 5), true),
            (
                FocusView::On(FocusedElement {
                    handle: ElementHandle("name".into()),
                    takes_text: true,
                    place: Some(TextPlace {
                        characters: 5,
                        caret: 2,
                        selection: (2, 2),
                    }),
                    browser_control: false,
                }),
                false,
            ),
        ] {
            let mut sight = Shows::new(unmoved.iter().cloned().chain([after]));
            sight.under = Some("name");
            let actions = [plain.clone(), chord(&["F8"]), text("x")];
            assert_eq!(run(&sight, &actions).is_ok(), handled);
        }
    }

    const ALL: [&str; 2] = ["ctrl", "a"];

    #[test]
    fn a_field_with_nothing_more_to_select_takes_the_text_after_the_keys_to_select_all() {
        // Empty, or selected whole by the Tab that led to it, it shows
        // nothing. One that shows no selection at all is given time to.
        let unread = FocusView::On(FocusedElement {
            handle: ElementHandle("name".into()),
            takes_text: true,
            place: None,
            browser_control: false,
        });
        for (held, looks) in [
            (field("name", 0), Some(2)),
            (element("name", true, 5, 5), Some(2)),
            (field("name", 5), None),
            (unread, None),
        ] {
            let sight = Shows::new([held]);
            run(&sight, &[chord(&ALL), text("bob")]).unwrap();
            assert!(looks.is_none_or(|looks| looks == sight.looks.get()));
        }
        // The keys may be pressed one by one.
        let hold = |key: &str| Action::Key {
            key: key.into(),
            state: InputState::Pressed,
        };
        let sight = Shows::new([field("name", 0)]);
        run(&sight, &[hold("ctrl"), hold("a"), text("bob")]).unwrap();

        // What takes no text may do anything with them.
        let list = Shows::new([element("list", false, 0, 0)]);
        assert_eq!(
            run(&list, &[chord(&ALL), text("bob")]).unwrap_err(),
            (1, ErrorCode::WaitFailed)
        );
    }

    #[test]
    fn a_selection_made_after_a_click_shows_that_the_click_left_the_focus() {
        // Nothing shows where the click was, as in a window whose place is not known.
        let actions = [click(), chord(&ALL), text("bob")];
        let held = || vec![field("name", 5); 20];
        let mut views = held();
        views.push(element("name", true, 5, 5));
        run(&Shows::new(views), &actions).unwrap();

        // The click may have been in another field that takes its time, or
        // on something that opens a window.
        for unshown in [field("name", 5), field("name", 0)] {
            assert_eq!(
                run(&Shows::new([unshown]), &actions).unwrap_err(),
                (2, ErrorCode::WaitFailed)
            );
        }
        let mut views = held();
        views.push(element("open", false, 0, 0));
        assert_eq!(
            run(&Shows::new(views), &actions).unwrap_err(),
            (2, ErrorCode::WaitFailed)
        );
        // A window that it opens just after is waited for.
        let mut opens = Shows::new([field("name", 5), element("name", true, 5, 5)]);
        opens.held_for = 10;
        assert_eq!(
            run(&opens, &actions).unwrap_err(),
            (2, ErrorCode::FocusChanged)
        );

        // In the field it is known to be in, an empty one too, it needs
        // neither sign.
        for held in [field("name", 0), field("name", 5)] {
            let mut sight = Shows::new([held]);
            sight.under = Some("name");
            run(&sight, &actions).unwrap();
        }
    }

    #[test]
    fn a_late_selection_of_all_is_not_taken_for_the_effect_of_a_key_after_it() {
        let selected = || element("name", true, 5, 5);
        let caret = FocusView::On(FocusedElement {
            handle: ElementHandle("name".into()),
            takes_text: true,
            place: Some(TextPlace {
                characters: 5,
                caret: 2,
                selection: (2, 2),
            }),
            browser_control: false,
        });
        let refused = |under, actions: &[Action], shown: Vec<FocusView>| {
            let mut sight = Shows::new(shown.clone());
            sight.under = under;
            let last = actions.len() - 1;
            assert_eq!(
                run(&sight, actions).unwrap_err(),
                (last, ErrorCode::WaitFailed),
                "{shown:?}"
            );
            // The field the Tab leads to is the one the text is for.
            let mut sight = Shows::new(shown.into_iter().chain([field("password", 0)]));
            sight.under = under;
            run(&sight, actions).unwrap();
        };
        let unmoved = || vec![field("name", 5); 30];
        let then = |views: Vec<FocusView>, late: &[FocusView]| {
            views.into_iter().chain(late.iter().cloned()).collect()
        };
        let tabbed = [chord(&ALL), chord(&["tab"]), text("secret")];
        refused(None, &tabbed, then(unmoved(), &[selected()]));

        let clicked = [&[click()], &tabbed[..]].concat();
        // The click has moved the focus, and the selection comes after.
        let moved = vec![field("other", 3), field("name", 5)];
        refused(None, &clicked, then(moved, &[selected()]));
        // The click has placed the caret.
        let placed = vec![field("name", 5), caret.clone()];
        refused(None, &clicked, then(placed, &[selected()]));
        // Neither the click nor the keys have shown anything.
        let late = [caret.clone(), selected()];
        refused(Some("name"), &clicked, then(unmoved(), &late));

        // Text typed after them shows nothing either, and the caret that the
        // click then places is not taken for the first of it.
        let typed = [
            &[click(), chord(&ALL)],
            &[text("alice"), chord(&["tab"]), text("secret")][..],
        ]
        .concat();
        let mut sight = Shows::new(then([unmoved(), vec![caret; 40]].concat(), &[selected()]));
        sight.under = Some("name");
        assert_eq!(run(&sight, &typed).unwrap_err(), (4, ErrorCode::WaitFailed));
    }

    fn address_bar(characters: i32, selected: i32) -> FocusView {
        let FocusView::On(field) = element("address", true, characters, selected) else {
            unreachable!("an element has the focus");
        };
        FocusView::On(FocusedElement {
            browser_control: true,
            ..field
        })
    }

    #[test]
    fn the_keys_to_the_address_bar_need_no_other_sign_in_the_address_bar() {
        let run_from = |view: FocusView, keys: &[&str]| {
            run(&Shows::new([view]), &[chord(keys), text("example.org")])
        };
        let hold = Action::Key {
            key: "ctrl".into(),
            state: InputState::Pressed,
        };
        let l = Action::Key {
            key: "l".into(),
            state: InputState::Pressed,
        };
        for bar in [address_bar(0, 0), address_bar(9, 9)] {
            run_from(bar.clone(), &["ctrl", "l"]).unwrap();
            run_from(bar.clone(), &["alt", "d"]).unwrap();
            run(&Shows::new([bar]), &[hold.clone(), l.clone(), text("x")]).unwrap();
        }
        run_from(address_bar(0, 0), &["ctrl", "t"]).unwrap();
        // The selection the first keys may still make is no sign of the next,
        // which may yet open a window. An end to it is.
        let (caret, whole) = (address_bar(9, 0), address_bar(9, 9));
        for (before, after, handled) in [(&caret, &whole, false), (&whole, &caret, true)] {
            let mut views = vec![before.clone(); 30];
            views.push(after.clone());
            let actions = [chord(&["ctrl", "l"]), chord(&["F8"]), text("x")];
            assert_eq!(run(&Shows::new(views), &actions).is_ok(), handled);
        }
        for (view, keys) in [
            (address_bar(9, 9), ["ctrl", "t"]),
            (address_bar(0, 0), ["ctrl", "n"]),
            (field("name", 0), ["ctrl", "l"]),
            (field("name", 5), ["alt", "d"]),
        ] {
            assert_eq!(
                run_from(view, &keys).unwrap_err(),
                (1, ErrorCode::WaitFailed),
                "{keys:?}"
            );
        }
    }

    #[test]
    fn a_page_listed_only_after_the_input_shows_nothing_of_it() {
        let unlisted = || FocusView::Pending(Unshown::Page);
        let text_after = |before: Unshown, after: FocusView| {
            let mut trail = FocusTrail::new(1);
            let before = Shows::new([FocusView::Pending(before)]);
            send(&mut trail, &before, &chord(&["F8"])).unwrap();
            send(&mut trail, &Shows::new([after]), &text("x"))
        };
        for after in [field("name", 0), unlisted()] {
            assert_eq!(text_after(Unshown::Page, after), Err(ErrorCode::WaitFailed));
        }
        // The browser's own address bar is listed from the start, unless its
        // window was yet to be told from another.
        text_after(Unshown::Page, address_bar(0, 0)).unwrap();
        assert_eq!(
            text_after(Unshown::Which, address_bar(0, 0)),
            Err(ErrorCode::WaitFailed)
        );
        // A page that takes a moment to be listed, or to say what in it has the
        // focus, is waited for.
        for first in [unlisted(), FocusView::Nowhere] {
            let sight = Shows::new([first, field("name", 5), field("password", 0)]);
            run(&sight, &[chord(&["tab"]), text("x")]).unwrap();
            assert_eq!(sight.looks.get(), 3);
        }
    }

    #[test]
    fn a_page_busy_with_every_key_is_given_time_for_each_character() {
        let sent = |before, owed, input| Sent {
            before: Some(before),
            owed,
            input,
            awaited: None,
            then_select_all: false,
            place: None,
            stayed: Cell::new(false),
            behind_unseen: None,
        };
        let typed = Input::Text(19);
        let time = |sent: Sent| sent.time_to_show().as_millis();
        assert_eq!(time(sent(field("name", 0), Owed::Nothing, typed)), 11_500);
        let owed = Owed::Characters(19);
        assert_eq!(time(sent(field("name", 4), owed, Input::Other)), 11_500);
        assert_eq!(time(sent(FocusView::Nowhere, Owed::Nothing, typed)), 2_000);
        assert_eq!(
            time(sent(field("name", 0), Owed::Nothing, Input::Text(i32::MAX))),
            32_000
        );
    }

    #[test]
    fn typing_over_as_many_characters_is_seen_by_the_selection_it_ends() {
        let selected = element("name", true, 5, 5);
        let actions = [text("carol"), chord(&["ctrl", "n"]), text("x")];
        // The first of the typing arrives while the chord is still to come.
        let mut views = vec![selected; 4];
        views.extend([field("name", 1), field("name", 5)]);
        let sight = Shows::new(views);
        assert_eq!(
            run(&sight, &actions).unwrap_err(),
            (2, ErrorCode::WaitFailed)
        );
    }

    #[test]
    fn text_after_a_confirmed_focus_behind_input_goes_only_to_what_takes_text() {
        let focus = Action::Accessibility {
            element: ElementHandle("open".into()),
            operation: AccessibilityOperation::Focus {},
        };
        let actions = [chord(&["tab"]), focus.clone(), text("secret")];
        let button = element("open", false, 0, 0);
        let tabbed = [field("name", 5), field("password", 0)];
        let onto = |view: &FocusView| Shows::new(tabbed.iter().chain([view]).cloned());
        assert_eq!(
            run(&onto(&button), &actions).unwrap_err(),
            (2, ErrorCode::WaitFailed)
        );
        run(&onto(&field("note", 3)), &actions).unwrap();
        let waited = [
            chord(&["tab"]),
            focus,
            wait_for_focus("open"),
            text("secret"),
        ];
        run(&onto(&button), &waited).unwrap();
    }

    #[test]
    fn a_window_that_stops_showing_its_focus_has_shown_only_a_field_left() {
        let unseen = || FocusView::Unseen("not searched whole".into());
        run(
            &Shows::new([field("name", 5), unseen()]),
            &[chord(&["tab"]), text("x")],
        )
        .unwrap();
        let mut trail = FocusTrail::new(1);
        let nowhere = Shows::new([FocusView::Nowhere]);
        send(&mut trail, &nowhere, &chord(&["tab"])).unwrap();
        assert_eq!(
            send(&mut trail, &Shows::new([unseen()]), &text("x")),
            Err(ErrorCode::WaitFailed)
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
    fn a_selection_is_told_from_typing_that_still_arrives() {
        // The field stops short of the five characters, and the rest arrives
        // only after the key that follows them.
        let shown = |short: FocusView, last: FocusView| {
            let mut views = vec![field("name", 0)];
            views.extend(vec![short; 40]);
            views.extend([field("name", 5), last]);
            let actions = [text("alice"), chord(&["ctrl", "a"]), text("bob")];
            run(&Shows::new(views), &actions)
        };
        shown(field("name", 3), element("name", true, 5, 5)).unwrap();
        // The field proposes to complete what was typed, which it selects, and
        // the next character can do away with the proposal.
        let proposal = |typed| element("name", true, 9, 9 - typed);
        for (short, last) in [
            (field("name", 3), proposal(5)),
            (proposal(3), field("name", 5)),
        ] {
            assert_eq!(shown(short, last).unwrap_err(), (2, ErrorCode::WaitFailed));
        }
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
        let modifiers = [hold, chord(&["shift", "ctrl"])];
        assert!(!run(&sight, &modifiers).unwrap().input_sent());
        run(&sight, &[&modifiers[..], &[text("alice")]].concat()).unwrap();
        assert_eq!(sight.looks.get(), 0);
    }
}
