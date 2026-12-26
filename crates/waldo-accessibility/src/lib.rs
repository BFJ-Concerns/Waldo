//! AT-SPI observation of one window and deterministic element actions.

mod browser_focus;
mod choice;
mod focus_view;
mod focused_field;
mod handles;
mod introspection;
mod listing;
mod paste;
mod patience;
mod presses;
mod rich_text;
#[cfg(any(test, feature = "scripted-bus"))]
pub mod scripted;
mod text_entry;

pub use focus_view::{FocusView, FocusedElement, TextPlace};
pub use paste::{FocusedPaste, PasteReadback};
pub use patience::{Patience, SLOW_LIMIT};
pub use x11_owner::is_x11_bridge;

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    ops::ControlFlow,
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use atspi_common::{
    Action as AtspiAction, CoordType, Interface, InterfaceSet, ObjectRefOwned, StateSet,
};
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_controller::ExecutionToken;
use waldo_endpoints::DesktopEndpoints;
use waldo_protocol::{
    AccessibilityNode, AccessibilityOperation, Action, ActionRoute, ElementHandle, ErrorCode,
    LogicalPoint, LogicalRect, LogicalSize, ProtocolError, WindowId, WindowState,
};
use zbus::blocking::Connection;

use crate::{
    bus::{Bus, Object, Unfinished},
    handles::HandleRegistry,
    listing::{LeftOut, MAX_NODES, Reach, most_useful, read_for_words, walk},
    presses::Presses,
    x11_owner::X11Owner,
};

mod bus;
mod x11_owner;

use browser_focus::{BrowserFocus, browser_focus};

/// How many applications on the accessibility bus a snapshot searches for
/// the window's own.
const MAX_APPLICATIONS: usize = 128;
/// How many top-level windows of the window's applications a snapshot reads.
const MAX_TOP_LEVELS: usize = 64;
const MAX_TEXT_CHARACTERS: usize = 512;
/// How many elements a snapshot has asked for at a time, and how many of them
/// at once. Reading one takes some twelve calls, each needing the answer of the
/// one before, and most of the time goes in passing them back and forth.
const READ_AHEAD: usize = 128;
const READERS: usize = 8;
/// How long a field set through `SetTextContents` has to show its text.
const SET_TEXT_READBACK_DEADLINE: Duration = Duration::from_secs(1);
const SET_TEXT_READBACK_POLL: Duration = Duration::from_millis(20);
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const APPLICATION: &str = "org.a11y.atspi.Application";
const ACTION: &str = "org.a11y.atspi.Action";
const HYPERLINK: &str = "org.a11y.atspi.Hyperlink";
const HYPERTEXT: &str = "org.a11y.atspi.Hypertext";
const COMPONENT: &str = "org.a11y.atspi.Component";
const EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";
const SELECTION: &str = "org.a11y.atspi.Selection";
const TEXT: &str = "org.a11y.atspi.Text";
const VALUE: &str = "org.a11y.atspi.Value";
/// The path of the object every application registers for itself.
const APPLICATION_ROOT: &str = "/org/a11y/atspi/accessible/root";
/// The toolkits of Chromium, Electron and the browsers built on Chromium, and
/// of Firefox, as they name themselves.
const CHROMIUM: &str = "Chromium";
const GECKO: &str = "Gecko";
/// How long Chromium has to list a window's page once it was asked for it.
const PAGE_DEADLINE: Duration = Duration::from_secs(1);
const PAGE_POLL: Duration = Duration::from_millis(50);
/// How long the focus of a page that may be only now listed has to stay where
/// it is. Chromium lists what has the focus after the page, and the frames of a
/// page after that.
const PAGE_STEADY: Duration = Duration::from_millis(300);
/// The role of a page in a browser's window.
const PAGE_ROLE: &str = "document web";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// Checks accessibility arguments independently of the desktop and element.
pub fn validate_action_shape(action: &Action) -> Result<(), ProtocolError> {
    match action {
        Action::Accessibility {
            operation: AccessibilityOperation::SetValue { value },
            ..
        } => parse_finite_value(value).map(|_| ()),
        _ => Ok(()),
    }
}

fn parse_finite_value(value: &str) -> Result<f64, ProtocolError> {
    value
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .ok_or_else(|| {
            ProtocolError::invalid_request("accessibility value must be a finite number")
        })
}

/// A compact snapshot plus its focused element, if AT-SPI reports one.
#[derive(Debug)]
pub struct AccessibilitySnapshot {
    pub nodes: Vec<AccessibilityNode>,
    pub focused: Option<ElementHandle>,
    /// How much of the window's tree `nodes` holds.
    pub coverage: TreeCoverage,
    /// Sentences telling the agent what the snapshot could not establish:
    /// a tree cut short, a window whose tree was not found, element bounds
    /// that could not be placed on the screen.
    pub limitations: Vec<String>,
}

/// How much of the observed window's accessible tree a snapshot holds.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TreeCoverage {
    /// Every node of the window's tree was read.
    Whole,
    /// The window has more elements than `nodes` holds, or a browser may not
    /// have finished listing them: an element absent from the nodes may still
    /// exist, and focus beyond them is unknown.
    CutShort,
    /// No tree was shown to be the window's, so the snapshot holds no
    /// elements and says nothing of what the window contains.
    NotFound,
}

/// Tells the agent that a cut-short list holds what the window shows, and
/// that hidden elements missing from it may exist.
pub const HIDDEN_LEFT_OUT_LIMITATION: &str = "the window has more elements than are listed; those its application marks as showing were read first, and what was left out is under elements marked as not showing, such as background tabs and closed menus, or among the choices of a closed drop-down";

/// Tells the agent that elements the window shows may be missing from a
/// cut-short list.
pub const SHOWING_LEFT_OUT_LIMITATION: &str = "the window has more elements than are listed, and some that are showing were left out; those that can be acted on were kept before those that only hold text";

/// The path of a reference to nothing, such as the parent of a topmost
/// element.
const NO_OBJECT: &str = "/org/a11y/atspi/null";

/// Tells the agent why an element's text cannot be set by its handle, and what
/// enters text there instead.
const UNEDITABLE_FIELD: &str = "the element's application takes no text for it through accessibility, as Chromium browsers and Electron do not for the fields of a page; nothing was sent. A text action enters text there, and needs the field focused in the window that has focus";

/// Tells the agent why a Chromium window's page may be missing.
pub const NO_PAGE_LIMITATION: &str = "the window's page lists no elements: it is empty, or the browser had not finished listing it, in which case a later observation holds them";

/// Tells the agent why element bounds are absent: the application's
/// coordinates could not be related to the window's place on the screen.
pub const UNANCHORED_BOUNDS_LIMITATION: &str = "the application's accessibility coordinates could not be anchored to the window's place on the screen, so elements below the window carry no bounds; locate them in the frame instead";

/// Shared AT-SPI authority whose handles remain opaque outside the process.
pub struct AccessibilityBackend {
    state: Mutex<BackendState>,
    /// The desktop observed, whose X server says who owns an X11 window.
    endpoints: DesktopEndpoints,
    presses: Presses,
}

struct BackendState {
    connection: Connection,
    registry: HandleRegistry,
}

#[derive(Clone, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ObjectKey {
    name: String,
    path: String,
}

#[derive(Clone, Debug)]
struct ObservedElement {
    key: ObjectKey,
    window_root: ObjectKey,
    /// The Niri window whose tree the element was read from.
    window: WindowId,
    accessible_id: Option<String>,
    /// Whether a snapshot gave the element a value, which is what a
    /// `set_value` can be for.
    showed_value: bool,
    /// How many snapshots had been taken when the element was last known to
    /// exist, or last asked about.
    last_asked: u64,
}

#[derive(Clone, Debug)]
struct RawNode {
    accessible_id: Option<String>,
    role: String,
    name: Option<String>,
    value: Option<String>,
    text: Option<String>,
    states: Vec<String>,
    bounds: Option<LogicalRect>,
    actions: Vec<String>,
    children: Vec<ObjectKey>,
    focused: bool,
}

impl RawNode {
    /// Whether the node has the AT-SPI state named `state`.
    fn is(&self, state: &str) -> bool {
        self.states.iter().any(|held| held == state)
    }

    fn reach_of_children(&self) -> Reach {
        Reach::of_children(|state| self.is(state))
    }
}

impl AccessibilityBackend {
    /// Connects to the accessibility bus of the desktop reached at
    /// `endpoints` — found through that desktop's session bus, never the
    /// one the process environment names — and proves its registry is
    /// queryable.
    pub fn initialise(endpoints: &DesktopEndpoints) -> Result<Self, ProtocolError> {
        let session_bus = endpoints.session_bus().map_err(|missing| {
            ProtocolError::unsupported_capability(format!("connect to session D-Bus: {missing}"))
        })?;
        let session = bus::connect(session_bus).map_err(|error| {
            ProtocolError::backend_failure(format!("connect to session D-Bus: {error}"), true)
        })?;
        let address: String = Bus::uncancelled(&session)
            .object("org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus")?
            .call("GetAddress", &())
            .map_err(|error| {
                ProtocolError::backend_failure(format!("read AT-SPI bus address: {error}"), true)
            })?;
        let connection = bus::connect(&address).map_err(|error| {
            ProtocolError::backend_failure(format!("connect to AT-SPI bus: {error}"), true)
        })?;
        registry_children(&Bus::uncancelled(&connection))?;

        Ok(Self {
            state: Mutex::new(BackendState {
                connection,
                registry: HandleRegistry::new(),
            }),
            endpoints: endpoints.clone(),
            presses: Presses::default(),
        })
    }

    /// Returns the semantics of `window`, whether or not it has focus,
    /// keeping the elements that fall within `observed_region`, the logical
    /// area the observation's frame shows. `desktop_windows` is every window
    /// Niri lists, among which the others of the window's process are told
    /// from it.
    ///
    /// The elements come only from an application shown to be the window's
    /// own: one whose bus connection belongs to the window's process, or, for
    /// a window Niri shows through its X11 bridge, to the process the X
    /// server records as owning the window. Otherwise the snapshot holds no
    /// elements and says why the window's tree was not found.
    ///
    /// An application that does not answer a read within Waldo's limit
    /// ends the snapshot with an error that says so, and so does
    /// `cancellation`, where an action batch takes the snapshot, being
    /// cancelled.
    pub fn snapshot(
        &self,
        window: &WindowState,
        desktop_windows: &[WindowState],
        observed_region: LogicalRect,
        cancellation: Option<&ExecutionToken>,
    ) -> Result<AccessibilitySnapshot, ProtocolError> {
        let mut state = self.state()?;
        let connection = state.connection.clone();
        let cancelled = || cancellation.is_some_and(ExecutionToken::is_cancelled);
        let source = BusSource {
            bus: Bus::cancellable(&connection, &cancelled),
            endpoints: &self.endpoints,
        };
        let snapshot = take_snapshot(
            &source,
            &mut state.registry,
            window,
            desktop_windows,
            observed_region,
            &cancelled,
        )?;
        state.registry.forget_gone(&source, &snapshot.nodes);
        Ok(snapshot)
    }

    /// The element of `window`, the focused Niri window, that has focus now,
    /// read from the accessibility bus at the call rather than taken from any
    /// earlier observation. It is searched for in the window's tree as a
    /// snapshot reads it, within the same node budget and for no longer than
    /// [`FOCUS_SEARCH_DEADLINE`]; otherwise the inner error says why none was
    /// found. A failure of the bus is an error, and so is `cancellation`
    /// being cancelled, which ends the search at the next element read.
    /// `desktop_windows` is every window Niri lists.
    pub fn focused_element(
        &self,
        window: &WindowState,
        desktop_windows: &[WindowState],
        cancellation: &ExecutionToken,
    ) -> Result<Result<ElementHandle, String>, ProtocolError> {
        Ok(self
            .search_focus(window, desktop_windows, cancellation)?
            .map(|(element, _)| element)
            .map_err(|no_focus| no_focus.to_string()))
    }

    /// As [`Self::focused_element`], and whether the element is a control of
    /// a browser itself.
    fn search_focus(
        &self,
        window: &WindowState,
        desktop_windows: &[WindowState],
        cancellation: &ExecutionToken,
    ) -> Result<Result<(ElementHandle, bool), NoFocus>, ProtocolError> {
        let mut state = self.state()?;
        let connection = state.connection.clone();
        let cancelled = || cancellation.is_cancelled();
        let source = BusSource {
            bus: Bus::cancellable(&connection, &cancelled),
            endpoints: &self.endpoints,
        };
        find_focus(
            &source,
            &mut state.registry,
            window,
            desktop_windows,
            Instant::now() + FOCUS_SEARCH_DEADLINE,
            &|| cancellation.is_cancelled(),
        )
    }

    /// Checks whether a previously issued opaque handle still resolves to
    /// the element it was issued for. The reads end once `cancellation` is
    /// cancelled.
    pub fn element_exists(
        &self,
        element: &ElementHandle,
        cancellation: &ExecutionToken,
    ) -> Result<bool, ProtocolError> {
        let connection = self.connection()?;
        let cancelled = || cancellation.is_cancelled();
        let bus = Bus::cancellable(&connection, &cancelled);
        Ok(self.resolved_element(&bus, element)?.is_some())
    }

    /// Checks a fresh AT-SPI state bit on a previously issued element;
    /// `None` when the element no longer resolves. The reads end once
    /// `cancellation` is cancelled.
    pub fn element_state(
        &self,
        element: &ElementHandle,
        expected: &str,
        cancellation: &ExecutionToken,
    ) -> Result<Option<bool>, ProtocolError> {
        require_known_state(expected)?;
        let connection = self.connection()?;
        let cancelled = || cancellation.is_cancelled();
        let bus = Bus::cancellable(&connection, &cancelled);
        let Some(key) = self.resolved_element(&bus, element)? else {
            return Ok(None);
        };
        let accessible = proxy(&bus, &key, ACCESSIBLE)?;
        let Some(states) = read_states(&accessible).or_gone()? else {
            return Ok(None);
        };
        Ok(Some(
            states
                .into_iter()
                .any(|state| state.to_static_str() == expected),
        ))
    }

    fn state(&self) -> Result<MutexGuard<'_, BackendState>, ProtocolError> {
        self.state.lock().map_err(|_| {
            ProtocolError::backend_failure(
                "accessibility handle registry is poisoned".to_owned(),
                false,
            )
        })
    }

    /// The connection to the accessibility bus.
    fn connection(&self) -> Result<Connection, ProtocolError> {
        let state = self.state()?;
        Ok(state.connection.clone())
    }

    /// The element a handle was issued for, when its object still exists
    /// and still carries the identity it was observed with.
    fn resolved_element(
        &self,
        bus: &Bus<'_>,
        element: &ElementHandle,
    ) -> Result<Option<ObjectKey>, ProtocolError> {
        let observed = {
            let state = self.state()?;
            let Some(observed) = state.registry.handles.get(element).cloned() else {
                return Ok(None);
            };
            observed
        };
        Ok(
            object_matches_observed_identity(bus, &observed.key, &observed.accessible_id)?
                .then_some(observed.key),
        )
    }

    fn execute_accessibility(
        &self,
        element: &ElementHandle,
        operation: &AccessibilityOperation,
        windows: &[&WindowId],
        window_held: &dyn Fn(&WindowId) -> Result<(), ActionExecutionFailure>,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let observed = || {
            self.state()
                .and_then(|state| {
                    state
                        .registry
                        .observed_for_action(element, windows, operation)
                })
                .map_err(ActionExecutionFailure::not_executed)
        };
        // What the last press did may put another element in this one's place,
        // so which element it is, is read only once the button has let go. The
        // application answers every read below after it has.
        if matches!(operation, AccessibilityOperation::Invoke { .. }) {
            self.presses.wait_let_go(&observed()?.key, cancellation)?;
        }
        let observed = observed()?;
        let window = observed.window.clone();
        // A Stop that comes while Niri is asked is the reason nothing was
        // sent, whatever Niri then answers.
        let window_held = || {
            let held = window_held(&window);
            if cancellation.is_cancelled() {
                return Err(ActionExecutionFailure::not_executed(
                    ProtocolError::cancelled(
                        "the action batch was cancelled while the element's window was checked; nothing was sent",
                    ),
                ));
            }
            held
        };
        let connection = self
            .connection()
            .map_err(ActionExecutionFailure::not_executed)?;
        let cancelled = || cancellation.is_cancelled();
        let bus = Bus::cancellable(&connection, &cancelled);
        let key = self.resolve_action_element(
            &bus,
            element,
            observed,
            matches!(operation, AccessibilityOperation::SetValue { .. }),
        )?;
        let accessible =
            proxy(&bus, &key, ACCESSIBLE).map_err(ActionExecutionFailure::not_executed)?;
        read_before_action(required(
            &accessible,
            accessible.call::<_, _, String>("GetRoleName", &()),
            "confirm accessibility element before action",
        ))?;
        let interfaces: InterfaceSet = read_before_action(required(
            &accessible,
            accessible.call("GetInterfaces", &()),
            "read accessibility interfaces before action",
        ))?;

        match operation {
            AccessibilityOperation::Invoke { action } => {
                require_interface(&interfaces, Interface::Action, "actions")?;
                let proxy =
                    proxy(&bus, &key, ACTION).map_err(ActionExecutionFailure::not_executed)?;
                // The application is told the action by its place in its
                // list, which it may change at any time, so the names in the
                // list are the last thing read before the call.
                window_held()?;
                let index = read_before_action(action_names(&proxy))?
                    .iter()
                    .position(|name| !name.is_empty() && name == action)
                    .ok_or_else(|| {
                        ActionExecutionFailure::not_executed(ProtocolError::invalid_request(
                            format!("element has no accessibility action named {action:?}"),
                        ))
                    })?;
                let answer = proxy.call("DoAction", &(index as i32));
                self.presses.sent(&key);
                require_true(answer, "invoke accessibility action")?;
            }
            AccessibilityOperation::SetText { text } => {
                if !interfaces.contains(Interface::EditableText) {
                    return Err(ActionExecutionFailure::not_executed(
                        ProtocolError::unsupported_capability(UNEDITABLE_FIELD),
                    ));
                }
                let proxy = proxy(&bus, &key, EDITABLE_TEXT)
                    .map_err(ActionExecutionFailure::not_executed)?;
                window_held()?;
                require_true(
                    proxy.call("SetTextContents", &(text.as_str())),
                    "set accessibility text",
                )?;
                confirm_text_held(&bus, &key, &interfaces, text, cancellation)?;
            }
            AccessibilityOperation::SetValue { value } => {
                require_interface(&interfaces, Interface::Value, "numeric value")?;
                let value =
                    parse_finite_value(value).map_err(ActionExecutionFailure::not_executed)?;
                let proxy =
                    proxy(&bus, &key, VALUE).map_err(ActionExecutionFailure::not_executed)?;
                window_held()?;
                proxy
                    .set_property("CurrentValue", value)
                    .map_err(|error| action_error("set accessibility value", error.into()))?;
            }
            AccessibilityOperation::Focus {} => {
                require_interface(&interfaces, Interface::Component, "component focus")?;
                let states = read_before_action(read_states(&accessible))?;
                if !states.contains(atspi_common::State::Focusable) {
                    return Err(ActionExecutionFailure::not_executed(
                        ProtocolError::unsupported_capability(
                            "accessibility element is not focusable",
                        ),
                    ));
                }
                let proxy =
                    proxy(&bus, &key, COMPONENT).map_err(ActionExecutionFailure::not_executed)?;
                window_held()?;
                focus_element(proxy.call("GrabFocus", &()))?;
                let states: StateSet = accessible
                    .call("GetState", &())
                    .map_err(|error| after_dispatch("verify accessibility focus", error))?;
                if !states.contains(atspi_common::State::Focused) {
                    return Err(ActionExecutionFailure::indeterminate(
                        ActionRoute::Accessibility,
                        ProtocolError {
                            code: ErrorCode::VerificationFailed,
                            message: "AT-SPI accepted focus without reporting the element focused"
                                .into(),
                            retryable: false,
                        },
                    ));
                }
            }
            AccessibilityOperation::Select {} => choice::select(
                &bus,
                &key,
                &accessible,
                &interfaces,
                &window_held,
                cancellation,
            )?,
        }
        Ok(ActionRoute::Accessibility.into())
    }

    fn resolve_action_element(
        &self,
        bus: &Bus<'_>,
        element: &ElementHandle,
        observed: ObservedElement,
        allow_identity_refresh: bool,
    ) -> Result<ObjectKey, ActionExecutionFailure> {
        let Some(accessible_id) = observed.accessible_id.as_deref() else {
            if object_matches_observed_identity(bus, &observed.key, &None)
                .map_err(ActionExecutionFailure::not_executed)?
            {
                return Ok(observed.key);
            }
            return Err(ActionExecutionFailure::not_executed(stale_target(
                "accessibility element no longer resolves",
            )));
        };
        if !allow_identity_refresh {
            if object_matches_observed_identity(bus, &observed.key, &observed.accessible_id)
                .map_err(ActionExecutionFailure::not_executed)?
            {
                return Ok(observed.key);
            }
            return Err(ActionExecutionFailure::not_executed(stale_target(
                "accessibility element no longer resolves",
            )));
        }
        let refreshed = find_unique_accessible_id(bus, &observed.window_root, accessible_id)
            .map_err(ActionExecutionFailure::not_executed)?
            .ok_or_else(|| {
                ActionExecutionFailure::not_executed(stale_target(
                    "accessibility element identity no longer resolves uniquely",
                ))
            })?;
        let mut state = self.state.lock().map_err(|_| {
            ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                "accessibility handle registry is poisoned".to_owned(),
                false,
            ))
        })?;
        state
            .registry
            .follow_identity(element, &observed, refreshed.clone())
            .map_err(ActionExecutionFailure::not_executed)?;
        Ok(refreshed)
    }
}

