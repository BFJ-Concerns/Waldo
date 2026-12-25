//! Choosing an element among its parent's, such as an option in a list.

use std::{
    thread,
    time::{Duration, Instant},
};

use atspi_common::{Interface, InterfaceSet, ObjectRefOwned, State, StateSet};
use waldo_action::ActionExecutionFailure;
use waldo_controller::ExecutionToken;
use waldo_protocol::{ActionRoute, ErrorCode, ProtocolError};

use crate::{
    ACCESSIBLE, ACTION, CHROMIUM, GECKO, ObjectKey, OrGone as _, PAGE_ROLE, ReadError, SELECTION,
    action_names, after_dispatch,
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
/// What browsers name the action that does what a click on an element does,
/// where they do not name it `select`. The name follows how the page listens
/// for the click and what the element is, and an element lists one of them.
const CLICKS: [&str; 6] = [
    "click",
    "press",
    "switch",
    "activate",
    "clickAncestor",
    "doDefault",
];
/// The roles of what holds options and can close as one of them is chosen.
const MENUS: [&str; 4] = ["menu", "popup menu", "menu bar", "list box"];
/// How far above an option its menu and its page are looked for.
const MENU_DEPTH: usize = 128;
/// The role of what holds an application's windows.
const APPLICATION_ROLE: &str = "application";
const MENU_ITEM: &str = "menu item";
const TAB: &str = "page tab";
/// Refuses what a browser does not list as something to choose.
const NOT_SELECTABLE: &str = "the browser does not list the element as one that can be selected; nothing was sent. An action the element lists may do what is wanted";
/// Refuses what a browser lists as disabled, which it may tell the page of all
/// the same.
const DISABLED: &str = "the browser lists the element as disabled, so it cannot be chosen as things stand; nothing was sent";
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
/// it. In a browser an option, a tab, a tree item or a row is chosen by its own
/// action, as a person's click would: Firefox does not tell the page of a
/// choice made through the parent, and Chromium refuses one. Any other element
/// is chosen through its parent, save in a drop-down or a menu: GTK and Qt then
/// move the highlight, show the option as selected and keep the value they had,
/// so it is refused, whether or not it shows as selected already. `window_held`
/// is called before the last read, of the place in a list that names the target,
/// and before an element already selected is left.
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
    if let Some(CHROMIUM | GECKO) = read_before_action(toolkit(bus, key))?.as_deref() {
        if already {
            return window_held();
        }
        return click(
            bus,
            key,
            accessible,
            interfaces,
            states,
            window_held,
            cancellation,
        );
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
        return window_held();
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
    let selection = proxy(bus, &parent, SELECTION).map_err(ActionExecutionFailure::not_executed)?;
    // The parent is told the child by its index, which another child has once
    // one before it is added or removed, so which child has it is the last
    // thing read before the call.
    window_held()?;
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
    require_true(
        selection.call("SelectChild", &index),
        "select accessibility element",
    )?;
    confirm_selected(cancellation, || {
        selection
            .call("IsChildSelected", &index)
            .map_err(|error| after_dispatch("verify selected accessibility child", error))
    })?;
    // Children that moved between the read above and the selection leave
    // another child at the index selected.
    let indexed_child: ObjectRefOwned = parent_accessible
        .call("GetChildAtIndex", &index)
        .map_err(|error| after_dispatch("confirm which accessibility child was selected", error))?;
    if object_key(&indexed_child).as_ref() != Some(key) {
        return Err(not_seen_selected(
            "the elements beside the selected one changed while it was selected, so another may have been selected in its place",
        ));
    }
    Ok(())
}

/// Chooses an element of a browser, in `states`, by the action of its own that
/// does what a click there does.
fn click(
    bus: &Bus<'_>,
    key: &ObjectKey,
    accessible: &Object<'_>,
    interfaces: &InterfaceSet,
    states: StateSet,
    window_held: &dyn Fn() -> Result<(), ActionExecutionFailure>,
    cancellation: &ExecutionToken,
) -> Result<(), ActionExecutionFailure> {
    let not_selectable = || {
        ActionExecutionFailure::not_executed(ProtocolError::unsupported_capability(NOT_SELECTABLE))
    };
    if !interfaces.contains(Interface::Action) {
        return Err(not_selectable());
    }
    if !states.contains(State::Enabled) {
        return Err(ActionExecutionFailure::not_executed(
            ProtocolError::unsupported_capability(DISABLED),
        ));
    }
    let role = read_before_action(role_of(accessible))?;
    // Chrome does not mark the tabs of its own window as selectable, nor
    // Firefox the items of a menu that a page draws.
    let selectable = states.contains(State::Selectable) || role == MENU_ITEM || role == TAB;
    let menu = if shows(states) {
        read_before_action(OpenMenu::around(bus, accessible))?
    } else {
        None
    };
    let actions = proxy(bus, key, ACTION).map_err(ActionExecutionFailure::not_executed)?;
    // The browser is told the action by its place in its list, which it may
    // change at any time, so the names are the last thing read.
    window_held()?;
    let names = read_before_action(action_names(&actions))?;
    let named = |wanted: &str| names.iter().position(|name| name == wanted);
    let select = named(SELECT);
    let clicks = || CLICKS.into_iter().find_map(named).filter(|_| selectable);
    let Some(index) = select.or_else(clicks) else {
        return Err(not_selectable());
    };
    require_true(
        actions.call("DoAction", &(index as i32)),
        "select accessibility element",
    )?;
    confirm_selected(cancellation, || chosen(bus, accessible, menu.as_ref()))
}

/// Whether an element in `states` is there and on the screen. Firefox goes on
/// answering for one that has gone, as defunct.
fn shows(states: StateSet) -> bool {
    states.contains(State::Showing) && !states.contains(State::Defunct)
}

/// A menu or a list that was on the screen before one of its options was
/// chosen.
struct OpenMenu {
    menu: ObjectKey,
    /// The page the menu is in, or the window where it is the browser's own.
    page: ObjectKey,
}

impl OpenMenu {
    /// The menu that shows `option`; `None` where nothing that can close
    /// does.
    fn around(bus: &Bus<'_>, option: &Object<'_>) -> Result<Option<Self>, ReadError> {
        let mut menu = None;
        let mut below = None;
        let mut above = parent_of(option)?;
        for _ in 0..MENU_DEPTH {
            let Some(key) = above else { break };
            let holder = proxy(bus, &key, ACCESSIBLE)?;
            let role = role_of(&holder)?;
            if role == APPLICATION_ROLE {
                break;
            }
            if menu.is_none() && MENUS.contains(&role.as_str()) {
                if !shows(read_states(&holder)?) {
                    return Ok(None);
                }
                menu = Some(key.clone());
            }
            above = parent_of(&holder)?;
            below = Some(key.clone());
            if role == PAGE_ROLE {
                break;
            }
        }
        Ok(menu.zip(below).map(|(menu, page)| Self { menu, page }))
    }

    /// Whether the menu has closed. It is a failure where what it was in is no
    /// longer on the screen either, since the menu then went for that reason.
    fn closed(&self, bus: &Bus<'_>) -> Result<bool, ActionExecutionFailure> {
        let shown = |key| {
            let states = proxy(bus, key, ACCESSIBLE)
                .map_err(ReadError::from)
                .and_then(|element| read_states(&element))
                .or_gone()
                .map_err(|error| {
                    ActionExecutionFailure::indeterminate(ActionRoute::Accessibility, error)
                })?;
            Ok(states.is_some_and(shows))
        };
        if shown(&self.menu)? {
            return Ok(false);
        }
        if shown(&self.page)? {
            return Ok(true);
        }
        Err(not_seen_selected(
            "the application accepted the selection, but the page or the window the element was in went away before the element showed as selected",
        ))
    }
}

pub(crate) fn parent_of(accessible: &Object<'_>) -> Result<Option<ObjectKey>, ReadError> {
    let parent: ObjectRefOwned = required(
        accessible,
        accessible.get_property("Parent"),
        "resolve selection parent",
    )?;
    Ok(object_key(&parent))
}

fn role_of(accessible: &Object<'_>) -> Result<String, ReadError> {
    required(
        accessible,
        accessible.call("GetRoleName", &()),
        "read the role of the element or of what holds it",
    )
}

/// Whether `parent`, or something above it, is a drop-down or a menu, where an
/// option selected through its parent is highlighted and not chosen.
fn only_highlights(bus: &Bus<'_>, parent: &ObjectKey) -> Result<bool, ReadError> {
    let mut above = Some(parent.clone());
    for _ in 0..HIGHLIGHTING_DEPTH {
        let Some(key) = above else { break };
        let accessible = proxy(bus, &key, ACCESSIBLE)?;
        let role = role_of(&accessible)?;
        if HIGHLIGHTING.contains(&role.as_str()) {
            return Ok(true);
        }
        above = parent_of(&accessible)?;
    }
    Ok(false)
}

/// Whether an option asked to be chosen now shows as selected, or has left the
/// screen with the `menu` that showed it, as it does when its choice closes the
/// menu. An option that leaves a menu still open may have been removed instead.
fn chosen(
    bus: &Bus<'_>,
    accessible: &Object<'_>,
    menu: Option<&OpenMenu>,
) -> Result<bool, ActionExecutionFailure> {
    let read = match read_states(accessible) {
        Err(ReadError::Gone) if menu.is_some() => Ok(None),
        read => confirm_resolved(read).map(Some).map_err(|error| {
            ActionExecutionFailure::indeterminate(ActionRoute::Accessibility, error)
        }),
    };
    let states = read?;
    if states.is_some_and(|states| states.contains(State::Selected)) {
        return Ok(true);
    }
    match menu {
        Some(menu) if !states.is_some_and(shows) => menu.closed(bus),
        _ => Ok(false),
    }
}

/// Asks `selected` until it says so. An element that is not seen to be
/// selected by the deadline leaves the action indeterminate.
pub(crate) fn confirm_selected(
    cancellation: &ExecutionToken,
    selected: impl Fn() -> Result<bool, ActionExecutionFailure>,
) -> Result<(), ActionExecutionFailure> {
    let deadline = Instant::now() + SELECTION_DEADLINE;
    loop {
        if selected()? {
            return Ok(());
        }
        if cancellation.is_cancelled() {
            return Err(ActionExecutionFailure::indeterminate(
                ActionRoute::Accessibility,
                ProtocolError::cancelled(
                    "the application accepted the selection, but the batch was stopped before the element showed as selected",
                ),
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(not_seen_selected(
                "the application accepted the selection, but the element did not show as selected before the deadline",
            ));
        }
        thread::sleep(SELECTION_POLL.min(deadline - now));
    }
}

/// The failure of a selection that was sent and not seen to be made.
fn not_seen_selected(message: &str) -> ActionExecutionFailure {
    ActionExecutionFailure::indeterminate(
        ActionRoute::Accessibility,
        ProtocolError {
            code: ErrorCode::VerificationFailed,
            message: message.to_owned(),
            retryable: false,
        },
    )
}
