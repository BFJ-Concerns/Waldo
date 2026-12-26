//! What an agent sends in an act.
//!
//! The Codex CLI passes on a tool's schema only while it is small, and the
//! schema of the wire's `ActRequest` is several times too large. So the `act`
//! tool takes a request of its own, which says the same in less room and names
//! things as an agent would guess them. [`ActArguments::into_request`] turns it
//! into the wire's. The CLI and the controller know nothing of it.
//!
//! A step is an object with one key, the action's name, and an action that
//! takes one thing takes it as that key's value. Each step becomes one wire
//! action, so that a receipt's `index` is the step's place in `actions`.
//!
//! The doc comments in here are what the agent reads in the tool's schema, and
//! `SCHEMA_ROOM` in the `tools` module bounds them.

use schemars::JsonSchema;
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::Value;
use waldo_protocol::{
    AccessibilityOperation, ActRequest, Action, ClipboardPreservationId, ClipboardRepresentation,
    ElementHandle, InputState, LogicalDelta, LogicalPoint, MAX_ACTION_DURATION_MS, ObservationId,
    OutputId, PointerButton, Predicate, SourceSelector, TextRoutePreference, WindowId,
    WindowOperation, WorkspaceId, WorkspaceOperation,
};

use crate::arguments::{Faults, decode, has_one_property};

/// How long the pointer takes over a drag or a path where the agent does not say.
const POINTER_TRAVEL_MS: u32 = 500;

