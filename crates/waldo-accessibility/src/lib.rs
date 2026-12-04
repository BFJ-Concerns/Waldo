//! Focused-window AT-SPI observation and deterministic element actions.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::Mutex,
};

use atspi_common::{
    Action as AtspiAction, CoordType, Interface, InterfaceSet, ObjectRefOwned, StateSet,
};
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_controller::ExecutionToken;
use waldo_endpoints::DesktopEndpoints;
use waldo_protocol::{
    AccessibilityNode, AccessibilityOperation, Action, ActionRoute, ElementHandle, ErrorCode,
    LogicalPoint, LogicalRect, ProtocolError, WindowState,
};
use zbus::blocking::{Connection, Proxy, connection::Builder as ConnectionBuilder};

const MAX_NODES: usize = 256;
const MAX_TEXT_CHARACTERS: usize = 512;
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const ACTION: &str = "org.a11y.atspi.Action";
const COMPONENT: &str = "org.a11y.atspi.Component";
const EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";
const SELECTION: &str = "org.a11y.atspi.Selection";
const TEXT: &str = "org.a11y.atspi.Text";
const VALUE: &str = "org.a11y.atspi.Value";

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
pub struct AccessibilitySnapshot {
    pub nodes: Vec<AccessibilityNode>,
    pub focused: Option<ElementHandle>,
    /// False when the walk stopped at the node budget or the window's tree
    /// was not found, so an element absent from `nodes` may still exist and
    /// `focused` may be unknown.
    pub complete: bool,
    /// Sentences telling the agent what the snapshot could not establish:
    /// a tree cut short, a window whose tree was not found, element bounds
    /// that could not be placed on the screen.
    pub limitations: Vec<String>,
}

/// Tells the agent that elements missing from a cut-short tree may exist.
pub const INCOMPLETE_TREE_LIMITATION: &str = "the accessibility tree was too large to read whole; elements and focus beyond the nodes listed were not inspected";

/// Tells the agent why element bounds are absent: the application's
/// coordinates could not be related to the window's place on the screen.
pub const UNANCHORED_BOUNDS_LIMITATION: &str = "the application's accessibility coordinates could not be anchored to the window's place on the screen, so elements below the window carry no bounds; locate them in the frame instead";

/// Shared AT-SPI authority whose handles remain opaque outside the process.
pub struct AccessibilityBackend {
    state: Mutex<BackendState>,
}

struct BackendState {
    connection: Connection,
    registry: HandleRegistry,
    focused: Option<ElementHandle>,
}

/// The opaque handles issued for AT-SPI objects, each meaning the object
/// and identity it was issued for.
struct HandleRegistry {
    next_handle: u64,
    handles: BTreeMap<ElementHandle, ObservedElement>,
    reverse_handles: BTreeMap<ObjectKey, ElementHandle>,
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
    accessible_id: Option<String>,
}

#[derive(Debug)]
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

impl AccessibilityBackend {
    /// Connects to the accessibility bus of the desktop reached at
    /// `endpoints` — found through that desktop's session bus, never the
    /// one the process environment names — and proves its registry is
    /// queryable.
    pub fn initialise(endpoints: &DesktopEndpoints) -> Result<Self, ProtocolError> {
        let session_bus = endpoints.session_bus().map_err(|missing| {
            ProtocolError::unsupported_capability(format!("connect to session D-Bus: {missing}"))
        })?;
        let session = ConnectionBuilder::address(session_bus)
            .and_then(|builder| builder.build())
            .map_err(|error| {
                ProtocolError::backend_failure(format!("connect to session D-Bus: {error}"), true)
            })?;
        let bus = Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus").map_err(
            |error| {
                ProtocolError::backend_failure(format!("open AT-SPI bus proxy: {error}"), false)
            },
        )?;
        let address: String = bus.call("GetAddress", &()).map_err(|error| {
            ProtocolError::backend_failure(format!("read AT-SPI bus address: {error}"), true)
        })?;
        let connection = ConnectionBuilder::address(address.as_str())
            .and_then(|builder| builder.build())
            .map_err(|error| {
                ProtocolError::backend_failure(format!("connect to AT-SPI bus: {error}"), true)
            })?;
        registry_children(&connection)?;