impl ActionExecutor for AccessibilityBackend {
    /// Refuses every action: an accessibility action reaches only a window
    /// its batch is grounded in, and is sent only while `window_held` allows
    /// it, both of which `execute_on_element` is given.
    fn execute(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.execute_on_element(action, &[], &|_| Ok(()), cancellation)
    }

    /// Acts on an element of one of `windows`, and refuses an element of any
    /// other before anything is sent.
    ///
    /// The element's identity, role, interfaces and state are read before
    /// the change is sent, and an application may take a while to answer
    /// them. `window_held` is called once those reads are done. Only one read
    /// can follow it before the change is sent, where the change names an
    /// action or a child by its place in a list: which one has that place.
    fn execute_on_element(
        &self,
        action: &Action,
        windows: &[&WindowId],
        window_held: &dyn Fn(&WindowId) -> Result<(), ActionExecutionFailure>,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        if cancellation.is_cancelled() {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::cancelled(
                    "the action batch was cancelled before accessibility dispatch",
                ),
            ));
        }
        let Action::Accessibility { element, operation } = action else {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::unsupported_capability("this action has no accessibility route"),
            ));
        };
        self.execute_accessibility(element, operation, windows, window_held, cancellation)
    }

    fn supports(&self, route: ActionRoute) -> bool {
        route == ActionRoute::Accessibility
    }
}

/// What a snapshot reads of the desktop: the applications on the
/// accessibility bus and their objects, and the X server's record of who
/// owns an X11 window.
trait AccessibilitySource {
    /// The applications registered on the accessibility bus.
    fn applications(&self) -> Result<Vec<ObjectKey>, ProtocolError>;
    /// The process behind an application's bus connection; `None` when the
    /// application has left the bus.
    fn application_process(&self, application: &ObjectKey) -> Result<Option<u32>, ProtocolError>;
    fn read(&self, key: &ObjectKey) -> Result<RawNode, ReadError>;
    /// Reads each of `keys`, answering in their order with `None` for one
    /// that has gone. Any other failure ends the reading.
    fn read_each(&self, keys: &[ObjectKey]) -> Result<Vec<Option<RawNode>>, ProtocolError> {
        keys.iter().map(|key| self.read(key).or_gone()).collect()
    }
    /// What a search for the focused element needs of an object: whether it
    /// has focus, its identity where it does, and its children.
    fn read_focus(&self, key: &ObjectKey) -> Result<FocusNode, ReadError>;
    /// Asks the application of the window at `root` to list the window's
    /// page, where it lists one only once asked. Returns whether it is such
    /// an application, whose page may take a moment to appear.
    fn ask_for_page(&self, root: &ObjectKey) -> Result<bool, ProtocolError>;
    /// Whether the application of the object at `key` is a browser, or built
    /// on one.
    fn is_browser(&self, key: &ObjectKey) -> Result<bool, ReadError>;
    /// Where the focus is in the window at `root`, where it is a browser's.
    fn browser_focus(&self, root: &ObjectKey) -> Result<Option<BrowserFocus>, ReadError>;
    /// The process the desktop's X server records as owning `window`, where
    /// Niri shows the window through its X11 bridge.
    fn x11_owner(&self, window: &WindowState, size: Option<LogicalSize>) -> X11Owner;
}

/// The desktop's accessibility bus and X server, as a snapshot reads them.
struct BusSource<'a> {
    bus: Bus<'a>,
    endpoints: &'a DesktopEndpoints,
}

impl AccessibilitySource for BusSource<'_> {
    fn applications(&self) -> Result<Vec<ObjectKey>, ProtocolError> {
        Ok(registry_children(&self.bus)?
            .iter()
            .filter_map(object_key)
            .collect())
    }

    fn application_process(&self, application: &ObjectKey) -> Result<Option<u32>, ProtocolError> {
        peer_pid(&self.bus, &application.name)
    }

    fn read(&self, key: &ObjectKey) -> Result<RawNode, ReadError> {
        read_node(&self.bus, key)
    }

    fn read_each(&self, keys: &[ObjectKey]) -> Result<Vec<Option<RawNode>>, ProtocolError> {
        read_nodes(&self.bus, keys)
    }

    fn read_focus(&self, key: &ObjectKey) -> Result<FocusNode, ReadError> {
        read_focus_node(&self.bus, key)
    }

    fn ask_for_page(&self, root: &ObjectKey) -> Result<bool, ProtocolError> {
        ask_for_page(&self.bus, root)
            .or_gone()
            .map(|asked| asked == Some(true))
    }

    fn is_browser(&self, key: &ObjectKey) -> Result<bool, ReadError> {
        let toolkit = toolkit(&self.bus, key)?;
        Ok(matches!(toolkit.as_deref(), Some(CHROMIUM | GECKO)))
    }

    fn browser_focus(&self, root: &ObjectKey) -> Result<Option<BrowserFocus>, ReadError> {
        browser_focus(&self.bus, root)
    }

    fn x11_owner(&self, window: &WindowState, size: Option<LogicalSize>) -> X11Owner {
        x11_owner::x11_owner(self.endpoints, window, size)
    }
}

/// The snapshot of `window`, one of `desktop_windows`, read from `source`,
/// issuing handles from `registry`.
///
/// The snapshot ends with a cancellation error once `cancelled` says so. A
/// read the cancellation gave up looks like any other failed read, which the
/// search for the window passes over, so the search asks after each read.
fn take_snapshot(
    source: &dyn AccessibilitySource,
    registry: &mut HandleRegistry,
    window: &WindowState,
    desktop_windows: &[WindowState],
    observed_region: LogicalRect,
    cancelled: &dyn Fn() -> bool,
) -> Result<AccessibilitySnapshot, ProtocolError> {
    let check = || {
        if cancelled() {
            return Err(ProtocolError::cancelled(
                "the action batch was cancelled during the accessibility snapshot",
            ));
        }
        Ok(())
    };
    let not_found = |reason: String| AccessibilitySnapshot {
        nodes: Vec::new(),
        focused: None,
        coverage: TreeCoverage::NotFound,
        limitations: vec![format!("{TREE_NOT_FOUND}: {reason}")],
    };
    let (root, root_node) = match find_window_tree(source, window, desktop_windows, &check)? {
        Ok(found) => found,
        Err(reason) => return Ok(not_found(reason)),
    };
    let Some(ReadTree {
        root_node,
        visited,
        left_out,
        page_missing,
    }) = read_tree(source, &root, root_node, &check)?
    else {
        return Ok(not_found(
            "the window went away while it was read".to_owned(),
        ));
    };

    let anchoring = window
        .logical_bounds
        .and_then(|bounds| screen_offset(root_node.bounds, bounds));
    let mut limitations = Vec::new();
    if anchoring.is_none() {
        limitations.push(UNANCHORED_BOUNDS_LIMITATION.to_owned());
    }
    let window_bounds = window
        .logical_bounds
        .filter(|bounds| rectangles_intersect(*bounds, observed_region));
    let application = window
        .application_id
        .clone()
        .unwrap_or_else(|| "accessible application".into());
    check()?;
    let (listed, dropped) = most_useful(visited);
    let complete = left_out.nothing() && !dropped && !page_missing;
    if dropped || left_out.showing {
        limitations.push(SHOWING_LEFT_OUT_LIMITATION.to_owned());
    } else if left_out.hidden {
        limitations.push(HIDDEN_LEFT_OUT_LIMITATION.to_owned());
    }
    if page_missing {
        limitations.push(NO_PAGE_LIMITATION.to_owned());
    }

    // Handles are issued only for elements listed: any other child
    // reference names nothing the agent is told of.
    let handles: BTreeMap<ObjectKey, ElementHandle> = listed
        .iter()
        .map(|(key, raw)| {
            let handle = registry.handle_for(
                key.clone(),
                root.clone(),
                &window.id,
                raw.accessible_id.clone(),
            );
            (key.clone(), handle)
        })
        .collect();
    let marked = listed.iter().filter(|(_, raw)| raw.focused);
    let mut marked: Vec<_> = marked.map(|(key, _)| key.clone()).collect();
    if marked.len() > 1
        && let Some(Some(focus)) = source.browser_focus(&root).or_gone()?
        && let Some(key) = focus.key()
    {
        marked = vec![key.clone()];
    }
    let focused = marked.last().and_then(|key| handles.get(key).cloned());
    let nodes = listed
        .into_iter()
        .map(|(key, raw)| {
            let is_root = key == root;
            let handle = handles[&key].clone();
            let bounds = if is_root {
                window_bounds
            } else {
                anchoring.and_then(|offset| {
                    raw.bounds
                        .map(|bounds| translated(bounds, offset))
                        .filter(|bounds| rectangles_intersect(*bounds, observed_region))
                })
            };
            AccessibilityNode {
                handle,
                application: application.clone(),
                window_id: Some(window.id.clone()),
                role: raw.role,
                name: raw.name,
                value: raw.value,
                text: raw.text,
                states: raw.states,
                bounds,
                actions: raw.actions,
                children: raw
                    .children
                    .iter()
                    .filter_map(|child| handles.get(child).cloned())
                    .collect(),
            }
        })
        .collect();

    Ok(AccessibilitySnapshot {
        nodes,
        focused,
        coverage: if complete {
            TreeCoverage::Whole
        } else {
            TreeCoverage::CutShort
        },
        limitations,
    })
}

/// A window's tree as a snapshot read it.
struct ReadTree {
    root_node: RawNode,
    visited: Vec<(ObjectKey, RawNode, Reach)>,
    left_out: LeftOut,
    /// Whether the application lists pages only once asked, and listed none
    /// for this window within [`PAGE_DEADLINE`].
    page_missing: bool,
}

/// Reads the tree of the window at `root`, first asking an application that
/// needs it to list the window's page, and waiting for the page to appear.
/// `None` where the window has gone.
fn read_tree(
    source: &dyn AccessibilitySource,
    root: &ObjectKey,
    root_node: RawNode,
    check: &dyn Fn() -> Result<(), ProtocolError>,
) -> Result<Option<ReadTree>, ProtocolError> {
    let read = |key: &ObjectKey| {
        check()?;
        source.read(key).or_gone()
    };
    let read_each = |keys: &[ObjectKey]| {
        check()?;
        source.read_each(keys)
    };
    check()?;
    let lists_when_asked = source.ask_for_page(root)?;
    let deadline = Instant::now() + PAGE_DEADLINE;
    // What the root listed before it was asked leaves out what it lists now.
    let mut fresh_root = if lists_when_asked {
        read(root)?
    } else {
        Some(root_node)
    };
    loop {
        let Some(root_node) = fresh_root else {
            return Ok(None);
        };
        let mut visited = Vec::new();
        let left_out = walk(
            root.clone(),
            root_node.clone(),
            READ_AHEAD,
            read_each,
            |node: &RawNode| (node.reach_of_children(), &node.children),
            |key, node, reach| {
                visited.push((key, node, reach));
                ControlFlow::Continue(())
            },
        )?;
        let page_missing = lists_when_asked
            && !visited
                .iter()
                .any(|(_, node, _)| node.role == PAGE_ROLE && !node.children.is_empty());
        if !page_missing || Instant::now() >= deadline {
            if left_out.showing {
                read_for_words(&mut visited, READ_AHEAD, read_each)?;
            }
            return Ok(Some(ReadTree {
                root_node,
                visited,
                left_out,
                page_missing,
            }));
        }
        check()?;
        thread::sleep(PAGE_POLL);
        fresh_root = read(root)?;
    }
}

/// Asks a Chromium application for the attributes of the window at `root`.
/// Chromium lists its windows on the accessibility bus but builds the tree of
/// a page only once a client reads an element's attributes, and may stop
/// keeping it up to date where none has for a while, so it is asked on every
/// snapshot. Returns whether the application is Chromium.
fn ask_for_page(bus: &Bus<'_>, root: &ObjectKey) -> Result<bool, ReadError> {
    if toolkit(bus, root)?.as_deref() != Some(CHROMIUM) {
        return Ok(false);
    }
    list_page(bus, root)?;
    Ok(true)
}

/// Has Chromium list the page of the window at `root`, as
/// [`ask_for_page`] says.
fn list_page(bus: &Bus<'_>, root: &ObjectKey) -> Result<(), ReadError> {
    let window = proxy(bus, root, ACCESSIBLE)?;
    optional(
        &window,
        window.call::<_, _, HashMap<String, String>>("GetAttributes", &()),
        "read accessibility attributes",
    )?;
    Ok(())
}

/// The toolkit that the application of the element at `key` says it is built
/// with.
fn toolkit(bus: &Bus<'_>, key: &ObjectKey) -> Result<Option<String>, ReadError> {
    let application = bus.object(&key.name, APPLICATION_ROOT, APPLICATION)?;
    optional_property(
        &application,
        application.get_property("ToolkitName"),
        "read accessibility toolkit",
    )
}

/// An object as a search for the focused element reads it.
#[derive(Clone, Debug)]
struct FocusNode {
    focused: bool,
    /// Read only where the object has focus.
    accessible_id: Option<String>,
    /// How soon the children are searched.
    reach_of_children: Reach,
    children: Vec<ObjectKey>,
}

impl From<RawNode> for FocusNode {
    fn from(node: RawNode) -> Self {
        Self {
            focused: node.focused,
            reach_of_children: node.reach_of_children(),
            accessible_id: node.accessible_id,
            children: node.children,
        }
    }
}

/// Why a search of a window found no element with focus.
#[derive(Debug, PartialEq)]
enum NoFocus {
    /// The window's whole tree was read, and no element in it has focus.
    Nowhere,
    /// The tree was not found, or not read whole, for the reason given.
    Unseen(String),
    /// The window may yet show one, once it shows this.
    Pending(Unshown),
}

/// What a window has yet to show, that says where its focus is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Unshown {
    /// Its accessibility tree, not found in the time a search has.
    Tree,
    /// Which of its browser's windows it is.
    Which,
    /// What its page holds. None of the browser's own controls has the focus.
    Page,
}

impl std::fmt::Display for Unshown {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Tree => "the focused window's accessibility tree was not found in time",
            Self::Which => {
                "the focused window's accessibility tree cannot be told from that of another window of its browser"
            }
            Self::Page => "the browser has not listed what its page holds",
        })
    }
}

impl std::fmt::Display for NoFocus {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Nowhere => formatter.write_str("no element of the focused window has focus"),
            Self::Unseen(reason) => formatter.write_str(reason),
            Self::Pending(unshown) => unshown.fmt(formatter),
        }
    }
}

/// How long text entry searches the focused window's tree for the element
/// that has focus before entering the text without it.
pub const FOCUS_SEARCH_DEADLINE: Duration = Duration::from_secs(1);

/// The element of `window` that has focus, searched for in the window's
/// tree in the order a snapshot reads it and within the same limits, issuing
/// its handle from `registry`, and whether it is a control of a browser
/// itself; otherwise why none was found.
/// The search ends unfinished at `deadline`, and with a cancellation error
/// once `cancelled` says so.
fn find_focus(
    source: &dyn AccessibilitySource,
    registry: &mut HandleRegistry,
    window: &WindowState,
    desktop_windows: &[WindowState],
    deadline: Instant,
    cancelled: &dyn Fn() -> bool,
) -> Result<Result<(ElementHandle, bool), NoFocus>, ProtocolError> {
    let out_of_time = std::cell::Cell::new(false);
    let check = || {
        if cancelled() {
            return Err(ProtocolError::cancelled(
                "the search for the focused element was cancelled; no text was entered",
            ));
        }
        if Instant::now() >= deadline {
            out_of_time.set(true);
            return Err(ProtocolError::backend_failure(
                "focus search deadline reached",
                true,
            ));
        }
        Ok(())
    };
    let pending = std::cell::Cell::new(Some(Unshown::Tree));
    let result = find_focus_until(source, registry, window, desktop_windows, &check, &pending);
    if out_of_time.get() {
        if let Some(unshown) = pending.get() {
            return Ok(Err(NoFocus::Pending(unshown)));
        }
        return Ok(Err(NoFocus::Unseen(format!(
            "the focused window's accessibility tree was not searched whole within {} ms",
            FOCUS_SEARCH_DEADLINE.as_millis()
        ))));
    }
    result
}

