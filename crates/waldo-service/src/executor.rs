use std::{
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use waldo_accessibility::{AccessibilityBackend, PasteReadback};
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_clipboard::ClipboardExecutor;
use waldo_controller::ExecutionToken;
use waldo_endpoints::DesktopEndpoints;
use waldo_niri::{NiriActionExecutor, SessionInspector};
use waldo_protocol::{
    Action, ActionRoute, ElementHandle, ErrorCode, ProtocolError, TextRoutePreference, WindowState,
};
use waldo_virtual_keyboard::{ActiveLayoutSource, KeyboardUnavailable, VirtualKeyboardExecutor};
use waldo_virtual_pointer::VirtualPointerExecutor;

pub(crate) trait PasteClipboard: ActionExecutor {
    type Snapshot;
    fn snapshot(&self) -> Result<Self::Snapshot, ProtocolError>;
    fn offer_paste_text(&self, text: &str) -> Result<(), ActionExecutionFailure>;
    fn temporary_paste_transferred(&self) -> Result<bool, ProtocolError>;
    fn restore_temporary(&self, snapshot: Self::Snapshot) -> Result<(), ProtocolError>;
    fn clipboard_limitation(&self) -> Option<String>;
}

impl PasteClipboard for ClipboardExecutor {
    fn clipboard_limitation(&self) -> Option<String> {
        self.limitation()
    }
    type Snapshot = waldo_clipboard::ClipboardSnapshot;
    fn snapshot(&self) -> Result<Self::Snapshot, ProtocolError> {
        self.snapshot()
    }
    fn offer_paste_text(&self, text: &str) -> Result<(), ActionExecutionFailure> {
        self.offer_paste_text(text)
    }
    fn temporary_paste_transferred(&self) -> Result<bool, ProtocolError> {
        self.temporary_paste_transferred()
    }
    fn restore_temporary(&self, snapshot: Self::Snapshot) -> Result<(), ProtocolError> {
        self.restore_temporary(snapshot)
    }
}

pub(crate) trait PasteKeyboard: ActionExecutor + Sized {
    fn initialise(
        endpoints: DesktopEndpoints,
        active_layout: ActiveLayoutSource,
    ) -> Result<Self, KeyboardUnavailable>;
}

impl PasteKeyboard for VirtualKeyboardExecutor {
    fn initialise(
        endpoints: DesktopEndpoints,
        active_layout: ActiveLayoutSource,
    ) -> Result<Self, KeyboardUnavailable> {
        Self::initialise(endpoints, active_layout)
    }
}

/// Routes each action to the backend for its desktop and action type.
pub(crate) struct DesktopActionExecutor<C = ClipboardExecutor, K = VirtualKeyboardExecutor> {
    endpoints: DesktopEndpoints,
    niri: NiriActionExecutor,
    /// Says which window has focus when text entry runs.
    inspector: Arc<dyn SessionInspector>,
    /// The pointer, or why it failed to initialise.
    pointer: Result<VirtualPointerExecutor, ProtocolError>,
    /// The keyboard, or why there is none. A retryable failure (Niri not
    /// answering at start-up, say) is retried on the next use, so a
    /// transient fault at daemon start does not disable the route for the
    /// daemon's life.
    keyboard: Mutex<Result<K, KeyboardUnavailable>>,
    active_layout: ActiveLayoutSource,
    /// The clipboard, or why it failed to initialise.
    clipboard: Result<C, ProtocolError>,
    paste_chord: Vec<String>,
    accessibility: Option<Arc<AccessibilityBackend>>,
}

impl DesktopActionExecutor {
    pub(crate) fn initialise(
        endpoints: &DesktopEndpoints,
        inspector: Arc<dyn SessionInspector>,
        accessibility: Option<Arc<AccessibilityBackend>>,
        active_layout: ActiveLayoutSource,
        settings: &waldo_settings::Settings,
    ) -> Result<Self, waldo_settings::SettingsError> {
        Self::with_backends(
            endpoints.clone(),
            inspector,
            accessibility,
            Arc::clone(&active_layout),
            settings,
            VirtualPointerExecutor::initialise(endpoints.clone()),
            VirtualKeyboardExecutor::initialise(endpoints.clone(), active_layout),
            ClipboardExecutor::initialise(endpoints),
        )
    }
}

impl<C: PasteClipboard, K: PasteKeyboard> DesktopActionExecutor<C, K> {
    #[allow(clippy::too_many_arguments)]
    fn with_backends(
        endpoints: DesktopEndpoints,
        inspector: Arc<dyn SessionInspector>,
        accessibility: Option<Arc<AccessibilityBackend>>,
        active_layout: ActiveLayoutSource,
        settings: &waldo_settings::Settings,
        pointer: Result<VirtualPointerExecutor, ProtocolError>,
        keyboard: Result<K, KeyboardUnavailable>,
        clipboard: Result<C, ProtocolError>,
    ) -> Result<Self, waldo_settings::SettingsError> {
        Ok(Self {
            niri: NiriActionExecutor::new(endpoints.clone()),
            endpoints,
            inspector,
            pointer,
            keyboard: Mutex::new(keyboard),
            active_layout,
            paste_chord: settings.clipboard_paste_chord()?,
            clipboard,
            accessibility,
        })
    }

    /// Runs `operation` on the keyboard, first retrying initialisation when
    /// the recorded failure said a retry could succeed.
    fn with_keyboard<T>(&self, operation: impl FnOnce(&K) -> T) -> Result<T, KeyboardUnavailable> {
        let mut keyboard = self
            .keyboard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Err(unavailable) = &*keyboard
            && unavailable.error.retryable
        {
            *keyboard = K::initialise(self.endpoints.clone(), Arc::clone(&self.active_layout));
        }
        keyboard.as_ref().map(operation).map_err(Clone::clone)
    }

    fn keyboard_limitation(&self) -> Option<String> {
        self.with_keyboard(|_| ())
            .err()
            .map(|unavailable| unavailable.limitation)
    }

    fn keyboard_execute(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.with_keyboard(|keyboard| keyboard.execute(action, cancellation))
            .map_err(|unavailable| {
                ActionExecutionFailure::not_executed(ProtocolError {
                    retryable: unavailable.error.retryable,
                    ..ProtocolError::unsupported_capability(format!(
                        "Wayland virtual-keyboard backend is unavailable: {}",
                        unavailable.limitation
                    ))
                })
            })?
    }

    fn execute_text(
        &self,
        text: &str,
        route: TextRoutePreference,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        match route {
            TextRoutePreference::VirtualKeyboard => self.virtual_keyboard_text(text, cancellation),
            TextRoutePreference::Accessibility => {
                self.accessibility_text(&self.text_focus(cancellation)?, text, cancellation)
            }
            TextRoutePreference::ClipboardPaste => {
                let focus = self.text_focus(cancellation)?;
                let readback = self.paste_readback(&focus, text)?;
                self.clipboard_paste(text, &focus, readback, cancellation)
            }
            TextRoutePreference::Automatic => {
                let focus = self.text_focus(cancellation)?;
                automatic_text(
                    || self.accessibility_text(&focus, text, cancellation),
                    || self.paste_readback(&focus, text),
                    |readback| matches!(readback, PasteReadback::Expected(_)),
                    |readback| self.clipboard_paste(text, &focus, readback, cancellation),
                    || self.virtual_keyboard_text(text, cancellation),
                )
            }
        }
    }

    /// The window Niri has focused now, if any.
    fn focused_window(&self) -> Result<Option<WindowState>, ActionExecutionFailure> {
        let snapshot = self.inspector.inspect(true).map_err(|error| {
            ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                format!("could not inspect Niri for the focused window before text entry: {error}"),
                true,
            ))
        })?;
        Ok(snapshot.focused_window.and_then(|focused| {
            snapshot
                .windows
                .into_iter()
                .find(|window| window.id == focused)
        }))
    }

    /// Where text entry lands, read as the action runs. A cancellation
    /// during the search for the focused element ends the action with
    /// nothing entered.
    fn text_focus(
        &self,
        cancellation: &ExecutionToken,
    ) -> Result<TextFocus, ActionExecutionFailure> {
        let window = self.focused_window()?;
        let element = match (&self.accessibility, &window) {
            (None, _) => Err("this desktop has no accessibility backend".to_owned()),
            (Some(_), None) => Err("no window has focus".to_owned()),
            (Some(accessibility), Some(window)) => {
                match accessibility.focused_element(window, cancellation) {
                    Ok(found) => found,
                    Err(error) if error.code == ErrorCode::Cancelled => {
                        return Err(ActionExecutionFailure::not_executed(error));
                    }
                    Err(error) => Err(format!(
                        "the focused element could not be found: {}",
                        error.message
                    )),
                }
            }
        };
        Ok(TextFocus { window, element })
    }

    fn accessibility_text(
        &self,
        focus: &TextFocus,
        text: &str,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let accessibility = self.accessibility.as_ref().ok_or_else(|| {
            ActionExecutionFailure::not_executed(ProtocolError::unsupported_capability(
                "AT-SPI text entry is unavailable",
            ))
        })?;
        let element = focus.element.as_ref().map_err(|reason| {
            ActionExecutionFailure::not_executed(ProtocolError {
                retryable: true,
                ..ProtocolError::unsupported_capability(reason.clone())
            })
        })?;
        if cancellation.is_cancelled() {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::cancelled("text entry was cancelled before AT-SPI dispatch"),
            ));
        }
        tokio::runtime::Handle::current().block_on(accessibility.enter_focused_text(element, text))
    }

    fn virtual_keyboard_text(
        &self,
        text: &str,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.keyboard_execute(
            &Action::Text {
                text: text.to_owned(),
                route: TextRoutePreference::VirtualKeyboard,
            },
            cancellation,
        )
    }

    /// What reading the focused field back can show of a paste of `text`;
    /// a refusal, with nothing sent, where focus is seen to have left the
    /// field, or where the field found does not answer in time to show that
    /// it still has focus.
    fn paste_readback(
        &self,
        focus: &TextFocus,
        text: &str,
    ) -> Result<PasteReadback, ActionExecutionFailure> {
        let (Some(accessibility), Ok(element)) = (&self.accessibility, &focus.element) else {
            let reason = focus.element.as_ref().err().cloned();
            return Ok(PasteReadback::Unavailable(reason.unwrap_or_else(|| {
                "this desktop has no accessibility backend".to_owned()
            })));
        };
        tokio::runtime::Handle::current()
            .block_on(async {
                tokio::time::timeout(
                    PASTE_READBACK_TIMEOUT,
                    accessibility.prepare_paste(element, text),
                )
                .await
            })
            .unwrap_or_else(|_| {
                Err(ProtocolError {
                    code: ErrorCode::StaleAccessibilityTarget,
                    message: "the focused field did not answer in time to show it still had focus; nothing was pasted".to_owned(),
                    retryable: true,
                })
            })
            .map_err(ActionExecutionFailure::not_executed)
    }

    /// Refuses the paste before the clipboard is replaced where focus is
    /// seen to have moved since `focus` was read, to another window or off
    /// the field the readback was prepared for, and where whether that
    /// field still has focus can no longer be read.
    fn require_focus_held(
        &self,
        focus: &TextFocus,
        readback: &PasteReadback,
    ) -> Result<(), ActionExecutionFailure> {
        let window = |window: &Option<WindowState>| window.as_ref().map(|window| window.id.clone());
        if window(&self.focused_window()?) != window(&focus.window) {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::focus_changed(
                    "focus moved to another window before the paste; nothing was pasted",
                ),
            ));
        }
        if let PasteReadback::Expected(evidence) = readback {
            let held = tokio::runtime::Handle::current().block_on(async {
                tokio::time::timeout(PASTE_READBACK_TIMEOUT, evidence.focus_held())
                    .await
                    .ok()
                    .flatten()
            });
            match held {
                Some(true) => {}
                Some(false) => {
                    return Err(ActionExecutionFailure::not_executed(
                        ProtocolError::focus_changed(
                            "the focused field lost focus before the paste; nothing was pasted",
                        ),
                    ));
                }
                None => {
                    return Err(ActionExecutionFailure::not_executed(ProtocolError {
                        code: ErrorCode::StaleAccessibilityTarget,
                        message: "whether the focused field still had focus could not be read before the paste; nothing was pasted".to_owned(),
                        retryable: true,
                    }));
                }
            }
        }
        Ok(())
    }

    fn clipboard_paste(
        &self,
        text: &str,
        focus: &TextFocus,
        readback: PasteReadback,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let clipboard = self
            .clipboard
            .as_ref()
            .map_err(|error| unavailable_backend("clipboard", error))?;
        self.with_keyboard(|_| ()).map_err(|unavailable| {
            ActionExecutionFailure::not_executed(ProtocolError::unsupported_capability(format!(
                "clipboard paste needs the virtual keyboard: {}",
                unavailable.limitation
            )))
        })?;
        let snapshot = clipboard
            .snapshot()
            .map_err(ActionExecutionFailure::not_executed)?;
        self.require_focus_held(focus, &readback)?;
        // Checked after the focus check, which can take a while, so a Stop
        // during it leaves the clipboard as it was.
        if cancellation.is_cancelled() {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::cancelled("clipboard paste was cancelled before publication"),
            ));
        }
        if let Err(failure) = clipboard.offer_paste_text(text) {
            return restore_after_failure(clipboard, snapshot, failure);
        }
        let key_result = self.keyboard_execute(
            &Action::KeyChord {
                keys: self.paste_chord.clone(),
            },
            cancellation,
        );
        if let Err(failure) = key_result {
            return restore_after_failure(clipboard, snapshot, failure);
        }

        if let Err(error) = wait_for_paste(clipboard, &readback, cancellation) {
            let failure = ActionExecutionFailure::indeterminate(ActionRoute::ClipboardPaste, error);
            return restore_after_failure(clipboard, snapshot, failure);
        }
        clipboard.restore_temporary(snapshot).map_err(|error| {
            ActionExecutionFailure::indeterminate(ActionRoute::ClipboardPaste, error)
        })?;
        Ok(ActionRoute::ClipboardPaste.into())
    }
}

