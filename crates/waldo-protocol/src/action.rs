use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    ElementHandle, LogicalDelta, LogicalPoint, ObservationId, SourceSelector, WindowId, WorkspaceId,
};

/// Longest timed pointer action or wait accepted in a batch.
pub const MAX_ACTION_DURATION_MS: u32 = 60_000;

/// Which button, whichever hand the pointer is set up for: `primary` is an
/// ordinary click and `secondary` opens a context menu.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PointerButton {
    Primary,
    Secondary,
    Middle,
    Back,
    Forward,
}

/// Whether to press the key or button, or let it up. One left pressed stays
/// down into later acts, until it is released or you stop driving the desktop.
/// You stop driving it with `stop`, or by leaving it unused, by default for
/// 30 seconds.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum InputState {
    Pressed,
    Released,
}

/// How to enter the text.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TextRoutePreference {
    /// Whichever of the others suits the field and the text. A line break or a
    /// tab goes in as a character, never as a key press.
    Automatic,
    /// Straight into the field, which has to list as editable text. ASCII only,
    /// and not after other input in the same act.
    Accessibility,
    /// By the clipboard, which is put back afterwards.
    ClipboardPaste,
    /// Key by key, for a program that must see the keys. A line break presses
    /// Return, which may send a message or submit a form, and a tab presses
    /// Tab. Accented letters reach only programs that compose them.
    VirtualKeyboard,
}

/// One form of the same content, such as its plain text or its HTML.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClipboardRepresentation {
    pub mime_type: String,
    pub data_base64: String,
}

/// What to do to the element. All but `focus` work in a window that does not
/// have focus, where the cited observation named it in
/// `accessibility_window`.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum AccessibilityOperation {
    /// Do one of the actions the element lists, such as `Click`.
    Invoke {
        /// Spelled as in the element's `actions`.
        action: String,
    },
    /// Replace everything the field holds. Fields in Chromium and Electron
    /// pages refuse it: focus the field there, select all and enter text.
    SetText { text: String },
    /// Set a slider, spin box or other element that has a `value`.
    SetValue { value: String },
    /// Give the element the keyboard focus. Its window must have focus already.
    Focus {},
    /// Choose an option, tab, tree item or row. In a browser or an Electron
    /// program this does what a click would, so it can also open the item. Use
    /// it there in place of invoking the option, which can clear one already
    /// chosen. An option that is not listed may be in a closed drop-down:
    /// open that and observe again.
    Select {},
}

/// What to do to the window.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum WindowOperation {
    /// Give it the keyboard focus, which also brings it into view.
    Focus {},
    /// Ask its program to close it, as its close button does. The program may
    /// ask about unsaved work first.
    Close {},
    MoveToWorkspace {
        workspace_id: WorkspaceId,
    },
    MoveToOutput {
        /// The output's `name` from a query.
        output: String,
    },
    /// Resize it, in logical pixels.
    SetSize {
        width: u32,
        height: u32,
    },
}

/// What to do to the workspace.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum WorkspaceOperation {
    /// Show it on its output.
    Focus {},
    MoveToOutput {
        /// The output's `name` from a query.
        output: String,
    },
}

/// A condition that Waldo can measure.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Predicate {
    /// The picture differs from an earlier one of the same source. The pointer
    /// and a blinking caret do not count.
    FrameChanged {
        /// One of your eight newest observations.
        from: ObservationId,
    },
    /// The element is still there. In `verification`, the cited observation
    /// must have listed elements.
    ElementExists {
        element: ElementHandle,
    },
    /// The element has a state, or lacks it where `present` is false. In
    /// `verification`, the cited observation must have listed elements.
    ElementState {
        element: ElementHandle,
        /// Spelled as in an element's `states`, such as `focused`.
        state: String,
        present: bool,
    },
    WindowExists {
        window_id: WindowId,
    },
    FocusedWindow {
        window_id: WindowId,
    },
    ProcessExited {
        /// The process you started, not a window's `pid`, which for an X11
        /// window is one process shared by all of them.
        pid: u32,
    },
}