/// `pending` is what the window may yet show, should `check` end the search
/// where it stands.
fn find_focus_until(
    source: &dyn AccessibilitySource,
    registry: &mut HandleRegistry,
    window: &WindowState,
    desktop_windows: &[WindowState],
    check: &dyn Fn() -> Result<(), ProtocolError>,
    pending: &std::cell::Cell<Option<Unshown>>,
) -> Result<Result<(ElementHandle, bool), NoFocus>, ProtocolError> {
    let (root, root_node) = loop {
        let not_found = match find_window_tree(source, window, desktop_windows, check)? {
            Ok(found) => break found,
            Err(not_found) => not_found,
        };
        // A browser lists its windows, and one that cannot be told from
        // another for now may be once a title has changed.
        if !of_browser(source, window, check)? {
            return Ok(Err(NoFocus::Unseen(format!(
                "{TREE_NOT_FOUND}: {not_found}"
            ))));
        }
        pending.set(Some(Unshown::Which));
        thread::sleep(PAGE_POLL);
    };
    // The focus of a page that may be only now listed, and since when.
    let mut appeared: Option<(BrowserFocus, Instant)> = None;
    loop {
        check()?;
        let focus = match source.browser_focus(&root) {
            Ok(Some(focus)) => focus,
            Ok(None) => break,
            Err(ReadError::Gone) => {
                return Ok(Err(NoFocus::Unseen(
                    "the window went away while it was searched".to_owned(),
                )));
            }
            Err(ReadError::Failed(error) | ReadError::Unanswered(error)) => return Err(error),
        };
        pending.set(Some(Unshown::Page));
        let settled = match (&focus, &appeared) {
            (BrowserFocus::OnControl(_), _) | (BrowserFocus::InPage(_), None) => true,
            (BrowserFocus::PageUnlisted, _) => false,
            (_, Some((last, since))) => *last == focus && since.elapsed() >= PAGE_STEADY,
            (BrowserFocus::Page(_) | BrowserFocus::Nowhere, None) => false,
        };
        if settled {
            let browser_control = matches!(focus, BrowserFocus::OnControl(_));
            let Some(key) = focus.key() else {
                return Ok(Err(NoFocus::Nowhere));
            };
            return Ok(match source.read_focus(key).or_gone()? {
                Some(node) => Ok((
                    registry.handle_for(key.clone(), root, &window.id, node.accessible_id),
                    browser_control,
                )),
                None => Err(NoFocus::Nowhere),
            });
        }
        if appeared.as_ref().is_none_or(|(last, _)| *last != focus) {
            appeared = Some((focus, Instant::now()));
        }
        thread::sleep(PAGE_POLL);
    }
    pending.set(None);
    let mut focused = None;
    let unanswered = std::cell::Cell::new(false);
    let walked = walk(
        root.clone(),
        FocusNode::from(root_node),
        1,
        |keys| {
            check()?;
            let read = source.read_focus(&keys[0]);
            // An application that did not answer is reported as such, not
            // as a search that ran out of time waiting for it.
            if let Err(ReadError::Unanswered(error)) = read {
                unanswered.set(true);
                return Err(error);
            }
            check()?;
            Ok(vec![read.or_gone()?])
        },
        |node: &FocusNode| (node.reach_of_children, &node.children),
        |key, node, _| {
            if node.focused {
                focused = Some((key, node.accessible_id));
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        },
    );
    if !unanswered.get() {
        check()?;
    }
    let left_out = walked?;
    Ok(match focused {
        Some((key, accessible_id)) => Ok((
            registry.handle_for(key, root, &window.id, accessible_id),
            false,
        )),
        None if left_out.nothing() => Err(NoFocus::Nowhere),
        None => Err(NoFocus::Unseen(
            "no element read of the focused window's accessibility tree has focus, and it was too large to read whole".to_owned(),
        )),
    })
}

/// Whether an application of the process that serves `window` is a browser.
fn of_browser(
    source: &dyn AccessibilitySource,
    window: &WindowState,
    check: &dyn Fn() -> Result<(), ProtocolError>,
) -> Result<bool, ProtocolError> {
    for application in source.applications()?.iter().take(MAX_APPLICATIONS) {
        let process = source.application_process(application);
        check()?;
        if window.pid.is_some()
            && process.is_ok_and(|process| process == window.pid)
            && source.is_browser(application).or_gone()? == Some(true)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Opens every limitation of a snapshot that found no tree for the window.
const TREE_NOT_FOUND: &str = "the window's accessibility tree was not found";

/// The top-level accessible window that is `window`, from the applications
/// shown to be its own; otherwise why none was found. Only a failure of the
/// accessibility bus itself is an error. An application whose process cannot
/// be learnt may be another registration of the owning process, and an
/// application or window that went away during the search may have been the
/// observed window; like an application or window of the owner that cannot
/// be read, each leaves no window shown to be the only match, so none is
/// taken. `desktop_windows` is every window Niri lists: another of the same
/// process that the tree leaves out may be the one an accessible window is.
fn find_window_tree(
    source: &dyn AccessibilitySource,
    window: &WindowState,
    desktop_windows: &[WindowState],
    check: &dyn Fn() -> Result<(), ProtocolError>,
) -> Result<Result<(ObjectKey, RawNode), String>, ProtocolError> {
    let size = window_size(window);
    let mut search = Search::default();
    check()?;
    let listed = source.applications();
    check()?;
    let listed = listed?;
    search.beyond_bound = listed.len().saturating_sub(MAX_APPLICATIONS);
    let mut processes = Vec::new();
    for application in listed.into_iter().take(MAX_APPLICATIONS) {
        let process = source.application_process(&application);
        check()?;
        match process {
            Ok(Some(pid)) => processes.push((application, pid)),
            Ok(None) => search.gone += 1,
            Err(_) => search.unidentified += 1,
        }
    }

    let Some(window_pid) = window.pid else {
        return Ok(Err(search.explain(
            "Niri does not report the window's process, so no application can be shown to be its own"
                .to_owned(),
        )));
    };
    let owner = if processes.iter().any(|(_, pid)| *pid == window_pid) {
        window_pid
    } else {
        let owner = source.x11_owner(window, size);
        check()?;
        match owner {
            X11Owner::Process(pid) => pid,
            X11Owner::NotBridged => {
                return Ok(Err(search.explain(format!(
                    "no accessible application belongs to process {window_pid}, which serves the window"
                ))));
            }
            X11Owner::Unknown(reason) => {
                return Ok(Err(
                    search.explain(format!("the window is shown through X11 and {reason}"))
                ));
            }
        }
    };
    let roots: Vec<_> = processes
        .into_iter()
        .filter_map(|(application, pid)| (pid == owner).then_some(application))
        .collect();
    if roots.is_empty() {
        return Ok(Err(search.explain(format!(
            "the desktop's X server records the window as owned by process {owner}, and no accessible application belongs to that process"
        ))));
    }

    let candidates = top_levels(source, roots, &mut search, check)?;
    // A window that was not read, or that went away, may be the observed
    // one, so an incomplete search shows no window to be the observed one.
    if let Some(gap) = search.owner_gap() {
        return Ok(Err(search.explain(format!(
            "{gap}, so no accessible window of process {owner} can be shown to be the only one that is the observed window"
        ))));
    }
    let others: Vec<_> = desktop_windows
        .iter()
        .filter(|other| other.pid == Some(window_pid) && other.id != window.id)
        .collect();
    // Niri lists every X11 window under its bridge's process, so another of
    // them is the owner's own only where the X server does not name another
    // process for it.
    let of_another_process = |other: &WindowState| {
        if owner == window_pid {
            return Ok(false);
        }
        let other_owner = source.x11_owner(other, window_size(other));
        check()?;
        Ok(matches!(other_owner, X11Owner::Process(pid) if pid != owner))
    };
    Ok(
        select_window_root(candidates, window, &others, &of_another_process)?
            .map_err(|not_found| search.explain(not_found.reason(owner))),
    )
}

/// The size Niri reports for the window, which it knows for a tiled window
/// whose place on the screen it does not report.
fn window_size(window: &WindowState) -> Option<LogicalSize> {
    window.logical_size.or_else(|| {
        window.logical_bounds.map(|bounds| LogicalSize {
            width: bounds.width,
            height: bounds.height,
        })
    })
}

/// What a search for the window's tree passed over, which may have held it.
#[derive(Default)]
struct Search {
    /// Applications whose process could not be learnt.
    unidentified: usize,
    /// Applications or windows that went away during the search.
    gone: usize,
    /// Applications or windows of the owning process that could not be read.
    owner_unread: usize,
    /// Applications listed beyond the number searched.
    beyond_bound: usize,
    /// Whether top-level windows were left unread at the bound.
    top_levels_bounded: bool,
}

impl Search {
    /// Why the owner's windows that were read may not be all of them: the
    /// search stopped at a bound, an application's process could not be
    /// learnt, an application or window went away, or some of the owner's
    /// could not be read.
    fn owner_gap(&self) -> Option<&'static str> {
        if self.beyond_bound > 0 || self.top_levels_bounded {
            Some("the search stopped at its bound")
        } else if self.unidentified > 0 {
            Some(
                "an accessible application whose process could not be learnt may belong to the window's owner",
            )
        } else if self.gone > 0 {
            Some("an accessible application or window went away during the search")
        } else if self.owner_unread > 0 {
            Some("not every accessible application or window of the window's owner could be read")
        } else {
            None
        }
    }

    /// The reason a tree was not found, with what the search passed over.
    fn explain(&self, reason: String) -> String {
        let mut explained = reason;
        if self.unidentified > 0 {
            explained.push_str(&format!(
                ", and the process of {} accessible applications could not be learnt",
                self.unidentified
            ));
        }
        if self.gone > 0 {
            explained.push_str(&format!(
                ", and {} accessible applications or windows went away during the search",
                self.gone
            ));
        }
        if self.owner_unread > 0 {
            explained.push_str(&format!(
                ", and {} accessible applications or windows of the window's owner could not be read",
                self.owner_unread
            ));
        }
        if self.beyond_bound > 0 {
            explained.push_str(&format!(
                ", and {} accessible applications beyond the first {MAX_APPLICATIONS} were not searched",
                self.beyond_bound
            ));
        }
        if self.top_levels_bounded {
            explained.push_str(&format!(
                ", and windows beyond the first {MAX_TOP_LEVELS} of its applications were not read"
            ));
        }
        explained
    }
}

/// The top-level windows of the given AT-SPI applications, as read now,
/// from at most [`MAX_TOP_LEVELS`] attempted reads, whether they succeed or
/// not. An application or window that cannot be read, or that has gone, is
/// counted in `search` and passed over, leaving the caller to judge what
/// the gap hides. An application that does not answer ends the search with
/// an error that says so, since every later read of it would wait as long.
fn top_levels(
    source: &dyn AccessibilitySource,
    application_roots: Vec<ObjectKey>,
    search: &mut Search,
    check: &dyn Fn() -> Result<(), ProtocolError>,
) -> Result<Vec<(ObjectKey, RawNode)>, ProtocolError> {
    let mut top_levels = Vec::new();
    let mut attempted = 0;
    for application_root in application_roots {
        let application = source.read(&application_root);
        if let Err(ReadError::Unanswered(error)) = application {
            return Err(error);
        }
        check()?;
        let application = match application {
            Ok(application) => application,
            Err(ReadError::Gone) => {
                search.gone += 1;
                continue;
            }
            Err(ReadError::Failed(_) | ReadError::Unanswered(_)) => {
                search.owner_unread += 1;
                continue;
            }
        };
        for child in application.children {
            if attempted == MAX_TOP_LEVELS {
                search.top_levels_bounded = true;
                return Ok(top_levels);
            }
            attempted += 1;
            let read = source.read(&child);
            if let Err(ReadError::Unanswered(error)) = read {
                return Err(error);
            }
            check()?;
            match read {
                Ok(raw) => top_levels.push((child, raw)),
                Err(ReadError::Gone) => search.gone += 1,
                Err(ReadError::Failed(_) | ReadError::Unanswered(_)) => search.owner_unread += 1,
            }
        }
    }
    Ok(top_levels)
}

/// Why none of an application's windows was taken as the observed window.
#[derive(Debug, PartialEq)]
enum WindowNotFound {
    /// Several windows carry the window's title, and sizes do not tell them
    /// apart.
    TitleShared,
    /// No window carries the window's title, and sizes do not tell which of
    /// several that may be the window is.
    SizeShared,
    /// The one window that may be the observed one may be another instead:
    /// one that Niri shows too, or one that it does not list.
    MayBeAnother,
    /// Nothing shows any window to be the observed one.
    NoneMatches,
}

impl WindowNotFound {
    fn reason(&self, process: u32) -> String {
        match self {
            Self::TitleShared => format!(
                "several accessible windows of process {process} carry the window's title, and sizes do not tell them apart, since not every window of that title has the size of just one of them"
            ),
            Self::SizeShared => format!(
                "none of the accessible windows of process {process} carries the window's title, and sizes do not tell which of several that may be it is"
            ),
            Self::MayBeAnother => format!(
                "an accessible window of process {process} is like the observed window, but its title and size leave open that it may be another window of the process"
            ),
            Self::NoneMatches => format!(
                "none of the accessible windows of process {process} is shown to be the observed window"
            ),
        }
    }
}

/// How far an application's window-relative accessibility coordinates
/// must move to land on the screen, given the window root's extents and
/// the window's logical bounds on the screen; `None` when the two cannot be
/// related.
///
/// Extents are read relative to the window, because a Wayland client
/// cannot know where its window is: GTK 4 answers a request for screen
/// coordinates with every element at the origin. A root whose size is the
/// window's is the window, so the offset between their origins carries
/// every element onto the screen. A root of another size, such as a
/// surface that includes its shadow, gives no point known to coincide with
/// the window's, so nothing is anchored.
fn screen_offset(root: Option<LogicalRect>, window: LogicalRect) -> Option<LogicalPoint> {
    let root = root?;
    sizes_near(
        root,
        LogicalSize {
            width: window.width,
            height: window.height,
        },
        SIZE_TOLERANCE,
    )
    .then_some(LogicalPoint {
        x: window.origin.x - root.origin.x,
        y: window.origin.y - root.origin.y,
    })
}

fn translated(bounds: LogicalRect, offset: LogicalPoint) -> LogicalRect {
    LogicalRect {
        origin: LogicalPoint {
            x: bounds.origin.x + offset.x,
            y: bounds.origin.y + offset.y,
        },
        ..bounds
    }
}

/// The one window among an application's top-level windows, `candidates`,
/// that is `window`: taken only where its title and size leave open neither
/// that it is one of `others`, the other windows Niri shows the process to
/// have, nor that `window` is another of the candidates.
///
/// `of_another_process` says which of `others` belong elsewhere, and is not
/// asked of one that no candidate could be.
fn select_window_root(
    mut candidates: Vec<(ObjectKey, RawNode)>,
    window: &WindowState,
    others: &[&WindowState],
    of_another_process: &dyn Fn(&WindowState) -> Result<bool, ProtocolError>,
) -> Result<Result<(ObjectKey, RawNode), WindowNotFound>, ProtocolError> {
    let mut windows = vec![window];
    for other in others {
        let named = candidates.iter().any(|(_, node)| may_be_named(node, other));
        if named && !of_another_process(other)? {
            windows.push(other);
        }
    }
    set_popups_aside(&mut candidates, windows.len());
    let nodes: Vec<_> = candidates.iter().map(|(_, node)| node).collect();
    let sole = nodes.len() == 1 && others.is_empty();
    let picked = pick_window_root(&nodes, &windows, sole);
    Ok(picked.map(|picked| candidates.swap_remove(picked)))
}

/// The roles that applications give a popup, such as a menu, which Niri does
/// not list. GTK 3 calls its windows `frame`, `dialog` and the like, and its
/// menus, drop-down lists and popups `window`.
const POPUP_ROLES: [&str; 3] = ["window", "popup menu", "tool tip"];

/// Takes what its application calls a popup out of `candidates`, where the
/// rest that are showing are enough for the process to have one for each of
/// the `windows` Niri lists. Where they are too few, one of those windows may
/// be what is called a popup, as a GTK 3 splash screen can be, so all are left
/// to be told apart by name and size.
fn set_popups_aside(candidates: &mut Vec<(ObjectKey, RawNode)>, windows: usize) {
    let is_popup = |node: &RawNode| POPUP_ROLES.contains(&node.role.as_str());
    let shown = candidates
        .iter()
        .filter(|(_, node)| !is_popup(node) && node.is("showing"))
        .count();
    if shown >= windows {
        candidates.retain(|(_, node)| !is_popup(node));
    }
}

/// The index in `nodes` of the accessible window that is the first of
/// `windows`. `sole` says that the process has no other of either.
///
/// An application gives a window's title and its accessible name from one
/// source, so names divide the process's windows first. Those of a title are
/// weighed with the accessible windows that carry it, and one of each is a
/// pair whatever the sizes. A window whose title too few carry may be an
/// accessible window with no name, and one whose name too few windows have
/// may be an untitled window, so those are weighed together.
///
/// Within such a group only sizes can tell, and one that differs shows
/// nothing: a shadow, a title bar and the application's own scale each part
/// a window from its extents, the last by any amount. So sizes tell only
/// where they give every window of the group just one accessible window
/// exactly. An application's extents are all larger than its windows or all
/// smaller, so were any of those pairs wrong, some window would have none.
///
/// An accessible window left over then is a popup that its application does not
/// call one, as Qt's and Chromium's do not, where it has no name and is not near the size of any
/// of those windows. One that is near may be that window with its shadow, and
/// one that is named may be a window the application has hidden, so that the
/// exact size is another's by chance: neither leaves the pairs certain.
///
/// The process's only window takes its only accessible window by less: there
/// is no other to confuse them with, so a size near enough for a shadow or a
/// title bar to explain will do.
fn pick_window_root(
    nodes: &[&RawNode],
    windows: &[&WindowState],
    sole: bool,
) -> Result<usize, WindowNotFound> {
    let window = windows[0];
    let carriers = |title: &Option<String>| nodes.iter().filter(|node| node.name == *title).count();
    let holders = |name: &Option<String>| windows.iter().filter(|held| held.title == *name).count();
    let by_title = window.title.is_some() && carriers(&window.title) > 0;
    let rivals: Vec<_> = windows
        .iter()
        .filter(|rival| match &rival.title {
            title if by_title => *title == window.title,
            None => true,
            title => carriers(title) < holders(title),
        })
        .collect();
    let group: Vec<_> = (0..nodes.len())
        .filter(|index| match &nodes[*index].name {
            name if by_title => *name == window.title,
            None => true,
            name => {
                holders(name) < carriers(name)
                    && rivals
                        .iter()
                        .any(|rival| may_be_named(nodes[*index], rival))
            }
        })
        .collect();

    if let ([index], [_]) = (group.as_slice(), rivals.as_slice())
        && (by_title || sole && is_near_size_of(nodes[*index], window))
    {
        return Ok(*index);
    }
    let fits = |index: &usize, window: &WindowState| {
        may_be_named(nodes[*index], window) && has_size_of(nodes[*index], window)
    };
    let is_popup = |index: &usize| {
        let node = nodes[*index];
        node.name.is_none() && !rivals.iter().any(|rival| is_near_size_of(node, rival))
    };
    let paired_off = rivals
        .iter()
        .all(|rival| group.iter().filter(|index| fits(index, rival)).count() == 1)
        && group.iter().all(|index| {
            is_popup(index) || rivals.iter().filter(|rival| fits(index, rival)).count() == 1
        });
    if paired_off && let Some(index) = group.iter().find(|index| fits(index, window)) {
        return Ok(*index);
    }
    Err(match (group.len(), rivals.len()) {
        (0, _) => WindowNotFound::NoneMatches,
        (1, 1) if sole => WindowNotFound::NoneMatches,
        (1, _) => WindowNotFound::MayBeAnother,
        _ if by_title => WindowNotFound::TitleShared,
        _ => WindowNotFound::SizeShared,
    })
}

/// Whether an accessible window's name allows it to be `window`.
fn may_be_named(node: &RawNode, window: &WindowState) -> bool {
    match (&window.title, &node.name) {
        (Some(wanted), Some(actual)) => wanted == actual,
        _ => true,
    }
}

/// Whether decorations could account for how the extents of `node` differ
/// from the size of `window`, or either is unknown. GTK 3 counts the shadow
/// of a window that draws its own decorations, and Qt leaves out a title bar
/// it draws itself.
fn is_near_size_of(node: &RawNode, window: &WindowState) -> bool {
    /// The most by which decorations part the two in width or in height.
    /// GTK 3's own shadow adds 52 and Qt's title bar takes 33.
    const DECORATIONS: f64 = 128.0;
    sizes_within(node, window, DECORATIONS) != Some(false)
}

/// Whether the extents of `node` are known to be the size of `window`, within
/// rounding.
fn has_size_of(node: &RawNode, window: &WindowState) -> bool {
    sizes_within(node, window, SIZE_TOLERANCE) == Some(true)
}

/// Whether the extents of `node` and the size of `window` part by no more
/// than `margin`; `None` where either is unknown.
fn sizes_within(node: &RawNode, window: &WindowState, margin: f64) -> Option<bool> {
    let (bounds, size) = node.bounds.zip(window_size(window))?;
    Some(sizes_near(bounds, size, margin))
}

/// The logical pixels by which rounding can part two reports of one size.
const SIZE_TOLERANCE: f64 = 8.0;

/// Whether two sizes part by no more than `margin` in width and in height.
fn sizes_near(bounds: LogicalRect, size: LogicalSize, margin: f64) -> bool {
    (bounds.width - size.width).abs() <= margin && (bounds.height - size.height).abs() <= margin
}

fn registry_children(bus: &Bus<'_>) -> Result<Vec<ObjectRefOwned>, ProtocolError> {
    let registry = bus.object(
        "org.a11y.atspi.Registry",
        "/org/a11y/atspi/accessible/root",
        ACCESSIBLE,
    )?;
    let operation = "enumerate AT-SPI applications";
    registry
        .call("GetChildren", &())
        .map_err(|error| match unfinished_read(&error, operation) {
            Some(ReadError::Failed(error) | ReadError::Unanswered(error)) => error,
            _ => ProtocolError::backend_failure(format!("{operation}: {error}"), true),
        })
}

/// The process behind an AT-SPI application's bus connection; `None` when
/// the connection has gone.
fn peer_pid(bus: &Bus<'_>, name: &str) -> Result<Option<u32>, ProtocolError> {
    let daemon = bus.object(
        "org.freedesktop.DBus",
        "/org/freedesktop/DBus",
        "org.freedesktop.DBus",
    )?;
    required(
        &daemon,
        daemon.call("GetConnectionUnixProcessID", &(name)),
        "resolve AT-SPI peer process",
    )
    .or_gone()
}

/// Why reading an AT-SPI object failed.
enum ReadError {
    /// The object or its application no longer exists.
    Gone,
    /// The bus or the application failed; what was read is incomplete.
    Failed(ProtocolError),
    /// The application did not answer within Waldo's limit, and a later
    /// read of it would wait as long.
    Unanswered(ProtocolError),
}

trait OrGone<T> {
    /// A read whose object has gone yields nothing; any other failure
    /// stays an error.
    fn or_gone(self) -> Result<Option<T>, ProtocolError>;
}

impl<T> OrGone<T> for Result<T, ReadError> {
    fn or_gone(self) -> Result<Option<T>, ProtocolError> {
        match self {
            Ok(value) => Ok(Some(value)),
            Err(ReadError::Gone) => Ok(None),
            Err(ReadError::Failed(error) | ReadError::Unanswered(error)) => Err(error),
        }
    }
}

/// The D-Bus error name a failed call carries, when it carries one.
fn dbus_error_name(error: &zbus::Error) -> Option<String> {
    match error {
        zbus::Error::MethodError(name, _, _) => Some(name.as_str().to_owned()),
        zbus::Error::FDO(error) => Some(zbus::DBusError::name(error.as_ref()).as_str().to_owned()),
        _ => None,
    }
}

fn reports_gone(error: &zbus::Error) -> bool {
    matches!(
        dbus_error_name(error).as_deref(),
        Some(
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.UnknownObject"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
        )
    )
}

/// Whether the path holds an object. An unregistered GDBus path returns
/// an introspection node without interfaces, including when the path is
/// an ancestor of objects. An invalid document or an inconclusive probe
/// leaves existence unknown.
fn path_registered(result: zbus::fdo::Result<String>) -> Option<bool> {
    let xml = match result {
        Ok(xml) => xml,
        Err(error) => return reports_gone(&error.into()).then_some(false),
    };
    introspection::root_has_interfaces(&xml)
}

/// A required read can fail because its object went away or because the
/// backend failed. An optional read can also be absent on a live object.
///
/// A call that ended without the application's answer fails the read as
/// unanswered, or, where its request was cancelled, as cancelled.
fn read_value<T>(
    result: Result<T, zbus::Error>,
    operation: &str,
    may_be_absent: bool,
    probe: impl FnOnce() -> Result<Option<bool>, ReadError>,
) -> Result<Option<T>, ReadError> {
    let error = match result {
        Ok(value) => return Ok(Some(value)),
        Err(error) => error,
    };
    if let Some(unfinished) = unfinished_read(&error, operation) {
        return Err(unfinished);
    }
    if reports_gone(&error) {
        return Err(ReadError::Gone);
    }
    let name = dbus_error_name(&error);
    if name.as_deref() == Some("org.freedesktop.DBus.Error.UnknownMethod") {
        // GDBus uses UnknownMethod for both an unregistered path and a
        // missing method. Probe that same path without reading the message.
        match probe()? {
            Some(false) => return Err(ReadError::Gone),
            Some(true) if may_be_absent => return Ok(None),
            _ => {}
        }
    } else if may_be_absent
        && (is_not_supported(&error)
            || matches!(
                name.as_deref(),
                Some(
                    "org.freedesktop.DBus.Error.UnknownInterface"
                        | "org.freedesktop.DBus.Error.UnknownProperty"
                )
            ))
    {
        return Ok(None);
    }
    Err(ReadError::Failed(ProtocolError::backend_failure(
        format!("{operation}: {error}"),
        true,
    )))
}

/// How a call that ended without the application's answer fails the read
/// it served; `None` for any other failure.
fn unfinished_read(error: &zbus::Error, operation: &str) -> Option<ReadError> {
    Some(match bus::unfinished(error)? {
        Unfinished::Unanswered => ReadError::Unanswered(bus::unanswered(operation)),
        Unfinished::Abandoned { .. } => ReadError::Failed(bus::abandoned_call(operation)),
    })
}

/// Whether the path of `object` holds an object, asked of the path's own
/// introspection.
fn probe_path(object: &Object<'_>) -> Result<Option<bool>, ReadError> {
    let introspection = object.introspect();
    if let Err(zbus::fdo::Error::ZBus(error)) = &introspection
        && let Some(unfinished) = unfinished_read(error, "introspect accessibility object")
    {
        return Err(unfinished);
    }
    Ok(path_registered(introspection))
}

fn required<T>(
    object: &Object<'_>,
    result: Result<T, zbus::Error>,
    operation: &str,
) -> Result<T, ReadError> {
    read_value(result, operation, false, || probe_path(object))
        .map(|value| value.expect("required reads return a value or an error"))
}

fn optional<T>(
    object: &Object<'_>,
    result: Result<T, zbus::Error>,
    operation: &str,
) -> Result<Option<T>, ReadError> {
    read_value(result, operation, true, || probe_path(object))
}

/// GLib returns InvalidArgs for an absent property.
fn optional_property<T>(
    object: &Object<'_>,
    result: Result<T, zbus::Error>,
    operation: &str,
) -> Result<Option<T>, ReadError> {
    match result {
        Err(error)
            if dbus_error_name(&error).as_deref()
                == Some("org.freedesktop.DBus.Error.InvalidArgs") =>
        {
            Ok(None)
        }
        result => optional(object, result, operation),
    }
}

impl From<ProtocolError> for ReadError {
    fn from(error: ProtocolError) -> Self {
        Self::Failed(error)
    }
}

fn read_states(accessible: &Object<'_>) -> Result<StateSet, ReadError> {
    required(
        accessible,
        accessible.call("GetState", &()),
        "read accessibility states",
    )
}

/// Refuses a state name AT-SPI does not define, so a misspelt name cannot
/// make a negative state predicate pass.
pub fn require_known_state(name: &str) -> Result<(), ProtocolError> {
    let known = (0..u64::BITS)
        .filter_map(|bit| StateSet::from_bits(1_u64 << bit).ok())
        .flat_map(StateSet::iter)
        .any(|state| state.to_static_str() == name);
    if known {
        Ok(())
    } else {
        Err(ProtocolError::invalid_request(format!(
            "{name:?} is not an AT-SPI state name"
        )))
    }
}

/// Reads each of `keys`, [`READERS`] of them at once, as
/// [`AccessibilitySource::read_each`] says.
fn read_nodes(bus: &Bus<'_>, keys: &[ObjectKey]) -> Result<Vec<Option<RawNode>>, ProtocolError> {
    let next = AtomicUsize::new(0);
    let failed = AtomicBool::new(false);
    // Reads the next element nobody has taken until none is left or a read
    // has failed: an application that does not answer is waited for once.
    let read = || {
        let mut nodes = Vec::new();
        while !failed.load(Ordering::Relaxed) {
            let place = next.fetch_add(1, Ordering::Relaxed);
            let Some(key) = keys.get(place) else { break };
            match read_node(bus, key).or_gone() {
                Ok(node) => nodes.push((place, node)),
                Err(error) => {
                    failed.store(true, Ordering::Relaxed);
                    return Err(error);
                }
            }
        }
        Ok(nodes)
    };
    let mut nodes = vec![None; keys.len()];
    let read_by_each = thread::scope(|scope| {
        let readers: Vec<_> = (0..READERS.min(keys.len()))
            .map(|_| scope.spawn(read))
            .collect();
        readers
            .into_iter()
            .map(|reader| {
                reader
                    .join()
                    .unwrap_or_else(|panic| std::panic::resume_unwind(panic))
            })
            .collect::<Result<Vec<_>, _>>()
    })?;
    for (place, node) in read_by_each.into_iter().flatten() {
        nodes[place] = node;
    }
    Ok(nodes)
}

fn read_node(bus: &Bus<'_>, key: &ObjectKey) -> Result<RawNode, ReadError> {
    let accessible = proxy(bus, key, ACCESSIBLE)?;
    let interfaces: InterfaceSet = required(
        &accessible,
        accessible.call("GetInterfaces", &()),
        "read accessibility interfaces",
    )?;
    let states = read_states(&accessible)?;
    let focused = states.contains(atspi_common::State::Focused);
    let states = states
        .into_iter()
        .map(|state| state.to_static_str().to_owned())
        .collect();
    let children: Vec<ObjectRefOwned> = optional(
        &accessible,
        accessible.call("GetChildren", &()),
        "read accessibility children",
    )?
    .unwrap_or_default();
    let children = children.iter().filter_map(object_key).collect();
    let role = optional(
        &accessible,
        accessible.call("GetRoleName", &()),
        "read accessibility role",
    )?
    .unwrap_or_else(|| "unknown".into());
    let name = optional_property(
        &accessible,
        accessible.get_property("Name"),
        "read accessibility name",
    )?
    .and_then(non_empty);
    let accessible_id = optional_property(
        &accessible,
        accessible.get_property("AccessibleId"),
        "read accessibility identity",
    )?
    .and_then(non_empty);
    let bounds = if interfaces.contains(Interface::Component) {
        read_extents(bus, key)?
    } else {
        None
    };
    let text = if interfaces.contains(Interface::Text) {
        read_text(bus, key)?
    } else {
        None
    }
    .and_then(non_empty)
    // Browsers put this character where an element holds another, so a text
    // of nothing else but the spaces between them says only what the element's
    // children do.
    .filter(|text| {
        !text.contains('\u{fffc}')
            || text
                .chars()
                .any(|character| character != '\u{fffc}' && !character.is_whitespace())
    })
    // Only the opening characters are asked for, but an application that
    // answers with more is cut to the same limit.
    .map(|text| text.chars().take(MAX_TEXT_CHARACTERS).collect());
    let value = if interfaces.contains(Interface::Value) {
        optional_property(
            &accessible,
            proxy(bus, key, VALUE)?.get_property::<f64>("CurrentValue"),
            "read accessibility value",
        )?
        .map(|value| value.to_string())
    } else {
        None
    };
    let actions = if interfaces.contains(Interface::Action) {
        action_names(&proxy(bus, key, ACTION)?)?
            .into_iter()
            .filter(|name| !name.is_empty())
            .collect()
    } else {
        Vec::new()
    };

    Ok(RawNode {
        accessible_id,
        role,
        name,
        value,
        text,
        states,
        bounds,
        actions,
        children,
        focused,
    })
}

/// The opening characters of an object that offers `Text`.
fn read_text(bus: &Bus<'_>, key: &ObjectKey) -> Result<Option<String>, ReadError> {
    let element = proxy(bus, key, TEXT)?;
    let up_to = |end: i32| {
        optional(
            &element,
            element.call::<_, _, String>("GetText", &(0_i32, end)),
            "read accessibility text",
        )
    };
    let text = up_to(MAX_TEXT_CHARACTERS as i32)?;
    // Firefox answers with nothing where it is asked for more than there is,
    // so the whole of such a text is shorter than what was asked for.
    if text.as_deref() == Some("") {
        return up_to(-1);
    }
    Ok(text)
}

/// The extents of an object that offers `Component`, relative to its window;
/// `None` where it gives none.
fn read_extents(bus: &Bus<'_>, key: &ObjectKey) -> Result<Option<LogicalRect>, ReadError> {
    let component = proxy(bus, key, COMPONENT)?;
    let extents: Option<(i32, i32, i32, i32)> = optional(
        &component,
        component.call("GetExtents", &CoordType::Window),
        "read accessibility bounds",
    )?;
    Ok(extents.and_then(|(x, y, width, height)| {
        (width > 0 && height > 0).then_some(LogicalRect {
            origin: LogicalPoint {
                x: f64::from(x),
                y: f64::from(y),
            },
            width: f64::from(width),
            height: f64::from(height),
        })
    }))
}

/// The names of an element's actions, each at the index that invokes it, and
/// empty where the application gives none. `GetActions` answers for them all
/// at once, but Chromium leaves the names in it blank, and Firefox puts the
/// action's keyboard shortcut there, `;;` where it has none. Both give the
/// names one at a time.
fn action_names(element: &Object<'_>) -> Result<Vec<String>, ReadError> {
    let actions: Vec<AtspiAction> = optional(
        element,
        element.call("GetActions", &()),
        "read accessibility actions",
    )?
    .unwrap_or_default();
    actions
        .into_iter()
        .enumerate()
        .map(|(index, action)| {
            if !action.name.is_empty() && action.name != action.keybinding {
                return Ok(action.name);
            }
            let name: Option<String> = optional(
                element,
                element.call("GetName", &(index as i32)),
                "read accessibility action name",
            )?;
            Ok(name.unwrap_or_default())
        })
        .collect()
}

fn read_focus_node(bus: &Bus<'_>, key: &ObjectKey) -> Result<FocusNode, ReadError> {
    let accessible = proxy(bus, key, ACCESSIBLE)?;
    let states = read_states(&accessible)?;
    let focused = states.contains(atspi_common::State::Focused);
    let reach_of_children =
        Reach::of_children(|name| states.iter().any(|state| state.to_static_str() == name));
    let children: Vec<ObjectRefOwned> = optional(
        &accessible,
        accessible.call("GetChildren", &()),
        "read accessibility children",
    )?
    .unwrap_or_default();
    let accessible_id = if focused {
        optional_property(
            &accessible,
            accessible.get_property("AccessibleId"),
            "read accessibility identity",
        )?
        .and_then(non_empty)
    } else {
        None
    };
    Ok(FocusNode {
        focused,
        reach_of_children,
        accessible_id,
        children: children.iter().filter_map(object_key).collect(),
    })
}

/// Whether the object still exists and, when an identity was observed,
/// still carries it. A gone object, or one whose identity can no longer
/// be read, does not match; a failed read is an error.
fn object_matches_observed_identity(
    bus: &Bus<'_>,
    key: &ObjectKey,
    accessible_id: &Option<String>,
) -> Result<bool, ProtocolError> {
    let accessible = proxy(bus, key, ACCESSIBLE)?;
    if required(
        &accessible,
        accessible.call::<_, _, String>("GetRoleName", &()),
        "resolve accessibility element",
    )
    .or_gone()?
    .is_none()
    {
        return Ok(false);
    }
    let Some(expected) = accessible_id else {
        return Ok(true);
    };
    let actual = match optional_property(
        &accessible,
        accessible.get_property::<String>("AccessibleId"),
        "read accessibility identity",
    )
    .or_gone()?
    {
        Some(actual) => actual,
        None => return Ok(false),
    };
    Ok(actual.as_ref() == Some(expected))
}

/// The one element below `window_root` carrying `accessible_id`, or `None`
/// when there is none or more than one. Any branch that could not be read
/// is an error, since it could hold a second match.
fn find_unique_accessible_id(
    bus: &Bus<'_>,
    window_root: &ObjectKey,
    accessible_id: &str,
) -> Result<Option<ObjectKey>, ProtocolError> {
    let mut queue = VecDeque::from([window_root.clone()]);
    let mut matched = None;
    let mut visited = 0;
    while let Some(key) = queue.pop_front() {
        visited += 1;
        let accessible = proxy(bus, &key, ACCESSIBLE)?;
        // An element that vanished during the walk holds no identity.
        let Some(candidate) = optional_property(
            &accessible,
            accessible.get_property::<String>("AccessibleId"),
            "read accessibility identity",
        )
        .or_gone()?
        else {
            continue;
        };
        if candidate.as_deref() == Some(accessible_id) {
            if matched.is_some() {
                return Ok(None);
            }
            matched = Some(key.clone());
        }
        let Some(children) = optional(
            &accessible,
            accessible.call::<_, _, Vec<ObjectRefOwned>>("GetChildren", &()),
            "read accessibility children",
        )
        .or_gone()?
        else {
            continue;
        };
        queue.extend(children.unwrap_or_default().iter().filter_map(object_key));
        if visited + queue.len() > MAX_NODES {
            // More elements wait than the budget can inspect: the walk
            // cannot complete, so the identity cannot be proved unique.
            return Ok(None);
        }
    }
    Ok(matched)
}

fn proxy<'a>(
    bus: &Bus<'a>,
    key: &'a ObjectKey,
    interface: &'static str,
) -> Result<Object<'a>, ProtocolError> {
    bus.object(key.name.as_str(), key.path.as_str(), interface)
}

