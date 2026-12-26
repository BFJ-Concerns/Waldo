use std::{
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use waldo_accessibility::{
    AccessibilityBackend, PasteReadback, Patience, SLOW_LIMIT, is_x11_bridge,
};
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_clipboard::{ClipboardExecutor, PasteProgress};
use waldo_controller::{BackendCleanup, ExecutionToken};
use waldo_endpoints::DesktopEndpoints;
use waldo_niri::{NiriActionExecutor, SessionInspector};
use waldo_protocol::{
    Action, ActionRoute, ElementHandle, ErrorCode, ProtocolError, TextRoutePreference, WindowId,
    WindowState,
};
use waldo_virtual_keyboard::{ActiveLayoutSource, KeyboardUnavailable, VirtualKeyboardExecutor};
use waldo_virtual_pointer::VirtualPointerExecutor;

pub(crate) trait PasteClipboard: ActionExecutor {
    type Snapshot;
    fn snapshot(&self, cancellation: &ExecutionToken) -> Result<Self::Snapshot, ProtocolError>;
    fn offer_paste_text(
        &self,
        text: &str,
        application: Option<u32>,
        snapshot: &mut Self::Snapshot,
        cancellation: &ExecutionToken,
    ) -> Result<(), ActionExecutionFailure>;
    fn confirm_paste_offer(
        &self,
        snapshot: &Self::Snapshot,
        cancellation: &ExecutionToken,
    ) -> Result<(), ProtocolError>;
    fn expect_paste(&self, snapshot: &Self::Snapshot) -> Result<(), ProtocolError>;
    fn paste_sent(&self, snapshot: &Self::Snapshot);
    fn paste_progress(&self) -> Result<PasteProgress, ProtocolError>;
    fn paste_arrived(&self, snapshot: &Self::Snapshot);
    fn restore_paste(
        &self,
        snapshot: Self::Snapshot,
        cancellation: &ExecutionToken,
    ) -> Result<(), ProtocolError>;
    fn clipboard_limitation(&self) -> Option<String>;
}

impl PasteClipboard for ClipboardExecutor {
    fn clipboard_limitation(&self) -> Option<String> {
        self.limitation()
    }
    type Snapshot = waldo_clipboard::PasteSnapshot;
    fn snapshot(&self, cancellation: &ExecutionToken) -> Result<Self::Snapshot, ProtocolError> {
        self.snapshot_for_paste(cancellation)
    }
    fn offer_paste_text(
        &self,
        text: &str,
        application: Option<u32>,
        snapshot: &mut Self::Snapshot,
        cancellation: &ExecutionToken,
    ) -> Result<(), ActionExecutionFailure> {
        self.offer_paste_text(text, application, snapshot, cancellation)
    }
    fn confirm_paste_offer(
        &self,
        snapshot: &Self::Snapshot,
        cancellation: &ExecutionToken,
    ) -> Result<(), ProtocolError> {
        self.confirm_paste_offer(snapshot, cancellation)
    }
    fn expect_paste(&self, snapshot: &Self::Snapshot) -> Result<(), ProtocolError> {
        self.expect_paste(snapshot)
    }
    fn paste_sent(&self, snapshot: &Self::Snapshot) {
        self.paste_sent(snapshot);
    }
    fn paste_progress(&self) -> Result<PasteProgress, ProtocolError> {
        self.paste_progress()
    }
    fn paste_arrived(&self, snapshot: &Self::Snapshot) {
        self.paste_arrived(snapshot);
    }
    fn restore_paste(
        &self,
        snapshot: Self::Snapshot,
        cancellation: &ExecutionToken,
    ) -> Result<(), ProtocolError> {
        self.restore_paste(snapshot, cancellation)
    }
}

pub(crate) trait PasteKeyboard: ActionExecutor + Sized {
    fn initialise(
        endpoints: DesktopEndpoints,
        active_layout: ActiveLayoutSource,
    ) -> Result<Self, KeyboardUnavailable>;

    fn execute_after_refresh(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
        prepare: impl FnOnce() -> Result<(), ActionExecutionFailure>,
        check: impl Fn() -> Result<(), ActionExecutionFailure>,
        confirm: impl FnOnce() -> Result<(), ActionExecutionFailure>,
    ) -> Result<ActionExecution, ActionExecutionFailure>;
}

impl PasteKeyboard for VirtualKeyboardExecutor {
    fn initialise(
        endpoints: DesktopEndpoints,
        active_layout: ActiveLayoutSource,
    ) -> Result<Self, KeyboardUnavailable> {
        Self::initialise(endpoints, active_layout)
    }

    fn execute_after_refresh(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
        prepare: impl FnOnce() -> Result<(), ActionExecutionFailure>,
        check: impl Fn() -> Result<(), ActionExecutionFailure>,
        confirm: impl FnOnce() -> Result<(), ActionExecutionFailure>,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.execute_after_refresh(action, cancellation, prepare, check, confirm)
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
    /// the failure is transient or a new compositor keymap could recover it.
    fn with_keyboard<T>(&self, operation: impl FnOnce(&K) -> T) -> Result<T, KeyboardUnavailable> {
        let mut keyboard = self
            .keyboard
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Err(unavailable) = &*keyboard
            && (unavailable.error.retryable || unavailable.recheck_keymap)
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
        prepare: impl FnOnce() -> Result<(), ActionExecutionFailure>,
        check: impl Fn() -> Result<(), ActionExecutionFailure>,
        confirm: impl FnOnce() -> Result<(), ActionExecutionFailure>,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.with_keyboard(|keyboard| {
            keyboard.execute_after_refresh(action, cancellation, prepare, check, confirm)
        })
        .map_err(|unavailable| ActionExecutionFailure::not_executed(unavailable.error))?
    }

    /// Enters text. A failure once some of it may be in the field is never
    /// one to retry, whatever failed, since the text sent again would enter
    /// that part twice.
    fn execute_text(
        &self,
        text: &str,
        route: TextRoutePreference,
        grounded_window: Option<Option<&WindowId>>,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.enter_text(text, route, grounded_window, cancellation)
            .map_err(|failure| match failure {
                ActionExecutionFailure::Indeterminate { route, error } => {
                    ActionExecutionFailure::indeterminate(
                        route,
                        ProtocolError {
                            retryable: false,
                            ..error
                        },
                    )
                }
                refused => refused,
            })
    }

    fn enter_text(
        &self,
        text: &str,
        route: TextRoutePreference,
        grounded_window: Option<Option<&WindowId>>,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        if route == TextRoutePreference::VirtualKeyboard {
            let window = self.focused_window()?;
            if let Some(expected) = grounded_window {
                require_same_window(expected, window.as_ref())?;
            }
            return self.virtual_keyboard_text(text, cancellation, || {
                self.require_window_held(window.as_ref())
            });
        }
        let snapshot = self.inspect_text_focus()?;
        if let Some(expected) = grounded_window {
            require_same_window(expected, snapshot.focused_window.as_ref())?;
        }

        let window = snapshot
            .windows
            .iter()
            .find(|window| Some(&window.id) == snapshot.focused_window.as_ref());
        if snapshot.focused_window.is_some() && window.is_none() {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::focus_changed("the focused window disappeared before text dispatch"),
            ));
        }
        let focus = self.text_focus(&snapshot, window, cancellation)?;
        match route {
            TextRoutePreference::Accessibility => {
                self.accessibility_text(&focus, text, cancellation)
            }
            TextRoutePreference::ClipboardPaste => self.clipboard_paste(text, &focus, cancellation),
            TextRoutePreference::Automatic => automatic_text(
                || self.accessibility_text(&focus, text, cancellation),
                || self.paste_readback(&focus, text, cancellation),
                |readback| matches!(readback, PasteReadback::Expected(_)),
                |_| self.clipboard_paste(text, &focus, cancellation),
                (!presses_a_key_of_its_own(text)).then_some(|| {
                    self.virtual_keyboard_text(text, cancellation, || {
                        self.require_element_held(&focus, cancellation)?;
                        self.require_window_held(focus.window.as_ref())
                    })
                }),
            ),
            TextRoutePreference::VirtualKeyboard => unreachable!("handled above"),
        }
    }

    /// Enters `text` behind the input the batch sent before it, by the
    /// keyboard or a paste: the application comes to either after that
    /// input. The accessibility route asks the application at once and can
    /// overtake it, so it is not used.
    fn execute_text_behind_input(
        &self,
        text: &str,
        route: TextRoutePreference,
        window: Option<&WindowId>,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        match route {
            TextRoutePreference::Accessibility => Err(ActionExecutionFailure::not_executed(
                ProtocolError::unsupported_capability(
                    "text sent after other input in the same batch is entered as keyboard input, which the accessibility route is not; no text was entered. Send it by the automatic route, or as the first action of the next batch",
                ),
            )),
            TextRoutePreference::Automatic if presses_a_key_of_its_own(text) => self.execute_text(
                text,
                TextRoutePreference::ClipboardPaste,
                Some(window),
                cancellation,
            ),
            TextRoutePreference::Automatic if text.is_ascii() => {
                let typed = self.execute_text(
                    text,
                    TextRoutePreference::VirtualKeyboard,
                    Some(window),
                    cancellation,
                );
                match typed {
                    Err(failure) if may_fall_through(&failure) => self.execute_text(
                        text,
                        TextRoutePreference::ClipboardPaste,
                        Some(window),
                        cancellation,
                    ),
                    result => result,
                }
            }
            // The accessibility route takes no text beyond ASCII, so what is
            // left of the automatic choice is between the other two.
            route => self.execute_text(text, route, Some(window), cancellation),
        }
    }

    fn inspect_text_focus(&self) -> Result<waldo_niri::NiriSnapshot, ActionExecutionFailure> {
        self.inspector.inspect(true).map_err(|error| {
            ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                format!("could not inspect Niri for the focused window before text entry: {error}"),
                true,
            ))
        })
    }

    /// Where text entry lands, read as the action runs: `window` is the
    /// focused window of `snapshot`.
    /// A cancellation during the search for the focused element ends the
    /// action with nothing entered.
    fn text_focus(
        &self,
        snapshot: &waldo_niri::NiriSnapshot,
        window: Option<&WindowState>,
        cancellation: &ExecutionToken,
    ) -> Result<TextFocus, ActionExecutionFailure> {
        let element = match (&self.accessibility, window) {
            (None, _) => Err("this desktop has no accessibility backend".to_owned()),
            (Some(_), None) => Err("no window has focus".to_owned()),
            (Some(accessibility), Some(window)) => {
                match accessibility.focused_element(window, &snapshot.windows, cancellation) {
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
        Ok(TextFocus {
            window: snapshot.focused_window.clone(),
            application: window
                .and_then(|window| window.pid)
                .filter(|process| !is_x11_bridge(*process)),
            element,
        })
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
        tokio::runtime::Handle::current().block_on(accessibility.enter_focused_text(
            element,
            text,
            cancellation,
            || self.require_window_held(focus.window.as_ref()),
        ))
    }

    fn virtual_keyboard_text(
        &self,
        text: &str,
        cancellation: &ExecutionToken,
        check: impl Fn() -> Result<(), ActionExecutionFailure>,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let action = Action::Text {
            text: text.to_owned(),
            route: TextRoutePreference::VirtualKeyboard,
        };
        self.keyboard_execute(&action, cancellation, || Ok(()), check, || Ok(()))
    }

    /// What reading the focused field back can show of a paste of `text`;
    /// a refusal, with nothing sent, where focus is seen to have left the
    /// field, or where the field found does not answer in time to show that
    /// it still has focus.
    fn paste_readback(
        &self,
        focus: &TextFocus,
        text: &str,
        cancellation: &ExecutionToken,
    ) -> Result<PasteReadback, ActionExecutionFailure> {
        let (Some(accessibility), Ok(element)) = (&self.accessibility, &focus.element) else {
            let reason = focus.element.as_ref().err().cloned();
            return Ok(PasteReadback::Unavailable(reason.unwrap_or_else(|| {
                "this desktop has no accessibility backend".to_owned()
            })));
        };
        field_answer(accessibility.prepare_paste(element, text), cancellation)?
            .unwrap_or_else(|| {
                Err(ProtocolError {
                    code: ErrorCode::StaleAccessibilityTarget,
                    message: "the focused field did not answer in time to show it still had focus; nothing was pasted".to_owned(),
                    retryable: true,
                })
            })
            .map_err(ActionExecutionFailure::not_executed)
    }

    fn focused_window(&self) -> Result<Option<WindowId>, ActionExecutionFailure> {
        self.inspector.focused_window().map_err(|error| {
            ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                format!("could not read Niri's focused window before input dispatch: {error}"),
                true,
            ))
        })
    }

    fn require_window_held(&self, window: Option<&WindowId>) -> Result<(), ActionExecutionFailure> {
        require_same_window(window, self.focused_window()?.as_ref())
    }

    /// Checks the field independently of whether its text can be read back.
    fn require_element_held(
        &self,
        focus: &TextFocus,
        cancellation: &ExecutionToken,
    ) -> Result<(), ActionExecutionFailure> {
        if let (Some(accessibility), Ok(element)) = (&self.accessibility, &focus.element) {
            let held = field_answer(accessibility.focused_element_held(element), cancellation)?;
            match held.flatten() {
                Some(true) => {}
                Some(false) => {
                    return Err(ActionExecutionFailure::not_executed(
                        ProtocolError::focus_changed(
                            "the focused field lost focus before text dispatch",
                        ),
                    ));
                }
                None => {
                    return Err(ActionExecutionFailure::not_executed(ProtocolError {
                        code: ErrorCode::StaleAccessibilityTarget,
                        message: "whether the focused field still had focus could not be read before text dispatch".to_owned(),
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
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let clipboard = self
            .clipboard
            .as_ref()
            .map_err(|error| unavailable_backend("clipboard", error))?;
        self.with_keyboard(|_| ())
            .map_err(|unavailable| ActionExecutionFailure::not_executed(unavailable.error))?;
        let mut snapshot = clipboard
            .snapshot(cancellation)
            .map_err(ActionExecutionFailure::not_executed)?;
        self.require_element_held(focus, cancellation)?;
        self.require_window_held(focus.window.as_ref())?;
        // Checked after the focus check, which can take a while, so a Stop
        // during it leaves the clipboard as it was.
        if cancellation.is_cancelled() {
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::cancelled("clipboard paste was cancelled before publication"),
            ));
        }
        if let Err(failure) =
            clipboard.offer_paste_text(text, focus.application, &mut snapshot, cancellation)
        {
            return match failure {
                ActionExecutionFailure::NotExecuted { .. } => Err(failure),
                ActionExecutionFailure::Indeterminate { .. } => {
                    restore_after_failure(clipboard, snapshot, failure, cancellation)
                }
            };
        }
        let chord = Action::KeyChord {
            keys: self.paste_chord.clone(),
        };
        let mut readback = None;
        if let Err(failure) = self.keyboard_execute(
            &chord,
            cancellation,
            || {
                readback = Some(self.paste_readback(focus, text, cancellation)?);
                clipboard
                    .confirm_paste_offer(&snapshot, cancellation)
                    .map_err(ActionExecutionFailure::not_executed)
            },
            || {
                self.require_element_held(focus, cancellation)?;
                self.require_window_held(focus.window.as_ref())
            },
            || {
                clipboard
                    .expect_paste(&snapshot)
                    .map_err(ActionExecutionFailure::not_executed)
            },
        ) {
            return restore_after_failure(clipboard, snapshot, failure, cancellation);
        }

        clipboard.paste_sent(&snapshot);
        let readback = readback.expect("the keyboard checked the paste target before dispatch");
        if let Err(error) = wait_for_paste(clipboard, &readback, cancellation) {
            let failure = ActionExecutionFailure::indeterminate(ActionRoute::ClipboardPaste, error);
            return restore_after_failure(clipboard, snapshot, failure, cancellation);
        }
        clipboard.paste_arrived(&snapshot);
        clipboard
            .restore_paste(snapshot, cancellation)
            .map_err(|restoration| {
                ActionExecutionFailure::indeterminate(
                    ActionRoute::ClipboardPaste,
                    ProtocolError {
                        message: format!(
                            "the text arrived in the focused field; {}",
                            unrestored(&restoration)
                        ),
                        ..restoration
                    },
                )
            })?;
        Ok(ActionRoute::ClipboardPaste.into())
    }
}

/// Where text entry lands: the window Niri has focused and, where
/// accessibility finds one, the element in it that has focus, or why none
/// was found. The window must still match the batch's observation when
/// grounded, and the field is found as the action runs.
struct TextFocus {
    window: Option<WindowId>,
    /// The process whose clipboard reads are the window's own. The X11 bridge
    /// is none, as it reads for every X11 program, a clipboard history among
    /// them.
    application: Option<u32>,
    element: Result<ElementHandle, String>,
}

pub(crate) fn require_same_window(
    expected: Option<&WindowId>,
    current: Option<&WindowId>,
) -> Result<(), ActionExecutionFailure> {
    if expected != current {
        return Err(ActionExecutionFailure::not_executed(
            ProtocolError::focus_changed("focus moved to another window before input dispatch"),
        ));
    }
    Ok(())
}

/// What the application answers when asked about the focused field, or `None`
/// where it is too slow. The answer says how the field is when the application
/// gives it, so one that comes late is as good. A Stop ends the wait.
fn field_answer<T>(
    asked: impl Future<Output = T>,
    cancellation: &ExecutionToken,
) -> Result<Option<T>, ActionExecutionFailure> {
    tokio::runtime::Handle::current().block_on(async {
        tokio::select! {
            answer = tokio::time::timeout(SLOW_LIMIT, asked) => Ok(answer.ok()),
            () = stopped(cancellation) => Err(ActionExecutionFailure::not_executed(
                ProtocolError::cancelled(
                    "text entry was cancelled before the application had answered whether the field still had focus; no text was entered",
                ),
            )),
        }
    })
}

/// How long a paste may take to be seen in the field once it was taken, and
/// longer where the application is slow to answer.
const PASTE_DEADLINE: Duration = Duration::from_secs(1);
/// How much longer each character the field will hold gives a paste, since an
/// application can lay all of a long field out for each key it takes in.
const PASTE_TIME_PER_CHARACTER: Duration = Duration::from_micros(100);
const PASTE_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// How long a paste that was taken may take to be seen in a field that will
/// then hold `characters`.
fn paste_deadline(characters: usize) -> Duration {
    let characters = u32::try_from(characters).unwrap_or(u32::MAX);
    PASTE_DEADLINE + PASTE_TIME_PER_CHARACTER.saturating_mul(characters)
}

/// Waits for the paste to show in the field, from the first read of its text
/// by any program. It is given up only once the application has taken the text,
/// or had its time to, and has then had its time to show it.
fn wait_for_paste(
    clipboard: &impl PasteClipboard,
    readback: &PasteReadback,
    cancellation: &ExecutionToken,
) -> Result<(), ProtocolError> {
    let mut patience: Option<Patience> = None;
    loop {
        if cancellation.is_cancelled() {
            return Err(ProtocolError::cancelled(
                "clipboard paste was cancelled after key dispatch, so the text may be in the field",
            ));
        }
        if patience.as_ref().is_some_and(Patience::is_spent) {
            return Err(unconfirmed_paste(true, readback));
        }
        let paste = clipboard.paste_progress()?;
        if paste.over && patience.is_none() {
            if !paste.read {
                return Err(unconfirmed_paste(false, readback));
            }
            patience = Some(Patience::new(match readback {
                PasteReadback::Expected(evidence) => paste_deadline(evidence.characters_expected()),
                PasteReadback::Unavailable(_) => PASTE_DEADLINE,
            }));
        }
        if paste.read
            && let PasteReadback::Expected(evidence) = readback
        {
            // A read is given all the time left, as one of a long text needs
            // more than a short one, and a Stop ends it.
            let verified = tokio::runtime::Handle::current().block_on(async {
                let ended = async {
                    match &patience {
                        Some(patience) => tokio::time::sleep(patience.left()).await,
                        None => paste_over(clipboard).await,
                    }
                };
                tokio::select! {
                    verified = evidence.confirmed() => verified,
                    () = ended => false,
                    () = stopped(cancellation) => false,
                }
            });
            if verified && !cancellation.is_cancelled() {
                return Ok(());
            }
        }
        if let Some(patience) = &mut patience {
            patience.answered();
        }
        thread::sleep(PASTE_POLL_INTERVAL);
    }
}

/// Resolves once the paste owes its application nothing more.
async fn paste_over(clipboard: &impl PasteClipboard) {
    while clipboard.paste_progress().is_ok_and(|paste| !paste.over) {
        tokio::time::sleep(PASTE_POLL_INTERVAL).await;
    }
}

fn unconfirmed_paste(transferred: bool, readback: &PasteReadback) -> ProtocolError {
    let message = match (transferred, readback) {
        (false, _) => {
            "no consumer received the temporary text before the paste deadline".to_owned()
        }
        (true, PasteReadback::Unavailable(reason)) => format!(
            "could not verify clipboard paste because the focused text was unavailable for readback: {reason}"
        ),
        (true, PasteReadback::Expected(_)) => {
            "could not confirm the expected text in the focused field before the paste deadline"
                .to_owned()
        }
    };
    ProtocolError::backend_failure(message, false)
}

/// Resolves once the batch is cancelled.
async fn stopped(cancellation: &ExecutionToken) {
    while !cancellation.is_cancelled() {
        tokio::time::sleep(PASTE_POLL_INTERVAL).await;
    }
}

/// Whether typing this text would press Return or Tab. An application takes
/// those as keys and not as part of the text: Return sends a chat message or
/// submits a form, and Tab leaves the field. So only an agent that names the
/// keyboard has them pressed.
fn presses_a_key_of_its_own(text: &str) -> bool {
    text.contains(['\n', '\r', '\t'])
}

/// Enters text by the semantic route where the focused element takes it.
/// Otherwise it pastes where reading the field back can show the paste
/// arriving, and types with the keyboard where it cannot, each falling back
/// to the other only on a refusal that lets it. A paste refused while its
/// readback is prepared ends the action there. With no `virtual_keyboard`, as
/// for text that is not to be typed, it pastes whatever can be read back.
fn automatic_text<R>(
    accessibility: impl FnOnce() -> Result<ActionExecution, ActionExecutionFailure>,
    paste_readback: impl FnOnce() -> Result<R, ActionExecutionFailure>,
    confirmable: impl FnOnce(&R) -> bool,
    clipboard: impl FnOnce(R) -> Result<ActionExecution, ActionExecutionFailure>,
    virtual_keyboard: Option<impl FnOnce() -> Result<ActionExecution, ActionExecutionFailure>>,
) -> Result<ActionExecution, ActionExecutionFailure> {
    match accessibility() {
        Err(failure) if may_fall_through(&failure) => {}
        result => return result,
    }
    let readback = paste_readback()?;
    let Some(virtual_keyboard) = virtual_keyboard else {
        return clipboard(readback);
    };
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
            Action::Text { text, route } => self.execute_text(text, *route, None, cancellation),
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
            Action::Key { .. } | Action::KeyChord { .. } => {
                let window = self.focused_window()?;
                self.execute_with_focus(action, window.as_ref(), cancellation)
            }
            Action::Accessibility { .. } => {
                let window = self.focused_window()?;
                self.execute_on_element(
                    action,
                    &window.iter().collect::<Vec<_>>(),
                    &|window| self.require_window_held(Some(window)),
                    cancellation,
                )
            }
            _ => self.niri.execute(action, cancellation),
        }
    }

    fn execute_with_focus(
        &self,
        action: &Action,
        window: Option<&WindowId>,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        match action {
            Action::Text { text, route } => {
                self.execute_text(text, *route, Some(window), cancellation)
            }
            Action::Key { .. } | Action::KeyChord { .. } => self.keyboard_execute(
                action,
                cancellation,
                || Ok(()),
                || self.require_window_held(window),
                || Ok(()),
            ),
            _ => self.execute(action, cancellation),
        }
    }

    fn execute_behind_input(
        &self,
        action: &Action,
        window: Option<&WindowId>,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        match action {
            Action::Text { text, route } => {
                self.execute_text_behind_input(text, *route, window, cancellation)
            }
            _ => self.execute_with_focus(action, window, cancellation),
        }
    }

    fn execute_on_element(
        &self,
        action: &Action,
        windows: &[&WindowId],
        window_held: &dyn Fn(&WindowId) -> Result<(), ActionExecutionFailure>,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.accessibility
            .as_ref()
            .ok_or_else(|| {
                ActionExecutionFailure::not_executed(ProtocolError {
                    retryable: true,
                    ..ProtocolError::unsupported_capability("AT-SPI backend is unavailable")
                })
            })?
            .execute_on_element(action, windows, window_held, cancellation)
    }

    fn execute_with_recheck(
        &self,
        action: &Action,
        recheck: &dyn Fn() -> Result<(), ActionExecutionFailure>,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.niri
            .execute_with_recheck(action, recheck, cancellation)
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
        self.release_for_lease_end().limitation()
    }

    fn release_for_lease_end(&self) -> BackendCleanup {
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
            .map(ActionExecutor::release_for_lease_end)
            .unwrap_or_default();
        BackendCleanup {
            pointer,
            keyboard,
            ..clipboard
        }
    }

    fn forget_ended_lease(&self) {
        // The pointer and the keyboard are torn down as they are released,
        // whether or not the release was confirmed, and keep nothing.
        if let Ok(clipboard) = &self.clipboard {
            clipboard.forget_ended_lease();
        }
    }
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

/// What a paste's receipt says of a clipboard not put back. A Stop only puts
/// the restoration off to the end of the lease it brings on, and whatever
/// ends the lease reports it where it fails then.
fn unrestored(restoration: &ProtocolError) -> String {
    if restoration.code == ErrorCode::Cancelled {
        "what the clipboard held before is put back as the driving lease ends, which reports it if that fails".to_owned()
    } else {
        format!(
            "restoring the clipboard afterwards failed: {}",
            restoration.message
        )
    }
}

/// Restores the operator's clipboard after a failed paste. Where that fails
/// too, or a Stop puts it off, the clipboard has been mutated, so the result
/// is indeterminate, but it keeps the paste failure's code and message first
/// so the caller can still tell what happened to the text.
fn restore_after_failure<C: PasteClipboard>(
    clipboard: &C,
    snapshot: C::Snapshot,
    failure: ActionExecutionFailure,
    cancellation: &ExecutionToken,
) -> Result<ActionExecution, ActionExecutionFailure> {
    let failure = as_clipboard_paste_failure(failure);
    match clipboard.restore_paste(snapshot, cancellation) {
        Ok(()) => Err(failure),
        Err(restoration) => {
            let original = failure.error();
            Err(ActionExecutionFailure::indeterminate(
                ActionRoute::ClipboardPaste,
                ProtocolError {
                    code: original.code,
                    message: format!("{}; {}", original.message, unrestored(&restoration)),
                    retryable: false,
                },
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    mod scripted_field;

    use std::{
        cell::Cell,
        sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    use waldo_action::{ActionExecution, ActionExecutionFailure};
    use waldo_controller::BackendCleanup;
    use waldo_protocol::{ActionRoute, ErrorCode, ProtocolError};

    use super::automatic_text;

    #[derive(Default)]
    struct TestClipboard {
        late_offer_loss: bool,
        offer_refusal: Option<ActionExecutionFailure>,
        restore_failure: Option<ProtocolError>,
        release_limitation: Option<String>,
        restore_limitation: Option<String>,
        offered: AtomicBool,
        confirmed: AtomicBool,
        restored: AtomicBool,
        forgotten: AtomicBool,
        /// How many more looks find that only another program has read the
        /// paste's text.
        owed: AtomicUsize,
        arrived: AtomicBool,
        /// Whether the application could still have asked for the text as the
        /// clipboard was put back.
        restored_early: AtomicBool,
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
            unreachable!("a lease's end asks the clipboard which failures it can retry")
        }

        fn release_for_lease_end(&self) -> BackendCleanup {
            BackendCleanup {
                clipboard: self.release_limitation.clone(),
                clipboard_restore: self.restore_limitation.clone(),
                ..BackendCleanup::default()
            }
        }

        fn forget_ended_lease(&self) {
            self.forgotten.store(true, Ordering::Relaxed);
        }
    }

    impl super::PasteClipboard for TestClipboard {
        type Snapshot = ();
        fn snapshot(&self, _: &waldo_controller::ExecutionToken) -> Result<(), ProtocolError> {
            Ok(())
        }
        fn offer_paste_text(
            &self,
            _: &str,
            _: Option<u32>,
            _: &mut (),
            _: &waldo_controller::ExecutionToken,
        ) -> Result<(), ActionExecutionFailure> {
            self.offered.store(true, Ordering::Relaxed);
            self.offer_refusal.clone().map_or(Ok(()), Err)
        }
        fn confirm_paste_offer(
            &self,
            _: &(),
            _: &waldo_controller::ExecutionToken,
        ) -> Result<(), ProtocolError> {
            self.confirmed.store(true, Ordering::Relaxed);
            Ok(())
        }
        fn expect_paste(&self, _: &()) -> Result<(), ProtocolError> {
            if self.late_offer_loss {
                assert!(self.confirmed.load(Ordering::Relaxed));
                return Err(ProtocolError::backend_failure(
                    "clipboard ownership changed after the probe",
                    true,
                ));
            }
            Ok(())
        }
        fn paste_sent(&self, _: &()) {}
        fn paste_progress(&self) -> Result<waldo_clipboard::PasteProgress, ProtocolError> {
            let owed = self.owed.load(Ordering::Relaxed);
            self.owed.store(owed.saturating_sub(1), Ordering::Relaxed);
            Ok(waldo_clipboard::PasteProgress {
                read: true,
                over: owed == 0,
            })
        }
        fn paste_arrived(&self, _: &()) {
            self.arrived.store(true, Ordering::Relaxed);
        }
        fn restore_paste(
            &self,
            _: (),
            _: &waldo_controller::ExecutionToken,
        ) -> Result<(), ProtocolError> {
            self.restored.store(true, Ordering::Relaxed);
            let owed = self.owed.load(Ordering::Relaxed) > 0;
            let early = owed && !self.arrived.load(Ordering::Relaxed);
            self.restored_early.store(early, Ordering::Relaxed);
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
            active_layout: waldo_virtual_keyboard::ActiveLayoutSource,
        ) -> Result<Self, waldo_virtual_keyboard::KeyboardUnavailable> {
            active_layout().map_err(|error| waldo_virtual_keyboard::KeyboardUnavailable {
                limitation: error.message.clone(),
                recheck_keymap: error.code == ErrorCode::UnsupportedCapability,
                error,
            })?;
            Ok(Self {
                observed: Default::default(),
                refusal: None,
                release_limitation: None,
            })
        }

        fn execute_after_refresh(
            &self,
            action: &waldo_protocol::Action,
            cancellation: &waldo_controller::ExecutionToken,
            prepare: impl FnOnce() -> Result<(), ActionExecutionFailure>,
            check: impl Fn() -> Result<(), ActionExecutionFailure>,
            confirm: impl FnOnce() -> Result<(), ActionExecutionFailure>,
        ) -> Result<ActionExecution, ActionExecutionFailure> {
            prepare()?;
            check()?;
            check()?;
            confirm()?;
            waldo_action::ActionExecutor::execute(self, action, cancellation)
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
        let token = waldo_controller::test_batch::token();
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
                &token,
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
    fn a_keyboard_unavailable_at_initialisation_can_recover() {
        use waldo_action::execute_batch;
        use waldo_protocol::{Action, InputState, ReceiptStatus, TextRoutePreference};
        use waldo_virtual_keyboard::{ActiveLayout, KeyboardUnavailable};

        let settings = waldo_settings::Settings::from_sources(
            None,
            std::iter::empty::<(std::ffi::OsString, std::ffi::OsString)>(),
            None,
        )
        .unwrap();
        let token = waldo_controller::test_batch::token();
        for initial_error in [
            ProtocolError::backend_failure("active layout is outside the keymap", true),
            ProtocolError::unsupported_capability("the compositor's keymap cannot be used"),
        ] {
            for action in [
                Action::Key {
                    key: "a".into(),
                    state: InputState::Pressed,
                },
                Action::Text {
                    text: "λ".into(),
                    route: TextRoutePreference::ClipboardPaste,
                },
            ] {
                let agrees = Arc::new(AtomicBool::new(false));
                let executor = super::DesktopActionExecutor::<_, TestKeyboard>::with_backends(
                    waldo_endpoints::DesktopEndpoints::from_process_environment(),
                    focused_on("17"),
                    None,
                    Arc::new({
                        let agrees = agrees.clone();
                        let initial_error = initial_error.clone();
                        move || {
                            if agrees.load(Ordering::Relaxed) {
                                Ok(ActiveLayout {
                                    index: 0,
                                    name: None,
                                })
                            } else {
                                Err(initial_error.clone())
                            }
                        }
                    }),
                    &settings,
                    Err(ProtocolError::internal("this test needs no pointer")),
                    Err(KeyboardUnavailable {
                        recheck_keymap: !initial_error.retryable,
                        limitation: initial_error.message.clone(),
                        error: initial_error.clone(),
                    }),
                    Ok(TestClipboard::default()),
                )
                .unwrap();
                let attempt = || {
                    execute_batch(&executor, std::slice::from_ref(&action), &token)
                        .receipts
                        .remove(0)
                };
                let clipboard = executor.clipboard.as_ref().unwrap();
                let first = attempt();
                assert_eq!(first.status, ReceiptStatus::Failed);
                assert_eq!(first.error, Some(initial_error.clone()));
                assert!(!clipboard.offered.load(Ordering::Relaxed));

                agrees.store(true, Ordering::Relaxed);
                let next = attempt();
                if matches!(action, Action::Text { .. }) {
                    assert!(clipboard.offered.load(Ordering::Relaxed));
                    assert_eq!(next.route, Some(ActionRoute::ClipboardPaste));
                    assert_eq!(next.status, ReceiptStatus::Indeterminate);
                } else {
                    assert_eq!(next.route, Some(ActionRoute::VirtualKeyboard));
                    assert_eq!(next.status, ReceiptStatus::Executed);
                }
            }
        }
    }

    /// The failure of text entered by `route` where the keyboard refuses
    /// with `refusal` and the clipboard is put back with `restore_failure`.
    fn text_failure(
        route: waldo_protocol::TextRoutePreference,
        refusal: ActionExecutionFailure,
        restore_failure: Option<ProtocolError>,
    ) -> (ActionRoute, ProtocolError) {
        use waldo_action::ActionExecutor;
        let settings = waldo_settings::Settings::from_sources(
            None,
            std::iter::empty::<(std::ffi::OsString, std::ffi::OsString)>(),
            None,
        )
        .unwrap();
        let token = waldo_controller::test_batch::token();
        let executor = super::DesktopActionExecutor::with_backends(
            waldo_endpoints::DesktopEndpoints::from_process_environment(),
            focused_on("17"),
            None,
            std::sync::Arc::new(|| panic!("the injected keyboard needs no layout discovery")),
            &settings,
            Err(ProtocolError::backend_failure(
                "text entry needs no pointer",
                false,
            )),
            Ok(TestKeyboard {
                observed: Default::default(),
                refusal: Some(refusal),
                release_limitation: None,
            }),
            Ok(TestClipboard {
                restore_failure,
                ..TestClipboard::default()
            }),
        )
        .unwrap();

        let result = executor.execute(
            &waldo_protocol::Action::Text {
                text: "enter me".into(),
                route,
            },
            &token,
        );
        let Err(ActionExecutionFailure::Indeterminate { route, error }) = result else {
            panic!("the text or the clipboard may have changed: {result:?}")
        };
        (route, error)
    }

    #[test]
    fn a_failed_restoration_keeps_the_paste_failure_it_followed() {
        let (route, error) = text_failure(
            waldo_protocol::TextRoutePreference::ClipboardPaste,
            ActionExecutionFailure::not_executed(ProtocolError::unsupported_capability(
                "key Insert is absent from active layout",
            )),
            Some(ProtocolError::backend_failure(
                "selection owner vanished",
                true,
            )),
        );
        assert_eq!(route, ActionRoute::ClipboardPaste);
        assert_eq!(error.code, ErrorCode::UnsupportedCapability);
        assert!(error.message.contains("absent from active layout"));
        assert!(error.message.contains("selection owner vanished"));
    }

    #[test]
    fn a_stopped_paste_says_the_clipboard_is_put_back_as_the_lease_ends() {
        let (route, error) = text_failure(
            waldo_protocol::TextRoutePreference::ClipboardPaste,
            ActionExecutionFailure::not_executed(ProtocolError::cancelled(
                "the keys were not sent",
            )),
            Some(ProtocolError::cancelled("clipboard paste was cancelled")),
        );
        assert_eq!(route, ActionRoute::ClipboardPaste);
        assert_eq!(error.code, ErrorCode::Cancelled);
        assert!(error.message.starts_with("the keys were not sent; "));
        assert!(
            error.message.contains("put back as the driving lease ends")
                && !error
                    .message
                    .contains("restoring the clipboard afterwards failed"),
            "{}",
            error.message
        );
    }

    #[test]
    fn text_that_may_be_partly_in_is_never_one_to_retry() {
        let (route, error) = text_failure(
            waldo_protocol::TextRoutePreference::VirtualKeyboard,
            ActionExecutionFailure::indeterminate(
                ActionRoute::VirtualKeyboard,
                ProtocolError::backend_failure("the connection closed part-way", true),
            ),
            None,
        );
        assert_eq!(route, ActionRoute::VirtualKeyboard);
        assert_eq!(error.message, "the connection closed part-way");
        assert!(!error.retryable);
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
        let build = |keyboard: Option<&str>, clipboard: Option<&str>, restore: Option<&str>| {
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
                    restore_limitation: restore.map(str::to_owned),
                    ..TestClipboard::default()
                }),
            )
            .unwrap()
        };

        assert_eq!(build(None, None, None).release_all(), None);
        assert_eq!(
            build(Some("keys may still be held"), None, None).release_all(),
            Some("keys may still be held".into())
        );
        assert_eq!(
            build(
                Some("keys may still be held"),
                Some("clipboard mutation is blocked"),
                None
            )
            .release_all(),
            Some("keys may still be held; clipboard mutation is blocked".into())
        );

        // A lease a refused handover keeps tries the clipboard again, so the
        // executor has to pass on which of its failures can be retried.
        let executor = build(
            Some("keys may still be held"),
            Some("the paste's clipboard is lost"),
            Some("the preserved clipboard can be retried"),
        );
        let report = executor.release_for_lease_end();
        assert_eq!(report.pointer, None);
        assert_eq!(report.keyboard.as_deref(), Some("keys may still be held"));
        assert_eq!(
            report.clipboard.as_deref(),
            Some("the paste's clipboard is lost")
        );
        assert_eq!(
            report.clipboard_restore.as_deref(),
            Some("the preserved clipboard can be retried")
        );
        assert_eq!(report.other, None);

        // What can be retried is kept until the lease is over.
        let forgotten = &executor.clipboard.as_ref().unwrap().forgotten;
        assert!(!forgotten.load(Ordering::Relaxed));
        executor.forget_ended_lease();
        assert!(forgotten.load(Ordering::Relaxed));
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
    fn losing_the_paste_offer_after_the_probe_prevents_the_chord() {
        use waldo_action::ActionExecutor;
        use waldo_protocol::{Action, TextRoutePreference};

        let settings = waldo_settings::Settings::from_sources(None, [], None).unwrap();
        let token = waldo_controller::test_batch::token();
        let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let executor = super::DesktopActionExecutor::with_backends(
            waldo_endpoints::DesktopEndpoints::from_process_environment(),
            focused_on("17"),
            None,
            Arc::new(|| panic!("the injected keyboard needs no layout discovery")),
            &settings,
            Err(ProtocolError::internal("this test needs no pointer")),
            Ok(TestKeyboard {
                observed: observed.clone(),
                refusal: None,
                release_limitation: None,
            }),
            Ok(TestClipboard {
                late_offer_loss: true,
                ..TestClipboard::default()
            }),
        )
        .unwrap();

        let result = executor.execute(
            &Action::Text {
                text: "temporary".into(),
                route: TextRoutePreference::ClipboardPaste,
            },
            &token,
        );
        let Err(ActionExecutionFailure::NotExecuted { error }) = result else {
            panic!("late ownership loss must refuse dispatch: {result:?}");
        };
        assert!(error.message.contains("ownership changed after the probe"));
        assert!(observed.lock().unwrap().is_empty());
        let clipboard = executor.clipboard.as_ref().unwrap();
        assert!(clipboard.offered.load(Ordering::Relaxed));
        assert!(clipboard.restored.load(Ordering::Relaxed));
    }

    #[test]
    fn a_paste_offer_refused_for_a_new_owner_leaves_that_owner_in_place() {
        use waldo_action::ActionExecutor;
        use waldo_protocol::{Action, TextRoutePreference};

        let settings = waldo_settings::Settings::from_sources(None, [], None).unwrap();
        let token = waldo_controller::test_batch::token();
        let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
        // How the clipboard refuses a paste whose snapshot another owner
        // has replaced: it published nothing, so there is nothing of
        // Waldo's to take back.
        let refusal = ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
            "clipboard ownership changed after the paste snapshot",
            true,
        ));
        let executor = super::DesktopActionExecutor::with_backends(
            waldo_endpoints::DesktopEndpoints::from_process_environment(),
            focused_on("17"),
            None,
            Arc::new(|| panic!("the injected keyboard needs no layout discovery")),
            &settings,
            Err(ProtocolError::internal("this test needs no pointer")),
            Ok(TestKeyboard {
                observed: observed.clone(),
                refusal: None,
                release_limitation: None,
            }),
            Ok(TestClipboard {
                offer_refusal: Some(refusal.clone()),
                ..TestClipboard::default()
            }),
        )
        .unwrap();

        let result = executor.execute(
            &Action::Text {
                text: "temporary".into(),
                route: TextRoutePreference::ClipboardPaste,
            },
            &token,
        );

        assert_eq!(result.unwrap_err(), refusal);
        let clipboard = executor.clipboard.as_ref().unwrap();
        assert!(clipboard.offered.load(Ordering::Relaxed));
        assert!(
            !clipboard.restored.load(Ordering::Relaxed),
            "the earlier copy is not put back over the new owner"
        );
        assert!(observed.lock().unwrap().is_empty());
    }

    /// The batch hands a window action a check to make once its wait for
    /// Niri is over, and this executor has to pass it on. The wait is real: a
    /// Niri socket whose accept queue is full until the test makes room.
    #[test]
    fn a_window_action_that_waited_for_niri_is_rechecked_before_it_is_sent() {
        use nix::sys::socket::{Backlog, listen};
        use std::{
            os::unix::net::{UnixListener, UnixStream},
            thread,
            time::Duration,
        };
        use waldo_action::ActionExecutor;

        let settings = waldo_settings::Settings::from_sources(
            None,
            std::iter::empty::<(std::ffi::OsString, std::ffi::OsString)>(),
            None,
        )
        .unwrap();
        let token = waldo_controller::test_batch::token();
        let focus = waldo_protocol::Action::Window {
            window_id: waldo_protocol::WindowId("17".into()),
            operation: waldo_protocol::WindowOperation::Focus {},
        };
        let refusal = ActionExecutionFailure::not_executed(error());

        // A busy machine can make room before the action has asked for a
        // place, and it then has no wait to recheck after. Each round leaves
        // it longer, within the second Niri is given to take a connection.
        let waited = (0..4).any(|round| {
            let directory =
                nix::unistd::mkdtemp(&std::env::temp_dir().join("waldo-recheck-XXXXXX")).unwrap();
            let socket = directory.join("niri.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            listen(&listener, Backlog::new(0).unwrap()).unwrap();
            let queued = UnixStream::connect(&socket).unwrap();
            let executor = super::DesktopActionExecutor::with_backends(
                waldo_endpoints::DesktopEndpoints::new(Default::default(), socket, String::new()),
                focused_on("17"),
                None,
                Arc::new(|| panic!("a window action needs no keyboard layout")),
                &settings,
                Err(error()),
                Ok(TestKeyboard {
                    observed: Default::default(),
                    refusal: None,
                    release_limitation: None,
                }),
                Ok(TestClipboard::default()),
            )
            .unwrap();
            let rechecked = AtomicBool::new(false);
            let result = thread::scope(|scope| {
                scope.spawn(|| {
                    thread::sleep(Duration::from_millis(50 << round));
                    drop(queued);
                    drop(listener.accept().unwrap());
                });
                executor.execute_with_recheck(
                    &focus,
                    &|| {
                        rechecked.store(true, Ordering::Relaxed);
                        Err(refusal.clone())
                    },
                    &token,
                )
            });
            std::fs::remove_dir_all(directory).unwrap();
            let rechecked = rechecked.into_inner();
            if rechecked {
                assert_eq!(result, Err(refusal.clone()));
            }
            rechecked
        });
        assert!(waited, "no window action was rechecked after its wait");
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
        let token = waldo_controller::test_batch::token();
        use waldo_protocol::{TextRoutePreference, WindowId};

        let earlier = WindowId("16".into());
        for (route, earlier, after_publication) in [
            (TextRoutePreference::ClipboardPaste, None, false),
            (TextRoutePreference::ClipboardPaste, None, true),
            (TextRoutePreference::Automatic, None, false),
            (TextRoutePreference::ClipboardPaste, Some(&earlier), false),
            (TextRoutePreference::VirtualKeyboard, Some(&earlier), false),
        ] {
            let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
            let clipboard = TestClipboard::default();
            let executor = super::DesktopActionExecutor::with_backends(
                waldo_endpoints::DesktopEndpoints::from_process_environment(),
                if after_publication {
                    focus_sequence(&["17", "17", "18"])
                } else {
                    focus_sequence(&["17", "18"])
                },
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

            let text = waldo_protocol::Action::Text {
                text: "paste me".into(),
                route,
            };
            let result = if earlier.is_some() {
                executor.execute_with_focus(&text, earlier, &token)
            } else {
                executor.execute(&text, &token)
            };

            let Err(ActionExecutionFailure::NotExecuted { error }) = result else {
                panic!("a paste into a window that lost focus is refused: {result:?}");
            };
            assert_eq!(error.code, ErrorCode::FocusChanged, "{error:?}");
            let clipboard = executor.clipboard.as_ref().unwrap();
            assert_eq!(clipboard.offered.load(Ordering::Relaxed), after_publication);
            assert_eq!(
                clipboard.restored.load(Ordering::Relaxed),
                after_publication
            );
            assert!(
                observed.lock().unwrap().is_empty(),
                "no paste chord is sent: {:?}",
                observed.lock().unwrap()
            );
        }
    }

    #[test]
    fn keyboard_input_refuses_when_the_window_moves() {
        use waldo_action::ActionExecutor;
        use waldo_protocol::{Action, InputState};

        let settings = waldo_settings::Settings::from_sources(None, [], None).unwrap();
        let token = waldo_controller::test_batch::token();
        let original_window = waldo_protocol::WindowId("17".into());
        for action in [
            Action::Key {
                key: "shift".into(),
                state: InputState::Pressed,
            },
            Action::KeyChord {
                keys: vec!["shift".into()],
            },
            Action::Text {
                text: "text".into(),
                route: waldo_protocol::TextRoutePreference::VirtualKeyboard,
            },
        ] {
            for grounded in [false, true] {
                let observed = Arc::new(std::sync::Mutex::new(Vec::new()));
                let executor = super::DesktopActionExecutor::with_backends(
                    waldo_endpoints::DesktopEndpoints::from_process_environment(),
                    focus_sequence(if grounded { &["18"] } else { &["17", "18"] }),
                    None,
                    Arc::new(|| panic!("the injected keyboard needs no layout discovery")),
                    &settings,
                    Err(ProtocolError::internal("this test needs no pointer")),
                    Ok(TestKeyboard {
                        observed: observed.clone(),
                        refusal: None,
                        release_limitation: None,
                    }),
                    Ok(TestClipboard::default()),
                )
                .unwrap();

                let result = if grounded {
                    executor.execute_with_focus(&action, Some(&original_window), &token)
                } else {
                    executor.execute(&action, &token)
                };
                let failure = result.unwrap_err();
                assert_eq!(failure.error().code, ErrorCode::FocusChanged);
                assert!(observed.lock().unwrap().is_empty());
            }
        }
    }

    struct TestDirectory(std::path::PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            Self(nix::unistd::mkdtemp(&std::env::temp_dir().join("wp-XXXXXX")).unwrap())
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    #[ignore = "requires Niri, Xvfb, AT-SPI and a systemd user manager"]
    fn a_paste_replaced_after_publication_sends_no_keys_and_leaves_the_new_owner() {
        use std::sync::atomic::AtomicUsize;
        use waldo_action::ActionExecutor;
        use waldo_clipboard::ClipboardExecutor;
        use waldo_private_desktop::{DesktopSpec, PrivateDesktop};
        use waldo_protocol::{Action, ActionOutput, TextRoutePreference};
        use waldo_virtual_keyboard::{ActiveLayout, ActiveLayoutSource, VirtualKeyboardExecutor};

        let directory = TestDirectory::new();
        let desktop =
            PrivateDesktop::start(&DesktopSpec::in_directory(directory.0.join("d"))).unwrap();
        let endpoints = desktop.endpoints();
        let settings = waldo_settings::Settings::from_sources(
            None,
            std::iter::empty::<(std::ffi::OsString, std::ffi::OsString)>(),
            None,
        )
        .unwrap();
        let cancellation = &waldo_controller::test_batch::token();
        let owner = ClipboardExecutor::initialise(endpoints).unwrap();
        owner
            .execute(
                &Action::ClipboardWrite {
                    mime_type: "text/plain".into(),
                    data_base64: "b2xkIGNvcHk=".into(),
                },
                cancellation,
            )
            .unwrap();
        let layout_reads = Arc::new(AtomicUsize::new(0));
        let layout: ActiveLayoutSource = Arc::new({
            let layout_reads = Arc::clone(&layout_reads);
            let cancellation = cancellation.clone();
            move || {
                // Initialisation reads once. Planning the paste reads again,
                // after the temporary source has published its selection.
                if layout_reads.fetch_add(1, Ordering::Relaxed) == 1 {
                    owner
                        .execute(
                            &Action::ClipboardWrite {
                                mime_type: "text/plain".into(),
                                data_base64: "bmV3IGNvcHk=".into(),
                            },
                            &cancellation,
                        )
                        .unwrap();
                }
                Ok(ActiveLayout {
                    index: 0,
                    name: None,
                })
            }
        });
        let keyboard = VirtualKeyboardExecutor::initialise(endpoints.clone(), Arc::clone(&layout));
        assert!(keyboard.is_ok(), "{:?}", keyboard.err());
        let executor = super::DesktopActionExecutor::with_backends(
            endpoints.clone(),
            focused_on("17"),
            None,
            layout,
            &settings,
            Err(ProtocolError::internal("this test needs no pointer")),
            keyboard,
            Ok(ClipboardExecutor::initialise(endpoints).unwrap()),
        )
        .unwrap();
        let failure = executor
            .execute(
                &Action::Text {
                    text: "temporary".into(),
                    route: TextRoutePreference::ClipboardPaste,
                },
                cancellation,
            )
            .unwrap_err();
        assert!(matches!(
            failure,
            ActionExecutionFailure::NotExecuted { .. }
        ));
        assert!(
            failure
                .error()
                .message
                .contains("clipboard ownership changed")
        );
        assert_eq!(layout_reads.load(Ordering::Relaxed), 2);

        let current = executor
            .execute(
                &Action::ClipboardRead {
                    mime_type: "text/plain".into(),
                },
                cancellation,
            )
            .unwrap();
        let Some(ActionOutput::Clipboard { data_base64, .. }) = current.output else {
            panic!("read must return clipboard bytes");
        };
        assert_eq!(data_base64, "bmV3IGNvcHk=");
        drop(executor);
        assert_eq!(desktop.end(), None);
    }

    #[test]
    #[ignore = "requires Niri, Xvfb, AT-SPI, GTK 4 PyGObject and a systemd user manager"]
    fn text_dispatch_refuses_when_focus_moves_within_the_window() {
        use std::{
            process::Command,
            sync::atomic::AtomicUsize,
            time::{Duration, Instant},
        };
        use waldo_accessibility::AccessibilityBackend;
        use waldo_action::ActionExecutor;
        use waldo_clipboard::ClipboardExecutor;
        use waldo_niri::NiriInspector;
        use waldo_private_desktop::{DesktopSpec, PrivateDesktop};
        use waldo_protocol::{Action, TextRoutePreference};
        use waldo_virtual_keyboard::{ActiveLayout, ActiveLayoutSource, VirtualKeyboardExecutor};

        /// Asks until there is an answer: a compositor or an application on
        /// a busy machine can miss the deadline of one read.
        fn answered<T>(what: &str, mut ask: impl FnMut() -> Result<T, String>) -> T {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                match ask() {
                    Ok(answer) => return answer,
                    Err(reason) => assert!(
                        Instant::now() < deadline,
                        "timed out waiting for {what}: {reason}"
                    ),
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        let directory = TestDirectory::new();
        let desktop =
            PrivateDesktop::start(&DesktopSpec::in_directory(directory.0.join("d"))).unwrap();
        let endpoints = desktop.endpoints();
        let record = directory.0.join("fields.json");
        let environment = desktop.launch_environment();
        let mut command = Command::new("python3");
        command
            .args(["-c", include_str!("../tests/fixtures/text_entry.py")])
            .arg(&record);
        for name in environment.unset {
            command.env_remove(name);
        }
        command.envs(environment.set).env("GTK_A11Y", "atspi");
        struct Fixture(std::process::Child);
        impl Drop for Fixture {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.try_wait();
            }
        }
        let mut application = Fixture(command.spawn().unwrap());
        desktop.adopt_launched(application.0.id()).unwrap();
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let accessibility = Arc::new(AccessibilityBackend::initialise(endpoints).unwrap());
        let inspector = Arc::new(NiriInspector::new(endpoints.clone()));
        let settings = waldo_settings::Settings::from_sources(None, [], None).unwrap();
        let cancellation = &waldo_controller::test_batch::token();
        let read_layout = || {
            Ok(ActiveLayout {
                index: 0,
                name: None,
            })
        };
        let focus_driver = Arc::new(
            VirtualKeyboardExecutor::initialise(endpoints.clone(), Arc::new(read_layout)).unwrap(),
        );
        let window = answered("the probe's window to have focus", || {
            assert!(application.0.try_wait().unwrap().is_none());
            let snapshot = inspector.inspect(true).map_err(|error| error.to_string())?;
            snapshot
                .windows
                .into_iter()
                .find(|w| {
                    Some(&w.id) == snapshot.focused_window.as_ref()
                        && w.title.as_deref() == Some("Waldo text entry probe")
                })
                .ok_or_else(|| "another window or none has it".into())
        });
        let focused = || {
            answered("an element of the window to have focus", || {
                accessibility
                    .focused_element(&window, std::slice::from_ref(&window), cancellation)
                    .map_err(|error| error.message)?
            })
        };
        let first = focused();

        let move_focus = {
            let accessibility = Arc::clone(&accessibility);
            let cancellation = cancellation.clone();
            let focus_driver = Arc::clone(&focus_driver);
            move |original: &waldo_protocol::ElementHandle, keys: &[&str]| {
                focus_driver
                    .execute(
                        &Action::KeyChord {
                            keys: keys.iter().map(|key| (*key).into()).collect(),
                        },
                        &cancellation,
                    )
                    .unwrap();
                answered("Tab to move focus", || {
                    match accessibility.element_state(original, "focused", &cancellation) {
                        Ok(Some(false)) => Ok(()),
                        other => Err(format!("{other:?}")),
                    }
                });
            }
        };

        let edit =
            runtime.block_on(
                accessibility.enter_focused_text(&first, "abc", cancellation, || {
                    move_focus(&first, &["Tab"]);
                    Ok(())
                }),
            );
        let Err(ActionExecutionFailure::NotExecuted { error }) = edit else {
            panic!("an edit must refuse when the field lost focus: {edit:?}");
        };
        assert_eq!(error.code, ErrorCode::FocusChanged);
        let second = focused();
        move_focus(&second, &["shift", "Tab"]);

        for route in [
            TextRoutePreference::ClipboardPaste,
            TextRoutePreference::Automatic,
        ] {
            if route == TextRoutePreference::Automatic {
                // The paste case moved A to B. Move on to the non-editable
                // key sink so automatic selects the virtual keyboard.
                move_focus(&focused(), &["Tab"]);
            }
            let original = focused();
            let move_focus = move_focus.clone();
            let reads = Arc::new(AtomicUsize::new(0));
            let layout: ActiveLayoutSource = Arc::new({
                let reads = Arc::clone(&reads);
                move || {
                    // Initialisation and planning each read once. Move focus
                    // during the final read, after the first target check.
                    if reads.fetch_add(1, Ordering::Relaxed) == 2 {
                        if route == TextRoutePreference::Automatic {
                            move_focus(&original, &["shift", "Tab"]);
                        } else {
                            move_focus(&original, &["Tab"]);
                        }
                    }
                    read_layout()
                }
            });
            let keyboard =
                VirtualKeyboardExecutor::initialise(endpoints.clone(), Arc::clone(&layout))
                    .unwrap();
            let executor = super::DesktopActionExecutor::with_backends(
                endpoints.clone(),
                inspector.clone(),
                Some(accessibility.clone()),
                layout,
                &settings,
                Err(ProtocolError::internal("this test needs no pointer")),
                Ok(keyboard),
                ClipboardExecutor::initialise(endpoints),
            )
            .unwrap();
            let failure = {
                let _runtime = runtime.enter();
                executor
                    .execute(
                        &Action::Text {
                            text: "abc".into(),
                            route,
                        },
                        cancellation,
                    )
                    .unwrap_err()
            };
            assert!(
                matches!(failure, ActionExecutionFailure::NotExecuted { .. }),
                "{failure:?}"
            );
            assert_eq!(failure.error().code, ErrorCode::FocusChanged, "{failure:?}");
            assert_eq!(reads.load(Ordering::Relaxed), 3);
            let after = answered("the desktop to answer an inspection", || {
                inspector.inspect(false).map_err(|error| error.to_string())
            });
            assert_eq!(after.focused_window, Some(window.id.clone()));
        }
        let fields: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&record).unwrap()).unwrap();
        assert_eq!(fields["a"], "alpha");
        assert_eq!(fields["b"], "");
        assert_eq!(fields["typed"], "");
        assert_eq!(desktop.end(), None);
        let deadline = Instant::now() + Duration::from_secs(30);
        while application.0.try_wait().unwrap().is_none() {
            assert!(
                Instant::now() < deadline,
                "the private desktop left its fixture running"
            );
            std::thread::sleep(Duration::from_millis(10));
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
            Some(|| executed(ActionRoute::VirtualKeyboard)),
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
            Some(not_executed),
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
            Some(|| {
                typed.set(true);
                executed(ActionRoute::VirtualKeyboard)
            }),
        )
        .unwrap();

        assert_eq!(result.route, ActionRoute::ClipboardPaste);
        assert!(!typed.get());

        let result = automatic_text(
            not_executed,
            || Ok(true),
            |confirmable| *confirmable,
            |_| not_executed(),
            Some(|| executed(ActionRoute::VirtualKeyboard)),
        )
        .unwrap();
        assert_eq!(result.route, ActionRoute::VirtualKeyboard);
    }

    #[test]
    fn automatic_pastes_what_is_not_to_be_typed_or_gives_the_refusal() {
        type Typed = fn() -> Result<ActionExecution, ActionExecutionFailure>;
        for confirmable in [true, false] {
            let pasted = automatic_text(
                not_executed,
                || Ok(confirmable),
                |confirmable| *confirmable,
                |_| executed(ActionRoute::ClipboardPaste),
                None::<Typed>,
            )
            .unwrap();
            assert_eq!(pasted.route, ActionRoute::ClipboardPaste);

            let refused = automatic_text(
                not_executed,
                || Ok(confirmable),
                |confirmable| *confirmable,
                |_| not_executed(),
                None::<Typed>,
            );
            assert!(matches!(
                refused,
                Err(ActionExecutionFailure::NotExecuted { .. })
            ));
        }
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
                Some(|| {
                    later_route_attempted.set(true);
                    executed(ActionRoute::VirtualKeyboard)
                }),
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
            Some(|| {
                keyboard_attempted.set(true);
                executed(ActionRoute::VirtualKeyboard)
            }),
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
            Some(|| indeterminate(ActionRoute::VirtualKeyboard)),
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
            Some(|| {
                later_route_attempted.set(true);
                executed(ActionRoute::VirtualKeyboard)
            }),
        );
        assert_eq!(result.unwrap_err().error().code, ErrorCode::FocusChanged);
        assert!(!later_route_attempted.get());

        let typed = Cell::new(false);
        let result = automatic_text(
            not_executed,
            || Ok(true),
            |confirmable| *confirmable,
            |_| focus_changed(),
            Some(|| {
                typed.set(true);
                executed(ActionRoute::VirtualKeyboard)
            }),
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
                Some(not_executed),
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
                Some(|| {
                    later_route_attempted.set(true);
                    executed(ActionRoute::VirtualKeyboard)
                }),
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
            Some(|| {
                typed.set(true);
                executed(ActionRoute::VirtualKeyboard)
            }),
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