/// Where text entry lands: the window Niri has focused and, where
/// accessibility finds one, the element in it that has focus, or why none
/// was found. Both are read when the text action runs, never taken from an
/// earlier observation.
struct TextFocus {
    window: Option<WindowState>,
    element: Result<ElementHandle, String>,
}

const PASTE_DEADLINE: Duration = Duration::from_secs(1);
const PASTE_READBACK_TIMEOUT: Duration = Duration::from_millis(200);

fn wait_for_paste(
    clipboard: &impl PasteClipboard,
    readback: &PasteReadback,
    cancellation: &ExecutionToken,
) -> Result<(), ProtocolError> {
    let deadline = Instant::now() + PASTE_DEADLINE;
    loop {
        if cancellation.is_cancelled() {
            return Err(ProtocolError::cancelled(
                "clipboard paste was cancelled after key dispatch",
            ));
        }
        let transferred = clipboard.temporary_paste_transferred()?;
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            let message = match (transferred, readback) {
                (false, _) => {
                    "no consumer received the temporary text before the paste deadline".to_owned()
                }
                (true, PasteReadback::Unavailable(reason)) => format!(
                    "could not verify clipboard paste because the focused text was unavailable for readback: {reason}"
                ),
                (true, PasteReadback::Expected(_)) => {
                    "could not confirm the expected text in the focused field before the paste deadline".to_owned()
                }
            };
            return Err(ProtocolError::backend_failure(message, false));
        }
        if transferred && let PasteReadback::Expected(evidence) = readback {
            let verified = tokio::runtime::Handle::current().block_on(async {
                tokio::time::timeout(remaining.min(PASTE_READBACK_TIMEOUT), evidence.confirmed())
                    .await
                    .unwrap_or(false)
            });
            if verified && !cancellation.is_cancelled() {
                return Ok(());
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Enters text by the semantic route where the focused element takes it.
/// Otherwise it pastes where reading the field back can show the paste
/// arriving, and types with the keyboard where it cannot, each falling back
/// to the other only on a refusal that lets it. A paste refused while its
/// readback is prepared ends the action there.
fn automatic_text<R>(
    accessibility: impl FnOnce() -> Result<ActionExecution, ActionExecutionFailure>,
    paste_readback: impl FnOnce() -> Result<R, ActionExecutionFailure>,
    confirmable: impl FnOnce(&R) -> bool,
    clipboard: impl FnOnce(R) -> Result<ActionExecution, ActionExecutionFailure>,
    virtual_keyboard: impl FnOnce() -> Result<ActionExecution, ActionExecutionFailure>,
) -> Result<ActionExecution, ActionExecutionFailure> {
    match accessibility() {
        Err(failure) if may_fall_through(&failure) => {}
        result => return result,
    }
    let readback = paste_readback()?;
    if confirmable(&readback) {
        match clipboard(readback) {
            Err(failure) if may_fall_through(&failure) => virtual_keyboard(),
            result => result,
        }
    } else {
        match virtual_keyboard() {
            Err(failure) if may_fall_through(&failure) => clipboard(readback),
            result => result,
        }
    }
}

/// Whether `automatic` may try another route after this one failed: only
/// where the route sent nothing because it could not run. A route that
/// refused because focus moved, its target went stale or focus could not
/// be checked, or because the batch was cancelled, leaves the next route
/// no better placed, so the refusal is the answer.
fn may_fall_through(failure: &ActionExecutionFailure) -> bool {
    matches!(
        failure,
        ActionExecutionFailure::NotExecuted { error } if !matches!(
            error.code,
            ErrorCode::FocusChanged | ErrorCode::StaleAccessibilityTarget | ErrorCode::Cancelled
        )
    )
}

impl<C: PasteClipboard, K: PasteKeyboard> ActionExecutor for DesktopActionExecutor<C, K> {
    fn execute(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        match action {
            Action::PointerMoveAbsolute { .. }
            | Action::PointerMoveRelative { .. }
            | Action::PointerButton { .. }
            | Action::PointerClick { .. }
            | Action::PointerDrag { .. }
            | Action::PointerPath { .. }
            | Action::Scroll { .. } => self
                .pointer
                .as_ref()
                .map_err(|error| unavailable_backend("virtual-pointer", error))?
                .execute(action, cancellation),
            Action::Key { .. } | Action::KeyChord { .. } => {
                self.keyboard_execute(action, cancellation)
            }
            Action::Text { text, route } => self.execute_text(text, *route, cancellation),
            Action::ClipboardRead { .. }
            | Action::ClipboardWrite { .. }
            | Action::ClipboardWriteOffer { .. }
            | Action::ClipboardPreserve {}
            | Action::ClipboardRestore { .. }
            | Action::ClipboardKeep { .. } => self
                .clipboard
                .as_ref()
                .map_err(|error| unavailable_backend("clipboard", error))?
                .execute(action, cancellation),
            Action::Accessibility { .. } => self
                .accessibility
                .as_ref()
                .ok_or_else(|| {
                    ActionExecutionFailure::not_executed(ProtocolError {
                        retryable: true,
                        ..ProtocolError::unsupported_capability("AT-SPI backend is unavailable")
                    })
                })?
                .execute(action, cancellation),
            _ => self.niri.execute(action, cancellation),
        }
    }

    fn supports(&self, route: ActionRoute) -> bool {
        match route {
            ActionRoute::VirtualPointer => self
                .pointer
                .as_ref()
                .is_ok_and(|pointer| pointer.supports(route)),
            ActionRoute::VirtualKeyboard => self
                .with_keyboard(|keyboard| keyboard.supports(route))
                .unwrap_or(false),
            ActionRoute::Clipboard => self
                .clipboard
                .as_ref()
                .is_ok_and(|clipboard| clipboard.supports(route)),
            _ => false,
        }
    }

    fn limitation(&self, route: ActionRoute) -> Option<String> {
        match route {
            ActionRoute::VirtualPointer => self
                .pointer
                .as_ref()
                .err()
                .map(|error| initialisation_failed("virtual-pointer", error)),
            ActionRoute::VirtualKeyboard => self.keyboard_limitation(),
            ActionRoute::Clipboard => match &self.clipboard {
                Ok(clipboard) => clipboard.clipboard_limitation(),
                Err(error) => Some(initialisation_failed("clipboard", error)),
            },
            _ => None,
        }
    }

    fn caveat(&self, route: ActionRoute) -> Option<String> {
        self.clipboard
            .as_ref()
            .ok()
            .and_then(|clipboard| clipboard.caveat(route))
    }

    fn release_all(&self) -> Option<String> {
        let pointer = self
            .pointer
            .as_ref()
            .ok()
            .and_then(|pointer| pointer.release_all());
        let keyboard = self
            .keyboard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .ok()
            .and_then(|keyboard| keyboard.release_all());
        let clipboard = self
            .clipboard
            .as_ref()
            .ok()
            .and_then(|clipboard| clipboard.release_all());
        combined_limitation([pointer, keyboard, clipboard])
    }
}

/// Every backend releases on its own, so one limitation carries each
/// backend's report rather than the last one's only.
fn combined_limitation(limitations: impl IntoIterator<Item = Option<String>>) -> Option<String> {
    let limitations: Vec<String> = limitations.into_iter().flatten().collect();
    (!limitations.is_empty()).then(|| limitations.join("; "))
}

fn initialisation_failed(backend: &str, error: &ProtocolError) -> String {
    format!(
        "Wayland {backend} backend initialisation failed: {}",
        error.message
    )
}

/// A backend that failed to initialise stays unavailable until `waldod`
/// restarts, so repeating the action cannot succeed.
fn unavailable_backend(backend: &str, error: &ProtocolError) -> ActionExecutionFailure {
    ActionExecutionFailure::not_executed(ProtocolError::unsupported_capability(
        initialisation_failed(backend, error),
    ))
}

fn as_clipboard_paste_failure(failure: ActionExecutionFailure) -> ActionExecutionFailure {
    match failure {
        ActionExecutionFailure::NotExecuted { error } => {
            ActionExecutionFailure::NotExecuted { error }
        }
        ActionExecutionFailure::Indeterminate { error, .. } => {
            ActionExecutionFailure::indeterminate(ActionRoute::ClipboardPaste, error)
        }
    }
}

/// Restores the operator's clipboard after a failed paste. When restoration
/// fails too, the clipboard has been mutated, so the result is indeterminate,
/// but it keeps the paste failure's code and message ahead of the restoration
/// failure so the caller can still tell what happened to the text.
fn restore_after_failure<C: PasteClipboard>(
    clipboard: &C,
    snapshot: C::Snapshot,
    failure: ActionExecutionFailure,
) -> Result<ActionExecution, ActionExecutionFailure> {
    let failure = as_clipboard_paste_failure(failure);
    match clipboard.restore_temporary(snapshot) {
        Ok(()) => Err(failure),
        Err(restoration) => {
            let original = failure.error();
            Err(ActionExecutionFailure::indeterminate(
                ActionRoute::ClipboardPaste,
                ProtocolError {
                    code: original.code,
                    message: format!(
                        "{}; restoring the clipboard afterwards also failed: {}",
                        original.message, restoration.message
                    ),
                    retryable: false,
                },
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        cell::Cell,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    use waldo_action::{ActionExecution, ActionExecutionFailure};
    use waldo_protocol::{ActionRoute, ErrorCode, ProtocolError};

    use super::automatic_text;

    #[derive(Default)]
    struct TestClipboard {
        restore_failure: Option<ProtocolError>,
        release_limitation: Option<String>,
        offered: AtomicBool,
    }

    impl waldo_action::ActionExecutor for TestClipboard {
        fn execute(
            &self,
            _: &waldo_protocol::Action,
            _: &waldo_controller::ExecutionToken,
        ) -> Result<ActionExecution, ActionExecutionFailure> {
            panic!("clipboard paste must use its transport operations")
        }

        fn release_all(&self) -> Option<String> {
            self.release_limitation.clone()
        }
    }

    impl super::PasteClipboard for TestClipboard {
        type Snapshot = ();
        fn snapshot(&self) -> Result<(), ProtocolError> {
            Ok(())
        }
        fn offer_paste_text(&self, _: &str) -> Result<(), ActionExecutionFailure> {
            self.offered.store(true, Ordering::Relaxed);
            Ok(())
        }
        fn temporary_paste_transferred(&self) -> Result<bool, ProtocolError> {
            Ok(true)
        }
        fn restore_temporary(&self, _: ()) -> Result<(), ProtocolError> {
            self.restore_failure.clone().map_or(Ok(()), Err)
        }
        fn clipboard_limitation(&self) -> Option<String> {
            None
        }
    }

    struct TestKeyboard {
        observed: std::sync::Arc<std::sync::Mutex<Vec<waldo_protocol::Action>>>,
        refusal: Option<ActionExecutionFailure>,
        release_limitation: Option<String>,
    }

    impl waldo_action::ActionExecutor for TestKeyboard {
        fn execute(
            &self,
            action: &waldo_protocol::Action,
            _: &waldo_controller::ExecutionToken,
        ) -> Result<ActionExecution, ActionExecutionFailure> {
            self.observed.lock().unwrap().push(action.clone());
            match &self.refusal {
                Some(refusal) => Err(refusal.clone()),
                None => Ok(ActionRoute::VirtualKeyboard.into()),
            }
        }

        fn release_all(&self) -> Option<String> {
            self.release_limitation.clone()
        }
    }

    impl super::PasteKeyboard for TestKeyboard {
        fn initialise(
            _: waldo_endpoints::DesktopEndpoints,
            _: waldo_virtual_keyboard::ActiveLayoutSource,
        ) -> Result<Self, waldo_virtual_keyboard::KeyboardUnavailable> {
            panic!("the injected keyboard is already available")
        }
    }

    #[test]
    fn configured_paste_chord_reaches_keyboard_and_refusal_propagates() {
        use waldo_action::ActionExecutor;
        let settings = waldo_settings::Settings::from_sources(
            Some((
                std::path::Path::new("settings"),
                "WALDO_CLIPBOARD_PASTE_CHORD=ctrl+v",
            )),
            [("WALDO_CLIPBOARD_PASTE_CHORD".into(), "shift+Insert".into())],
            None,
        )
        .unwrap();
        let mut controller = waldo_controller::Controller::new(std::time::Duration::from_secs(30));
        let connection = controller.connect();
        let authority = controller
            .begin_execution(
                controller.live_desktop(),
                connection,
                std::time::Duration::ZERO,
            )
            .unwrap();
        let refusal = ActionExecutionFailure::not_executed(ProtocolError::unsupported_capability(
            "key Insert is absent from active layout",
        ));
        for failure in [None, Some(refusal.clone())] {
            let observed = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let executor = super::DesktopActionExecutor::with_backends(
                waldo_endpoints::DesktopEndpoints::from_process_environment(),
                focused_on("17"),
                None,
                std::sync::Arc::new(|| panic!("the injected keyboard needs no layout discovery")),
                &settings,
                Err(ProtocolError::backend_failure(
                    "the paste test needs no pointer",
                    false,
                )),
                Ok(TestKeyboard {
                    observed: observed.clone(),
                    refusal: failure.clone(),
                    release_limitation: None,
                }),
                Ok(TestClipboard::default()),
            )
            .unwrap();
            let result = executor.execute(
                &waldo_protocol::Action::Text {
                    text: "paste me".into(),
                    route: waldo_protocol::TextRoutePreference::ClipboardPaste,
                },
                authority.cancellation(),
            );
            assert_eq!(
                *observed.lock().unwrap(),
                vec![waldo_protocol::Action::KeyChord {
                    keys: vec!["shift".into(), "Insert".into()]
                }]
            );
            if let Some(error) = failure {
                assert_eq!(result, Err(error));
            } else {
                let Err(ActionExecutionFailure::Indeterminate { route, error }) = result else {
                    panic!("a transfer without readback cannot verify paste: {result:?}");
                };
                assert_eq!(route, ActionRoute::ClipboardPaste);
                assert!(error.message.contains("unavailable for readback"));
                // Without an accessibility backend there is nothing to read,
                // and the receipt says so.
                assert!(
                    error.message.contains("no accessibility backend"),
                    "{error:?}"
                );
                assert!(!error.retryable);
            }
        }
    }

    #[test]
    fn a_failed_restoration_keeps_the_paste_failure_it_followed() {
        use waldo_action::ActionExecutor;
        let settings = waldo_settings::Settings::from_sources(
            None,
            std::iter::empty::<(std::ffi::OsString, std::ffi::OsString)>(),
            None,
        )
        .unwrap();
        let mut controller = waldo_controller::Controller::new(std::time::Duration::from_secs(30));
        let connection = controller.connect();
        let authority = controller
            .begin_execution(
                controller.live_desktop(),
                connection,
                std::time::Duration::ZERO,
            )
            .unwrap();
        let executor = super::DesktopActionExecutor::with_backends(
            waldo_endpoints::DesktopEndpoints::from_process_environment(),
            focused_on("17"),
            None,
            std::sync::Arc::new(|| panic!("the injected keyboard needs no layout discovery")),
            &settings,
            Err(ProtocolError::backend_failure(
                "the paste test needs no pointer",
                false,
            )),
            Ok(TestKeyboard {
                observed: Default::default(),
                refusal: Some(ActionExecutionFailure::not_executed(
                    ProtocolError::unsupported_capability(
                        "key Insert is absent from active layout",
                    ),
                )),
                release_limitation: None,
            }),
            Ok(TestClipboard {
                restore_failure: Some(ProtocolError::backend_failure(
                    "selection owner vanished",
                    true,
                )),
                ..TestClipboard::default()
            }),
        )
        .unwrap();

        let result = executor.execute(
            &waldo_protocol::Action::Text {
                text: "paste me".into(),
                route: waldo_protocol::TextRoutePreference::ClipboardPaste,
            },
            authority.cancellation(),
        );

        let Err(ActionExecutionFailure::Indeterminate { route, error }) = result else {
            panic!("an unrestored clipboard must make the paste indeterminate: {result:?}")
        };
        assert_eq!(route, ActionRoute::ClipboardPaste);
        assert_eq!(error.code, ErrorCode::UnsupportedCapability);
        assert!(error.message.contains("absent from active layout"));
        assert!(error.message.contains("selection owner vanished"));
    }

    #[test]
    fn release_reports_every_backend_that_could_not_release() {
        use waldo_action::ActionExecutor;
        let settings = waldo_settings::Settings::from_sources(
            None,
            std::iter::empty::<(std::ffi::OsString, std::ffi::OsString)>(),
            None,
        )
        .unwrap();
        let build = |keyboard: Option<&str>, clipboard: Option<&str>| {
            super::DesktopActionExecutor::with_backends(
                waldo_endpoints::DesktopEndpoints::from_process_environment(),
                focused_on("17"),
                None,
                std::sync::Arc::new(|| panic!("the injected keyboard needs no layout discovery")),
                &settings,
                Err(ProtocolError::backend_failure(
                    "the release test needs no pointer",
                    false,
                )),
                Ok(TestKeyboard {
                    observed: Default::default(),
                    refusal: None,
                    release_limitation: keyboard.map(str::to_owned),
                }),
                Ok(TestClipboard {
                    release_limitation: clipboard.map(str::to_owned),
                    ..TestClipboard::default()
                }),
            )
            .unwrap()
        };

        assert_eq!(build(None, None).release_all(), None);
        assert_eq!(
            build(Some("keys may still be held"), None).release_all(),
            Some("keys may still be held".into())
        );
        assert_eq!(
            build(
                Some("keys may still be held"),
                Some("clipboard mutation is blocked")
            )
            .release_all(),
            Some("keys may still be held; clipboard mutation is blocked".into())
        );
    }

    /// A desktop whose Niri reports `window` focused, first at the text
    /// action's start and then at each later look.
    fn focused_on(window: &str) -> Arc<dyn waldo_niri::SessionInspector> {
        focus_sequence(&[window])
    }

    /// A desktop whose Niri reports each window of `windows` focused in
    /// turn, the last for every look after.
    fn focus_sequence(windows: &[&str]) -> Arc<dyn waldo_niri::SessionInspector> {
        struct Sequence(std::sync::Mutex<Vec<String>>);
        impl waldo_niri::SessionInspector for Sequence {
            fn inspect(
                &self,
                _: bool,
            ) -> Result<waldo_niri::NiriSnapshot, waldo_niri::InspectionError> {
                let mut windows = self.0.lock().unwrap();
                let focused = if windows.len() > 1 {
                    windows.remove(0)
                } else {
                    windows[0].clone()
                };
                let id = waldo_protocol::WindowId(focused);
                let mut snapshot = waldo_niri::NiriSnapshot::unavailable("test fixture");
                snapshot.windows = vec![waldo_protocol::WindowState {
                    id: id.clone(),
                    title: None,
                    application_id: None,
                    pid: None,
                    logical_size: None,
                    logical_bounds: None,
                    is_floating: false,
                    capture: waldo_protocol::WindowCaptureCapability::default(),
                    focused: true,
                    workspace_id: None,
                    output_id: None,
                }];
                snapshot.focused_window = Some(id);
                Ok(snapshot)
            }
        }
        Arc::new(Sequence(std::sync::Mutex::new(
            windows.iter().map(|window| (*window).to_owned()).collect(),
        )))
    }

    #[test]
    fn a_paste_whose_window_lost_focus_sends_nothing() {
        use waldo_action::ActionExecutor;
        let settings = waldo_settings::Settings::from_sources(
            None,
            std::iter::empty::<(std::ffi::OsString, std::ffi::OsString)>(),
            None,
        )
        .unwrap();
        let mut controller = waldo_controller::Controller::new(std::time::Duration::from_secs(30));
        let connection = controller.connect();
        let authority = controller
            .begin_execution(
                controller.live_desktop(),
                connection,
                std::time::Duration::ZERO,
            )
            .unwrap();
        for route in [
            waldo_protocol::TextRoutePreference::ClipboardPaste,
            waldo_protocol::TextRoutePreference::Automatic,
        ] {
            let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
            let clipboard = TestClipboard::default();
            let executor = super::DesktopActionExecutor::with_backends(
                waldo_endpoints::DesktopEndpoints::from_process_environment(),
                focus_sequence(&["17", "18"]),
                None,
                Arc::new(|| panic!("the injected keyboard needs no layout discovery")),
                &settings,
                Err(ProtocolError::backend_failure(
                    "the paste test needs no pointer",
                    false,
                )),
                Ok(TestKeyboard {
                    observed: observed.clone(),
                    // Typing is refused, so `automatic` reaches the paste.
                    refusal: Some(ActionExecutionFailure::not_executed(
                        ProtocolError::unsupported_capability("λ is absent from the layout"),
                    )),
                    release_limitation: None,
                }),
                Ok(clipboard),
            )
            .unwrap();

            let result = executor.execute(
                &waldo_protocol::Action::Text {
                    text: "paste me".into(),
                    route,
                },
                authority.cancellation(),
            );

            let Err(ActionExecutionFailure::NotExecuted { error }) = result else {
                panic!("a paste into a window that lost focus is refused: {result:?}");
            };
            assert_eq!(error.code, ErrorCode::FocusChanged, "{error:?}");
            assert!(
                !executor
                    .clipboard
                    .as_ref()
                    .unwrap()
                    .offered
                    .load(Ordering::Relaxed)
            );
            assert!(
                observed
                    .lock()
                    .unwrap()
                    .iter()
                    .all(|action| !matches!(action, waldo_protocol::Action::KeyChord { .. })),
                "no paste chord is sent: {:?}",
                observed.lock().unwrap()
            );
        }
    }

    #[test]
    fn automatic_types_where_a_paste_could_not_be_read_back() {
        let pasted = Cell::new(false);
        let result = automatic_text(
            not_executed,
            || Ok(false),
            |confirmable| *confirmable,
            |_| {
                pasted.set(true);
                executed(ActionRoute::ClipboardPaste)
            },
            || executed(ActionRoute::VirtualKeyboard),
        )
        .unwrap();

        assert_eq!(result.route, ActionRoute::VirtualKeyboard);
        assert!(!pasted.get());

        // Where the keyboard cannot type the text, the paste is still tried.
        let result = automatic_text(
            not_executed,
            || Ok(false),
            |confirmable| *confirmable,
            |_| executed(ActionRoute::ClipboardPaste),
            not_executed,
        )
        .unwrap();
        assert_eq!(result.route, ActionRoute::ClipboardPaste);
    }

    #[test]
    fn automatic_pastes_where_the_paste_can_be_read_back() {
        let typed = Cell::new(false);
        let result = automatic_text(
            not_executed,
            || Ok(true),
            |confirmable| *confirmable,
            |_| executed(ActionRoute::ClipboardPaste),
            || {
                typed.set(true);
                executed(ActionRoute::VirtualKeyboard)
            },
        )
        .unwrap();

        assert_eq!(result.route, ActionRoute::ClipboardPaste);
        assert!(!typed.get());

        let result = automatic_text(
            not_executed,
            || Ok(true),
            |confirmable| *confirmable,
            |_| not_executed(),
            || executed(ActionRoute::VirtualKeyboard),
        )
        .unwrap();
        assert_eq!(result.route, ActionRoute::VirtualKeyboard);
    }

    #[test]
    fn automatic_never_falls_through_an_indeterminate_route() {
        for confirmable in [true, false] {
            let later_route_attempted = Cell::new(false);
            let result = automatic_text(
                || indeterminate(ActionRoute::Accessibility),
                || Ok(confirmable),
                |confirmable| *confirmable,
                |_| {
                    later_route_attempted.set(true);
                    executed(ActionRoute::ClipboardPaste)
                },
                || {
                    later_route_attempted.set(true);
                    executed(ActionRoute::VirtualKeyboard)
                },
            );
            assert!(matches!(
                result,
                Err(ActionExecutionFailure::Indeterminate {
                    route: ActionRoute::Accessibility,
                    ..
                })
            ));
            assert!(!later_route_attempted.get());
        }

        let keyboard_attempted = Cell::new(false);
        let result = automatic_text(
            not_executed,
            || Ok(true),
            |confirmable| *confirmable,
            |_| indeterminate(ActionRoute::ClipboardPaste),
            || {
                keyboard_attempted.set(true);
                executed(ActionRoute::VirtualKeyboard)
            },
        );
        assert!(matches!(
            result,
            Err(ActionExecutionFailure::Indeterminate {
                route: ActionRoute::ClipboardPaste,
                ..
            })
        ));
        assert!(!keyboard_attempted.get());

        let pasted = Cell::new(false);
        let result = automatic_text(
            not_executed,
            || Ok(false),
            |confirmable| *confirmable,
            |_| {
                pasted.set(true);
                executed(ActionRoute::ClipboardPaste)
            },
            || indeterminate(ActionRoute::VirtualKeyboard),
        );
        assert!(matches!(
            result,
            Err(ActionExecutionFailure::Indeterminate {
                route: ActionRoute::VirtualKeyboard,
                ..
            })
        ));
        assert!(!pasted.get());
    }

    #[test]
    fn automatic_stops_where_focus_moved() {
        let later_route_attempted = Cell::new(false);
        let result = automatic_text(
            focus_changed,
            || Ok(false),
            |confirmable| *confirmable,
            |_| {
                later_route_attempted.set(true);
                executed(ActionRoute::ClipboardPaste)
            },
            || {
                later_route_attempted.set(true);
                executed(ActionRoute::VirtualKeyboard)
            },
        );
        assert_eq!(result.unwrap_err().error().code, ErrorCode::FocusChanged);
        assert!(!later_route_attempted.get());

        let typed = Cell::new(false);
        let result = automatic_text(
            not_executed,
            || Ok(true),
            |confirmable| *confirmable,
            |_| focus_changed(),
            || {
                typed.set(true);
                executed(ActionRoute::VirtualKeyboard)
            },
        );
        assert_eq!(result.unwrap_err().error().code, ErrorCode::FocusChanged);
        assert!(!typed.get());
    }

    #[test]
    fn automatic_falls_through_only_definitely_not_executed_routes() {
        for confirmable in [true, false] {
            let result = automatic_text(
                not_executed,
                || Ok(confirmable),
                |confirmable| *confirmable,
                |_| not_executed(),
                not_executed,
            );
            assert!(matches!(
                result,
                Err(ActionExecutionFailure::NotExecuted { .. })
            ));
        }
    }

    #[test]
    fn automatic_stops_where_its_target_went_stale_or_was_cancelled() {
        for refusal in [
            ProtocolError {
                code: ErrorCode::StaleAccessibilityTarget,
                message: "focus could not be checked".into(),
                retryable: true,
            },
            ProtocolError::cancelled("stopped"),
        ] {
            let code = refusal.code;
            let later_route_attempted = Cell::new(false);
            let result = automatic_text(
                || Err(ActionExecutionFailure::not_executed(refusal.clone())),
                || Ok(true),
                |confirmable| *confirmable,
                |_| {
                    later_route_attempted.set(true);
                    executed(ActionRoute::ClipboardPaste)
                },
                || {
                    later_route_attempted.set(true);
                    executed(ActionRoute::VirtualKeyboard)
                },
            );
            assert_eq!(result.unwrap_err().error().code, code);
            assert!(!later_route_attempted.get());
        }

        // A paste refused while its readback is prepared is not typed.
        let typed = Cell::new(false);
        let result = automatic_text(
            not_executed,
            || focus_changed().map(|_| true),
            |confirmable| *confirmable,
            |_| executed(ActionRoute::ClipboardPaste),
            || {
                typed.set(true);
                executed(ActionRoute::VirtualKeyboard)
            },
        );
        assert_eq!(result.unwrap_err().error().code, ErrorCode::FocusChanged);
        assert!(!typed.get());
    }

    fn focus_changed() -> Result<ActionExecution, ActionExecutionFailure> {
        Err(ActionExecutionFailure::not_executed(
            ProtocolError::focus_changed("deliberate focus move"),
        ))
    }

    fn executed(route: ActionRoute) -> Result<ActionExecution, ActionExecutionFailure> {
        Ok(route.into())
    }

    fn not_executed() -> Result<ActionExecution, ActionExecutionFailure> {
        Err(ActionExecutionFailure::not_executed(error()))
    }

    fn indeterminate(route: ActionRoute) -> Result<ActionExecution, ActionExecutionFailure> {
        Err(ActionExecutionFailure::indeterminate(route, error()))
    }

    fn error() -> ProtocolError {
        ProtocolError::backend_failure("deliberate route boundary", true)
    }
}
