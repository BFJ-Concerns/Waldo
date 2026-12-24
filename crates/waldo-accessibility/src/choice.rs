//! Choosing an element among its parent's, such as an option in a list.

use std::{
    thread,
    time::{Duration, Instant},
};

use atspi_common::{Interface, InterfaceSet, ObjectRefOwned, State};
use waldo_action::ActionExecutionFailure;
use waldo_controller::ExecutionToken;
use waldo_protocol::{ActionRoute, ErrorCode, ProtocolError};

use crate::{
    ACCESSIBLE, ACTION, GECKO, ObjectKey, ReadError, SELECTION, action_names, after_dispatch,
    bus::{Bus, Object},
    confirm_resolved, object_key, proxy, read_before_action, read_states, require_interface,
    require_true, required, stale_target, toolkit,
};

/// How long an element has to show as selected once it was chosen. Browsers
/// accept the choice before the page has made it.
const SELECTION_DEADLINE: Duration = Duration::from_secs(1);
const SELECTION_POLL: Duration = Duration::from_millis(20);
/// What browsers name the action that chooses an option.
const SELECT: &str = "select";
/// What Firefox names it on an option of an open drop-down, and on one a page
/// draws for itself.
const FIREFOX_CHOICE: &str = "click";
/// The roles of what holds options that their parent can only highlight.
const HIGHLIGHTING: [&str; 3] = ["combo box", "menu", "popup menu"];
/// How far above an option its drop-down is looked for. GTK 4 puts five
/// elements between the two.
const HIGHLIGHTING_DEPTH: usize = 10;
/// Refuses an option that would be highlighted and not chosen.
const ONLY_HIGHLIGHTED: &str = "the element is in a drop-down or a menu whose application only highlights what is selected there through accessibility, and does not choose it; nothing was sent. Its own Click action chooses it where it lists one. Otherwise it takes the keyboard or the pointer, with the drop-down open in the window that has focus";

/// Selects the element at `key`, whose interfaces are `interfaces`, and
/// returns once it is seen to be selected.
///
/// An element already selected is left as it is, since asking again can clear
/// it. A browser's option is chosen by its own action, as a person's click
/// would: Firefox does not tell the page of a choice made through the parent,
/// and Chromium refuses one in a drop-down. Any other element is chosen
/// through its parent, save in a drop-down or a menu: GTK and Qt then move the
/// highlight, show the option as selected and keep the value they had, so it is
/// refused, whether or not it shows as selected already. `window_held` is
/// called immediately before the change is sent.
pub(crate) fn select(
    bus: &Bus<'_>,
    key: &ObjectKey,
    accessible: &Object<'_>,
    interfaces: &InterfaceSet,
    window_held: &dyn Fn() -> Result<(), ActionExecutionFailure>,
    cancellation: &ExecutionToken,
) -> Result<(), ActionExecutionFailure> {
    let states = read_before_action(read_states(accessible))?;
    let already = states.contains(State::Selected);
    if interfaces.contains(Interface::Action) {
        let actions = proxy(bus, key, ACTION).map_err(ActionExecutionFailure::not_executed)?;
        let names = read_before_action(action_names(&actions))?;
        let named = |wanted: &str| names.iter().position(|name| name == wanted);
        let mut index = named(SELECT);
        if index.is_none()
            && let Some(click) = named(FIREFOX_CHOICE)
            && read_before_action(toolkit(bus, key))?.as_deref() == Some(GECKO)
        {
            index = Some(click);
        }
        if let Some(index) = index {
            if already {
                return Ok(());
            }
            window_held()?;
            require_true(
                actions.call("DoAction", &(index as i32)),
                "select accessibility element",
            )?;
            let was_showing = states.contains(State::Showing);
            return confirm_selected(cancellation, || chosen(accessible, was_showing));
        }
    }

    let parent = read_before_action(parent_of(accessible))?;
    if let Some(parent) = &parent
        && read_before_action(only_highlights(bus, parent))?
    {
        return Err(ActionExecutionFailure::not_executed(
            ProtocolError::unsupported_capability(ONLY_HIGHLIGHTED),
        ));
    }
    if already {
        return Ok(());
    }
    // An element with no parent has nothing to select it, and a
    // fresh handle for it would have no parent either.
    let Some(parent) = parent else {
        return Err(ActionExecutionFailure::not_executed(
            ProtocolError::unsupported_capability(
                "accessibility element has no parent that could select it",
            ),
        ));
    };
    let index: i32 = read_before_action(required(
        accessible,
        accessible.call("GetIndexInParent", &()),
        "resolve selection index",
    ))?;
    // An element that gives no index in its parent cannot be
    // named to the parent, and a fresh handle for it would give
    // none either.
    if index < 0 {
        return Err(ActionExecutionFailure::not_executed(
            ProtocolError::unsupported_capability(
                "accessibility element gives no index in its parent to select it by",
            ),
        ));
    }
    let parent_accessible =
        proxy(bus, &parent, ACCESSIBLE).map_err(ActionExecutionFailure::not_executed)?;
    let parent_interfaces: InterfaceSet = read_before_action(required(
        &parent_accessible,
        parent_accessible.call("GetInterfaces", &()),
        "read selection parent interfaces",
    ))?;
    require_interface(&parent_interfaces, Interface::Selection, "selection")?;
    let indexed_child: ObjectRefOwned = read_before_action(required(
        &parent_accessible,
        parent_accessible.call("GetChildAtIndex", &index),
        "resolve indexed selection child",
    ))?;
    if object_key(&indexed_child).as_ref() != Some(key) {
        return Err(ActionExecutionFailure::not_executed(stale_target(
            "accessibility selection parent no longer contains the observed child",
        )));
    }
    let selection = proxy(bus, &parent, SELECTION).map_err(ActionExecutionFailure::not_executed)?;
    window_held()?;
    require_true(
        selection.call("SelectChild", &index),
        "select accessibility element",
    )?;
    confirm_selected(cancellation, || {
        selection
            .call("IsChildSelected", &index)
            .map_err(|error| after_dispatch("verify selected accessibility child", error))
    })
}