/// The object a reference names; `None` for AT-SPI's reference to no object.
/// One read as a property keeps the name it was sent with, empty or not.
fn object_key(reference: &ObjectRefOwned) -> Option<ObjectKey> {
    let name = reference.name()?.as_str();
    let path = reference.path().as_str();
    (!name.is_empty() && path != NO_OBJECT).then(|| ObjectKey {
        name: name.to_owned(),
        path: path.to_owned(),
    })
}

fn non_empty(value: String) -> Option<String> {
    (!value.is_empty()).then_some(value)
}

fn rectangles_intersect(left: LogicalRect, right: LogicalRect) -> bool {
    left.origin.x < right.origin.x + right.width
        && left.origin.x + left.width > right.origin.x
        && left.origin.y < right.origin.y + right.height
        && left.origin.y + left.height > right.origin.y
}

fn require_true(
    result: Result<bool, zbus::Error>,
    operation: &str,
) -> Result<(), ActionExecutionFailure> {
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err(ActionExecutionFailure::not_executed(
            ProtocolError::backend_failure(format!("AT-SPI refused to {operation}"), false),
        )),
        Err(error) => Err(action_error(operation, error)),
    }
}

/// Reads a field back until it holds `text` and nothing else, so that
/// setting its text is receipted on what the field shows and not on the
/// application's answer alone. A field that gives no text to read, or does
/// not show the text by the deadline, leaves the action indeterminate.
fn confirm_text_held(
    bus: &Bus<'_>,
    key: &ObjectKey,
    interfaces: &InterfaceSet,
    text: &str,
    cancellation: &ExecutionToken,
) -> Result<(), ActionExecutionFailure> {
    if !interfaces.contains(Interface::Text) {
        return Err(text_unconfirmed(
            "the application accepted the text, but the field gives no text to read it back",
        ));
    }
    let opened = |interface| {
        proxy(bus, key, interface).map_err(|error| {
            ActionExecutionFailure::indeterminate(ActionRoute::Accessibility, error)
        })
    };
    let field = opened(TEXT)?;
    // Asked of the properties interface on each read: a proxy's property
    // cache follows change signals, which applications do not send for a
    // field's length.
    let properties = opened(PROPERTIES)?;
    // The field's length must be the text's too, so that a field holding
    // more is not read as holding the text, whether its offsets count
    // characters or, as some toolkits do, UTF-16 units: there a length that
    // differs from the character count leaves the operation unconfirmed.
    let length = i32::try_from(text.chars().count()).unwrap_or(i32::MAX);
    let deadline = Instant::now() + SET_TEXT_READBACK_DEADLINE;
    loop {
        let count: zbus::zvariant::OwnedValue =
            properties
                .call("Get", &(TEXT, "CharacterCount"))
                .map_err(|error| after_dispatch("read back accessibility text length", error))?;
        if i32::try_from(count).is_ok_and(|count| count == length) {
            let held: String = field
                .call("GetText", &(0_i32, length))
                .map_err(|error| after_dispatch("read back accessibility text", error))?;
            if held == text {
                return Ok(());
            }
        }
        if cancellation.is_cancelled() {
            return Err(text_unconfirmed(
                "the application accepted the text, but the batch was stopped before the field showed it",
            ));
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(text_unconfirmed(
                "the application accepted the text, but the field did not hold it, and nothing else, before the deadline",
            ));
        }
        thread::sleep(SET_TEXT_READBACK_POLL.min(deadline - now));
    }
}