// The steps and conditions are read one by one from an `ActArguments` of plain
// values, so that a refusal can tell of a fault in each of them.
#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct ActArguments<S = Step, C = Condition> {
    #[schemars(with = "u64")]
    pub observation_id: ObservationId,
    pub actions: Vec<S>,
    /// Checked once the actions have finished. A condition on an element needs
    /// the cited observation to have listed elements.
    #[serde(default = "Vec::<C>::new")]
    pub verification: Vec<C>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Step {
    Click {
        x: f64,
        y: f64,
        #[serde(default)]
        button: Button,
        #[serde(default = "once")]
        #[schemars(range(min = 1))]
        count: u8,
    },
    MovePointer(Point),
    MovePointerBy(Point),
    ButtonDown(Button),
    ButtonUp(Button),
    Drag {
        from: Point,
        to: Point,
        #[serde(default)]
        button: Button,
        #[serde(default = "pointer_travel")]
        #[schemars(range(max = MAX_ACTION_DURATION_MS))]
        duration_ms: u32,
    },
    MovePointerAlong {
        points: Vec<Point>,
        #[serde(default = "pointer_travel")]
        #[schemars(range(max = MAX_ACTION_DURATION_MS))]
        duration_ms: u32,
    },
    Scroll {
        #[serde(default)]
        dx: f64,
        #[serde(default)]
        dy: f64,
    },
    PressKeys(Vec<String>),
    KeyDown(String),
    KeyUp(String),
    EnterText {
        text: String,
        #[serde(default)]
        route: Route,
    },
    InvokeElement {
        element: ElementHandle,
        /// One of the element's `actions`.
        action: String,
    },
    SetElementText {
        element: ElementHandle,
        text: String,
    },
    SetElementValue {
        element: ElementHandle,
        value: String,
    },
    FocusElement(ElementHandle),
    SelectElement(ElementHandle),
    FocusWindow(WindowId),
    CloseWindow(WindowId),
    ResizeWindow {
        window_id: WindowId,
        width: u32,
        height: u32,
    },
    MoveWindowToWorkspace {
        window_id: WindowId,
        #[schemars(with = "u64")]
        workspace_id: WorkspaceId,
    },
    MoveWindowToOutput {
        window_id: WindowId,
        /// The output's `name` from a query.
        output: String,
    },
    FocusWorkspace(#[schemars(with = "u64")] WorkspaceId),
    MoveWorkspaceToOutput {
        #[schemars(with = "u64")]
        workspace_id: WorkspaceId,
        /// The output's `name` from a query.
        output: String,
    },
    /// A MIME type, such as `text/plain`.
    ClipboardRead(String),
    ClipboardWrite(Vec<ClipboardForm>),
    ClipboardPreserve {},
    ClipboardRestore(#[schemars(with = "u64")] ClipboardPreservationId),
    ClipboardKeep(#[schemars(with = "u64")] ClipboardPreservationId),
    Wait {
        until: Condition,
        #[schemars(range(max = MAX_ACTION_DURATION_MS))]
        timeout_ms: u32,
    },
    /// The output's `id` from a query.
    CaptureOutput(#[schemars(with = "String")] OutputId),
    CaptureWindow(WindowId),
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Condition {
    /// The `id` of one of your eight newest observations.
    FrameChangedFrom(#[schemars(with = "u64")] ObservationId),
    ElementExists(ElementHandle),
    ElementState {
        element: ElementHandle,
        /// As in an element's `states`, such as `focused`.
        state: String,
        present: bool,
    },
    WindowExists(WindowId),
    WindowFocused(WindowId),
    /// The pid of a process you started, not a window's `pid`.
    ProcessExited(u32),
}

#[derive(Clone, Copy, Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Point {
    x: f64,
    y: f64,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Button {
    #[default]
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[schemars(inline)]
pub(crate) enum Route {
    #[default]
    Automatic,
    Accessibility,
    ClipboardPaste,
    VirtualKeyboard,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(inline)]
pub(crate) struct ClipboardForm {
    mime_type: String,
    data_base64: String,
}

const fn once() -> u8 {
    1
}

const fn pointer_travel() -> u32 {
    POINTER_TRAVEL_MS
}

impl ActArguments {
    /// Reads what an agent sent, or says what is wrong with each part of it.
    pub(crate) fn read(arguments: Value) -> Result<Self, Faults> {
        let ActArguments::<Value, Value> {
            observation_id,
            actions,
            verification,
        } = decode(arguments, "")?;
        let mut faults = Faults::default();
        let actions = read_each(actions, "actions", &mut faults);
        let verification = read_each(verification, "verification", &mut faults);
        if faults.is_empty() {
            Ok(Self {
                observation_id,
                actions,
                verification,
            })
        } else {
            Err(faults)
        }
    }

    /// The request the controller takes for it.
    pub(crate) fn into_request(self) -> ActRequest {
        ActRequest {
            observation_id: self.observation_id,
            actions: self.actions.into_iter().map(Action::from).collect(),
            verification: self.verification.into_iter().map(Predicate::from).collect(),
        }
    }
}

/// Those of `items` that are what `field` holds, and in `faults` what is wrong
/// with the others.
fn read_each<T: DeserializeOwned + JsonSchema>(
    items: Vec<Value>,
    field: &str,
    faults: &mut Faults,
) -> Vec<T> {
    let mut unnamed = Vec::new();
    let mut unnamed_waits = Vec::new();
    let mut read = Vec::new();
    for (index, item) in items.into_iter().enumerate() {
        let place = format!("{field}[{index}]");
        if !has_one_property(&item) {
            unnamed.push(place);
        } else if let Some(until) = item.pointer("/wait/until")
            && !has_one_property(until)
        {
            unnamed_waits.push(format!("{place}.wait.until"));
        } else {
            match decode(item, &place) {
                Ok(item) => read.push(item),
                Err(found) => faults.extend(found),
            }
        }
    }
    faults.add_unnamed::<T>(&unnamed);
    faults.add_unnamed::<Condition>(&unnamed_waits);
    read
}

impl From<Step> for Action {
    fn from(step: Step) -> Self {
        let on_element = |element, operation| Self::Accessibility { element, operation };
        let on_window = |window_id, operation| Self::Window {
            window_id,
            operation,
        };
        let on_workspace = |workspace_id, operation| Self::Workspace {
            workspace_id,
            operation,
        };
        match step {
            Step::Click {
                x,
                y,
                button,
                count,
            } => Self::PointerClick {
                position: LogicalPoint { x, y },
                button: button.into(),
                count,
            },
            Step::MovePointer(point) => Self::PointerMoveAbsolute {
                position: point.into(),
            },
            Step::MovePointerBy(Point { x, y }) => Self::PointerMoveRelative {
                delta: LogicalDelta { x, y },
            },
            Step::ButtonDown(button) => Self::PointerButton {
                button: button.into(),
                state: InputState::Pressed,
            },
            Step::ButtonUp(button) => Self::PointerButton {
                button: button.into(),
                state: InputState::Released,
            },
            Step::Drag {
                from,
                to,
                button,
                duration_ms,
            } => Self::PointerDrag {
                from: from.into(),
                to: to.into(),
                button: button.into(),
                duration_ms,
            },
            Step::MovePointerAlong {
                points,
                duration_ms,
            } => Self::PointerPath {
                points: points.into_iter().map(LogicalPoint::from).collect(),
                duration_ms,
            },
            Step::Scroll { dx, dy } => Self::Scroll {
                delta: LogicalDelta { x: dx, y: dy },
            },
            Step::PressKeys(keys) => Self::KeyChord { keys },
            Step::KeyDown(key) => Self::Key {
                key,
                state: InputState::Pressed,
            },
            Step::KeyUp(key) => Self::Key {
                key,
                state: InputState::Released,
            },
            Step::EnterText { text, route } => Self::Text {
                text,
                route: route.into(),
            },
            Step::InvokeElement { element, action } => {
                on_element(element, AccessibilityOperation::Invoke { action })
            }
            Step::SetElementText { element, text } => {
                on_element(element, AccessibilityOperation::SetText { text })
            }
            Step::SetElementValue { element, value } => {
                on_element(element, AccessibilityOperation::SetValue { value })
            }
            Step::FocusElement(element) => on_element(element, AccessibilityOperation::Focus {}),
            Step::SelectElement(element) => on_element(element, AccessibilityOperation::Select {}),
            Step::FocusWindow(window_id) => on_window(window_id, WindowOperation::Focus {}),
            Step::CloseWindow(window_id) => on_window(window_id, WindowOperation::Close {}),
            Step::ResizeWindow {
                window_id,
                width,
                height,
            } => on_window(window_id, WindowOperation::SetSize { width, height }),
            Step::MoveWindowToWorkspace {
                window_id,
                workspace_id,
            } => on_window(window_id, WindowOperation::MoveToWorkspace { workspace_id }),
            Step::MoveWindowToOutput { window_id, output } => {
                on_window(window_id, WindowOperation::MoveToOutput { output })
            }
            Step::FocusWorkspace(workspace_id) => {
                on_workspace(workspace_id, WorkspaceOperation::Focus {})
            }
            Step::MoveWorkspaceToOutput {
                workspace_id,
                output,
            } => on_workspace(workspace_id, WorkspaceOperation::MoveToOutput { output }),
            Step::ClipboardRead(mime_type) => Self::ClipboardRead { mime_type },
            Step::ClipboardWrite(forms) => Self::ClipboardWriteOffer {
                representations: forms
                    .into_iter()
                    .map(ClipboardRepresentation::from)
                    .collect(),
            },
            Step::ClipboardPreserve {} => Self::ClipboardPreserve {},
            Step::ClipboardRestore(preservation_id) => Self::ClipboardRestore { preservation_id },
            Step::ClipboardKeep(preservation_id) => Self::ClipboardKeep { preservation_id },
            Step::Wait { until, timeout_ms } => Self::Wait {
                predicate: until.into(),
                timeout_ms,
            },
            Step::CaptureOutput(output_id) => Self::Capture {
                source: SourceSelector::Output { output_id },
            },
            Step::CaptureWindow(window_id) => Self::Capture {
                source: SourceSelector::Window { window_id },
            },
        }
    }
}

impl From<Condition> for Predicate {
    fn from(condition: Condition) -> Self {
        match condition {
            Condition::FrameChangedFrom(from) => Self::FrameChanged { from },
            Condition::ElementExists(element) => Self::ElementExists { element },
            Condition::ElementState {
                element,
                state,
                present,
            } => Self::ElementState {
                element,
                state,
                present,
            },
            Condition::WindowExists(window_id) => Self::WindowExists { window_id },
            Condition::WindowFocused(window_id) => Self::FocusedWindow { window_id },
            Condition::ProcessExited(pid) => Self::ProcessExited { pid },
        }
    }
}

impl From<Point> for LogicalPoint {
    fn from(Point { x, y }: Point) -> Self {
        Self { x, y }
    }
}

impl From<ClipboardForm> for ClipboardRepresentation {
    fn from(form: ClipboardForm) -> Self {
        Self {
            mime_type: form.mime_type,
            data_base64: form.data_base64,
        }
    }
}

impl From<Button> for PointerButton {
    fn from(button: Button) -> Self {
        match button {
            Button::Left => Self::Primary,
            Button::Right => Self::Secondary,
            Button::Middle => Self::Middle,
            Button::Back => Self::Back,
            Button::Forward => Self::Forward,
        }
    }
}

impl From<Route> for TextRoutePreference {
    fn from(route: Route) -> Self {
        match route {
            Route::Automatic => Self::Automatic,
            Route::Accessibility => Self::Accessibility,
            Route::ClipboardPaste => Self::ClipboardPaste,
            Route::VirtualKeyboard => Self::VirtualKeyboard,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use serde_json::{Value, json};
    use waldo_protocol::{ActRequest, ProtocolError};

    use super::{ActArguments, Condition, Step};
    use crate::arguments::schema;

    /// Each step an agent can send, beside the wire action it stands for.
    fn steps() -> Vec<(Value, Value)> {
        let on_element = |operation: Value| json!({"type": "accessibility", "element": "e", "operation": operation});
        let on_window =
            |operation: Value| json!({"type": "window", "window_id": "7", "operation": operation});
        let on_workspace = |operation: Value| json!({"type": "workspace", "workspace_id": 3, "operation": operation});
        vec![
            (
                json!({"click": {"x": 1.0, "y": 2.0}}),
                json!({"type": "pointer_click", "position": {"x": 1.0, "y": 2.0},
                       "button": "primary", "count": 1}),
            ),
            (
                json!({"click": {"x": 1.0, "y": 2.0, "button": "right", "count": 2}}),
                json!({"type": "pointer_click", "position": {"x": 1.0, "y": 2.0},
                       "button": "secondary", "count": 2}),
            ),
            (
                json!({"move_pointer": {"x": 1.0, "y": 2.0}}),
                json!({"type": "pointer_move_absolute", "position": {"x": 1.0, "y": 2.0}}),
            ),
            (
                json!({"move_pointer_by": {"x": 1.0, "y": 2.0}}),
                json!({"type": "pointer_move_relative", "delta": {"x": 1.0, "y": 2.0}}),
            ),
            (
                json!({"move_pointer_along": {"points": [{"x": 1.0, "y": 2.0}]}}),
                json!({"type": "pointer_path", "points": [{"x": 1.0, "y": 2.0}],
                       "duration_ms": 500}),
            ),
            (
                json!({"button_down": "left"}),
                json!({"type": "pointer_button", "button": "primary", "state": "pressed"}),
            ),
            (
                json!({"button_up": "middle"}),
                json!({"type": "pointer_button", "button": "middle", "state": "released"}),
            ),
            (
                json!({"button_up": "back"}),
                json!({"type": "pointer_button", "button": "back", "state": "released"}),
            ),
            (
                json!({"button_up": "forward"}),
                json!({"type": "pointer_button", "button": "forward", "state": "released"}),
            ),
            (
                json!({"drag": {"from": {"x": 1.0, "y": 2.0}, "to": {"x": 3.0, "y": 4.0}}}),
                json!({"type": "pointer_drag", "from": {"x": 1.0, "y": 2.0},
                       "to": {"x": 3.0, "y": 4.0}, "button": "primary", "duration_ms": 500}),
            ),
            (
                json!({"scroll": {"dy": 300.0}}),
                json!({"type": "scroll", "delta": {"x": 0.0, "y": 300.0}}),
            ),
            (
                json!({"scroll": {"dx": -5.0}}),
                json!({"type": "scroll", "delta": {"x": -5.0, "y": 0.0}}),
            ),
            (
                json!({"press_keys": ["ctrl", "s"]}),
                json!({"type": "key_chord", "keys": ["ctrl", "s"]}),
            ),
            (
                json!({"key_down": "shift"}),
                json!({"type": "key", "key": "shift", "state": "pressed"}),
            ),
            (
                json!({"key_up": "shift"}),
                json!({"type": "key", "key": "shift", "state": "released"}),
            ),
            (
                json!({"enter_text": {"text": "hello"}}),
                json!({"type": "text", "text": "hello", "route": "automatic"}),
            ),
            (
                json!({"enter_text": {"text": "hello", "route": "accessibility"}}),
                json!({"type": "text", "text": "hello", "route": "accessibility"}),
            ),
            (
                json!({"enter_text": {"text": "hello", "route": "clipboard_paste"}}),
                json!({"type": "text", "text": "hello", "route": "clipboard_paste"}),
            ),
            (
                json!({"enter_text": {"text": "hello", "route": "virtual_keyboard"}}),
                json!({"type": "text", "text": "hello", "route": "virtual_keyboard"}),
            ),
            (
                json!({"invoke_element": {"element": "e", "action": "Click"}}),
                on_element(json!({"type": "invoke", "action": "Click"})),
            ),
            (
                json!({"set_element_text": {"element": "e", "text": "hello"}}),
                on_element(json!({"type": "set_text", "text": "hello"})),
            ),
            (
                json!({"set_element_value": {"element": "e", "value": "37"}}),
                on_element(json!({"type": "set_value", "value": "37"})),
            ),
            (
                json!({"focus_element": "e"}),
                on_element(json!({"type": "focus"})),
            ),
            (
                json!({"select_element": "e"}),
                on_element(json!({"type": "select"})),
            ),
            (
                json!({"focus_window": "7"}),
                on_window(json!({"type": "focus"})),
            ),
            (
                json!({"close_window": "7"}),
                on_window(json!({"type": "close"})),
            ),
            (
                json!({"resize_window": {"window_id": "7", "width": 800, "height": 600}}),
                on_window(json!({"type": "set_size", "width": 800, "height": 600})),
            ),
            (
                json!({"move_window_to_workspace": {"window_id": "7", "workspace_id": 3}}),
                on_window(json!({"type": "move_to_workspace", "workspace_id": 3})),
            ),
            (
                json!({"move_window_to_output": {"window_id": "7", "output": "DP-1"}}),
                on_window(json!({"type": "move_to_output", "output": "DP-1"})),
            ),
            (
                json!({"focus_workspace": 3}),
                on_workspace(json!({"type": "focus"})),
            ),
            (
                json!({"move_workspace_to_output": {"workspace_id": 3, "output": "DP-1"}}),
                on_workspace(json!({"type": "move_to_output", "output": "DP-1"})),
            ),
            (
                json!({"clipboard_read": "text/plain"}),
                json!({"type": "clipboard_read", "mime_type": "text/plain"}),
            ),
            (
                json!({"clipboard_write": [{"mime_type": "text/plain", "data_base64": "aGk="}]}),
                json!({"type": "clipboard_write_offer", "representations": [
                    {"mime_type": "text/plain", "data_base64": "aGk="}]}),
            ),
            (
                json!({"clipboard_preserve": {}}),
                json!({"type": "clipboard_preserve"}),
            ),
            (
                json!({"clipboard_restore": 41}),
                json!({"type": "clipboard_restore", "preservation_id": 41}),
            ),
            (
                json!({"clipboard_keep": 41}),
                json!({"type": "clipboard_keep", "preservation_id": 41}),
            ),
            (
                json!({"wait": {"until": {"window_exists": "7"}, "timeout_ms": 900}}),
                json!({"type": "wait", "timeout_ms": 900,
                       "predicate": {"type": "window_exists", "window_id": "7"}}),
            ),
            (
                json!({"capture_output": "DP-1"}),
                json!({"type": "capture", "source": {"type": "output", "output_id": "DP-1"}}),
            ),
            (
                json!({"capture_window": "7"}),
                json!({"type": "capture", "source": {"type": "window", "window_id": "7"}}),
            ),
        ]
    }

    /// Each condition an agent can send, beside the wire predicate it stands for.
    fn conditions() -> Vec<(Value, Value)> {
        vec![
            (
                json!({"frame_changed_from": 12}),
                json!({"type": "frame_changed", "from": 12}),
            ),
            (
                json!({"element_exists": "e"}),
                json!({"type": "element_exists", "element": "e"}),
            ),
            (
                json!({"element_state": {"element": "e", "state": "checked", "present": true}}),
                json!({"type": "element_state", "element": "e", "state": "checked",
                       "present": true}),
            ),
            (
                json!({"window_exists": "7"}),
                json!({"type": "window_exists", "window_id": "7"}),
            ),
            (
                json!({"window_focused": "7"}),
                json!({"type": "focused_window", "window_id": "7"}),
            ),
            (
                json!({"process_exited": 99}),
                json!({"type": "process_exited", "pid": 99}),
            ),
        ]
    }

    #[test]
    fn each_step_and_condition_is_one_of_the_wires() {
        let (sent_steps, actions): (Vec<_>, Vec<_>) = steps().into_iter().unzip();
        let (sent_conditions, predicates): (Vec<_>, Vec<_>) = conditions().into_iter().unzip();
        let arguments = json!({
            "observation_id": 5, "actions": sent_steps, "verification": sent_conditions
        });
        let request = ActArguments::read(arguments).unwrap().into_request();
        let wire: ActRequest = serde_json::from_value(json!({
            "observation_id": 5, "actions": actions, "verification": predicates
        }))
        .unwrap();
        assert_eq!(request, wire);
    }

    /// An action the schema did not list, or listed otherwise than it is read,
    /// is one an agent could only guess at.
    #[test]
    fn the_schema_lists_the_steps_and_conditions_that_are_read() {
        fn check(listed: schemars::Schema, sent: Vec<(Value, Value)>) {
            let listed = serde_json::to_value(listed).unwrap();
            let listed: BTreeSet<_> = listed["properties"].as_object().unwrap().keys().collect();
            let sent: Vec<_> = sent.into_iter().map(|(sent, _)| sent).collect();
            let sent: BTreeSet<_> = sent
                .iter()
                .flat_map(|sent| sent.as_object().unwrap().keys())
                .collect();
            assert_eq!(listed, sent);
        }
        check(schema::<Step>(), steps());
        check(schema::<Condition>(), conditions());
    }

    #[test]
    fn nothing_to_verify_need_not_be_said() {
        let read = ActArguments::read(json!({"observation_id": 5, "actions": []})).unwrap();
        assert!(read.verification.is_empty());
    }

    fn refusal(arguments: Value) -> String {
        ProtocolError::from(ActArguments::read(arguments).unwrap_err()).message
    }

    #[test]
    fn a_refusal_tells_of_each_step_that_is_wrong_and_what_it_takes() {
        let message = refusal(json!({
            "observation_id": 5,
            "actions": [
                {"click": {"position": {"x": 1, "y": 2}}},
                {"press_keys": ["Return"]},
                {"tap": {"x": 1, "y": 2}},
                {"click": {"x": 1, "y": 2, "button": "primary"}},
                {"click": {"x": 1}}
            ],
            "verification": [{"window_open": "7"}]
        }));
        for told in [
            "`actions[0].click.position`: unknown field `position`, expected one of `x`, `y`, `button`, `count`",
            "`actions[2]`: unknown variant `tap`, expected one of `click`, ",
            "`actions[3].click.button`: unknown variant `primary`, expected one of `left`, `right`",
            "`actions[4].click`: missing field `y`",
            "`verification[0]`: unknown variant `window_open`",
        ] {
            assert!(message.contains(told), "{told}: {message}");
        }
        assert!(!message.contains("actions[1]"), "{message}");
    }

    /// The shape `waldo act` takes is one an agent may have met in the docs. What
    /// it is told has to be enough to send the right one next.
    #[test]
    fn a_step_in_the_wires_shape_is_answered_with_the_steps_there_are() {
        let (steps, actions): (Vec<_>, Vec<_>) = steps().into_iter().unzip();
        let (conditions, predicates): (Vec<_>, Vec<_>) = conditions().into_iter().unzip();
        let names = |sent: &[Value]| -> Vec<String> {
            sent.iter()
                .flat_map(|sent| sent.as_object().unwrap().keys().cloned())
                .collect()
        };
        let message = refusal(json!({
            "observation_id": 5, "actions": [actions[0], actions[1]],
            "verification": [predicates[0]]
        }));
        assert!(
            message.contains("`actions[0]`, `actions[1]`: expected an object with one property"),
            "{message}"
        );
        assert!(message.contains("`verification[0]`: expected"), "{message}");
        for name in names(&steps).iter().chain(&names(&conditions)) {
            assert!(message.contains(&format!("`{name}`")), "{name}: {message}");
        }
        assert_eq!(message.matches("`move_pointer_along`").count(), 1);

        let message = refusal(json!({
            "observation_id": 5,
            "actions": [{"wait": {"until": predicates[3], "timeout_ms": 900}}]
        }));
        assert!(
            message.contains("`actions[0].wait.until`: expected an object with one property"),
            "{message}"
        );
        for name in names(&conditions) {
            assert!(message.contains(&format!("`{name}`")), "{name}: {message}");
        }
    }

    #[test]
    fn a_step_that_is_not_one_named_action_is_refused() {
        for step in [
            json!({"click": {"x": 1, "y": 2}, "press_keys": ["Return"]}),
            json!({}),
            json!("hunter2"),
            json!(null),
        ] {
            let message = refusal(json!({
                "observation_id": 5,
                "actions": [{"press_keys": ["Return"]}, step]
            }));
            assert!(
                message.contains("`actions[1]`: expected an object with one property"),
                "{message}"
            );
            assert!(!message.contains("actions[0]"), "{message}");
            assert!(!message.contains("hunter2"), "{message}");
        }
    }
}