        Ok(Self {
            state: Mutex::new(BackendState {
                connection,
                registry: HandleRegistry::new(),
                focused: None,
            }),
        })
    }

    /// Returns the semantics of `window`, the focused Niri window, keeping
    /// the elements that fall within `observed_region`, the logical area the
    /// observation's frame shows.
    ///
    /// The window's accessible tree is found among the AT-SPI applications
    /// whose bus connection belongs to the window's process. A window served
    /// through another process, as an X11 window is by the process that
    /// serves X11 for the desktop, has no such application; its tree is then
    /// the one accessible window, from any application, carrying its title.
    pub fn snapshot(
        &self,
        window: &WindowState,
        observed_region: LogicalRect,
    ) -> Result<AccessibilitySnapshot, ProtocolError> {
        let mut state = self.state.lock().map_err(|_| {
            ProtocolError::backend_failure(
                "accessibility handle registry is poisoned".to_owned(),
                false,
            )
        })?;
        // Text entry relies on the focus this snapshot finds; until it
        // finishes, no earlier window's element stands in for it.
        state.focused = None;
        let connection = state.connection.clone();
        let mut owned_roots = Vec::new();
        let mut other_roots = Vec::new();
        for reference in registry_children(&connection)? {
            let Some(key) = object_key(&reference) else {
                continue;
            };
            // An application that left the bus since it was listed has no
            // window to offer.
            match peer_pid(&connection, &key.name)? {
                Some(pid) if Some(pid) == window.pid => owned_roots.push(key),
                Some(_) => other_roots.push(key),
                None => {}
            }
        }

        let title = window.title.as_deref();
        let selected = if owned_roots.is_empty() {
            let candidates = top_levels(&connection, other_roots)?;
            select_window_by_title(candidates, title, window.logical_bounds)
        } else {
            let candidates = top_levels(&connection, owned_roots)?;
            select_window_root(candidates, title, window.logical_bounds)?
                .ok_or(WindowNotFound::NoneMatches)
        };
        let (root, root_node) = match selected {
            Ok(selected) => selected,
            Err(not_found) => {
                return Ok(AccessibilitySnapshot {
                    nodes: Vec::new(),
                    focused: None,
                    complete: false,
                    limitations: vec![not_found.limitation(window)],
                });
            }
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
        let window_root = root.clone();
        let mut visited = Vec::new();
        let complete = bounded_walk(
            root,
            root_node,
            MAX_NODES,
            |key| read_node(&connection, key).or_gone(),
            |raw| &raw.children,
            |key, raw, is_root| visited.push((key, raw, is_root)),
        )?;
        if !complete {
            limitations.push(INCOMPLETE_TREE_LIMITATION.to_owned());
        }

        // Handles are issued only for elements the walk read: a child
        // reference beyond the node budget names nothing inspected.
        let handles: BTreeMap<ObjectKey, ElementHandle> = visited
            .iter()
            .map(|(key, raw, _)| {
                let handle = state.registry.handle_for(
                    key.clone(),
                    window_root.clone(),
                    raw.accessible_id.clone(),
                );
                (key.clone(), handle)
            })
            .collect();
        let mut focused = None;
        let nodes = visited
            .into_iter()
            .map(|(key, raw, is_root)| {
                let handle = handles[&key].clone();
                if raw.focused {
                    focused = Some(handle.clone());
                }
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

        state.focused = focused.clone();
        Ok(AccessibilitySnapshot {
            nodes,
            focused,
            complete,
            limitations,
        })
    }

    /// Checks whether a previously issued opaque handle still resolves to
    /// the element it was issued for.
    pub fn element_exists(&self, element: &ElementHandle) -> Result<bool, ProtocolError> {
        Ok(self.resolved_element(element)?.is_some())
    }

    /// Checks a fresh AT-SPI state bit on a previously issued element;
    /// `None` when the element no longer resolves.
    pub fn element_state(
        &self,
        element: &ElementHandle,
        expected: &str,
    ) -> Result<Option<bool>, ProtocolError> {
        require_known_state(expected)?;
        let Some((connection, key)) = self.resolved_element(element)? else {
            return Ok(None);
        };
        let accessible = proxy(&connection, &key, ACCESSIBLE)?;
        let Some(states) = read_states(&accessible).or_gone()? else {
            return Ok(None);
        };
        Ok(Some(
            states
                .into_iter()
                .any(|state| state.to_static_str() == expected),
        ))
    }

    /// The element a handle was issued for, when its object still exists
    /// and still carries the identity it was observed with.
    fn resolved_element(
        &self,
        element: &ElementHandle,
    ) -> Result<Option<(Connection, ObjectKey)>, ProtocolError> {
        let (connection, observed) = {
            let state = self.state.lock().map_err(|_| {
                ProtocolError::backend_failure(
                    "accessibility handle registry is poisoned".to_owned(),
                    false,
                )
            })?;
            let Some(observed) = state.registry.handles.get(element).cloned() else {
                return Ok(None);
            };
            (state.connection.clone(), observed)
        };
        Ok(
            object_matches_observed_identity(&connection, &observed.key, &observed.accessible_id)?
                .then_some((connection, observed.key)),
        )
    }

    /// Sets text on the focused element from the latest semantic observation.
    pub fn set_focused_text(
        &self,
        text: &str,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        if cancellation.is_cancelled() {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::cancelled("text entry was cancelled before AT-SPI dispatch"),
            ));
        }
        let element = self
            .state
            .lock()
            .map_err(|_| {
                ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                    "accessibility handle registry is poisoned".to_owned(),
                    false,
                ))
            })?
            .focused
            .clone()
            .ok_or_else(|| {
                ActionExecutionFailure::not_executed(ProtocolError {
                    retryable: true,
                    ..ProtocolError::unsupported_capability(
                        "the latest accessibility snapshot has no focused element",
                    )
                })
            })?;
        self.require_still_focused(&element)
            .map_err(ActionExecutionFailure::not_executed)?;
        self.execute_accessibility(
            &element,
            &AccessibilityOperation::SetText {
                text: text.to_owned(),
            },
        )
    }

    /// Refuses text entry into the cached focused element unless it still
    /// has focus and its window is still the active one: a batch may have
    /// moved focus since the snapshot that found it.
    fn require_still_focused(&self, element: &ElementHandle) -> Result<(), ProtocolError> {
        let (connection, observed) = {
            let state = self.state.lock().map_err(|_| {
                ProtocolError::backend_failure(
                    "accessibility handle registry is poisoned".to_owned(),
                    false,
                )
            })?;
            let observed = state
                .registry
                .handles
                .get(element)
                .cloned()
                .ok_or_else(|| stale_target("the focused accessibility element was retired"))?;
            (state.connection.clone(), observed)
        };
        let still_focused =
            object_matches_observed_identity(&connection, &observed.key, &observed.accessible_id)?
                && read_states(&proxy(&connection, &observed.key, ACCESSIBLE)?)
                    .or_gone()?
                    .is_some_and(|states| states.contains(atspi_common::State::Focused));
        if !still_focused {
            return Err(stale_target(
                "the observed focused element no longer has focus; observe again",
            ));
        }
        let window_active = read_states(&proxy(&connection, &observed.window_root, ACCESSIBLE)?)
            .or_gone()?
            .is_some_and(|states| states.contains(atspi_common::State::Active));
        if !window_active {
            return Err(stale_target(
                "the observed focused element's window is no longer active; observe again",
            ));
        }
        Ok(())
    }

    fn execute_accessibility(
        &self,
        element: &ElementHandle,
        operation: &AccessibilityOperation,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let state = self.state.lock().map_err(|_| {
            ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                "accessibility handle registry is poisoned".to_owned(),
                false,
            ))
        })?;
        let observed = state
            .registry
            .handles
            .get(element)
            .cloned()
            .ok_or_else(|| {
                ActionExecutionFailure::not_executed(stale_target(
                    "accessibility handle is unknown",
                ))
            })?;
        let connection = state.connection.clone();
        drop(state);
        let key = self.resolve_action_element(
            element,
            observed,
            matches!(operation, AccessibilityOperation::SetValue { .. }),
        )?;
        let accessible =
            proxy(&connection, &key, ACCESSIBLE).map_err(ActionExecutionFailure::not_executed)?;
        confirm_resolved(accessible.call::<_, _, String>("GetRoleName", &()))
            .map_err(ActionExecutionFailure::not_executed)?;
        let interfaces: InterfaceSet = accessible.call("GetInterfaces", &()).map_err(|error| {
            ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                format!("read accessibility interfaces before action: {error}"),
                true,
            ))
        })?;

        match operation {
            AccessibilityOperation::Invoke { action } => {
                require_interface(&interfaces, Interface::Action, "actions")?;
                let proxy = proxy(&connection, &key, ACTION)
                    .map_err(ActionExecutionFailure::not_executed)?;
                let actions: Vec<AtspiAction> = proxy
                    .call("GetActions", &())
                    .map_err(|error| action_error("enumerate element actions", error))?;
                let index = actions
                    .iter()
                    .position(|candidate| candidate.name == *action)
                    .ok_or_else(|| {
                        ActionExecutionFailure::not_executed(ProtocolError::invalid_request(
                            format!("element has no accessibility action named {action:?}"),
                        ))
                    })?;
                require_true(
                    proxy.call("DoAction", &(index as i32)),
                    "invoke accessibility action",
                )?;
            }
            AccessibilityOperation::SetText { text } => {
                require_interface(&interfaces, Interface::EditableText, "editable text")?;
                let proxy = proxy(&connection, &key, EDITABLE_TEXT)
                    .map_err(ActionExecutionFailure::not_executed)?;
                require_true(
                    proxy.call("SetTextContents", &(text.as_str())),
                    "set accessibility text",
                )?;
            }
            AccessibilityOperation::SetValue { value } => {
                require_interface(&interfaces, Interface::Value, "numeric value")?;
                let value =
                    parse_finite_value(value).map_err(ActionExecutionFailure::not_executed)?;
                let proxy = proxy(&connection, &key, VALUE)
                    .map_err(ActionExecutionFailure::not_executed)?;
                proxy
                    .set_property("CurrentValue", value)
                    .map_err(|error| action_error("set accessibility value", error.into()))?;
            }
            AccessibilityOperation::Focus {} => {
                require_interface(&interfaces, Interface::Component, "component focus")?;
                let states: StateSet = accessible.call("GetState", &()).map_err(|error| {
                    ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                        format!("read accessibility focus capability: {error}"),
                        false,
                    ))
                })?;
                if !states.contains(atspi_common::State::Focusable) {
                    return Err(ActionExecutionFailure::not_executed(
                        ProtocolError::unsupported_capability(
                            "accessibility element is not focusable",
                        ),
                    ));
                }
                let proxy = proxy(&connection, &key, COMPONENT)
                    .map_err(ActionExecutionFailure::not_executed)?;
                focus_element(proxy.call("GrabFocus", &()))?;
                let states: StateSet = accessible.call("GetState", &()).map_err(|error| {
                    ActionExecutionFailure::indeterminate(
                        ActionRoute::Accessibility,
                        ProtocolError::backend_failure(
                            format!("verify accessibility focus after dispatch: {error}"),
                            false,
                        ),
                    )
                })?;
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
                // Later text entry types into the element focus moved to.
                focus_cache(self.state.lock())?.focused = Some(element.clone());
            }
            AccessibilityOperation::Select {} => {
                let parent: ObjectRefOwned = accessible
                    .get_property("Parent")
                    .map_err(|error| action_error("resolve selection parent", error))?;
                let Some(parent) = object_key(&parent) else {
                    return Err(ActionExecutionFailure::not_executed(stale_target(
                        "accessibility element has no selectable parent",
                    )));
                };
                let index: i32 = accessible
                    .call("GetIndexInParent", &())
                    .map_err(|error| action_error("resolve selection index", error))?;
                if index < 0 {
                    return Err(ActionExecutionFailure::not_executed(stale_target(
                        "accessibility element has no current selection index",
                    )));
                }
                let parent_accessible = proxy(&connection, &parent, ACCESSIBLE)
                    .map_err(ActionExecutionFailure::not_executed)?;
                let parent_interfaces: InterfaceSet = parent_accessible
                    .call("GetInterfaces", &())
                    .map_err(|error| {
                        ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                            format!("read selection parent interfaces: {error}"),
                            true,
                        ))
                    })?;
                require_interface(&parent_interfaces, Interface::Selection, "selection")?;
                let indexed_child: ObjectRefOwned = parent_accessible
                    .call("GetChildAtIndex", &index)
                    .map_err(|error| action_error("resolve indexed selection child", error))?;
                if object_key(&indexed_child).as_ref() != Some(&key) {
                    return Err(ActionExecutionFailure::not_executed(stale_target(
                        "accessibility selection parent no longer contains the observed child",
                    )));
                }
                let selection = proxy(&connection, &parent, SELECTION)
                    .map_err(ActionExecutionFailure::not_executed)?;
                require_true(
                    selection.call("SelectChild", &index),
                    "select accessibility element",
                )?;
                let selected: bool =
                    selection.call("IsChildSelected", &index).map_err(|error| {
                        ActionExecutionFailure::indeterminate(
                            ActionRoute::Accessibility,
                            ProtocolError::backend_failure(
                                format!("verify selected accessibility child: {error}"),
                                false,
                            ),
                        )
                    })?;
                if !selected {
                    return Err(ActionExecutionFailure::indeterminate(
                        ActionRoute::Accessibility,
                        ProtocolError {
                            code: ErrorCode::VerificationFailed,
                            message: "AT-SPI accepted selection without selecting the child".into(),
                            retryable: false,
                        },
                    ));
                }
            }
        }
        Ok(ActionRoute::Accessibility.into())
    }

    fn resolve_action_element(
        &self,
        element: &ElementHandle,
        observed: ObservedElement,
        allow_identity_refresh: bool,
    ) -> Result<ObjectKey, ActionExecutionFailure> {
        let connection = self
            .state
            .lock()
            .map_err(|_| {
                ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                    "accessibility handle registry is poisoned".to_owned(),
                    false,
                ))
            })?
            .connection
            .clone();
        let Some(accessible_id) = observed.accessible_id.as_deref() else {
            if object_matches_observed_identity(&connection, &observed.key, &None)
                .map_err(ActionExecutionFailure::not_executed)?
            {
                return Ok(observed.key);
            }
            return Err(ActionExecutionFailure::not_executed(stale_target(
                "accessibility element no longer resolves",
            )));
        };
        if !allow_identity_refresh {
            if object_matches_observed_identity(&connection, &observed.key, &observed.accessible_id)
                .map_err(ActionExecutionFailure::not_executed)?
            {
                return Ok(observed.key);
            }
            return Err(ActionExecutionFailure::not_executed(stale_target(
                "accessibility element no longer resolves",
            )));
        }
        let refreshed =
            find_unique_accessible_id(&connection, &observed.window_root, accessible_id)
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
        let previous_key = {
            let Some(current) = state.registry.handles.get_mut(element) else {
                return Err(ActionExecutionFailure::not_executed(stale_target(
                    "accessibility handle was retired during refresh",
                )));
            };
            if current.key != observed.key || current.accessible_id != observed.accessible_id {
                return Err(ActionExecutionFailure::not_executed(stale_target(
                    "accessibility handle changed during refresh",
                )));
            }
            let previous_key = current.key.clone();
            current.key = refreshed.clone();
            previous_key
        };
        state.registry.reverse_handles.remove(&previous_key);
        state
            .registry
            .reverse_handles
            .insert(refreshed.clone(), element.clone());
        Ok(refreshed)
    }
}