fn text_unconfirmed(message: &str) -> ActionExecutionFailure {
    ActionExecutionFailure::indeterminate(
        ActionRoute::Accessibility,
        ProtocolError {
            code: ErrorCode::VerificationFailed,
            message: message.to_owned(),
            retryable: false,
        },
    )
}

fn focus_element(result: Result<bool, zbus::Error>) -> Result<(), ActionExecutionFailure> {
    match result {
        Ok(true) => Ok(()),
        Ok(false) => Err(ActionExecutionFailure::not_executed(
            ProtocolError::unsupported_capability(
                "AT-SPI refused to focus the accessibility element",
            ),
        )),
        Err(error) if is_not_supported(&error) => Err(ActionExecutionFailure::not_executed(
            ProtocolError::unsupported_capability(format!(
                "AT-SPI does not support focusing this element: {error}"
            )),
        )),
        Err(error) => Err(action_error("focus accessibility element", error)),
    }
}

fn is_not_supported(error: &zbus::Error) -> bool {
    match error {
        zbus::Error::Unsupported => true,
        zbus::Error::FDO(error) => matches!(error.as_ref(), zbus::fdo::Error::NotSupported(_)),
        zbus::Error::MethodError(name, _, _) => {
            name.as_str() == "org.freedesktop.DBus.Error.NotSupported"
        }
        _ => false,
    }
}

fn require_interface(
    interfaces: &InterfaceSet,
    interface: Interface,
    operation: &str,
) -> Result<(), ActionExecutionFailure> {
    if interfaces.contains(interface) {
        Ok(())
    } else {
        Err(ActionExecutionFailure::not_executed(
            ProtocolError::unsupported_capability(format!(
                "accessibility element does not expose {operation}"
            )),
        ))
    }
}

/// Classifies the failure of the call that asks the application to act.
/// A call cancelled before it was sent did nothing; one sent and then given
/// up, unanswered, or failed otherwise may still have acted.
fn action_error(operation: &str, error: zbus::Error) -> ActionExecutionFailure {
    match bus::unfinished(&error) {
        Some(Unfinished::Abandoned { sent: false }) => {
            ActionExecutionFailure::not_executed(bus::abandoned_call(operation))
        }
        Some(Unfinished::Abandoned { sent: true }) => ActionExecutionFailure::indeterminate(
            ActionRoute::Accessibility,
            bus::abandoned_call(operation),
        ),
        Some(Unfinished::Unanswered) => ActionExecutionFailure::indeterminate(
            ActionRoute::Accessibility,
            bus::unanswered(operation),
        ),
        None => ActionExecutionFailure::indeterminate(
            ActionRoute::Accessibility,
            ProtocolError::backend_failure(format!("could not {operation}: {error}"), true),
        ),
    }
}

/// Classifies the failure of a read made after the application was asked
/// to act, which leaves the action's effect unknown.
fn after_dispatch(operation: &str, error: zbus::Error) -> ActionExecutionFailure {
    let error = match bus::unfinished(&error) {
        Some(Unfinished::Unanswered) => bus::unanswered(operation),
        Some(Unfinished::Abandoned { .. }) => bus::abandoned_call(operation),
        None => ProtocolError::backend_failure(format!("{operation}: {error}"), false),
    };
    ActionExecutionFailure::indeterminate(ActionRoute::Accessibility, error)
}

/// Classifies a read made before the application is asked to act, whose
/// failure leaves the action not executed. A vanished object makes the
/// target stale; other read failures retain their own error.
fn read_before_action<T>(result: Result<T, ReadError>) -> Result<T, ActionExecutionFailure> {
    confirm_resolved(result).map_err(ActionExecutionFailure::not_executed)
}

/// Classifies a pre-action read. A vanished object makes the target stale.
/// Other read failures retain their original error.
fn confirm_resolved<T>(result: Result<T, ReadError>) -> Result<T, ProtocolError> {
    match result {
        Ok(value) => Ok(value),
        Err(ReadError::Gone) => Err(stale_target("accessibility element no longer resolves")),
        Err(ReadError::Failed(error) | ReadError::Unanswered(error)) => Err(error),
    }
}