/// One step of an act.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    PointerMoveAbsolute {
        position: LogicalPoint,
    },
    /// Move from where the pointer is. Needs a pointer action before it in the
    /// same act.
    PointerMoveRelative {
        delta: LogicalDelta,
    },
    /// Press or release a button where the pointer is. Needs a pointer action
    /// before it in the same act.
    PointerButton {
        button: PointerButton,
        state: InputState,
    },
    /// Move to a point and click whatever is there by then.
    PointerClick {
        position: LogicalPoint,
        button: PointerButton,
        /// 2 for a double click.
        #[schemars(range(min = 1))]
        count: u8,
    },
    /// Press at one point, move steadily to the other and release, all on one
    /// output.
    PointerDrag {
        from: LogicalPoint,
        to: LogicalPoint,
        button: PointerButton,
        #[schemars(range(max = MAX_ACTION_DURATION_MS))]
        duration_ms: u32,
    },
    /// Visit points at equal intervals over `duration_ms`. The pointer jumps
    /// from each to the next, so a smooth movement takes many points.
    PointerPath {
        points: Vec<LogicalPoint>,
        #[schemars(range(max = MAX_ACTION_DURATION_MS))]
        duration_ms: u32,
    },
    /// Turn the wheel over whatever the pointer is on. Needs a pointer action
    /// before it in the same act, such as a move to what is to scroll.
    Scroll {
        /// In logical pixels: positive `y` scrolls down, positive `x` right.
        delta: LogicalDelta,
    },
    /// Press or release one key in the focused window.
    Key {
        /// Named as in `key_chord`.
        key: String,
        state: InputState,
    },
    /// Press keys together in the focused window and release them.
    KeyChord {
        /// X keysym names, such as `Return`, `F5` or `a`, or `ctrl`, `shift`,
        /// `alt`, `altgr`, `super`, `enter`, `esc`, `backspace`, `tab`,
        /// `space`, `delete`, `up`, `down`, `left`, `right`, `home`, `end`,
        /// `pageup` or `pagedown`. In any letter case.
        keys: Vec<String>,
    },
    /// Enter text at the caret of the focused field, or over its selection. It
    /// may follow a click, `tab` or `ctrl` `a` in the same act: in a window that
    /// lists its elements, Waldo waits for the program to take that input, and
    /// enters nothing if it cannot tell where the text would go. Text for a
    /// window that the act itself opens goes in the next act.
    Text {
        text: String,
        route: TextRoutePreference,
    },
    /// Work an element directly, with no pointer. It works on one that is out
    /// of sight too, so check in the picture that it is the one you mean.
    Accessibility {
        element: ElementHandle,
        operation: AccessibilityOperation,
    },
    /// Read the desktop's clipboard. The receipt's `output` holds what was read,
    /// or the error names the types that are there.
    ClipboardRead {
        /// Such as `text/plain`.
        mime_type: String,
    },
    /// Put one thing on the desktop's clipboard. The user's own is on the live
    /// desktop: wrap changes to it in `clipboard_preserve` and
    /// `clipboard_restore`.
    ClipboardWrite {
        mime_type: String,
        data_base64: String,
    },
    /// Put one thing on the clipboard in several forms, for programs to pick
    /// from.
    ClipboardWriteOffer {
        representations: Vec<ClipboardRepresentation>,
    },
    /// Save what the clipboard holds. The receipt's `output` gives the
    /// `preservation_id`. What is still saved when you stop driving the desktop
    /// is put back then.
    ClipboardPreserve {},
    /// Put back what was saved.
    ClipboardRestore {
        preservation_id: crate::ClipboardPreservationId,
    },
    /// Forget what was saved, and leave the clipboard as it is.
    ClipboardKeep {
        preservation_id: crate::ClipboardPreservationId,
    },
    Window {
        window_id: WindowId,
        operation: WindowOperation,
    },
    Workspace {
        workspace_id: WorkspaceId,
        operation: WorkspaceOperation,
    },
    /// Hold the act until something is so, or fail it when the time is up.
    /// There is no need of one just to let the screen settle, as the picture is
    /// taken after that.
    Wait {
        predicate: Predicate,
        #[schemars(range(max = MAX_ACTION_DURATION_MS))]
        timeout_ms: u32,
    },
    /// Have the result picture this source in place of the one the cited
    /// observation shows.
    Capture {
        source: SourceSelector,
    },
}