impl HandleRegistry {
    fn new() -> Self {
        Self {
            next_handle: 1,
            handles: BTreeMap::new(),
            reverse_handles: BTreeMap::new(),
        }
    }

    fn handle_for(
        &mut self,
        key: ObjectKey,
        window_root: ObjectKey,
        accessible_id: Option<String>,
    ) -> ElementHandle {
        if let Some(handle) = self.reverse_handles.get(&key).cloned() {
            let observed = self
                .handles
                .get_mut(&handle)
                .expect("every reverse handle names an issued handle");
            let same_identity = match (&observed.accessible_id, &accessible_id) {
                (Some(previous), Some(current)) => previous == current,
                _ => true,
            };
            if same_identity && observed.window_root == window_root {
                if accessible_id.is_some() {
                    observed.accessible_id = accessible_id;
                }
                return handle;
            }
            // The object path now names a different control. The old handle
            // keeps meaning the old control, so it is retired rather than
            // silently redirected.
            self.handles.remove(&handle);
            self.reverse_handles.remove(&key);
        }
        let handle = ElementHandle(format!("element-{}", self.next_handle));
        self.next_handle = self
            .next_handle
            .checked_add(1)
            .expect("accessibility handle space exhausted");
        self.handles.insert(
            handle.clone(),
            ObservedElement {
                key: key.clone(),
                window_root,
                accessible_id,
            },
        );
        self.reverse_handles.insert(key, handle.clone());
        handle
    }
}