fn stale_target(message: &str) -> ProtocolError {
    ProtocolError {
        code: ErrorCode::StaleAccessibilityTarget,
        message: message.into(),
        retryable: true,
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        collections::BTreeMap,
    };

    use waldo_protocol::{
        LogicalPoint, LogicalRect, LogicalSize, ProtocolError, WindowCaptureCapability, WindowId,
        WindowState,
    };

    use super::{
        AccessibilitySnapshot, AccessibilitySource, BrowserFocus, HandleRegistry, MAX_APPLICATIONS,
        MAX_TOP_LEVELS, ObjectKey, RawNode, ReadError, TreeCoverage, X11Owner,
        rectangles_intersect, take_snapshot,
    };

    #[test]
    fn a_handle_whose_object_now_carries_another_identity_is_retired() {
        let mut registry = super::HandleRegistry::new();
        let key = ObjectKey {
            name: ":1.7".into(),
            path: "/org/a11y/atspi/accessible/42".into(),
        };
        let window = ObjectKey {
            name: ":1.7".into(),
            path: "/org/a11y/atspi/accessible/1".into(),
        };

        let id = WindowId("7".into());

        let first = registry.handle_for(key.clone(), window.clone(), &id, Some("save".into()));
        let again = registry.handle_for(key.clone(), window.clone(), &id, Some("save".into()));
        let unidentified = registry.handle_for(key.clone(), window.clone(), &id, None);
        let replaced = registry.handle_for(key.clone(), window, &id, Some("delete".into()));

        assert_eq!(again, first);
        assert_eq!(unidentified, first);
        assert_ne!(replaced, first);
        assert!(!registry.handles.contains_key(&first));
        assert_eq!(
            registry.handles[&replaced].accessible_id.as_deref(),
            Some("delete")
        );
    }

    #[test]
    fn a_handle_whose_object_is_now_read_in_another_window_is_retired() {
        let mut registry = super::HandleRegistry::new();
        let key = ObjectKey {
            name: ":1.7".into(),
            path: "/org/a11y/atspi/accessible/42".into(),
        };
        let root = ObjectKey {
            name: ":1.7".into(),
            path: "/org/a11y/atspi/accessible/1".into(),
        };
        let first_window = WindowId("7".into());
        let second_window = WindowId("8".into());

        let first = registry.handle_for(
            key.clone(),
            root.clone(),
            &first_window,
            Some("save".into()),
        );
        let moved = registry.handle_for(key, root, &second_window, Some("save".into()));

        assert_ne!(moved, first);
        assert!(!registry.handles.contains_key(&first));
        assert_eq!(registry.handles[&moved].window, second_window);
        assert!(
            registry
                .observed_for_action(
                    &moved,
                    &[&first_window],
                    &super::AccessibilityOperation::Select {},
                )
                .is_err()
        );
        assert!(
            registry
                .observed_for_action(
                    &moved,
                    &[&second_window],
                    &super::AccessibilityOperation::Select {},
                )
                .is_ok()
        );
    }

    #[test]
    fn state_names_outside_at_spi_are_refused() {
        assert!(super::require_known_state("focused").is_ok());
        assert!(super::require_known_state("multi-line").is_ok());
        assert_eq!(
            super::require_known_state("focussed").unwrap_err().code,
            waldo_protocol::ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn only_a_gone_object_makes_the_final_resolution_read_stale() {
        let required = |error| {
            super::read_value::<()>(
                Err(zbus::Error::FDO(Box::new(error))),
                "confirm accessibility element before action",
                false,
                || panic!("only UnknownMethod needs a probe"),
            )
        };
        let gone = required(zbus::fdo::Error::UnknownObject("gone".into()));
        let failed = required(zbus::fdo::Error::Timeout(
            "application did not answer".into(),
        ));

        assert_eq!(
            super::confirm_resolved(gone).unwrap_err().code,
            waldo_protocol::ErrorCode::StaleAccessibilityTarget
        );
        let error = super::confirm_resolved(failed).unwrap_err();
        assert_eq!(error.code, waldo_protocol::ErrorCode::BackendFailure);
        assert!(error.message.contains("application did not answer"));
        assert!(super::confirm_resolved(Ok(())).is_ok());
    }

    #[test]
    fn semantic_bounds_are_filtered_to_the_observed_frame() {
        let frame = LogicalRect {
            origin: LogicalPoint { x: 100.0, y: 50.0 },
            width: 200.0,
            height: 100.0,
        };
        assert!(rectangles_intersect(
            frame,
            LogicalRect {
                origin: LogicalPoint { x: 150.0, y: 75.0 },
                width: 10.0,
                height: 10.0,
            }
        ));
        assert!(!rectangles_intersect(
            frame,
            LogicalRect {
                origin: LogicalPoint { x: 0.0, y: 0.0 },
                width: 50.0,
                height: 50.0,
            }
        ));
    }

    /// A deadline no focus search in these tests reaches.
    fn far() -> std::time::Instant {
        std::time::Instant::now() + std::time::Duration::from_secs(3600)
    }

    fn rect(x: f64, y: f64, width: f64, height: f64) -> LogicalRect {
        LogicalRect {
            origin: LogicalPoint { x, y },
            width,
            height,
        }
    }

    #[test]
    fn window_relative_extents_are_carried_onto_the_window_on_screen() {
        // A tiled window on the right half of a 2560-wide output.
        let tiled = rect(1280.0, 0.0, 1280.0, 1440.0);
        let offset = super::screen_offset(Some(rect(0.0, 0.0, 1280.0, 1440.0)), tiled)
            .expect("a root the window's size is the window");
        let open_button = super::translated(rect(1214.0, 1380.0, 60.0, 30.0), offset);
        assert_eq!(
            open_button.origin,
            LogicalPoint {
                x: 2494.0,
                y: 1380.0
            }
        );

        // A floating window, as GTK 4 reports it relative to itself: the
        // centred button lands on the window's centre on the screen.
        let floating = rect(500.0, 200.0, 600.0, 400.0);
        let offset = super::screen_offset(Some(rect(0.0, 0.0, 600.0, 400.0)), floating).unwrap();
        let button = super::translated(rect(200.0, 150.0, 200.0, 100.0), offset);
        assert_eq!(button.origin, LogicalPoint { x: 700.0, y: 350.0 });
    }

    #[test]
    fn extents_that_cannot_be_related_to_the_window_are_not_anchored() {
        let window = rect(1280.0, 0.0, 1280.0, 1440.0);

        // A root of another size gives no point known to be the window's,
        // even where its origin happens to sit on the window's.
        assert_eq!(
            super::screen_offset(Some(rect(0.0, 0.0, 1320.0, 1480.0)), window),
            None
        );
        assert_eq!(
            super::screen_offset(Some(rect(1280.0, 0.0, 1320.0, 1480.0)), window),
            None
        );
        assert_eq!(super::screen_offset(None, window), None);
    }

    #[test]
    fn unknown_method_checks_the_path_without_reading_the_error_message() {
        let reply = zbus::message::Message::method_call("/", "GetRoleName")
            .unwrap()
            .build(&())
            .unwrap();
        let cases = [
            zbus::Error::FDO(Box::new(zbus::fdo::Error::UnknownMethod(
                "L’objet n’existe pas à l’emplacement indiqué".into(),
            ))),
            zbus::Error::MethodError(
                "org.freedesktop.DBus.Error.UnknownMethod"
                    .try_into()
                    .unwrap(),
                None,
                reply,
            ),
        ];
        for error in cases {
            let read = |xml: &str, optional| {
                super::read_value::<String>(
                    Err(error.clone()),
                    "read accessibility role",
                    optional,
                    || Ok(super::path_registered(Ok(xml.to_owned()))),
                )
            };
            let empty = "<node><node name='child'/></node>";
            assert!(matches!(read(empty, true), Err(ReadError::Gone)));
            assert_eq!(
                super::confirm_resolved(read(empty, false))
                    .unwrap_err()
                    .code,
                waldo_protocol::ErrorCode::StaleAccessibilityTarget,
            );
            let live = "<node><interface name='org.a11y.atspi.Accessible'/></node>";
            assert!(matches!(read(live, true), Ok(None)));
            assert!(matches!(read(live, false), Err(ReadError::Failed(_))));
            for invalid in ["<", "<html/>", "<node></node><node/>"] {
                assert!(matches!(read(invalid, true), Err(ReadError::Failed(_))));
            }
            assert!(matches!(
                super::read_value::<String>(Err(error), "read accessibility role", true, || {
                    Ok(super::path_registered(Err(zbus::fdo::Error::Timeout(
                        "timeout".into(),
                    ))))
                },),
                Err(ReadError::Failed(_)),
            ));
        }
    }

    /// A desktop's accessibility bus and X server as a snapshot reads them,
    /// counting what it is asked.
    struct FakeDesktop {
        /// Each application, with its process, or `None` where asking for
        /// the process fails.
        applications: Vec<(ObjectKey, Option<u32>)>,
        /// Each object, or `None` where reading it fails.
        objects: BTreeMap<ObjectKey, Option<RawNode>>,
        /// Bus names of applications that left the bus after being listed.
        departed: Vec<String>,
        x11: X11Owner,
        /// Whose an X11 window is, by its Niri ID, where that is not `x11`.
        x11_by_window: BTreeMap<&'static str, X11Owner>,
        x11_lookups: Cell<usize>,
        process_lookups: Cell<usize>,
        reads: Cell<usize>,
        focus_reads: Cell<usize>,
        /// A window that lists the page at the given key only once asked, and
        /// after it was read that many times since.
        page: Option<(ObjectKey, ObjectKey, usize)>,
        reads_since_asked: Cell<Option<usize>>,
        /// What a browser says of its focus, one answer after another and
        /// then the last; empty where the windows are no browser's.
        browser_focus: RefCell<Vec<BrowserFocus>>,
    }

    impl FakeDesktop {
        fn new() -> Self {
            Self {
                applications: Vec::new(),
                objects: BTreeMap::new(),
                departed: Vec::new(),
                x11: X11Owner::NotBridged,
                x11_by_window: BTreeMap::new(),
                x11_lookups: Cell::new(0),
                process_lookups: Cell::new(0),
                reads: Cell::new(0),
                focus_reads: Cell::new(0),
                page: None,
                reads_since_asked: Cell::new(None),
                browser_focus: RefCell::new(Vec::new()),
            }
        }

        /// Adds an application of process `pid` with top-level windows of
        /// the given titles and sizes, each holding one button.
        fn application(&mut self, bus: &str, pid: Option<u32>, windows: &[(&str, LogicalRect)]) {
            let key = |path: String| ObjectKey {
                name: bus.into(),
                path,
            };
            let root = key("/root".into());
            let mut application = node(None, None);
            for (index, (title, bounds)) in windows.iter().enumerate() {
                let window = key(format!("/window/{index}"));
                let button = key(format!("/window/{index}/button"));
                let mut top_level = node(Some(title), Some(*bounds));
                top_level.children = vec![button.clone()];
                self.objects.insert(window.clone(), Some(top_level));
                self.objects
                    .insert(button, Some(node(Some(&format!("{title} button")), None)));
                application.children.push(window);
            }
            self.objects.insert(root.clone(), Some(application));
            self.applications.push((root, pid));
        }

        fn window_key(bus: &str, index: usize) -> ObjectKey {
            ObjectKey {
                name: bus.into(),
                path: format!("/window/{index}"),
            }
        }

        /// Leaves window `index` of the application on `bus` without an
        /// accessible name.
        fn unname(&mut self, bus: &str, index: usize) {
            if let Some(Some(node)) = self.objects.get_mut(&Self::window_key(bus, index)) {
                node.name = None;
            }
        }

        /// Leaves window `index` of the application on `bus` with no
        /// extents to read.
        fn unbound(&mut self, bus: &str, index: usize) {
            if let Some(Some(node)) = self.objects.get_mut(&Self::window_key(bus, index)) {
                node.bounds = None;
            }
        }

        /// Closes window `index` of the application on `bus` after the
        /// application lists it.
        fn close(&mut self, bus: &str, index: usize) {
            self.objects.remove(&Self::window_key(bus, index));
        }

        fn fail_reading_windows(&mut self, bus: &str) {
            for (key, object) in &mut self.objects {
                if key.name == bus && key.path.starts_with("/window/") {
                    *object = None;
                }
            }
        }

        fn fail_reading(&mut self, bus: &str) {
            self.objects.insert(
                ObjectKey {
                    name: bus.into(),
                    path: "/root".into(),
                },
                None,
            );
        }
    }

    impl AccessibilitySource for FakeDesktop {
        fn applications(&self) -> Result<Vec<ObjectKey>, ProtocolError> {
            Ok(self
                .applications
                .iter()
                .map(|(key, _)| key.clone())
                .collect())
        }

        fn application_process(
            &self,
            application: &ObjectKey,
        ) -> Result<Option<u32>, ProtocolError> {
            self.process_lookups.set(self.process_lookups.get() + 1);
            if self.departed.contains(&application.name) {
                return Ok(None);
            }
            let (_, pid) = self
                .applications
                .iter()
                .find(|(key, _)| key == application)
                .expect("only listed applications are asked about");
            pid.map(Some).ok_or_else(|| {
                ProtocolError::backend_failure("the application's connection failed", true)
            })
        }

        fn read(&self, key: &ObjectKey) -> Result<RawNode, ReadError> {
            self.reads.set(self.reads.get() + 1);
            if let Some((window, page, after)) = &self.page
                && key == window
                && let Some(reads) = self.reads_since_asked.get()
            {
                self.reads_since_asked.set(Some(reads + 1));
                if reads >= *after {
                    let mut listing = self.objects[window].clone().unwrap();
                    listing.children.push(page.clone());
                    return Ok(listing);
                }
            }
            match self.objects.get(key) {
                Some(Some(node)) => Ok(node.clone()),
                Some(None) => Err(ReadError::Failed(ProtocolError::backend_failure(
                    "the application did not answer",
                    true,
                ))),
                None => Err(ReadError::Gone),
            }
        }

        fn read_focus(&self, key: &ObjectKey) -> Result<super::FocusNode, ReadError> {
            self.focus_reads.set(self.focus_reads.get() + 1);
            self.read(key).map(super::FocusNode::from)
        }

        fn ask_for_page(&self, root: &ObjectKey) -> Result<bool, ProtocolError> {
            let asked = self
                .page
                .as_ref()
                .is_some_and(|(window, ..)| window == root);
            if asked {
                self.reads_since_asked.set(Some(0));
            }
            Ok(asked)
        }

        fn is_browser(&self, _: &ObjectKey) -> Result<bool, ReadError> {
            Ok(!self.browser_focus.borrow().is_empty())
        }

        fn browser_focus(&self, _: &ObjectKey) -> Result<Option<BrowserFocus>, ReadError> {
            let mut answers = self.browser_focus.borrow_mut();
            Ok(if answers.len() > 1 {
                Some(answers.remove(0))
            } else {
                answers.first().cloned()
            })
        }

        fn x11_owner(&self, window: &WindowState, _: Option<LogicalSize>) -> X11Owner {
            self.x11_lookups.set(self.x11_lookups.get() + 1);
            self.x11_by_window
                .get(window.id.0.as_str())
                .unwrap_or(&self.x11)
                .clone()
        }
    }

    fn node(name: Option<&str>, bounds: Option<LogicalRect>) -> RawNode {
        RawNode {
            accessible_id: None,
            role: "frame".into(),
            name: name.map(str::to_owned),
            value: None,
            text: None,
            states: Vec::new(),
            bounds,
            actions: Vec::new(),
            children: Vec::new(),
            focused: false,
        }
    }

    /// The focused window Niri reports: served by process `pid`, on screen
    /// at `bounds` where Niri says where it is.
    fn observed(pid: u32, title: Option<&str>, bounds: Option<LogicalRect>) -> WindowState {
        WindowState {
            id: WindowId("7".into()),
            title: title.map(str::to_owned),
            application_id: None,
            pid: Some(pid),
            logical_bounds: bounds,
            logical_size: bounds.map(|bounds| LogicalSize {
                width: bounds.width,
                height: bounds.height,
            }),
            is_floating: false,
            capture: WindowCaptureCapability::default(),
            focused: true,
            workspace_id: None,
            output_id: None,
        }
    }

    const SCREEN: LogicalRect = LogicalRect {
        origin: LogicalPoint { x: 0.0, y: 0.0 },
        width: 2560.0,
        height: 1440.0,
    };

    fn snapshot_of(desktop: &FakeDesktop, window: &WindowState) -> AccessibilitySnapshot {
        snapshot_beside(desktop, window, &[])
    }

    /// The snapshot of `window` where Niri lists `others` too.
    fn snapshot_beside(
        desktop: &FakeDesktop,
        window: &WindowState,
        others: &[WindowState],
    ) -> AccessibilitySnapshot {
        let mut listed = others.to_vec();
        listed.push(window.clone());
        take_snapshot(
            desktop,
            &mut HandleRegistry::new(),
            window,
            &listed,
            SCREEN,
            &|| false,
        )
        .expect("only the bus failing fails a snapshot")
    }

    /// The object path of the window a snapshot took as the observed one.
    fn taken_window(desktop: &FakeDesktop, window: &WindowState) -> String {
        let mut registry = HandleRegistry::new();
        let snapshot =
            take_snapshot(desktop, &mut registry, window, &[], SCREEN, &|| false).unwrap();
        assert_eq!(snapshot.coverage, TreeCoverage::Whole);
        registry.handles[&snapshot.nodes[0].handle].key.path.clone()
    }

    fn names(snapshot: &AccessibilitySnapshot) -> Vec<&str> {
        snapshot
            .nodes
            .iter()
            .filter_map(|node| node.name.as_deref())
            .collect()
    }

    fn assert_not_found(snapshot: &AccessibilitySnapshot, reason: &str) {
        assert_eq!(snapshot.coverage, TreeCoverage::NotFound);
        assert!(snapshot.nodes.is_empty());
        assert_eq!(snapshot.focused, None);
        let [limitation] = snapshot.limitations.as_slice() else {
            panic!("one sentence says why: {:?}", snapshot.limitations);
        };
        assert!(
            limitation.starts_with("the window's accessibility tree was not found: "),
            "{limitation}"
        );
        assert!(limitation.contains(reason), "{limitation}");
    }

    #[test]
    fn text_entry_finds_the_focus_the_window_holds_when_it_looks() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(7), &[("Editor", bounds)]);
        let window = observed(7, Some("Editor"), Some(bounds));
        let button = ObjectKey {
            name: ":1.1".into(),
            path: "/window/0/button".into(),
        };
        let mut registry = HandleRegistry::new();

        assert_eq!(
            super::find_focus(&desktop, &mut registry, &window, &[], far(), &|| false).unwrap(),
            Err(super::NoFocus::Nowhere)
        );

        let Some(Some(node)) = desktop.objects.get_mut(&button) else {
            panic!("the fake window holds a button");
        };
        node.focused = true;
        node.accessible_id = Some("save".into());
        let (handle, _) =
            super::find_focus(&desktop, &mut registry, &window, &[], far(), &|| false)
                .unwrap()
                .expect("the focused button is found");
        assert_eq!(registry.handles[&handle].key, button);
        assert_eq!(
            registry.handles[&handle].accessible_id.as_deref(),
            Some("save")
        );
        // The handle an observation issued for the same element is the one
        // text entry finds, so the two never name it differently.
        let snapshot =
            take_snapshot(&desktop, &mut registry, &window, &[], SCREEN, &|| false).unwrap();
        assert_eq!(snapshot.focused, Some(handle));

        let elsewhere = observed(8, Some("Editor"), Some(bounds));
        let not_found =
            super::find_focus(&desktop, &mut registry, &elsewhere, &[], far(), &|| false)
                .unwrap()
                .unwrap_err()
                .to_string();
        assert!(
            not_found.starts_with("the window's accessibility tree was not found: "),
            "{not_found}"
        );
    }

    #[test]
    fn a_browser_says_which_of_the_elements_marked_has_the_focus() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(7), &[("Login", bounds)]);
        let window = observed(7, Some("Login"), Some(bounds));
        let key = |path: &str| ObjectKey {
            name: ":1.1".into(),
            path: path.into(),
        };
        // The address bar and, still, the page's field.
        for path in ["/address", "/field"] {
            let mut element = node(Some(path), None);
            element.focused = true;
            desktop.objects.insert(key(path), Some(element));
        }
        let Some(Some(root)) = desktop.objects.get_mut(&key("/window/0")) else {
            panic!("the fake application has a window");
        };
        root.children = vec![key("/address"), key("/field")];
        // The browser lists its page only a while after it was asked.
        let answers = [
            BrowserFocus::PageUnlisted,
            BrowserFocus::OnControl(key("/address")),
        ];
        desktop.browser_focus = RefCell::new(answers.to_vec());

        let mut registry = HandleRegistry::new();
        let (found, browser_control) =
            super::find_focus(&desktop, &mut registry, &window, &[], far(), &|| false)
                .unwrap()
                .unwrap();
        assert!(browser_control);
        assert_eq!(registry.handles[&found].key, key("/address"));
        let snapshot =
            take_snapshot(&desktop, &mut registry, &window, &[], SCREEN, &|| false).unwrap();
        assert_eq!(snapshot.focused, Some(found));
    }

    #[test]
    fn a_browsers_window_is_waited_for_until_it_shows_where_its_focus_is() {
        use std::time::{Duration, Instant};

        use waldo_protocol::WindowId;

        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(7), &[("Login", bounds)]);
        let window = observed(7, Some("Login"), Some(bounds));
        let key = |path: &str| ObjectKey {
            name: ":1.1".into(),
            path: path.into(),
        };
        for path in ["/page", "/field"] {
            desktop
                .objects
                .insert(key(path), Some(node(Some(path), None)));
        }
        let search = |desktop: &FakeDesktop, deadline| {
            let mut registry = HandleRegistry::new();
            let found =
                super::find_focus(desktop, &mut registry, &window, &[], deadline, &|| false)
                    .unwrap();
            found.map(|(found, _)| registry.handles[&found].key.path.clone())
        };

        let listing = [
            BrowserFocus::PageUnlisted,
            BrowserFocus::Page(key("/page")),
            BrowserFocus::InPage(key("/field")),
        ];
        desktop.browser_focus = RefCell::new(listing.to_vec());
        assert_eq!(search(&desktop, far()), Ok("/field".to_owned()));
        // The page was listed before, so the focus it shows is no news.
        assert_eq!(search(&desktop, far()), Ok("/field".to_owned()));
        // A page that has the focus itself may be one whose listing has begun.
        desktop.browser_focus = RefCell::new(listing[1..].to_vec());
        assert_eq!(search(&desktop, far()), Ok("/field".to_owned()));
        desktop.browser_focus = RefCell::new(listing[1..2].to_vec());
        assert_eq!(search(&desktop, far()), Ok("/page".to_owned()));

        // Two windows of one title and size, either of which has the focus.
        let mut twins = FakeDesktop::new();
        twins.application(":1.1", Some(7), &[("Login", bounds), ("Login", bounds)]);
        let second = WindowState {
            id: WindowId("another".into()),
            ..observed(7, Some("Login"), Some(bounds))
        };
        let search_twins = |twins: &FakeDesktop| {
            super::find_focus(
                twins,
                &mut HandleRegistry::new(),
                &window,
                &[window.clone(), second.clone()],
                Instant::now() + Duration::from_millis(100),
                &|| false,
            )
            .unwrap()
            .unwrap_err()
        };
        assert!(matches!(search_twins(&twins), super::NoFocus::Unseen(_)));
        twins.browser_focus = RefCell::new(vec![BrowserFocus::Nowhere]);
        assert_eq!(
            search_twins(&twins),
            super::NoFocus::Pending(super::Unshown::Which)
        );

        desktop.browser_focus = RefCell::new(vec![BrowserFocus::PageUnlisted]);
        let soon = Instant::now() + Duration::from_millis(100);
        assert_eq!(
            search(&desktop, soon),
            Err(super::NoFocus::Pending(super::Unshown::Page))
        );
    }

    #[test]
    fn a_focus_search_ends_at_its_deadline_or_a_cancellation() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(7), &[("Editor", bounds)]);
        let window = observed(7, Some("Editor"), Some(bounds));
        let mut registry = HandleRegistry::new();

        let past = std::time::Instant::now();
        let out_of_time = super::find_focus(&desktop, &mut registry, &window, &[], past, &|| false)
            .unwrap()
            .unwrap_err()
            .to_string();
        assert!(out_of_time.contains("not found in time"), "{out_of_time}");
        assert_eq!(desktop.process_lookups.get(), 0);
        assert_eq!(desktop.reads.get(), 0);

        let cancelled =
            super::find_focus(&desktop, &mut registry, &window, &[], far(), &|| true).unwrap_err();
        assert_eq!(cancelled.code, waldo_protocol::ErrorCode::Cancelled);
        assert_eq!(desktop.process_lookups.get(), 0);
        assert_eq!(desktop.reads.get(), 0);
    }

    #[test]
    fn a_stop_during_window_lookup_ends_the_focus_search() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(7), &[("Editor", bounds)]);
        let window = observed(7, Some("Editor"), Some(bounds));
        let mut registry = HandleRegistry::new();
        let stopped = super::find_focus(&desktop, &mut registry, &window, &[], far(), &|| {
            desktop.process_lookups.get() > 0
        })
        .unwrap_err();
        assert_eq!(stopped.code, waldo_protocol::ErrorCode::Cancelled);
        assert_eq!(desktop.process_lookups.get(), 1);
        assert_eq!(desktop.focus_reads.get(), 0);
        assert!(registry.handles.is_empty());
    }

    /// A read a Stop gave up fails like any other, and a search for the
    /// window passes over a failed read. The Stop has to end the snapshot
    /// there: neither the reads left nor the X server is asked after it.
    #[test]
    fn a_stop_during_window_lookup_ends_the_snapshot() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let object = |path: &str| ObjectKey {
            name: ":1.1".into(),
            path: path.into(),
        };
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(7), &[("Editor", bounds), ("Other", bounds)]);
        let window = observed(7, Some("Editor"), Some(bounds));

        // The first read is the application's root and the second its first
        // window; each in turn is the read the Stop gives up.
        for (given_up, reads) in [(object("/root"), 1), (object("/window/0"), 2)] {
            let node = desktop
                .objects
                .insert(given_up.clone(), None)
                .expect("the fake desktop holds the object");
            desktop.reads.set(0);
            let mut registry = HandleRegistry::new();
            let stopped = take_snapshot(&desktop, &mut registry, &window, &[], SCREEN, &|| {
                desktop.reads.get() >= reads
            })
            .unwrap_err();
            assert_eq!(stopped.code, waldo_protocol::ErrorCode::Cancelled);
            assert_eq!(desktop.reads.get(), reads, "{given_up:?}");
            assert!(registry.handles.is_empty());
            desktop.objects.insert(given_up, node);
        }

        // A Stop while the applications' processes are asked for ends the
        // snapshot before any object is read.
        desktop.reads.set(0);
        desktop.process_lookups.set(0);
        let stopped = take_snapshot(
            &desktop,
            &mut HandleRegistry::new(),
            &window,
            &[],
            SCREEN,
            &|| desktop.process_lookups.get() > 0,
        )
        .unwrap_err();
        assert_eq!(stopped.code, waldo_protocol::ErrorCode::Cancelled);
        assert_eq!(desktop.reads.get(), 0);

        // Nor is the X server asked, where no application is of the
        // window's own process.
        desktop.process_lookups.set(0);
        take_snapshot(
            &desktop,
            &mut HandleRegistry::new(),
            &observed(9, Some("Editor"), Some(bounds)),
            &[],
            SCREEN,
            &|| desktop.process_lookups.get() > 0,
        )
        .unwrap_err();
        assert_eq!(desktop.x11_lookups.get(), 0);

        // A Stop at the last read leaves no snapshot either: the root, both
        // windows and the observed one's button.
        desktop.reads.set(0);
        let mut registry = HandleRegistry::new();
        let stopped = take_snapshot(&desktop, &mut registry, &window, &[], SCREEN, &|| {
            desktop.reads.get() >= 4
        })
        .unwrap_err();
        assert_eq!(stopped.code, waldo_protocol::ErrorCode::Cancelled);
        assert_eq!(desktop.reads.get(), 4);
        assert!(registry.handles.is_empty());
    }

    /// A focus search looks for a Stop at every step: before and after each
    /// read, so that none is made after it and no handle comes of it.
    #[test]
    fn a_stop_at_any_read_ends_the_focus_search_there() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(7), &[("Editor", bounds)]);
        let window_key = FakeDesktop::window_key(":1.1", 0);
        let more = ["first", "second", "third"].map(|name| ObjectKey {
            name: ":1.1".into(),
            path: format!("/window/0/{name}"),
        });
        for key in &more {
            desktop.objects.insert(key.clone(), Some(node(None, None)));
        }
        let Some(Some(root)) = desktop.objects.get_mut(&window_key) else {
            panic!("the fake window is there");
        };
        root.children = more.to_vec();
        let window = observed(7, Some("Editor"), Some(bounds));

        // The application's root, the window, and the window's three
        // elements.
        for stop_at in 1..=5 {
            desktop.reads.set(0);
            let mut registry = HandleRegistry::new();
            let stopped = super::find_focus(&desktop, &mut registry, &window, &[], far(), &|| {
                desktop.reads.get() >= stop_at
            })
            .unwrap_err();
            assert_eq!(stopped.code, waldo_protocol::ErrorCode::Cancelled);
            assert_eq!(desktop.reads.get(), stop_at);
        }
    }

    #[test]
    fn a_focus_read_answered_after_cancellation_cannot_issue_a_handle() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(7), &[("Editor", bounds)]);
        let button = ObjectKey {
            name: ":1.1".into(),
            path: "/window/0/button".into(),
        };
        desktop
            .objects
            .get_mut(&button)
            .unwrap()
            .as_mut()
            .unwrap()
            .focused = true;
        let window = observed(7, Some("Editor"), Some(bounds));
        let mut registry = HandleRegistry::new();
        let error = super::find_focus(&desktop, &mut registry, &window, &[], far(), &|| {
            desktop.focus_reads.get() > 0
        })
        .unwrap_err();
        assert_eq!(error.code, waldo_protocol::ErrorCode::Cancelled);
        assert!(registry.handles.is_empty());
    }

    /// A browser window whose page, holding one link, is listed once the
    /// window was asked for it and then read `after` times.
    fn browser(after: usize) -> (FakeDesktop, WindowState) {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(7), &[("Page", bounds)]);
        let key = |path: &str| ObjectKey {
            name: ":1.1".into(),
            path: path.into(),
        };
        let mut page = node(Some("Page"), None);
        page.role = super::PAGE_ROLE.into();
        page.children = vec![key("/link")];
        desktop.objects.insert(key("/page"), Some(page));
        desktop
            .objects
            .insert(key("/link"), Some(node(Some("Terms"), None)));
        desktop.page = Some((FakeDesktop::window_key(":1.1", 0), key("/page"), after));
        (desktop, observed(7, Some("Page"), Some(bounds)))
    }

    #[test]
    fn a_browser_is_asked_for_its_page_and_waited_for() {
        for after in [0, 2] {
            let (desktop, window) = browser(after);
            let snapshot = snapshot_of(&desktop, &window);
            assert!(names(&snapshot).contains(&"Terms"), "{snapshot:?}");
            assert_eq!(snapshot.coverage, TreeCoverage::Whole);
            assert_eq!(snapshot.limitations, Vec::<String>::new());
        }
    }

    #[test]
    fn a_page_that_never_comes_is_reported_beside_what_was_listed() {
        let (desktop, window) = browser(usize::MAX);
        let started = std::time::Instant::now();
        let snapshot = snapshot_of(&desktop, &window);
        assert!(started.elapsed() >= super::PAGE_DEADLINE);
        assert_eq!(names(&snapshot), ["Page", "Page button"]);
        assert_eq!(snapshot.limitations, [super::NO_PAGE_LIMITATION]);
        // An element of the page is not shown to be absent.
        assert_eq!(snapshot.coverage, TreeCoverage::CutShort);
    }

    #[test]
    fn a_stop_ends_the_wait_for_a_page() {
        let (desktop, window) = browser(usize::MAX);
        let started = std::time::Instant::now();
        let error = take_snapshot(
            &desktop,
            &mut HandleRegistry::new(),
            &window,
            std::slice::from_ref(&window),
            SCREEN,
            &|| desktop.reads_since_asked.get() > Some(1),
        )
        .unwrap_err();
        assert_eq!(error.code, waldo_protocol::ErrorCode::Cancelled);
        assert!(started.elapsed() < super::PAGE_DEADLINE);
    }

    #[test]
    fn a_window_with_too_much_to_list_says_whether_what_it_shows_was_left_out() {
        for (states, limitation) in [
            (
                vec!["showing".to_owned()],
                super::SHOWING_LEFT_OUT_LIMITATION,
            ),
            (Vec::new(), super::HIDDEN_LEFT_OUT_LIMITATION),
        ] {
            let bounds = rect(0.0, 0.0, 300.0, 200.0);
            let mut desktop = FakeDesktop::new();
            desktop.application(":1.1", Some(7), &[("Editor", bounds)]);
            let window = FakeDesktop::window_key(":1.1", 0);
            let children: Vec<_> = (0..super::MAX_NODES)
                .map(|index| ObjectKey {
                    name: ":1.1".into(),
                    path: format!("/row/{index}"),
                })
                .collect();
            for child in &children {
                desktop
                    .objects
                    .insert(child.clone(), Some(node(Some("Row"), None)));
            }
            let top_level = desktop.objects.get_mut(&window).unwrap().as_mut().unwrap();
            top_level.states = states;
            top_level.children = children;

            let snapshot = snapshot_of(&desktop, &observed(7, Some("Editor"), Some(bounds)));
            assert_eq!(snapshot.nodes.len(), super::MAX_NODES);
            assert_eq!(snapshot.coverage, TreeCoverage::CutShort);
            assert_eq!(snapshot.limitations, [limitation]);
            // The window names only the children the list holds.
            assert_eq!(snapshot.nodes[0].children.len(), super::MAX_NODES - 1);
        }
    }

    #[test]
    fn a_title_never_joins_a_window_to_another_process_application() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(7), &[("xeyes", bounds)]);

        let snapshot = snapshot_of(&desktop, &observed(42, Some("xeyes"), Some(bounds)));

        assert_not_found(
            &snapshot,
            "no accessible application belongs to process 42, which serves the window",
        );
    }

    #[test]
    fn an_x11_window_takes_its_tree_from_the_process_its_x_server_names() {
        let bounds = rect(100.0, 50.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        // Another application's window carries the same title.
        desktop.application(":1.1", Some(8), &[("xeyes", bounds)]);
        desktop.application(":1.2", Some(7), &[("Other", bounds), ("xeyes", bounds)]);
        desktop.x11 = X11Owner::Process(7);

        let snapshot = snapshot_of(&desktop, &observed(42, Some("xeyes"), Some(bounds)));

        assert_eq!(snapshot.coverage, TreeCoverage::Whole);
        assert_eq!(names(&snapshot), ["xeyes", "xeyes button"]);
        assert!(
            snapshot
                .nodes
                .iter()
                .all(|node| node.window_id == Some(WindowId("7".into()))),
            "{:?}",
            snapshot.nodes
        );

        desktop.x11 = X11Owner::Process(9);
        assert_not_found(
            &snapshot_of(&desktop, &observed(42, Some("xeyes"), Some(bounds))),
            "records the window as owned by process 9, and no accessible application belongs to that process",
        );
        desktop.x11 = X11Owner::Unknown("several X11 windows carry its title".into());
        assert_not_found(
            &snapshot_of(&desktop, &observed(42, Some("xeyes"), Some(bounds))),
            "the window is shown through X11 and several X11 windows carry its title",
        );
    }

    #[test]
    fn a_shared_title_is_taken_only_where_the_window_size_tells_the_windows_apart() {
        let mut desktop = FakeDesktop::new();
        desktop.application(
            ":1.1",
            Some(42),
            &[
                ("Document", rect(0.0, 0.0, 300.0, 200.0)),
                ("Document", rect(0.0, 0.0, 800.0, 600.0)),
            ],
        );

        // Niri gives a tiled window's size where it does not say where the
        // window is.
        let mut tiled = observed(42, Some("Document"), None);
        tiled.logical_size = Some(LogicalSize {
            width: 800.0,
            height: 600.0,
        });
        // The window of the size Niri gives, not the first one listed.
        let beside = [another("8", Some("Document"), rect(0.0, 0.0, 300.0, 200.0))];
        assert_eq!(
            names(&snapshot_beside(&desktop, &tiled, &beside)),
            ["Document", "Document button"]
        );
        let sizes = [(DOCUMENT, 300.0, 200.0), (DOCUMENT, 800.0, 600.0)];
        assert_given(&[sizes[1], sizes[0]], &sizes, &[Some(1), Some(0)]);

        let unsized_window = observed(42, Some("Document"), None);
        assert_not_found(
            &snapshot_of(&desktop, &unsized_window),
            "several accessible windows of process 42 carry the window's title, and sizes do not tell them apart",
        );
        let other_size = observed(42, Some("Document"), Some(rect(0.0, 0.0, 640.0, 480.0)));
        assert_not_found(
            &snapshot_of(&desktop, &other_size),
            "carry the window's title, and sizes do not tell them apart",
        );
    }

    #[test]
    fn a_window_of_unknown_size_keeps_the_size_from_telling_windows_apart() {
        let small = rect(0.0, 0.0, 300.0, 200.0);
        let large = rect(0.0, 0.0, 800.0, 600.0);
        let window = |title| observed(42, Some(title), Some(large));
        // The second window, which may be the observed one, reports no extents.
        let desktop = |titles: [&str; 2]| {
            let mut desktop = FakeDesktop::new();
            desktop.application(":1.1", Some(42), &[(titles[0], large), (titles[1], small)]);
            if let Some(Some(node)) = desktop.objects.get_mut(&ObjectKey {
                name: ":1.1".into(),
                path: "/window/1".into(),
            }) {
                node.bounds = None;
            }
            desktop
        };

        assert_not_found(
            &snapshot_of(&desktop(["Document", "Document"]), &window("Document")),
            "carry the window's title, and sizes do not tell them apart",
        );
        assert_not_found(
            &snapshot_of(&desktop(["Editor", "Preferences"]), &window("Document")),
            "none of the accessible windows of process 42 is shown to be the observed window",
        );

        // Only a window whose title fits or is absent can compete by size.
        let competing = |unnamed| {
            let mut desktop = desktop(["", "Preferences"]);
            desktop.unname(":1.1", 0);
            if unnamed {
                desktop.unname(":1.1", 1);
            }
            desktop
        };
        assert_not_found(
            &snapshot_of(&competing(true), &window("Document")),
            "carries the window's title, and sizes do not tell which of several that may be it is",
        );
        assert_eq!(
            taken_window(&competing(false), &window("Document")),
            "/window/0"
        );

        let mut named = FakeDesktop::new();
        named.application(
            ":1.1",
            Some(42),
            &[("Editor", large), ("Preferences", small)],
        );
        assert_not_found(
            &snapshot_of(&named, &window("Document")),
            "none of the accessible windows of process 42 is shown to be the observed window",
        );
    }

    #[test]
    fn a_tree_with_no_name_is_a_rival_only_where_too_few_carry_a_title() {
        let large = (DOCUMENT, 800.0, 600.0);
        let small = (DOCUMENT, 300.0, 200.0);
        let unnamed = (None, 800.0, 600.0);
        // Each window has a tree that carries its title, so the one with no
        // name, such as a popup's, is neither's.
        assert_given(
            &[large, small],
            &[unnamed, small, large],
            &[Some(2), Some(1)],
        );
        // It may be a third window's of that title, or that of any of them.
        assert_given(&[large, small, small], &[unnamed, small, large], &[None; 3]);
        // Nor is it shown to be a window's of another title.
        let editor = (Some("Editor"), 800.0, 600.0);
        assert_given(&[editor, large, large], &[unnamed, large], &[None; 3]);
        assert_given(
            &[editor, large, small],
            &[unnamed, large, small],
            &[Some(0), Some(1), Some(2)],
        );
        // A popup's is not near the size of any window that has none by its
        // title, and takes nothing from those that have one by their size.
        let (notes, menu, tip) = (
            (Some("Notes"), 1920.0, 1080.0),
            (None, 134.0, 78.0),
            (None, 39.0, 19.0),
        );
        let maximised = (None, 1920.0, 1080.0);
        for trees in [&[maximised, menu][..], &[maximised, menu, menu, tip]] {
            assert_given(&[notes], trees, &[Some(0)]);
            assert_given(&[maximised], trees, &[Some(0)]);
        }
        assert_given(
            &[notes, editor],
            &[menu, unnamed, maximised],
            &[Some(2), Some(1)],
        );
        // One near a window's size may be that window with its shadow, and
        // the one of its size a popup laid over it.
        let shadowed = (None, 852.0, 652.0);
        assert_given(&[editor], &[unnamed, shadowed], &[None]);
        assert_given(
            &[notes, editor],
            &[maximised, unnamed, shadowed],
            &[None, None],
        );
        // Nor is it a popup's where a window is left without its size.
        assert_given(&[notes, editor], &[maximised, menu], &[None, None]);
        assert_given(&[notes], &[menu], &[None]);
        // A name more trees have than windows may be an untitled window's.
        assert_given(&[unnamed, large], &[large, large], &[None, None]);
        assert_given(&[unnamed, small], &[small], &[None, Some(0)]);
        assert_given(&[unnamed, large], &[unnamed, large, small], &[None, None]);
        // A size does not outweigh a name that is another's.
        assert_given(
            &[large, (None, 300.0, 200.0)],
            &[editor, (None, 300.0, 200.0)],
            &[None, None],
        );

        let limitation = given(&[large], &[unnamed, unnamed])[0].clone().unwrap_err();
        assert!(
            limitation.contains(
                "none of the accessible windows of process 42 carries the window's title, and sizes do not tell which of several that may be it is"
            ),
            "{limitation}"
        );
    }

    #[test]
    fn an_application_whose_process_is_unknown_leaves_no_window_unique() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let window = observed(42, Some("Editor"), Some(bounds));
        let mut desktop = FakeDesktop::new();
        // An application whose process cannot be learnt may be a second
        // registration of process 42.
        desktop.application(":1.1", None, &[("Editor", bounds)]);
        desktop.application(":1.2", Some(42), &[("Editor", bounds)]);

        let snapshot = snapshot_of(&desktop, &window);
        assert_not_found(
            &snapshot,
            "an accessible application whose process could not be learnt may belong to the window's owner, so no accessible window of process 42 can be shown",
        );
        assert!(
            snapshot.limitations[0]
                .contains("the process of 1 accessible applications could not be learnt"),
            "{:?}",
            snapshot.limitations
        );

        // With every process known, the window is found.
        desktop.applications[0].1 = Some(7);
        assert_eq!(taken_window(&desktop, &window), "/window/0");
    }

    #[test]
    fn an_application_or_window_that_goes_away_leaves_no_window_unique() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let window = observed(42, Some("Editor"), Some(bounds));

        // The observed window may be the one that closed after its
        // application listed it.
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(42), &[("Editor", bounds), ("Editor", bounds)]);
        desktop.close(":1.1", 0);
        let snapshot = snapshot_of(&desktop, &window);
        assert_not_found(
            &snapshot,
            "an accessible application or window went away during the search, so no accessible window of process 42 can be shown",
        );
        assert!(
            snapshot.limitations[0]
                .contains("1 accessible applications or windows went away during the search"),
            "{:?}",
            snapshot.limitations
        );

        // So may an application that left the bus once it was listed, or
        // whose tree went with it.
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(42), &[("Editor", bounds)]);
        desktop.application(":1.2", Some(42), &[("Editor", bounds)]);
        desktop.departed.push(":1.1".into());
        assert_not_found(
            &snapshot_of(&desktop, &window),
            "went away during the search",
        );
        desktop.departed.clear();
        desktop.objects.remove(&ObjectKey {
            name: ":1.1".into(),
            path: "/root".into(),
        });
        assert_not_found(
            &snapshot_of(&desktop, &window),
            "went away during the search",
        );
    }

    #[test]
    fn a_window_of_the_owner_that_cannot_be_read_leaves_no_window_unique() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        // The observed window may be the one that cannot be read.
        desktop.application(":1.1", Some(42), &[("Editor", bounds), ("Editor", bounds)]);
        desktop.objects.insert(
            ObjectKey {
                name: ":1.1".into(),
                path: "/window/0".into(),
            },
            None,
        );
        let window = observed(42, Some("Editor"), Some(bounds));
        assert_not_found(
            &snapshot_of(&desktop, &window),
            "not every accessible application or window of the window's owner could be read, so no accessible window of process 42 can be shown",
        );

        // As may a second application of the same process.
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(42), &[("Editor", bounds)]);
        desktop.fail_reading(":1.1");
        desktop.application(":1.2", Some(42), &[("Editor", bounds)]);
        assert_not_found(
            &snapshot_of(&desktop, &window),
            "1 accessible applications or windows of the window's owner could not be read",
        );
    }

    #[test]
    fn the_search_for_the_window_tree_is_bounded() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        let windows: Vec<(&str, LogicalRect)> = vec![("Untitled", bounds); 1000];
        desktop.application(":1.1", Some(42), &windows);
        for index in 0..(MAX_APPLICATIONS + 50) {
            desktop.application(&format!(":2.{index}"), Some(1000), &[]);
        }

        let snapshot = snapshot_of(
            &desktop,
            &observed(42, Some("Editor"), Some(rect(0.0, 0.0, 10.0, 10.0))),
        );

        assert_not_found(&snapshot, "beyond the first 128 were not searched");
        assert!(snapshot.limitations[0].contains("windows beyond the first 64"));
        assert_eq!(desktop.process_lookups.get(), MAX_APPLICATIONS);
        assert_eq!(desktop.reads.get(), 1 + MAX_TOP_LEVELS);
    }

    #[test]
    fn window_reads_that_fail_count_against_the_bound() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        let windows: Vec<(&str, LogicalRect)> = vec![("Untitled", bounds); 1000];
        desktop.application(":1.1", Some(42), &windows);
        desktop.fail_reading_windows(":1.1");

        let snapshot = snapshot_of(&desktop, &observed(42, Some("Editor"), Some(bounds)));

        assert_not_found(&snapshot, "windows beyond the first 64");
        assert_eq!(desktop.reads.get(), 1 + MAX_TOP_LEVELS);
    }

    #[test]
    fn a_title_is_not_taken_as_unique_from_a_search_cut_short() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let mut desktop = FakeDesktop::new();
        // The second window carrying the title lies beyond the bound.
        let mut windows: Vec<(&str, LogicalRect)> = vec![("Untitled", bounds); MAX_TOP_LEVELS + 1];
        windows[0].0 = "Editor";
        windows[MAX_TOP_LEVELS].0 = "Editor";
        desktop.application(":1.1", Some(42), &windows);

        let snapshot = snapshot_of(&desktop, &observed(42, Some("Editor"), Some(bounds)));

        assert_not_found(
            &snapshot,
            "the search stopped at its bound, so no accessible window of process 42 can be shown",
        );

        // Within the bound, the same title is unique and taken.
        desktop.applications.clear();
        desktop.objects.clear();
        desktop.application(":1.1", Some(42), &windows[..MAX_TOP_LEVELS]);
        assert_eq!(
            taken_window(&desktop, &observed(42, Some("Editor"), Some(bounds))),
            "/window/0"
        );
    }

    #[test]
    fn the_sole_window_of_the_window_own_application_is_taken_unless_its_name_or_size_differs() {
        let mut desktop = FakeDesktop::new();
        desktop.application(
            ":1.1",
            Some(42),
            &[("Preferences", rect(0.0, 0.0, 300.0, 200.0))],
        );
        let frame = rect(0.0, 0.0, 800.0, 600.0);

        assert_not_found(
            &snapshot_of(&desktop, &observed(42, Some("Editor"), Some(frame))),
            "none of the accessible windows of process 42 is shown to be the observed window",
        );
        // An untitled window is not given a sole window of another size: the
        // observed window may be one the application leaves out of the tree.
        assert_not_found(
            &snapshot_of(&desktop, &observed(42, None, Some(frame))),
            "none of the accessible windows of process 42 is shown to be the observed window",
        );
        assert_eq!(
            snapshot_of(&desktop, &observed(42, None, None)).coverage,
            TreeCoverage::Whole
        );
        // A size that matches does not make a window named otherwise the
        // observed one.
        let matching = observed(42, Some("Editor"), Some(rect(0.0, 0.0, 300.0, 200.0)));
        assert_not_found(
            &snapshot_of(&desktop, &matching),
            "none of the accessible windows of process 42 is shown to be the observed window",
        );
        // A sole window with no name of its own is taken where its size
        // is the window's or one of the two is unknown, and not otherwise.
        desktop.unname(":1.1", 0);
        assert_eq!(
            snapshot_of(&desktop, &matching).coverage,
            TreeCoverage::Whole
        );
        assert_eq!(
            snapshot_of(&desktop, &observed(42, Some("Editor"), None)).coverage,
            TreeCoverage::Whole
        );
        assert_not_found(
            &snapshot_of(&desktop, &observed(42, Some("Editor"), Some(frame))),
            "none of the accessible windows of process 42 is shown to be the observed window",
        );
        // Nor is a window with no extents refused for its size where Niri
        // knows the window's.
        desktop.unbound(":1.1", 0);
        assert_eq!(
            snapshot_of(&desktop, &observed(42, Some("Editor"), Some(frame))).coverage,
            TreeCoverage::Whole
        );
    }

    /// Another window of the observed one's process, or of its bridge.
    fn another(id: &str, title: Option<&str>, size: LogicalRect) -> WindowState {
        WindowState {
            id: WindowId(id.into()),
            focused: false,
            ..observed(42, title, Some(size))
        }
    }

    const MAY_BE_ANOTHER: &str =
        "its title and size leave open that it may be another window of the process";

    /// A title and a size, of a window Niri lists or of an accessible one,
    /// whose name is its title.
    type Sized<'a> = (Option<&'a str>, f64, f64);

    /// Which of `trees` each of `windows`, all of one process, is given:
    /// their index, or the limitation that says why there is none.
    fn given(windows: &[Sized<'_>], trees: &[Sized<'_>]) -> Vec<Result<usize, String>> {
        let mut desktop = FakeDesktop::new();
        let published: Vec<_> = trees
            .iter()
            .map(|(name, width, height)| (name.unwrap_or(""), rect(0.0, 0.0, *width, *height)))
            .collect();
        desktop.application(":1.1", Some(42), &published);
        for (index, (name, ..)) in trees.iter().enumerate() {
            if name.is_none() {
                desktop.unname(":1.1", index);
            }
        }
        let listed: Vec<_> = windows
            .iter()
            .enumerate()
            .map(|(id, (title, width, height))| {
                another(&id.to_string(), *title, rect(0.0, 0.0, *width, *height))
            })
            .collect();
        listed
            .iter()
            .map(|window| {
                let mut registry = HandleRegistry::new();
                let mut snapshot =
                    take_snapshot(&desktop, &mut registry, window, &listed, SCREEN, &|| false)
                        .unwrap();
                let Some(root) = snapshot.nodes.first() else {
                    return Err(snapshot.limitations.remove(0));
                };
                let path = &registry.handles[&root.handle].key.path;
                Ok((0..trees.len())
                    .find(|index| *path == FakeDesktop::window_key(":1.1", *index).path)
                    .unwrap())
            })
            .collect()
    }

    #[track_caller]
    fn assert_given(windows: &[Sized<'_>], trees: &[Sized<'_>], expected: &[Option<usize>]) {
        let taken = given(windows, trees);
        let indices: Vec<_> = taken.iter().map(|tree| tree.clone().ok()).collect();
        assert_eq!(indices, expected, "{windows:?} {trees:?} {taken:?}");
    }

    const DOCUMENT: Option<&str> = Some("Document");

    #[test]
    fn a_lone_windows_lone_tree_is_its_own_where_decorations_explain_the_size() {
        // GTK 3 gives a floating 600 by 400 window that draws its own
        // decorations extents of 652 by 452, taking in the shadow. Qt gives
        // one 594 by 367, leaving out the title bar and border.
        for (width, height) in [(652.0, 452.0), (594.0, 367.0), (728.0, 272.0)] {
            assert_given(
                &[(DOCUMENT, 600.0, 400.0)],
                &[(None, width, height)],
                &[Some(0)],
            );
        }
        // The tree can leave the observed window out and hold another, so a
        // size no decorations explain refuses the one it holds, as does a
        // name that is not the title.
        for (name, width, height) in [
            (None, 300.0, 200.0),
            (None, 729.0, 400.0),
            (None, 600.0, 529.0),
            (None, 471.0, 400.0),
            (None, 600.0, 271.0),
            (Some("Preferences"), 652.0, 452.0),
        ] {
            assert_given(
                &[(DOCUMENT, 600.0, 400.0)],
                &[(name, width, height)],
                &[None],
            );
        }
        // Nothing shows the pair to be one where the process has another
        // window, or another tree: a popup, which Niri does not list, can be
        // a little larger than a window that has no tree.
        let small = (Some("Find"), 300.0, 150.0);
        let popup = (None, 340.0, 170.0);
        assert_given(&[small, (DOCUMENT, 900.0, 700.0)], &[popup], &[None, None]);
        assert_given(
            &[small, (DOCUMENT, 900.0, 700.0)],
            &[(DOCUMENT, 900.0, 700.0), popup],
            &[None, Some(0)],
        );
        assert_given(&[small], &[popup, (None, 900.0, 700.0)], &[None]);
        // Nor where that other is one whose name keeps it from being either.
        let palette = (Some("Palette"), 900.0, 700.0);
        assert_given(&[small], &[popup, palette], &[None]);
        assert_given(
            &[(None, 300.0, 150.0), palette],
            &[(Some("Hint"), 340.0, 170.0)],
            &[None, None],
        );
    }

    #[test]
    fn what_an_application_calls_a_popup_is_no_window_where_the_rest_account_for_them() {
        // Each tree's role, name, size and whether it is showing.
        type Tree<'a> = (&'a str, Option<&'a str>, f64, f64, bool);
        let taken = |windows: &[Sized<'_>], trees: &[Tree<'_>]| -> Vec<Option<usize>> {
            let listed: Vec<_> = windows
                .iter()
                .enumerate()
                .map(|(id, (title, width, height))| {
                    another(&id.to_string(), *title, rect(0.0, 0.0, *width, *height))
                })
                .collect();
            listed
                .iter()
                .map(|window| {
                    let others: Vec<_> = listed
                        .iter()
                        .filter(|other| other.id != window.id)
                        .collect();
                    let candidates = trees.iter().enumerate();
                    let candidates =
                        candidates.map(|(index, (role, name, width, height, showing))| {
                            let mut tree = node(*name, Some(rect(0.0, 0.0, *width, *height)));
                            tree.role = (*role).to_owned();
                            tree.states =
                                showing.then(|| "showing".to_owned()).into_iter().collect();
                            (FakeDesktop::window_key(":1.1", index), tree)
                        });
                    super::select_window_root(candidates.collect(), window, &others, &|_| Ok(false))
                        .unwrap()
                        .ok()
                        .map(|(key, _)| {
                            (0..trees.len())
                                .find(|index| key == FakeDesktop::window_key(":1.1", *index))
                                .unwrap()
                        })
                })
                .collect()
        };
        // GTK 3 tiled, with a header bar: no name, and a shadow in the size.
        let window = (Some("editor"), 1920.0, 1080.0);
        let frame = ("frame", None, 1968.0, 1128.0, true);
        let menu = ("window", None, 1932.0, 86.0, true);
        assert_eq!(taken(&[window], &[frame, menu]), [Some(0)]);
        assert_eq!(taken(&[window], &[menu, frame]), [Some(1)]);
        // A popup of just the window's size, or of its title, is not it.
        for name in [None, Some("editor")] {
            for role in ["window", "popup menu", "tool tip"] {
                let popup = (role, name, 1920.0, 1080.0, true);
                assert_eq!(taken(&[window], &[popup, frame]), [Some(1)]);
            }
        }
        // What the application does not call a popup may be a window.
        let unsaid = ("filler", None, 1932.0, 86.0, true);
        assert_eq!(taken(&[window], &[frame, unsaid]), [None]);
        // Beside a dialog the shadows leave the two in doubt, menu or none.
        let dialog = (Some("Find"), 300.0, 150.0);
        let its_tree = ("dialog", Some("Find"), 352.0, 202.0, true);
        assert_eq!(
            taken(&[window, dialog], &[frame, its_tree, menu]),
            taken(&[window, dialog], &[frame, its_tree]),
        );
        assert_eq!(
            taken(&[window, dialog], &[frame, its_tree, menu])[1],
            Some(1)
        );
        // Niri lists a popup that GTK 3 opens with no window to belong to.
        let splash = (None, 400.0, 300.0);
        let its_tree = ("window", None, 400.0, 300.0, true);
        assert_eq!(taken(&[splash], &[its_tree]), [Some(0)]);
        let hidden = ("frame", None, 1920.0, 1080.0, false);
        assert_eq!(taken(&[splash], &[hidden, its_tree]), [Some(1)]);
        let named = ("frame", Some("editor"), 1968.0, 1128.0, true);
        assert_eq!(
            taken(&[window, splash], &[named, its_tree]),
            [Some(0), Some(1)]
        );
    }

    #[test]
    fn alike_windows_whose_trees_differ_from_them_in_size_are_all_refused() {
        type Size = (f64, f64);
        // Qt leaves out a title bar it draws, GTK 3 takes in a shadow, and
        // an application's own scale parts the sizes by any amount.
        let bar: fn(Size) -> Size = |(width, height)| (width - 6.0, height - 33.0);
        let shadow: fn(Size) -> Size = |(width, height)| (width + 52.0, height + 52.0);
        let scaled: fn(Size) -> Size = |(width, height)| (width / 1.5, height / 1.5);
        let grown: fn(Size) -> Size = |(width, height)| (width * 1.5, height * 1.5);
        let both: fn(Size) -> Size = |(width, height)| (width / 1.5 - 4.0, height / 1.5 - 22.0);
        for (extents, larger, smaller) in [
            (bar, (620.0, 460.0), (560.0, 400.0)),
            (bar, (1920.0, 600.0), (1920.0, 480.0)),
            (bar, (900.0, 700.0), (560.0, 400.0)),
            // The smaller window's tree has the larger's size.
            (shadow, (652.0, 452.0), (600.0, 400.0)),
            (shadow, (700.0, 560.0), (500.0, 300.0)),
            // The larger window's tree is the smaller's but for its title
            // bar, and nothing is near the larger.
            (both, (900.0, 640.0), (600.0, 480.0)),
            // The larger window's tree has the smaller's size.
            (scaled, (900.0, 600.0), (600.0, 400.0)),
            (scaled, (900.0, 600.0), (300.0, 200.0)),
            (grown, (800.0, 600.0), (500.0, 400.0)),
            (grown, (900.0, 600.0), (600.0, 400.0)),
        ] {
            let sized = |(width, height)| (DOCUMENT, width, height);
            let windows = [sized(larger), sized(smaller)];
            let (large, small) = (sized(extents(larger)), sized(extents(smaller)));
            for (trees, reason) in [
                (&[large, small][..], "sizes do not tell them apart"),
                (&[large], MAY_BE_ANOTHER),
                (&[small], MAY_BE_ANOTHER),
            ] {
                assert_given(&windows, trees, &[None, None]);
                for refused in given(&windows, trees) {
                    let limitation = refused.unwrap_err();
                    assert!(limitation.contains(reason), "{limitation}");
                }
            }
            // Untitled, with trees that have no name, they are no clearer.
            let untitled = windows.map(|(_, width, height)| (None, width, height));
            let unnamed = [large, small].map(|(_, width, height)| (None, width, height));
            assert_given(&untitled, &unnamed, &[None, None]);
            assert_given(&untitled, &unnamed[..1], &[None, None]);
            assert_given(&untitled, &unnamed[1..], &[None, None]);
        }
    }

    #[test]
    fn no_arrangement_of_three_windows_gives_one_the_tree_of_another() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Tree {
            Named,
            Unnamed,
            Missing,
        }
        // What one application makes of its windows' sizes.
        let extents: [fn(f64) -> f64; 6] = [
            |side| side,
            |side| side + 52.0,
            |side| side - 33.0,
            |side| side * 1.5,
            |side| side / 1.5,
            |side| side / 1.5 - 22.0,
        ];
        let (mut arranged, mut given) = (0, 0);
        for extent in extents {
            // Each size is what the extents of the one before it read.
            let first = 900.0;
            let sizes = [first, extent(first), extent(extent(first))];
            let mut each = Vec::new();
            for side in sizes {
                for title in [DOCUMENT, Some("Editor"), None] {
                    for tree in [Tree::Named, Tree::Unnamed, Tree::Missing] {
                        each.push((title, side, tree));
                    }
                }
            }
            for a in &each {
                for b in &each {
                    for c in &each {
                        let process = [a, b, c];
                        let windows = process.map(|(title, side, _)| {
                            another("8", *title, rect(0.0, 0.0, *side, *side))
                        });
                        let (owners, trees): (Vec<_>, Vec<_>) = process
                            .iter()
                            .enumerate()
                            .filter(|(_, (_, _, tree))| *tree != Tree::Missing)
                            .map(|(owner, (title, side, tree))| {
                                let name = title.filter(|_| *tree == Tree::Named);
                                let side = extent(*side);
                                (owner, node(name, Some(rect(0.0, 0.0, side, side))))
                            })
                            .unzip();
                        // A menu, and a popup that is near some of the sizes.
                        let popups =
                            [40.0, 500.0].map(|side| node(None, Some(rect(0.0, 0.0, side, side))));
                        let nodes: Vec<_> = trees.iter().collect();
                        let [with_menu, with_near] = popups
                            .each_ref()
                            .map(|popup| [nodes.as_slice(), &[popup]].concat());
                        for asked in 0..3 {
                            let mut order = [0, 1, 2];
                            order.swap(0, asked);
                            let listed = order.map(|index| &windows[index]);
                            arranged += 1;
                            let taken = super::pick_window_root(&nodes, &listed, false).ok();
                            if let Some(taken) = taken {
                                given += 1;
                                assert_eq!(owners[taken], asked, "{process:?}");
                            }
                            // An open menu changes nothing, and a popup of
                            // any size is never taken.
                            assert_eq!(
                                super::pick_window_root(&with_menu, &listed, false).ok(),
                                taken,
                                "{process:?}"
                            );
                            if let Ok(near) = super::pick_window_root(&with_near, &listed, false) {
                                assert_eq!(owners.get(near), Some(&asked), "{process:?}");
                            }
                        }
                    }
                }
            }
        }
        assert!(given > arranged / 20, "{given} of {arranged}");
    }

    #[test]
    fn exact_sizes_tell_alike_windows_apart_only_where_every_one_has_its_own() {
        let (large, small) = ((DOCUMENT, 600.0, 400.0), (DOCUMENT, 548.0, 348.0));
        assert_given(&[large, small], &[small, large], &[Some(1), Some(0)]);
        // Either tree could be the window's that has none, however far the
        // sizes are apart.
        let far = (DOCUMENT, 1800.0, 1200.0);
        assert_given(&[large, far], &[large], &[None, None]);
        assert_given(&[large, far], &[far], &[None, None]);
        assert_given(&[large, small], &[large], &[None, None]);
        assert_given(&[large, small], &[small], &[None, None]);
        // One tree of the smaller size does not account for both windows
        // that have it: the other's may be the one of the larger size.
        for name in [DOCUMENT, None] {
            assert_given(
                &[large, small, small],
                &[(name, 600.0, 400.0), (name, 548.0, 348.0)],
                &[None; 3],
            );
        }
        // Nor is it enough that two of three have one.
        let chain = [600.0, 500.0, 400.0].map(|width| (DOCUMENT, width, 400.0));
        assert_given(&chain, &chain, &[Some(0), Some(1), Some(2)]);
        assert_given(&chain, &chain[..2], &[None; 3]);
        // Another tree of the title may be the window's: an application can
        // keep one for a window it has hidden, which Niri does not list.
        assert_given(&[small], &[small, large], &[None]);
        assert_given(&[small], &[small, far], &[None]);
        // Rounding does not part two sizes, and more than that does.
        assert_given(&[large, large], &[large, large], &[None, None]);
        let rounded = (DOCUMENT, 592.0, 408.0);
        assert_given(&[large, small], &[rounded, small], &[Some(0), Some(1)]);
        let beyond = (DOCUMENT, 591.0, 400.0);
        assert_given(&[large, small], &[beyond, small], &[None, None]);
    }

    #[test]
    fn a_title_settles_only_the_one_window_and_the_one_tree_that_have_it() {
        let frame = (600.0, 400.0);
        let named = |title, (width, height)| (Some(title), width, height);
        let unnamed = (None, 600.0, 400.0);
        // Each window has its own tree by its title, whatever the sizes.
        assert_given(
            &[named("Editor", frame), named("Preferences", frame)],
            &[
                named("Preferences", (652.0, 452.0)),
                named("Editor", (300.0, 200.0)),
            ],
            &[Some(1), Some(0)],
        );
        // An untitled window does not take a titled one's tree, by its size
        // or otherwise, and nor does a tree with no name make it doubtful.
        assert_given(
            &[named("Editor", frame), (None, 300.0, 200.0), unnamed],
            &[named("Editor", (300.0, 200.0))],
            &[Some(0), None, None],
        );
        // The windows so settled are no rivals for the rest.
        assert_given(
            &[named("Editor", frame), named("Preferences", frame)],
            &[unnamed, named("Preferences", frame)],
            &[Some(0), Some(1)],
        );
        // A title two windows have settles nothing.
        assert_given(
            &[
                named("Editor", frame),
                named("Preferences", frame),
                named("Preferences", frame),
            ],
            &[unnamed, named("Preferences", frame)],
            &[None; 3],
        );
        // An unnamed tree may be any window's that has none, by its size or
        // against it.
        assert_given(
            &[named("Editor", frame), named("Preferences", frame)],
            &[unnamed],
            &[None, None],
        );
        assert_given(
            &[named("Editor", frame), named("Preferences", (300.0, 200.0))],
            &[unnamed],
            &[None, None],
        );
    }

    #[test]
    fn a_tree_of_unknown_size_may_be_any_window_of_the_process() {
        let frame = rect(0.0, 0.0, 600.0, 400.0);
        let window = observed(42, Some("Editor"), Some(frame));
        let mut desktop = FakeDesktop::new();
        desktop.application(":1.1", Some(42), &[("", frame)]);
        desktop.unname(":1.1", 0);
        desktop.unbound(":1.1", 0);
        assert_eq!(taken_window(&desktop, &window), "/window/0");

        let other = another("8", Some("Preferences"), rect(0.0, 0.0, 300.0, 200.0));
        assert_not_found(
            &snapshot_beside(&desktop, &window, std::slice::from_ref(&other)),
            MAY_BE_ANOTHER,
        );
        // A window of another process is no competitor.
        let elsewhere = WindowState {
            pid: Some(43),
            ..other
        };
        assert_eq!(
            snapshot_beside(&desktop, &window, &[elsewhere]).coverage,
            TreeCoverage::Whole
        );
    }

    #[test]
    fn an_x11_window_competes_only_with_those_of_its_own_process() {
        let frame = rect(0.0, 0.0, 600.0, 400.0);
        let mut desktop = FakeDesktop::new();
        // Niri lists both X11 windows under their bridge, process 42.
        // The X server tells them apart by size, and the extents, a shadow
        // included, could be either's.
        let extents = rect(0.0, 0.0, 652.0, 452.0);
        desktop.application(":1.1", Some(7), &[("Untitled", extents)]);
        desktop.x11 = X11Owner::Process(7);
        let window = observed(42, Some("Untitled"), Some(frame));
        let others = [another("8", Some("Untitled"), rect(0.0, 0.0, 630.0, 430.0))];

        desktop.x11_by_window.insert("8", X11Owner::Process(9));
        assert_eq!(
            snapshot_beside(&desktop, &window, &others).coverage,
            TreeCoverage::Whole
        );
        for owner in [
            X11Owner::Process(7),
            X11Owner::Unknown("several X11 windows carry its title".into()),
        ] {
            desktop.x11_by_window.insert("8", owner);
            assert_not_found(
                &snapshot_beside(&desktop, &window, &others),
                "may be another window of the process",
            );
        }

        // A Stop while the X server is asked about the other ends the search.
        desktop.x11_lookups.set(0);
        let stopped = take_snapshot(
            &desktop,
            &mut HandleRegistry::new(),
            &window,
            &others,
            SCREEN,
            &|| desktop.x11_lookups.get() > 1,
        )
        .unwrap_err();
        assert_eq!(stopped.code, waldo_protocol::ErrorCode::Cancelled);

        // The X server is not asked of a window that could not be the one.
        desktop.x11_lookups.set(0);
        let others = [another("8", Some("Other"), frame)];
        assert_eq!(
            snapshot_beside(&desktop, &window, &others).coverage,
            TreeCoverage::Whole
        );
        assert_eq!(desktop.x11_lookups.get(), 1);
    }
}

#[cfg(test)]
mod field_tests;
#[cfg(test)]
mod read_tests;
