//! An act of the protocol, written as the MCP server's `act` tool takes it.
//!
//! The saved requests and the campaigns' replays hold the protocol's documents,
//! for `waldo act`. The tool takes a shape of its own, so one that is to go
//! through it as well is put in that shape here.

use serde_json::{Value, json};
use waldo_protocol::{
    AccessibilityOperation, ActRequest, Action, ElementHandle, InputState, PointerButton,
    Predicate, SourceSelector, WindowId, WindowOperation, WorkspaceId, WorkspaceOperation,
};

/// The arguments of an `act` call that asks for what `request` does. Fails on a
/// capture of a region, which the tool does not offer.
pub fn act_tool_arguments(request: &ActRequest) -> Result<Value, &'static str> {
    Ok(json!({
        "observation_id": request.observation_id,
        "actions": request.actions.iter().map(step).collect::<Result<Vec<_>, _>>()?,
        "verification": request.verification.iter().map(condition).collect::<Vec<_>>(),
    }))
}

fn step(action: &Action) -> Result<Value, &'static str> {
    Ok(match action {
        Action::PointerMoveAbsolute { position } => json!({"move_pointer": position}),
        Action::PointerMoveRelative { delta } => json!({"move_pointer_by": delta}),
        Action::PointerButton { button, state } => match state {
            InputState::Pressed => json!({"button_down": named(*button)}),
            InputState::Released => json!({"button_up": named(*button)}),
        },
        Action::PointerClick {
            position,
            button,
            count,
        } => json!({"click": {
            "x": position.x, "y": position.y, "button": named(*button), "count": count
        }}),
        Action::PointerDrag {
            from,
            to,
            button,
            duration_ms,
        } => json!({"drag": {
            "from": from, "to": to, "button": named(*button), "duration_ms": duration_ms
        }}),
        Action::PointerPath {
            points,
            duration_ms,
        } => json!({"move_pointer_along": {"points": points, "duration_ms": duration_ms}}),
        Action::Scroll { delta } => json!({"scroll": {"dx": delta.x, "dy": delta.y}}),
        Action::Key { key, state } => match state {
            InputState::Pressed => json!({"key_down": key}),
            InputState::Released => json!({"key_up": key}),
        },
        Action::KeyChord { keys } => json!({"press_keys": keys}),
        Action::Text { text, route } => json!({"enter_text": {"text": text, "route": route}}),
        Action::Accessibility { element, operation } => on_element(element, operation),
        Action::ClipboardRead { mime_type } => json!({"clipboard_read": mime_type}),
        Action::ClipboardWrite {
            mime_type,
            data_base64,
        } => json!({"clipboard_write": [{"mime_type": mime_type, "data_base64": data_base64}]}),
        Action::ClipboardWriteOffer { representations } => {
            json!({"clipboard_write": representations})
        }
        Action::ClipboardPreserve {} => json!({"clipboard_preserve": {}}),
        Action::ClipboardRestore { preservation_id } => {
            json!({"clipboard_restore": preservation_id})
        }
        Action::ClipboardKeep { preservation_id } => json!({"clipboard_keep": preservation_id}),
        Action::Window {
            window_id,
            operation,
        } => on_window(window_id, operation),
        Action::Workspace {
            workspace_id,
            operation,
        } => on_workspace(*workspace_id, operation),
        Action::Wait {
            predicate,
            timeout_ms,
        } => json!({"wait": {"until": condition(predicate), "timeout_ms": timeout_ms}}),
        Action::Capture { source } => match source {
            SourceSelector::Output { output_id } => json!({"capture_output": output_id}),
            SourceSelector::Window { window_id } => json!({"capture_window": window_id}),
            SourceSelector::Region { .. } => {
                return Err("the act tool captures no region");
            }
        },
    })
}

fn on_element(element: &ElementHandle, operation: &AccessibilityOperation) -> Value {
    match operation {
        AccessibilityOperation::Invoke { action } => {
            json!({"invoke_element": {"element": element, "action": action}})
        }
        AccessibilityOperation::SetText { text } => {
            json!({"set_element_text": {"element": element, "text": text}})
        }
        AccessibilityOperation::SetValue { value } => {
            json!({"set_element_value": {"element": element, "value": value}})
        }
        AccessibilityOperation::Focus {} => json!({"focus_element": element}),
        AccessibilityOperation::Select {} => json!({"select_element": element}),
    }
}

fn on_window(window_id: &WindowId, operation: &WindowOperation) -> Value {
    match operation {
        WindowOperation::Focus {} => json!({"focus_window": window_id}),
        WindowOperation::Close {} => json!({"close_window": window_id}),
        WindowOperation::SetSize { width, height } => json!({"resize_window": {
            "window_id": window_id, "width": width, "height": height
        }}),
        WindowOperation::MoveToWorkspace { workspace_id } => json!({"move_window_to_workspace": {
            "window_id": window_id, "workspace_id": workspace_id
        }}),
        WindowOperation::MoveToOutput { output } => {
            json!({"move_window_to_output": {"window_id": window_id, "output": output}})
        }
    }
}

fn on_workspace(workspace_id: WorkspaceId, operation: &WorkspaceOperation) -> Value {
    match operation {
        WorkspaceOperation::Focus {} => json!({"focus_workspace": workspace_id}),
        WorkspaceOperation::MoveToOutput { output } => json!({"move_workspace_to_output": {
            "workspace_id": workspace_id, "output": output
        }}),
    }
}

fn condition(predicate: &Predicate) -> Value {
    match predicate {
        Predicate::FrameChanged { from } => json!({"frame_changed_from": from}),
        Predicate::ElementExists { element } => json!({"element_exists": element}),
        Predicate::ElementState {
            element,
            state,
            present,
        } => json!({"element_state": {"element": element, "state": state, "present": present}}),
        Predicate::WindowExists { window_id } => json!({"window_exists": window_id}),
        Predicate::FocusedWindow { window_id } => json!({"window_focused": window_id}),
        Predicate::ProcessExited { pid } => json!({"process_exited": pid}),
    }
}

fn named(button: PointerButton) -> Value {
    match button {
        PointerButton::Primary => json!("left"),
        PointerButton::Secondary => json!("right"),
        PointerButton::Middle | PointerButton::Back | PointerButton::Forward => json!(button),
    }
}