impl ActionExecutor for AccessibilityBackend {
    fn execute(
        &self,
        action: &Action,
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
        self.execute_accessibility(element, operation)
    }

    fn supports(&self, route: ActionRoute) -> bool {
        route == ActionRoute::Accessibility
    }
}

/// The top-level windows of the given AT-SPI applications, as read now.
fn top_levels(
    connection: &Connection,
    application_roots: Vec<ObjectKey>,
) -> Result<Vec<(ObjectKey, RawNode)>, ProtocolError> {
    let mut top_levels = Vec::new();
    for application_root in application_roots {
        let Some(application) = read_node(connection, &application_root).or_gone()? else {
            continue;
        };
        for child in application.children {
            if let Some(raw) = read_node(connection, &child).or_gone()? {
                top_levels.push((child, raw));
            }
        }
    }
    Ok(top_levels)
}

/// Why a snapshot found no accessible tree for the window.
#[derive(Debug, PartialEq)]
enum WindowNotFound {
    /// The window's process has accessible applications, but none of their
    /// windows is this one.
    NoneMatches,
    /// No accessible application belongs to the window's process, and the
    /// window has no title to find it by elsewhere.
    Untitled,
    /// No accessible application belongs to the window's process, and no
    /// accessible window elsewhere carries its title.
    TitleNotFound,
    /// No accessible application belongs to the window's process, and
    /// several accessible windows elsewhere carry its title.
    TitleShared,
}

impl WindowNotFound {
    fn limitation(&self, window: &WindowState) -> String {
        let process = window
            .pid
            .map_or_else(|| "its process".to_owned(), |pid| format!("process {pid}"));
        match self {
            Self::NoneMatches => format!(
                "none of the accessible windows of {process} is the observed window, so its semantics were not read"
            ),
            Self::Untitled => format!(
                "no accessible application belongs to {process}, which serves the window, and the window has no title to find its application by, so its semantics were not read"
            ),
            Self::TitleNotFound => format!(
                "no accessible application belongs to {process}, which serves the window, and no accessible window of its size carries its title, so the application exposes no semantics that could be found"
            ),
            Self::TitleShared => format!(
                "no accessible application belongs to {process}, which serves the window, and several accessible windows carry its title, so its semantics were not read"
            ),
        }
    }
}