fn parent_of(accessible: &Object<'_>) -> Result<Option<ObjectKey>, ReadError> {
    let parent: ObjectRefOwned = required(
        accessible,
        accessible.get_property("Parent"),
        "resolve selection parent",
    )?;
    Ok(object_key(&parent))
}

/// Whether `parent`, or something above it, is a drop-down or a menu, where an
/// option selected through its parent is highlighted and not chosen.
fn only_highlights(bus: &Bus<'_>, parent: &ObjectKey) -> Result<bool, ReadError> {
    let mut above = Some(parent.clone());
    for _ in 0..HIGHLIGHTING_DEPTH {
        let Some(key) = above else { break };
        let accessible = proxy(bus, &key, ACCESSIBLE)?;
        let role: String = required(
            &accessible,
            accessible.call("GetRoleName", &()),
            "read the role of what holds the element",
        )?;
        if HIGHLIGHTING.contains(&role.as_str()) {
            return Ok(true);
        }
        above = parent_of(&accessible)?;
    }
    Ok(false)
}

/// Whether an option asked to be chosen now shows as selected, or has left
/// the screen that showed it, as an option does when its choice closes the
/// menu it was in. Firefox goes on answering for such an option, as defunct.
fn chosen(accessible: &Object<'_>, was_showing: bool) -> Result<bool, ActionExecutionFailure> {
    match read_states(accessible) {
        Ok(states) => {
            let left = !states.contains(State::Showing) || states.contains(State::Defunct);
            Ok(states.contains(State::Selected) || was_showing && left)
        }
        Err(ReadError::Gone) if was_showing => Ok(true),
        read => confirm_resolved(read).map(|_| false).map_err(|error| {
            ActionExecutionFailure::indeterminate(ActionRoute::Accessibility, error)
        }),
    }
}

/// Asks `selected` until it says so. An element that is not seen to be
/// selected by the deadline leaves the action indeterminate.
fn confirm_selected(
    cancellation: &ExecutionToken,
    selected: impl Fn() -> Result<bool, ActionExecutionFailure>,
) -> Result<(), ActionExecutionFailure> {
    let deadline = Instant::now() + SELECTION_DEADLINE;
    loop {
        if selected()? {
            return Ok(());
        }
        let now = Instant::now();
        let message = if cancellation.is_cancelled() {
            "the application accepted the selection, but the batch was stopped before the element showed as selected"
        } else if now >= deadline {
            "the application accepted the selection, but the element did not show as selected before the deadline"
        } else {
            thread::sleep(SELECTION_POLL.min(deadline - now));
            continue;
        };
        return Err(ActionExecutionFailure::indeterminate(
            ActionRoute::Accessibility,
            ProtocolError {
                code: ErrorCode::VerificationFailed,
                message: message.to_owned(),
                retryable: false,
            },
        ));
    }
}