/// Finds a window served through a process other than its application's,
/// such as an X11 window, among every application's top-level windows: the
/// one window whose name is the window's title and whose size, where both
/// are known, is the window's. Nothing when no title or more than one
/// window says which: another application's window that merely shares the
/// title must not stand in for this one.
fn select_window_by_title(
    mut candidates: Vec<(ObjectKey, RawNode)>,
    window_title: Option<&str>,
    window_bounds: Option<LogicalRect>,
) -> Result<(ObjectKey, RawNode), WindowNotFound> {
    let title = window_title.ok_or(WindowNotFound::Untitled)?;
    let matches: Vec<_> = candidates
        .iter()
        .enumerate()
        .filter_map(|(index, (_, node))| {
            let size_contradicts = node
                .bounds
                .zip(window_bounds)
                .is_some_and(|(bounds, window)| !sizes_near(bounds, window, 8.0));
            (node.name.as_deref() == Some(title) && !size_contradicts).then_some(index)
        })
        .collect();
    match matches.as_slice() {
        [index] => Ok(candidates.swap_remove(*index)),
        [] => Err(WindowNotFound::TitleNotFound),
        _ => Err(WindowNotFound::TitleShared),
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
    sizes_near(root, window, 8.0).then_some(LogicalPoint {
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

fn select_window_root(
    mut candidates: Vec<(ObjectKey, RawNode)>,
    window_title: Option<&str>,
    window_bounds: Option<LogicalRect>,
) -> Result<Option<(ObjectKey, RawNode)>, ProtocolError> {
    if let Some(title) = window_title {
        let title_matches: Vec<_> = candidates
            .iter()
            .enumerate()
            .filter_map(|(index, (_, node))| (node.name.as_deref() == Some(title)).then_some(index))
            .collect();
        if let [index] = title_matches.as_slice() {
            return Ok(Some(candidates.swap_remove(*index)));
        }
        if title_matches.len() > 1 {
            return Err(ambiguous_target(format!(
                "multiple AT-SPI windows from the focused process have title {title:?}"
            )));
        }
    }

    let size_matches: Vec<_> = candidates
        .iter()
        .enumerate()
        .filter_map(|(index, (_, node))| {
            node.bounds
                .zip(window_bounds)
                .is_some_and(|(bounds, window)| sizes_near(bounds, window, 8.0))
                .then_some(index)
        })
        .collect();
    if let [index] = size_matches.as_slice() {
        return Ok(Some(candidates.swap_remove(*index)));
    }
    if size_matches.len() > 1 {
        return Err(ambiguous_target(
            "multiple AT-SPI windows match the focused window geometry".into(),
        ));
    }

    match candidates.len() {
        0 => Ok(None),
        // The process's only accessible window is taken unless its title
        // contradicts the supplied one: a matching size would have selected
        // it above, so nothing else identifies it, and it may be another
        // window of the process than the one observed.
        1 => {
            let (_, node) = &candidates[0];
            let title_differs = window_title
                .zip(node.name.as_deref())
                .is_some_and(|(wanted, actual)| wanted != actual);
            Ok((!title_differs).then(|| candidates.pop()).flatten())
        }
        _ => Err(ambiguous_target(
            "multiple AT-SPI windows remain for the focused process".into(),
        )),
    }
}

fn sizes_near(left: LogicalRect, right: LogicalRect, tolerance: f64) -> bool {
    (left.width - right.width).abs() <= tolerance && (left.height - right.height).abs() <= tolerance
}

fn registry_children(connection: &Connection) -> Result<Vec<ObjectRefOwned>, ProtocolError> {
    proxy(
        connection,
        &ObjectKey {
            name: "org.a11y.atspi.Registry".into(),
            path: "/org/a11y/atspi/accessible/root".into(),
        },
        ACCESSIBLE,
    )?
    .call("GetChildren", &())
    .map_err(|error| {
        ProtocolError::backend_failure(format!("enumerate AT-SPI applications: {error}"), true)
    })
}

/// The process behind an AT-SPI application's bus connection; `None` when
/// the connection has gone.
fn peer_pid(connection: &Connection, name: &str) -> Result<Option<u32>, ProtocolError> {
    required(
        Proxy::new(
            connection,
            "org.freedesktop.DBus",
            "/org/freedesktop/DBus",
            "org.freedesktop.DBus",
        )
        .map_err(|error| {
            ProtocolError::backend_failure(format!("open AT-SPI D-Bus proxy: {error}"), false)
        })?
        .call("GetConnectionUnixProcessID", &(name)),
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
            Err(ReadError::Failed(error)) => Err(error),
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

fn object_gone(error: &zbus::Error) -> bool {
    matches!(
        dbus_error_name(error).as_deref(),
        Some(
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.UnknownObject"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
        )
    )
}

/// The object exists but does not offer the method asked for.
fn not_offered(error: &zbus::Error) -> bool {
    is_not_supported(error)
        || matches!(
            dbus_error_name(error).as_deref(),
            Some(
                "org.freedesktop.DBus.Error.UnknownMethod"
                    | "org.freedesktop.DBus.Error.UnknownInterface"
                    | "org.freedesktop.DBus.Error.UnknownProperty"
            )
        )
}

/// The object exists but does not offer the property asked for. GLib's
/// D-Bus answers a read of a property it does not have with `InvalidArgs`,
/// so here, and only here, that error means absence rather than a call the
/// object refused.
fn property_not_offered(error: &zbus::Error) -> bool {
    not_offered(error)
        || dbus_error_name(error).as_deref() == Some("org.freedesktop.DBus.Error.InvalidArgs")
}

/// A value the object must provide.
fn required<T>(result: Result<T, zbus::Error>, operation: &str) -> Result<T, ReadError> {
    result.map_err(|error| {
        if object_gone(&error) {
            ReadError::Gone
        } else {
            ReadError::Failed(ProtocolError::backend_failure(
                format!("{operation}: {error}"),
                true,
            ))
        }
    })
}

/// A value the object may not offer: absent then, rather than an error.
fn optional<T>(result: Result<T, zbus::Error>, operation: &str) -> Result<Option<T>, ReadError> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if not_offered(&error) => Ok(None),
        Err(error) => required(Err(error), operation),
    }
}

/// A property the object may not have: absent then, rather than an error.
fn optional_property<T>(
    result: Result<T, zbus::Error>,
    operation: &str,
) -> Result<Option<T>, ReadError> {
    match result {
        Err(error) if property_not_offered(&error) => Ok(None),
        result => optional(result, operation),
    }
}

impl From<ProtocolError> for ReadError {
    fn from(error: ProtocolError) -> Self {
        Self::Failed(error)
    }
}

fn read_states(accessible: &Proxy<'_>) -> Result<StateSet, ReadError> {
    required(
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

fn read_node(connection: &Connection, key: &ObjectKey) -> Result<RawNode, ReadError> {
    let accessible = proxy(connection, key, ACCESSIBLE)?;
    let interfaces: InterfaceSet = required(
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
        accessible.call("GetChildren", &()),
        "read accessibility children",
    )?
    .unwrap_or_default();
    let children = children.iter().filter_map(object_key).collect();
    let role = optional(
        accessible.call("GetRoleName", &()),
        "read accessibility role",
    )?
    .unwrap_or_else(|| "unknown".into());
    let name = optional_property(accessible.get_property("Name"), "read accessibility name")?
        .and_then(non_empty);
    let accessible_id = optional_property(
        accessible.get_property("AccessibleId"),
        "read accessibility identity",
    )?
    .and_then(non_empty);
    let bounds = if interfaces.contains(Interface::Component) {
        optional(
            proxy(connection, key, COMPONENT)?
                .call::<_, _, (i32, i32, i32, i32)>("GetExtents", &CoordType::Window),
            "read accessibility bounds",
        )?
    } else {
        None
    }
    .and_then(|(x, y, width, height)| {
        (width > 0 && height > 0).then_some(LogicalRect {
            origin: LogicalPoint {
                x: f64::from(x),
                y: f64::from(y),
            },
            width: f64::from(width),
            height: f64::from(height),
        })
    });
    let text = if interfaces.contains(Interface::Text) {
        optional(
            proxy(connection, key, TEXT)?
                .call::<_, _, String>("GetText", &(0_i32, MAX_TEXT_CHARACTERS as i32)),
            "read accessibility text",
        )?
    } else {
        None
    }
    .and_then(non_empty)
    // Only the opening characters are asked for, but an application that
    // answers with more is cut to the same limit.
    .map(|text| text.chars().take(MAX_TEXT_CHARACTERS).collect());
    let value = if interfaces.contains(Interface::Value) {
        optional_property(
            proxy(connection, key, VALUE)?.get_property::<f64>("CurrentValue"),
            "read accessibility value",
        )?
        .map(|value| value.to_string())
    } else {
        None
    };
    let actions = if interfaces.contains(Interface::Action) {
        optional(
            proxy(connection, key, ACTION)?.call::<_, _, Vec<AtspiAction>>("GetActions", &()),
            "read accessibility actions",
        )?
        .map(|actions| actions.into_iter().map(|action| action.name).collect())
    } else {
        None
    }
    .unwrap_or_default();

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

/// Whether the object still exists and, when an identity was observed,
/// still carries it. A gone object, or one whose identity can no longer
/// be read, does not match; a failed read is an error.
fn object_matches_observed_identity(
    connection: &Connection,
    key: &ObjectKey,
    accessible_id: &Option<String>,
) -> Result<bool, ProtocolError> {
    let accessible = proxy(connection, key, ACCESSIBLE)?;
    if required(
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

/// Visits a tree breadth-first from its prefetched root, reading each later
/// node with `read`, and admits at most `limit` nodes, the root included,
/// so neither the visits nor the queue of nodes waiting to be read grows
/// past it. Returns whether every reachable node was visited. A node `read`
/// reports gone is skipped: an element that vanished mid-walk is simply no
/// longer there. Any other read failure ends the walk as an error.
fn bounded_walk<K: Clone, N>(
    root: K,
    root_node: N,
    limit: usize,
    mut read: impl FnMut(&K) -> Result<Option<N>, ProtocolError>,
    children: impl Fn(&N) -> &[K],
    mut visit: impl FnMut(K, N, bool),
) -> Result<bool, ProtocolError> {
    if limit == 0 {
        return Ok(false);
    }
    let mut queue = VecDeque::from([(root, Some(root_node), true)]);
    let mut admitted = 1;
    let mut complete = true;
    while let Some((key, prefetched, is_root)) = queue.pop_front() {
        let node = match prefetched {
            Some(node) => node,
            None => match read(&key)? {
                Some(node) => node,
                None => continue,
            },
        };
        let waiting = children(&node);
        let room = limit - admitted;
        if waiting.len() > room {
            complete = false;
        }
        let taken = waiting.len().min(room);
        queue.extend(
            waiting[..taken]
                .iter()
                .cloned()
                .map(|child| (child, None, false)),
        );
        admitted += taken;
        visit(key, node, is_root);
    }
    Ok(complete)
}

/// The one element below `window_root` carrying `accessible_id`, or `None`
/// when there is none or more than one. Any branch that could not be read
/// is an error, since it could hold a second match.
fn find_unique_accessible_id(
    connection: &Connection,
    window_root: &ObjectKey,
    accessible_id: &str,
) -> Result<Option<ObjectKey>, ProtocolError> {
    let mut queue = VecDeque::from([window_root.clone()]);
    let mut matched = None;
    let mut visited = 0;
    while let Some(key) = queue.pop_front() {
        visited += 1;
        let accessible = proxy(connection, &key, ACCESSIBLE)?;
        // An element that vanished during the walk holds no identity.
        let Some(candidate) = optional_property(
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
    connection: &'a Connection,
    key: &'a ObjectKey,
    interface: &'static str,
) -> Result<Proxy<'a>, ProtocolError> {
    Proxy::new(connection, key.name.as_str(), key.path.as_str(), interface).map_err(|error| {
        ProtocolError::backend_failure(format!("open accessibility object proxy: {error}"), true)
    })
}

fn object_key(reference: &ObjectRefOwned) -> Option<ObjectKey> {
    Some(ObjectKey {
        name: reference.name()?.as_str().to_owned(),
        path: reference.path().as_str().to_owned(),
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
        Err(error) => Err(ActionExecutionFailure::indeterminate(
            ActionRoute::Accessibility,
            ProtocolError::backend_failure(
                format!("could not focus accessibility element: {error}"),
                false,
            ),
        )),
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

fn action_error(operation: &str, error: zbus::Error) -> ActionExecutionFailure {
    ActionExecutionFailure::indeterminate(
        ActionRoute::Accessibility,
        ProtocolError::backend_failure(format!("could not {operation}: {error}"), true),
    )
}

/// The last read before acting on a resolved element: only an object that
/// has gone makes the target stale; any other failure is the backend's.
fn confirm_resolved<T>(result: Result<T, zbus::Error>) -> Result<(), ProtocolError> {
    match required(result, "confirm accessibility element before action") {
        Ok(_) => Ok(()),
        Err(ReadError::Gone) => Err(stale_target("accessibility element no longer resolves")),
        Err(ReadError::Failed(error)) => Err(error),
    }
}

/// The focus cache after AT-SPI has already moved focus, so a failure to
/// record it leaves the action's outcome indeterminate.
fn focus_cache<T>(lock: std::sync::LockResult<T>) -> Result<T, ActionExecutionFailure> {
    lock.map_err(|_| {
        ActionExecutionFailure::indeterminate(
            ActionRoute::Accessibility,
            ProtocolError::backend_failure(
                "focus moved, but the accessibility focus cache is poisoned so later text entry cannot target it".to_owned(),
                false,
            ),
        )
    })
}

fn stale_target(message: &str) -> ProtocolError {
    ProtocolError {
        code: ErrorCode::StaleAccessibilityTarget,
        message: message.into(),
        retryable: true,
    }
}

fn ambiguous_target(message: String) -> ProtocolError {
    ProtocolError {
        code: ErrorCode::AmbiguousTarget,
        message,
        retryable: true,
    }
}

#[cfg(test)]
mod tests {
    use waldo_protocol::{LogicalPoint, LogicalRect};

    use super::{ObjectKey, RawNode, rectangles_intersect, select_window_root};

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

        let first = registry.handle_for(key.clone(), window.clone(), Some("save".into()));
        let again = registry.handle_for(key.clone(), window.clone(), Some("save".into()));
        let unidentified = registry.handle_for(key.clone(), window.clone(), None);
        let replaced = registry.handle_for(key.clone(), window, Some("delete".into()));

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
    fn state_names_outside_at_spi_are_refused() {
        assert!(super::require_known_state("focused").is_ok());
        assert!(super::require_known_state("multi-line").is_ok());
        assert_eq!(
            super::require_known_state("focussed").unwrap_err().code,
            waldo_protocol::ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn a_sole_window_contradicted_by_title_and_size_is_not_taken() {
        let frame = LogicalRect {
            origin: LogicalPoint { x: 0.0, y: 0.0 },
            width: 800.0,
            height: 600.0,
        };
        let other = LogicalRect {
            origin: LogicalPoint { x: 0.0, y: 0.0 },
            width: 300.0,
            height: 200.0,
        };

        let contradicted = select_window_root(
            vec![candidate("/2", "Preferences", other)],
            Some("Editor"),
            Some(frame),
        )
        .unwrap();
        let unconfirmed = select_window_root(
            vec![candidate("/2", "Preferences", frame)],
            Some("Editor"),
            Some(frame),
        )
        .unwrap();

        assert!(contradicted.is_none());
        assert!(unconfirmed.is_some());
    }

    #[test]
    fn a_sole_window_with_a_contradictory_title_is_not_taken_on_geometry_alone() {
        let frame = LogicalRect {
            origin: LogicalPoint { x: 0.0, y: 0.0 },
            width: 800.0,
            height: 600.0,
        };
        let unsized_window = || {
            let (key, mut node) = candidate("/2", "Preferences", frame);
            node.bounds = None;
            vec![(key, node)]
        };

        let contradicted =
            select_window_root(unsized_window(), Some("Editor"), Some(frame)).unwrap();
        let untitled_request = select_window_root(unsized_window(), None, Some(frame)).unwrap();

        assert!(contradicted.is_none());
        assert!(untitled_request.is_some());
    }

    #[test]
    fn only_a_gone_object_makes_the_final_resolution_read_stale() {
        let gone: Result<(), zbus::Error> = Err(zbus::Error::FDO(Box::new(
            zbus::fdo::Error::UnknownObject("gone".into()),
        )));
        let failed: Result<(), zbus::Error> = Err(zbus::Error::FDO(Box::new(
            zbus::fdo::Error::Timeout("application did not answer".into()),
        )));

        assert_eq!(
            super::confirm_resolved(gone).unwrap_err().code,
            waldo_protocol::ErrorCode::StaleAccessibilityTarget
        );
        let error = super::confirm_resolved(failed).unwrap_err();
        assert_eq!(error.code, waldo_protocol::ErrorCode::BackendFailure);
        assert!(
            error.message.contains("application did not answer"),
            "{}",
            error.message
        );
        assert!(super::confirm_resolved(Ok(())).is_ok());
    }

    #[test]
    fn a_poisoned_focus_cache_after_focus_moved_is_indeterminate() {
        let cache = std::sync::Mutex::new(());
        let _ = std::panic::catch_unwind(|| {
            let _guard = cache.lock().unwrap();
            panic!("poison the cache");
        });

        match super::focus_cache(cache.lock()) {
            Err(waldo_action::ActionExecutionFailure::Indeterminate { route, error }) => {
                assert_eq!(route, waldo_protocol::ActionRoute::Accessibility);
                assert_eq!(error.code, waldo_protocol::ErrorCode::BackendFailure);
            }
            Err(other) => panic!("focus already moved, so the failure is indeterminate: {other:?}"),
            Ok(_) => panic!("a poisoned cache must be reported"),
        }
    }

    #[test]
    fn a_walk_cut_at_the_node_budget_reports_the_tree_incomplete() {
        // A root whose children are leaves: `leaves + 1` nodes in all.
        let walk = |leaves: usize| {
            let mut visited = Vec::new();
            let complete = super::bounded_walk(
                0_usize,
                (1..=leaves).collect::<Vec<_>>(),
                super::MAX_NODES,
                |_| Ok(Some(Vec::new())),
                |children: &Vec<usize>| children.as_slice(),
                |key, _, _| visited.push(key),
            )
            .unwrap();
            (complete, visited.len())
        };

        assert_eq!(walk(super::MAX_NODES), (false, super::MAX_NODES));
        assert_eq!(walk(super::MAX_NODES - 1), (true, super::MAX_NODES));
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

    #[test]
    fn exact_window_title_selects_one_top_level_from_a_shared_process() {
        let bounds = LogicalRect {
            origin: LogicalPoint { x: 0.0, y: 0.0 },
            width: 300.0,
            height: 200.0,
        };
        let selected = select_window_root(
            vec![
                candidate("/first", "Other window", bounds),
                candidate("/second", "Target window", bounds),
            ],
            Some("Target window"),
            Some(LogicalRect {
                origin: LogicalPoint {
                    x: 1000.0,
                    y: 200.0,
                },
                ..bounds
            }),
        )
        .expect("window selection should not be ambiguous")
        .expect("title should identify one top-level window");

        assert_eq!(selected.0.path, "/second");
    }

    #[test]
    fn duplicate_window_titles_are_reported_as_ambiguous() {
        let bounds = LogicalRect {
            origin: LogicalPoint { x: 0.0, y: 0.0 },
            width: 300.0,
            height: 200.0,
        };
        let result = select_window_root(
            vec![
                candidate("/first", "Repeated", bounds),
                candidate("/second", "Repeated", bounds),
            ],
            Some("Repeated"),
            Some(bounds),
        );
        let Err(error) = result else {
            panic!("duplicate titles must not select by similarity");
        };

        assert_eq!(error.code, waldo_protocol::ErrorCode::AmbiguousTarget);
        assert!(error.retryable);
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
    fn a_window_served_by_another_process_is_found_by_its_unique_title() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let found = super::select_window_by_title(
            vec![
                candidate("/terminal", "Terminal", bounds),
                candidate("/eyes", "xeyes", bounds),
            ],
            Some("xeyes"),
            Some(bounds),
        )
        .unwrap();
        assert_eq!(found.0.path, "/eyes");

        let missing = super::select_window_by_title(
            vec![candidate("/a", "Terminal", bounds)],
            Some("xeyes"),
            None,
        );
        let shared = super::select_window_by_title(
            vec![
                candidate("/a", "xeyes", bounds),
                candidate("/b", "xeyes", bounds),
            ],
            Some("xeyes"),
            None,
        );
        let resized = super::select_window_by_title(
            vec![candidate("/a", "xeyes", bounds)],
            Some("xeyes"),
            Some(rect(0.0, 0.0, 600.0, 400.0)),
        );
        let untitled =
            super::select_window_by_title(vec![candidate("/a", "xeyes", bounds)], None, None);

        assert_eq!(missing.unwrap_err(), super::WindowNotFound::TitleNotFound);
        assert_eq!(shared.unwrap_err(), super::WindowNotFound::TitleShared);
        assert_eq!(resized.unwrap_err(), super::WindowNotFound::TitleNotFound);
        assert_eq!(untitled.unwrap_err(), super::WindowNotFound::Untitled);
    }

    #[test]
    fn a_window_of_unknown_size_is_chosen_by_title_alone() {
        let bounds = rect(0.0, 0.0, 300.0, 200.0);
        let selected = select_window_root(
            vec![
                candidate("/a", "First", bounds),
                candidate("/b", "Second", bounds),
            ],
            Some("Second"),
            None,
        )
        .unwrap()
        .unwrap();
        assert_eq!(selected.0.path, "/b");

        let unidentified = select_window_root(
            vec![
                candidate("/a", "First", bounds),
                candidate("/b", "Second", bounds),
            ],
            None,
            None,
        );
        assert!(unidentified.is_err());
    }

    #[test]
    fn the_node_budget_bounds_the_children_waiting_to_be_read() {
        let mut reads = 0;
        let mut visited = 0;
        // Every node has a thousand children.
        let complete = super::bounded_walk(
            0_usize,
            (1..=1000).collect::<Vec<_>>(),
            super::MAX_NODES,
            |key| {
                reads += 1;
                Ok(Some((key * 1000 + 1..=key * 1000 + 1000).collect()))
            },
            |children: &Vec<usize>| children.as_slice(),
            |_, _, _| visited += 1,
        )
        .unwrap();

        assert!(!complete);
        assert_eq!(visited, super::MAX_NODES);
        assert_eq!(reads, super::MAX_NODES - 1);
    }

    #[test]
    fn invalid_arguments_mean_absence_only_for_a_property_read() {
        let invalid = zbus::Error::FDO(Box::new(zbus::fdo::Error::InvalidArgs(
            "No such property \"AccessibleId\"".into(),
        )));

        assert!(super::property_not_offered(&invalid));
        assert!(!super::not_offered(&invalid));
        let refused: Result<String, _> = Err(invalid);
        assert!(matches!(
            super::optional(refused, "read accessibility text"),
            Err(super::ReadError::Failed(_))
        ));
    }

    fn candidate(path: &str, name: &str, bounds: LogicalRect) -> (ObjectKey, RawNode) {
        (
            ObjectKey {
                name: ":1.42".into(),
                path: path.into(),
            },
            RawNode {
                accessible_id: None,
                role: "dialog".into(),
                name: Some(name.into()),
                value: None,
                text: None,
                states: Vec::new(),
                bounds: Some(bounds),
                actions: Vec::new(),
                children: Vec::new(),
                focused: false,
            },
        )
    }
}
