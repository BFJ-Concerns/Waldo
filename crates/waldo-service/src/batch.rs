use std::{
    collections::BTreeMap,
    sync::{
        Arc, Mutex, MutexGuard, PoisonError,
        mpsc::{self, RecvTimeoutError},
    },
    thread,
    time::{Duration, Instant},
};

use waldo_accessibility::{AccessibilityBackend, FocusView};
use waldo_action::{
    ActionExecution, ActionExecutionFailure, ActionExecutor, GroundingFailure, cursor_after,
    validate_grounding,
};
use waldo_controller::{ExecutionToken, ObservationGrounding};
use waldo_niri::{InspectionError, NiriSnapshot, SessionInspector};
use waldo_protocol::{
    AccessibilityOperation, Action, ActionRoute, ElementHandle, ErrorCode, LogicalPoint,
    LogicalRect, ObservationId, Predicate, ProtocolError, SourceSelector, WindowId,
    WindowOperation, WindowState, WorkspaceOperation,
};
use waldo_screencopy::ScreenCapturer;

use crate::{
    caret::{change_has_come, decode},
    executor::require_same_window,
    focus_trail::{FocusSight, FocusTrail},
    observe::capture_frame,
    verification::{frame_change_pixels, process_exited, window_exists, window_focused},
    window_place::window_place,
};

const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(25);
/// How often a question put to Niri looks for a Stop while it waits.
const CANCELLATION_POLL: Duration = Duration::from_millis(20);

/// Adds controller-owned wait and capture semantics to the desktop actuators.
pub(crate) struct BatchActionExecutor {
    desktop: Arc<dyn ActionExecutor>,
    inspector: Arc<dyn SessionInspector>,
    capturer: Arc<dyn ScreenCapturer>,
    accessibility: Option<Arc<AccessibilityBackend>>,
    grounding: ObservationGrounding,
    referenced_frames: BTreeMap<ObservationId, ObservationGrounding>,
    invalidated_grounding: Mutex<Option<GroundingFailure>>,
    cursor_position: Mutex<Option<LogicalPoint>>,
    focus_trail: Mutex<FocusTrail>,
}

impl BatchActionExecutor {
    pub(crate) fn new(
        desktop: Arc<dyn ActionExecutor>,
        inspector: Arc<dyn SessionInspector>,
        capturer: Arc<dyn ScreenCapturer>,
        accessibility: Option<Arc<AccessibilityBackend>>,
        grounding: ObservationGrounding,
        referenced_frames: BTreeMap<ObservationId, ObservationGrounding>,
    ) -> Self {
        let cursor_position = grounding.cursor_position;
        Self {
            desktop,
            inspector,
            capturer,
            accessibility,
            grounding,
            referenced_frames,
            invalidated_grounding: Mutex::new(None),
            cursor_position: Mutex::new(cursor_position),
            focus_trail: Mutex::new(FocusTrail::new(usize::MAX)),
        }
    }

    /// Says which actions the batch holds, so that the focus is looked at
    /// only where text is still to follow.
    pub(crate) fn sending(mut self, actions: &[Action]) -> Self {
        let texts = actions
            .iter()
            .filter(|action| matches!(action, Action::Text { .. }))
            .count();
        self.focus_trail = Mutex::new(FocusTrail::new(texts));
        self
    }

    fn focus_trail(&self) -> MutexGuard<'_, FocusTrail> {
        // One batch runs its actions one after another, and the trail is
        // whole between them.
        self.focus_trail
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn pointer(&self) -> Option<LogicalPoint> {
        *self
            .cursor_position
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn wait(
        &self,
        predicate: &Predicate,
        timeout_ms: u32,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        let cancelled = || {
            ActionExecutionFailure::not_executed(ProtocolError::cancelled(
                "the action batch was cancelled before this controller-owned wait or capture completed",
            ))
        };
        loop {
            if cancellation.is_cancelled() {
                return Err(cancelled());
            }
            let held = self.predicate(predicate, cancellation);
            // A Stop that arrived while the predicate was read ends the wait
            // whatever the read answered, so the receipt agrees with the Act.
            if cancellation.is_cancelled() {
                return Err(cancelled());
            }
            let held = held.map_err(ActionExecutionFailure::not_executed)?;
            if held {
                return Ok(ActionRoute::ControllerWait.into());
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(ActionExecutionFailure::not_executed(ProtocolError {
                    code: ErrorCode::WaitFailed,
                    message: format!(
                        "wait predicate was still false after {timeout_ms} milliseconds"
                    ),
                    retryable: true,
                }));
            }
            thread::sleep(WAIT_POLL_INTERVAL.min(deadline - now));
        }
    }

    fn predicate(
        &self,
        predicate: &Predicate,
        cancellation: &ExecutionToken,
    ) -> Result<bool, ProtocolError> {
        match predicate {
            Predicate::FrameChanged { from } => {
                let grounding = self
                    .referenced_frames
                    .get(from)
                    .ok_or_else(|| ProtocolError {
                        code: ErrorCode::StaleObservation,
                        message: "wait references an observation which is no longer retained"
                            .into(),
                        retryable: true,
                    })?;
                let capture = || {
                    capture_frame(
                        &grounding.source,
                        self.inspector.as_ref(),
                        self.capturer.as_ref(),
                        false,
                        Some(cancellation),
                    )
                };
                let frame = capture()?;
                if frame.application_frame_fingerprint == grounding.application_frame_fingerprint {
                    return Ok(false);
                }
                let earlier = frame_change_pixels(grounding, *from)?.png();
                change_has_come(
                    &earlier,
                    frame.application_png,
                    frame.output.scale,
                    || cancellation.is_cancelled(),
                    || capture().map(|frame| frame.application_png),
                )?
                .ok_or_else(|| ProtocolError::cancelled("a Stop interrupted the frame comparison"))
            }
            Predicate::WindowExists { window_id } => {
                Ok(window_exists(&self.snapshot_windows()?, window_id))
            }
            Predicate::FocusedWindow { window_id } => {
                Ok(window_focused(&self.snapshot_windows()?, window_id))
            }
            Predicate::ProcessExited { pid } => process_exited(*pid),
            Predicate::ElementExists { element } => {
                self.accessibility()?.element_exists(element, cancellation)
            }
            Predicate::ElementState {
                element,
                state,
                present,
            } => Ok(self
                .accessibility()?
                .element_state(element, state, cancellation)?
                .is_some_and(|actual| actual == *present)),
        }
    }

    fn accessibility(&self) -> Result<&AccessibilityBackend, ProtocolError> {
        self.accessibility.as_deref().ok_or_else(|| {
            ProtocolError::unsupported_capability(
                "AT-SPI backend is unavailable for accessibility predicates",
            )
        })
    }

    fn snapshot_windows(&self) -> Result<waldo_niri::NiriSnapshot, ProtocolError> {
        self.inspector.inspect(true).map_err(|error| {
            ProtocolError::backend_failure(
                format!("could not inspect Niri while evaluating a wait: {error}"),
                true,
            )
        })
    }

    fn capture(
        &self,
        source: &SourceSelector,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        capture_frame(
            source,
            self.inspector.as_ref(),
            self.capturer.as_ref(),
            false,
            Some(cancellation),
        )
        .map(|_| ActionRoute::Screencopy.into())
        .map_err(ActionExecutionFailure::not_executed)
    }

    fn validate_before_dispatch(&self, action: &Action) -> Result<(), ActionExecutionFailure> {
        if action_requires_stable_grounding(action) {
            let invalidated = *self.invalidated_grounding.lock().map_err(|_| {
                ActionExecutionFailure::not_executed(ProtocolError {
                    retryable: true,
                    ..ProtocolError::internal("batch grounding state is unavailable")
                })
            })?;
            if let Some(failure) = invalidated {
                return Err(ActionExecutionFailure::not_executed(
                    failure.protocol_error(),
                ));
            }
        }
        let include_windows = matches!(action, Action::Window { .. } | Action::Workspace { .. })
            || matches!(&self.grounding.source, SourceSelector::Window { .. });
        let snapshot = self.inspector.inspect(include_windows).map_err(|error| {
            ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                format!("could not revalidate desktop state before action: {error}"),
                true,
            ))
        })?;
        let mut current_grounding = self.grounding.clone();
        current_grounding.cursor_position = *self.cursor_position.lock().map_err(|_| {
            ActionExecutionFailure::not_executed(ProtocolError {
                retryable: true,
                ..ProtocolError::internal("batch cursor grounding state is unavailable")
            })
        })?;
        validate_grounding(
            &current_grounding,
            &snapshot.outputs,
            &snapshot.windows,
            &snapshot.workspaces,
            snapshot.focused_window.as_ref(),
            std::slice::from_ref(action),
        )
        .map_err(|failure| ActionExecutionFailure::not_executed(failure.protocol_error()))
    }

    /// The windows whose elements `operation` may act on: the one the cited
    /// observation had focused and the one it named to read elements of. An
    /// element is given focus in the first alone, where it can be seen to
    /// take it.
    fn element_windows(&self, operation: &AccessibilityOperation) -> Vec<&WindowId> {
        let named = self
            .grounding
            .accessibility_window
            .as_ref()
            .filter(|_| !matches!(operation, AccessibilityOperation::Focus {}));
        self.grounding
            .focused_window
            .as_ref()
            .into_iter()
            .chain(named)
            .collect()
    }

    /// Checks that an element of `window` may still be acted on, just before
    /// the change is sent. A window the observation named needs only to be
    /// on screen still; any other has to have kept the focus it was observed
    /// with. A Stop ends the check without waiting for Niri's answer.
    fn element_window_held(
        &self,
        operation: &AccessibilityOperation,
        window: &WindowId,
        cancellation: &ExecutionToken,
    ) -> Result<(), ActionExecutionFailure> {
        let unread = |error: InspectionError| {
            ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                format!("could not read the element's window from Niri before the action: {error}"),
                true,
            ))
        };
        if matches!(operation, AccessibilityOperation::Focus {})
            || self.grounding.accessibility_window.as_ref() != Some(window)
        {
            let inspector = Arc::clone(&self.inspector);
            let focused = unless_cancelled(cancellation, move || inspector.focused_window())?;
            if focused.map_err(unread)?.as_ref() == Some(window) {
                return Ok(());
            }
            return Err(ActionExecutionFailure::not_executed(
                ProtocolError::focus_changed("focus moved to another window before input dispatch"),
            ));
        }
        let inspector = Arc::clone(&self.inspector);
        let snapshot =
            unless_cancelled(cancellation, move || inspector.inspect(true))?.map_err(unread)?;
        let shown = snapshot
            .windows
            .iter()
            .find(|current| &current.id == window)
            .is_some_and(|current| snapshot.shows(current, &self.grounding.output_id));
        if shown {
            return Ok(());
        }
        Err(ActionExecutionFailure::not_executed(ProtocolError {
            code: ErrorCode::TargetLost,
            message: format!(
                "window {}, which the element is in, has closed or is no longer on the workspace the observed output shows; nothing was sent. Observe again, naming the window, to learn which",
                window.0
            ),
            retryable: true,
        }))
    }

    fn record_pointer_position(&self, action: &Action) -> Result<(), ActionExecutionFailure> {
        if !matches!(
            action,
            Action::PointerMoveAbsolute { .. }
                | Action::PointerMoveRelative { .. }
                | Action::PointerClick { .. }
                | Action::PointerDrag { .. }
                | Action::PointerPath { .. }
        ) {
            return Ok(());
        }
        let mut cursor = self.cursor_position.lock().map_err(|_| {
            ActionExecutionFailure::indeterminate(
                ActionRoute::VirtualPointer,
                ProtocolError {
                    retryable: true,
                    ..ProtocolError::internal(
                        "batch cursor grounding state is unavailable after pointer dispatch",
                    )
                },
            )
        })?;
        *cursor = cursor_after(action, *cursor);
        Ok(())
    }

    fn record_grounding_invalidation(&self, action: &Action) -> Result<(), ActionExecutionFailure> {
        let Some(failure) = action_grounding_invalidation(action) else {
            return Ok(());
        };
        *self.invalidated_grounding.lock().map_err(|_| {
            ActionExecutionFailure::indeterminate(
                ActionRoute::NiriIpc,
                ProtocolError {
                    retryable: true,
                    ..ProtocolError::internal(
                        "batch grounding state is unavailable after desktop mutation",
                    )
                },
            )
        })? = Some(failure);
        Ok(())
    }
}

impl ActionExecutor for BatchActionExecutor {
    fn execute(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        match action {
            Action::Wait {
                predicate,
                timeout_ms,
            } => {
                let execution = self.wait(predicate, *timeout_ms, cancellation)?;
                self.focus_trail().after(action, &execution, None);
                Ok(execution)
            }
            Action::Capture { source } => {
                if cancellation.is_cancelled() {
                    Err(ActionExecutionFailure::not_executed(
                        ProtocolError::cancelled(
                            "the action batch was cancelled before this controller-owned wait or capture completed",
                        ),
                    ))
                } else {
                    self.capture(source, cancellation)
                }
            }
            _ => {
                let window = InputWindow {
                    batch: self,
                    cancellation,
                };
                self.focus_trail()
                    .before(action, self.pointer(), &window, cancellation)?;
                // After any wait for the input before it, which leaves time
                // for the desktop to change.
                self.validate_before_dispatch(action)?;
                let execution = if let Action::Accessibility { operation, .. } = action {
                    self.desktop.execute_on_element(
                        action,
                        &self.element_windows(operation),
                        &|window| self.element_window_held(operation, window, cancellation),
                        cancellation,
                    )?
                } else if matches!(action, Action::Text { .. }) && self.focus_trail().input_sent() {
                    self.desktop.execute_behind_input(
                        action,
                        self.grounding.focused_window.as_ref(),
                        cancellation,
                    )?
                } else if matches!(
                    action,
                    Action::Text { .. } | Action::Key { .. } | Action::KeyChord { .. }
                ) {
                    self.desktop.execute_with_focus(
                        action,
                        self.grounding.focused_window.as_ref(),
                        cancellation,
                    )?
                } else if matches!(action, Action::Window { .. } | Action::Workspace { .. }) {
                    self.desktop.execute_with_recheck(
                        action,
                        &|| self.validate_before_dispatch(action),
                        cancellation,
                    )?
                } else {
                    self.desktop.execute(action, cancellation)?
                };
                self.record_pointer_position(action)?;
                self.record_grounding_invalidation(action)?;
                self.focus_trail().after(action, &execution, self.pointer());
                Ok(execution)
            }
        }
    }
}

/// The window that had focus in the observation the batch cites, which its
/// keyboard input goes to.
struct InputWindow<'a> {
    batch: &'a BatchActionExecutor,
    cancellation: &'a ExecutionToken,
}

impl InputWindow<'_> {
    fn find(&self) -> Result<Option<(WindowState, NiriSnapshot)>, ProtocolError> {
        let Some(id) = &self.batch.grounding.focused_window else {
            return Ok(None);
        };
        let snapshot = self.batch.snapshot_windows()?;
        let window = snapshot.windows.iter().find(|window| window.id == *id);
        Ok(window.cloned().map(|window| (window, snapshot)))
    }
}

impl FocusSight for InputWindow<'_> {
    fn view(&self, known: Option<&ElementHandle>) -> Result<FocusView, ProtocolError> {
        let Some(accessibility) = &self.batch.accessibility else {
            return Ok(FocusView::Unseen(
                "this desktop has no accessibility backend".to_owned(),
            ));
        };
        let Some((window, desktop)) = self.find()? else {
            return Ok(FocusView::Unseen("no window has focus".to_owned()));
        };
        accessibility.focus_view(&window, &desktop.windows, known, self.cancellation)
    }

    /// Where Niri says that the window is or, as it does not say for a tiled
    /// one, where a picture of its output shows it.
    fn place(&self, point: LogicalPoint) -> Result<Option<LogicalRect>, ProtocolError> {
        if self.batch.accessibility.is_none() {
            return Ok(None);
        }
        let Some((window, desktop)) = self.find()? else {
            return Ok(None);
        };
        if window.logical_bounds.is_some() {
            return Ok(window.logical_bounds);
        }
        let output = desktop
            .outputs
            .iter()
            .find(|output| Some(&output.id) == window.output_id.as_ref());
        let (Some(output), Some(size)) = (output, window.logical_size) else {
            return Ok(None);
        };
        let screen = output.logical_bounds;
        if (size.width, size.height) == (screen.width, screen.height) {
            return Ok(Some(screen));
        }
        let picture = self
            .batch
            .capturer
            .capture_application_output(&output.name)
            .map_err(|error| ProtocolError::backend_failure(error.to_string(), true))?;
        Ok(decode(&picture.png).and_then(|picture| window_place(&picture, screen, size, point)))
    }

    fn under(
        &self,
        element: &ElementHandle,
        window: LogicalRect,
        point: LogicalPoint,
    ) -> Result<bool, ProtocolError> {
        self.batch
            .accessibility
            .as_ref()
            .map_or(Ok(false), |accessibility| {
                accessibility.element_under(element, window, point, self.cancellation)
            })
    }

    fn held(&self) -> Result<(), ActionExecutionFailure> {
        let focused = self.batch.inspector.focused_window().map_err(|error| {
            ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                format!("could not read Niri's focused window before input dispatch: {error}"),
                true,
            ))
        })?;
        require_same_window(
            self.batch.grounding.focused_window.as_ref(),
            focused.as_ref(),
        )
    }
}

/// What `ask` answers, or a refusal as soon as `cancellation` is cancelled:
/// the question is then left to end by itself, its answer unused.
fn unless_cancelled<T: Send + 'static>(
    cancellation: &ExecutionToken,
    ask: impl FnOnce() -> T + Send + 'static,
) -> Result<T, ActionExecutionFailure> {
    let (answer, answered) = mpsc::channel();
    thread::spawn(move || {
        let _ = answer.send(ask());
    });
    loop {
        match answered.recv_timeout(CANCELLATION_POLL) {
            Ok(answer) => return Ok(answer),
            Err(RecvTimeoutError::Timeout) if cancellation.is_cancelled() => {
                return Err(ActionExecutionFailure::not_executed(
                    ProtocolError::cancelled(
                        "the action batch was cancelled while Niri was asked about the element's window; nothing was sent",
                    ),
                ));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(ActionExecutionFailure::not_executed(
                    ProtocolError::internal("the check of the element's window ended early"),
                ));
            }
        }
    }
}

fn action_requires_stable_grounding(action: &Action) -> bool {
    matches!(
        action,
        Action::PointerMoveAbsolute { .. }
            | Action::PointerMoveRelative { .. }
            | Action::PointerButton { .. }
            | Action::PointerClick { .. }
            | Action::PointerDrag { .. }
            | Action::PointerPath { .. }
            | Action::Scroll { .. }
            | Action::Key { .. }
            | Action::KeyChord { .. }
            | Action::Text { .. }
            | Action::Accessibility { .. }
    )
}

fn action_grounding_invalidation(action: &Action) -> Option<GroundingFailure> {
    match action {
        Action::Window {
            operation: WindowOperation::Focus {},
            ..
        }
        | Action::Workspace {
            operation: WorkspaceOperation::Focus {},
            ..
        } => Some(GroundingFailure::FocusChanged),
        Action::Window {
            operation: WindowOperation::Close {},
            ..
        } => Some(GroundingFailure::TargetLost),
        Action::Window {
            operation:
                WindowOperation::MoveToWorkspace { .. }
                | WindowOperation::MoveToOutput { .. }
                | WindowOperation::SetSize { .. },
            ..
        }
        | Action::Workspace {
            operation: WorkspaceOperation::MoveToOutput { .. },
            ..
        } => Some(GroundingFailure::GeometryChanged),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use waldo_action::execute_batch;
    use waldo_controller::test_batch::token;
    use waldo_protocol::{
        InputState, LogicalDelta, LogicalPoint, LogicalRect, OutputId, OutputState,
        OutputTransform, PointerButton, ReceiptStatus, WindowState, WorkspaceId, WorkspaceState,
    };
    use waldo_screencopy::UnavailableCapturer;

    use super::*;

    struct FixedInspector(NiriSnapshot);

    impl SessionInspector for FixedInspector {
        fn inspect(&self, _include_windows: bool) -> Result<NiriSnapshot, InspectionError> {
            Ok(self.0.clone())
        }
    }

    #[derive(Default)]
    struct CountingExecutor(AtomicUsize);

    #[derive(Default)]
    struct RecordingExecutor {
        actions: Mutex<Vec<Action>>,
        fail_on_attempt: Option<usize>,
    }

    impl ActionExecutor for CountingExecutor {
        fn execute(
            &self,
            _action: &Action,
            _cancellation: &ExecutionToken,
        ) -> Result<ActionExecution, ActionExecutionFailure> {
            self.0.fetch_add(1, Ordering::Relaxed);
            Ok(ActionRoute::NiriIpc.into())
        }
    }

    impl ActionExecutor for RecordingExecutor {
        fn execute(
            &self,
            action: &Action,
            _cancellation: &ExecutionToken,
        ) -> Result<ActionExecution, ActionExecutionFailure> {
            let mut actions = self.actions.lock().expect("recording executor lock");
            let attempt = actions.len();
            actions.push(action.clone());
            if self.fail_on_attempt == Some(attempt) {
                return Err(ActionExecutionFailure::not_executed(
                    ProtocolError::backend_failure("deliberate pointer dispatch failure", true),
                ));
            }
            Ok(ActionRoute::VirtualPointer.into())
        }
    }

    #[test]
    fn keys_and_chords_pass_the_observed_window_to_dispatch() {
        struct GroundedDispatch;

        impl ActionExecutor for GroundedDispatch {
            fn execute(
                &self,
                _: &Action,
                _: &ExecutionToken,
            ) -> Result<ActionExecution, ActionExecutionFailure> {
                panic!("dispatch must receive the observation's focused window")
            }

            fn execute_with_focus(
                &self,
                _: &Action,
                window: Option<&WindowId>,
                _: &ExecutionToken,
            ) -> Result<ActionExecution, ActionExecutionFailure> {
                assert_eq!(window, Some(&WindowId("17".into())));
                Ok(ActionRoute::VirtualKeyboard.into())
            }
        }

        let executor = BatchActionExecutor::new(
            Arc::new(GroundedDispatch),
            Arc::new(FixedInspector(snapshot())),
            Arc::new(UnavailableCapturer),
            None,
            grounding(),
            BTreeMap::new(),
        );
        let actions = [
            Action::Key {
                key: "shift".into(),
                state: InputState::Pressed,
            },
            Action::KeyChord {
                keys: vec!["shift".into()],
            },
        ];
        let result = execute_batch(&executor, &actions, &token());
        assert_eq!(result.receipts.len(), actions.len());
        assert!(
            result
                .receipts
                .iter()
                .all(|receipt| receipt.status == ReceiptStatus::Executed)
        );
    }

    /// Acts on an element of its window, as the accessibility backend does:
    /// refused unless grounded there, then sent only if the window is held.
    struct ElementIn {
        window: WindowId,
        sent: AtomicUsize,
    }

    impl ActionExecutor for ElementIn {
        fn execute(
            &self,
            _: &Action,
            _: &ExecutionToken,
        ) -> Result<ActionExecution, ActionExecutionFailure> {
            panic!("an accessibility action must be dispatched with its windows")
        }

        fn execute_on_element(
            &self,
            _: &Action,
            windows: &[&WindowId],
            window_held: &dyn Fn(&WindowId) -> Result<(), ActionExecutionFailure>,
            _: &ExecutionToken,
        ) -> Result<ActionExecution, ActionExecutionFailure> {
            if !windows.contains(&&self.window) {
                return Err(ActionExecutionFailure::not_executed(ProtocolError {
                    code: ErrorCode::StaleAccessibilityTarget,
                    message: "not grounded in the element's window".into(),
                    retryable: false,
                }));
            }
            window_held(&self.window)?;
            self.sent.fetch_add(1, Ordering::Relaxed);
            Ok(ActionRoute::Accessibility.into())
        }
    }

    /// The focused window 17 with window 18 beside it, both on the workspace
    /// the output shows, and a workspace it does not show.
    fn side_by_side() -> NiriSnapshot {
        let mut current = snapshot();
        current.workspaces = [(1, true), (2, false)]
            .map(|(id, active)| WorkspaceState {
                id: WorkspaceId::new(id),
                index: 1,
                name: None,
                output_id: Some(OutputId("DP-1".into())),
                focused: active,
                active,
            })
            .into();
        current.windows[0].workspace_id = Some(WorkspaceId::new(1));
        let mut beside = current.windows[0].clone();
        beside.id = WindowId("18".into());
        beside.focused = false;
        current.windows.push(beside);
        current
    }

    /// A desktop that changes once it has first been read.
    struct Changing {
        read: AtomicUsize,
        first: NiriSnapshot,
        then: NiriSnapshot,
    }

    impl SessionInspector for Changing {
        fn inspect(&self, _: bool) -> Result<NiriSnapshot, InspectionError> {
            Ok(if self.read.fetch_add(1, Ordering::SeqCst) == 0 {
                self.first.clone()
            } else {
                self.then.clone()
            })
        }
    }

    /// The refusal code of one operation on an element of `window`, or
    /// `None` where it was sent.
    fn act_on_element(
        window: &str,
        named: Option<&str>,
        operation: AccessibilityOperation,
        current: NiriSnapshot,
    ) -> Option<ErrorCode> {
        act_on_element_while(window, named, operation, Arc::new(FixedInspector(current)))
    }

    fn act_on_element_while(
        window: &str,
        named: Option<&str>,
        operation: AccessibilityOperation,
        inspector: Arc<dyn SessionInspector>,
    ) -> Option<ErrorCode> {
        let desktop = Arc::new(ElementIn {
            window: WindowId(window.into()),
            sent: AtomicUsize::new(0),
        });
        let mut recorded = grounding();
        recorded.accessibility_window = named.map(|id| WindowId(id.into()));
        let executor = BatchActionExecutor::new(
            desktop.clone(),
            inspector,
            Arc::new(UnavailableCapturer),
            None,
            recorded,
            BTreeMap::new(),
        );
        let action = Action::Accessibility {
            element: waldo_protocol::ElementHandle("element-1".into()),
            operation,
        };
        let refusal = executor
            .execute(&action, &token())
            .err()
            .map(|failure| failure.error().code);
        assert_eq!(
            desktop.sent.load(Ordering::Relaxed),
            usize::from(refusal.is_none())
        );
        refusal
    }

    fn press() -> AccessibilityOperation {
        AccessibilityOperation::Invoke {
            action: "click".into(),
        }
    }

    #[test]
    fn an_element_of_the_named_window_is_reached_wherever_focus_is() {
        assert_eq!(
            act_on_element("18", Some("18"), press(), side_by_side()),
            None
        );
        // Focus that moves to a third window, or to none, changes nothing.
        for focused in [Some(WindowId("19".into())), None] {
            let mut moved = side_by_side();
            moved.focused_window = focused;
            assert_eq!(act_on_element("18", Some("18"), press(), moved), None);
        }
    }

    #[test]
    fn an_element_of_a_window_the_observation_did_not_record_is_refused() {
        for named in [None, Some("17"), Some("19")] {
            assert_eq!(
                act_on_element("18", named, press(), side_by_side()),
                Some(ErrorCode::StaleAccessibilityTarget),
                "{named:?}"
            );
        }
    }

    #[test]
    fn an_element_of_the_named_window_is_refused_once_the_window_is_off_screen() {
        let mut closed = side_by_side();
        closed.windows.pop();
        let mut hidden = side_by_side();
        hidden.windows[1].workspace_id = Some(WorkspaceId::new(2));
        for current in [closed, hidden] {
            assert_eq!(
                act_on_element("18", Some("18"), press(), current),
                Some(ErrorCode::TargetLost)
            );
        }
    }

    #[test]
    fn focus_that_moves_once_the_batch_was_checked_sends_no_element_action() {
        for (named, operation) in [
            (None, press()),
            (Some("17"), AccessibilityOperation::Focus {}),
        ] {
            let mut moved = side_by_side();
            moved.focused_window = Some(WindowId("18".into()));
            let changing = Changing {
                read: AtomicUsize::new(0),
                first: side_by_side(),
                then: moved,
            };
            assert_eq!(
                act_on_element_while("17", named, operation, Arc::new(changing)),
                Some(ErrorCode::FocusChanged)
            );
        }
    }

    #[test]
    fn an_unnamed_window_and_a_focus_operation_need_the_window_to_keep_focus() {
        let mut moved = side_by_side();
        moved.focused_window = Some(WindowId("18".into()));
        assert_eq!(act_on_element("17", None, press(), side_by_side()), None);
        assert_eq!(
            act_on_element("17", None, press(), moved),
            Some(ErrorCode::FocusChanged)
        );
        let focus = || AccessibilityOperation::Focus {};
        assert_eq!(
            act_on_element("17", Some("17"), focus(), side_by_side()),
            None
        );
        assert_eq!(
            act_on_element("18", Some("18"), focus(), side_by_side()),
            Some(ErrorCode::StaleAccessibilityTarget)
        );
    }

    #[test]
    fn a_stop_does_not_wait_for_niri_to_say_whether_the_window_is_held() {
        /// Answers the check before dispatch, and not the one about the
        /// element's window until the test lets it.
        struct Unanswering {
            inspections: AtomicUsize,
            asked: ExecutionToken,
            released: Mutex<mpsc::Receiver<()>>,
        }
        impl SessionInspector for Unanswering {
            fn inspect(&self, _: bool) -> Result<NiriSnapshot, InspectionError> {
                if self.inspections.fetch_add(1, Ordering::SeqCst) > 0 {
                    self.asked.cancel();
                    // Far longer than a Stop may take, and not for ever, so
                    // that a check that waits for this fails the test.
                    let released = self.released.lock().unwrap();
                    let _ = released.recv_timeout(Duration::from_secs(20));
                }
                Ok(side_by_side())
            }
        }

        // The focused window's check and the named window's.
        for (window, named) in [("17", None), ("18", Some("18"))] {
            let cancellation = token();
            let (release, released) = mpsc::channel();
            let desktop = Arc::new(ElementIn {
                window: WindowId(window.into()),
                sent: AtomicUsize::new(0),
            });
            let mut recorded = grounding();
            recorded.accessibility_window = named.map(|id: &str| WindowId(id.into()));
            let executor = BatchActionExecutor::new(
                desktop.clone(),
                Arc::new(Unanswering {
                    inspections: AtomicUsize::new(0),
                    asked: cancellation.clone(),
                    released: Mutex::new(released),
                }),
                Arc::new(UnavailableCapturer),
                None,
                recorded,
                BTreeMap::new(),
            );
            let action = Action::Accessibility {
                element: waldo_protocol::ElementHandle("element-1".into()),
                operation: press(),
            };
            // Niri has still not answered when this returns.
            let started = Instant::now();
            let failure = executor.execute(&action, &cancellation).unwrap_err();
            assert!(started.elapsed() < Duration::from_secs(20));
            assert!(matches!(
                failure,
                ActionExecutionFailure::NotExecuted { .. }
            ));
            assert_eq!(failure.error().code, ErrorCode::Cancelled);
            assert_eq!(desktop.sent.load(Ordering::Relaxed), 0);
            drop(release);
        }
    }

    #[test]
    fn a_stop_while_an_element_is_read_ends_the_wait_as_cancelled() {
        use waldo_accessibility::scripted::{Answer, ScriptedBus};

        // The application answers the read the Stop comes behind, or never
        // does. The predicate holds, so only the Stop fails the wait.
        for answered in [true, false] {
            for state in [false, true] {
                let stopping = Arc::new(Mutex::new(None::<ExecutionToken>));
                let bus = ScriptedBus::start("", (0, 0), {
                    let stopping = stopping.clone();
                    move |_, _| match &*stopping.lock().unwrap() {
                        Some(cancellation) => {
                            cancellation.cancel();
                            if answered {
                                Answer::AsUsual
                            } else {
                                Answer::Never
                            }
                        }
                        None => Answer::AsUsual,
                    }
                });
                let accessibility =
                    Arc::new(AccessibilityBackend::initialise(&bus.endpoints()).unwrap());
                let window = bus.window("17");
                let cancellation = token();
                let element = accessibility
                    .focused_element(&window, std::slice::from_ref(&window), &cancellation)
                    .unwrap()
                    .unwrap();
                let executor = BatchActionExecutor::new(
                    Arc::new(CountingExecutor::default()),
                    Arc::new(FixedInspector(snapshot())),
                    Arc::new(UnavailableCapturer),
                    Some(accessibility),
                    grounding(),
                    BTreeMap::new(),
                );
                let wait = Action::Wait {
                    predicate: if state {
                        Predicate::ElementState {
                            element,
                            state: "focused".into(),
                            present: true,
                        }
                    } else {
                        Predicate::ElementExists { element }
                    },
                    timeout_ms: 0,
                };
                assert!(executor.execute(&wait, &cancellation).is_ok());

                *stopping.lock().unwrap() = Some(cancellation.clone());
                let started = Instant::now();
                let failure = executor.execute(&wait, &cancellation).unwrap_err();
                assert!(matches!(
                    failure,
                    ActionExecutionFailure::NotExecuted { .. }
                ));
                assert_eq!(failure.error().code, ErrorCode::Cancelled);
                // Unanswered, the call itself would end after two seconds.
                assert!(started.elapsed() < Duration::from_millis(1900));
            }
        }
    }

    #[test]
    fn window_and_workspace_operations_are_rechecked_against_the_desktop_at_dispatch() {
        /// Answers the batch's check before dispatch with the window and
        /// the workspace present, and every later inspection with both gone.
        /// It lists windows only where they are asked for, as Niri's does.
        struct TargetsGo(AtomicUsize);

        impl SessionInspector for TargetsGo {
            fn inspect(&self, include_windows: bool) -> Result<NiriSnapshot, InspectionError> {
                let mut current = snapshot();
                if !include_windows {
                    current.windows.clear();
                }
                if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                    current.workspaces = vec![waldo_protocol::WorkspaceState {
                        id: waldo_protocol::WorkspaceId::new(1),
                        index: 1,
                        name: None,
                        output_id: Some(OutputId("DP-1".into())),
                        focused: true,
                        active: true,
                    }];
                } else {
                    current.windows.clear();
                    current.focused_window = None;
                }
                Ok(current)
            }
        }

        /// Waits as though for a place in a full queue, then rechecks.
        struct QueuedDispatch;

        impl ActionExecutor for QueuedDispatch {
            fn execute(
                &self,
                _: &Action,
                _: &ExecutionToken,
            ) -> Result<ActionExecution, ActionExecutionFailure> {
                panic!("a window or workspace operation must be dispatched with its recheck")
            }

            fn execute_with_recheck(
                &self,
                _: &Action,
                recheck: &dyn Fn() -> Result<(), ActionExecutionFailure>,
                _: &ExecutionToken,
            ) -> Result<ActionExecution, ActionExecutionFailure> {
                recheck()?;
                Ok(ActionRoute::NiriIpc.into())
            }
        }

        for action in [
            Action::Window {
                window_id: WindowId("17".into()),
                operation: WindowOperation::Focus {},
            },
            Action::Workspace {
                workspace_id: waldo_protocol::WorkspaceId::new(1),
                operation: WorkspaceOperation::Focus {},
            },
        ] {
            let inspector = Arc::new(TargetsGo(AtomicUsize::new(0)));
            let executor = BatchActionExecutor::new(
                Arc::new(QueuedDispatch),
                inspector.clone(),
                Arc::new(UnavailableCapturer),
                None,
                grounding(),
                BTreeMap::new(),
            );
            let execution = execute_batch(&executor, std::slice::from_ref(&action), &token());
            assert_eq!(inspector.0.load(Ordering::SeqCst), 2, "{action:?}");
            assert_ne!(
                execution.receipts[0].status,
                ReceiptStatus::Executed,
                "{action:?}"
            );
        }
    }

    #[test]
    fn a_clipboard_action_is_refused_once_focus_moves_while_the_batch_runs() {
        /// Moves the focus to another window after the first action's check.
        struct FocusMoves(AtomicUsize);

        impl SessionInspector for FocusMoves {
            fn inspect(&self, _include_windows: bool) -> Result<NiriSnapshot, InspectionError> {
                let mut current = snapshot();
                if self.0.fetch_add(1, Ordering::SeqCst) > 0 {
                    current.focused_window = Some(WindowId("18".into()));
                }
                Ok(current)
            }
        }

        let read = Action::ClipboardRead {
            mime_type: "text/plain".into(),
        };
        let desktop = Arc::new(CountingExecutor::default());
        let executor = BatchActionExecutor::new(
            desktop.clone(),
            Arc::new(FocusMoves(AtomicUsize::new(0))),
            Arc::new(UnavailableCapturer),
            None,
            grounding(),
            BTreeMap::new(),
        );
        let execution = execute_batch(&executor, &[read.clone(), read], &token());

        assert_eq!(execution.receipts[0].status, ReceiptStatus::Executed);
        assert_eq!(execution.receipts[1].status, ReceiptStatus::Failed);
        assert_eq!(
            execution.receipts[1].error.as_ref().map(|error| error.code),
            Some(ErrorCode::FocusChanged)
        );
        assert_eq!(desktop.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn executed_absolute_motion_grounds_following_button_and_scroll_dispatch() {
        let desktop = Arc::new(RecordingExecutor::default());
        let mut recorded = grounding();
        recorded.cursor_position = None;
        let executor = BatchActionExecutor::new(
            desktop.clone(),
            Arc::new(FixedInspector(snapshot())),
            Arc::new(UnavailableCapturer),
            None,
            recorded,
            BTreeMap::new(),
        );
        let actions = vec![
            Action::PointerMoveAbsolute {
                position: LogicalPoint { x: 100.0, y: 100.0 },
            },
            Action::PointerButton {
                button: PointerButton::Primary,
                state: InputState::Pressed,
            },
            Action::PointerButton {
                button: PointerButton::Primary,
                state: InputState::Released,
            },
            Action::Scroll {
                delta: LogicalDelta { x: 2.0, y: 3.0 },
            },
        ];

        let execution = execute_batch(&executor, &actions, &token());

        assert_eq!(
            execution
                .receipts
                .iter()
                .map(|receipt| receipt.status)
                .collect::<Vec<_>>(),
            vec![ReceiptStatus::Executed; 4]
        );
        assert_eq!(*desktop.actions.lock().expect("recorded actions"), actions);
    }

    #[test]
    fn failed_absolute_motion_prevents_following_pointer_dispatch() {
        let desktop = Arc::new(RecordingExecutor {
            actions: Mutex::new(Vec::new()),
            fail_on_attempt: Some(0),
        });
        let mut recorded = grounding();
        recorded.cursor_position = None;
        let executor = BatchActionExecutor::new(
            desktop.clone(),
            Arc::new(FixedInspector(snapshot())),
            Arc::new(UnavailableCapturer),
            None,
            recorded,
            BTreeMap::new(),
        );
        let actions = [
            Action::PointerMoveAbsolute {
                position: LogicalPoint { x: 100.0, y: 100.0 },
            },
            Action::PointerButton {
                button: PointerButton::Primary,
                state: InputState::Pressed,
            },
        ];

        let execution = execute_batch(&executor, &actions, &token());

        assert_eq!(execution.receipts[0].status, ReceiptStatus::Failed);
        assert_eq!(execution.receipts[1].status, ReceiptStatus::NotExecuted);
        assert_eq!(desktop.actions.lock().expect("recorded actions").len(), 1);
    }

    #[test]
    fn compositor_mutation_invalidates_later_application_input_without_waiting_for_ipc_state() {
        let desktop = Arc::new(CountingExecutor::default());
        let executor = BatchActionExecutor::new(
            desktop.clone(),
            Arc::new(FixedInspector(snapshot())),
            Arc::new(UnavailableCapturer),
            None,
            grounding(),
            BTreeMap::new(),
        );
        let actions = [
            Action::Window {
                window_id: WindowId("17".into()),
                operation: WindowOperation::SetSize {
                    width: 420,
                    height: 380,
                },
            },
            Action::PointerClick {
                position: LogicalPoint { x: 100.0, y: 100.0 },
                button: PointerButton::Primary,
                count: 1,
            },
        ];

        let execution = execute_batch(&executor, &actions, &token());

        assert_eq!(desktop.0.load(Ordering::Relaxed), 1);
        assert_eq!(execution.receipts[0].status, ReceiptStatus::Executed);
        assert_eq!(execution.receipts[1].status, ReceiptStatus::Failed);
        assert_eq!(
            execution.stop_reason,
            waldo_protocol::StopReason::GeometryChanged
        );
        assert_eq!(
            execution.receipts[1].error.as_ref().map(|error| error.code),
            Some(ErrorCode::GeometryChanged)
        );
        assert_eq!(execution.first_not_executed, Some(1));
    }

    /// Answers a window read as `snapshot` has it, with a Stop arriving while
    /// the read is under way.
    struct StoppedDuringRead {
        snapshot: NiriSnapshot,
        stop: ExecutionToken,
    }

    impl SessionInspector for StoppedDuringRead {
        fn inspect(&self, _include_windows: bool) -> Result<NiriSnapshot, InspectionError> {
            self.stop.cancel();
            Ok(self.snapshot.clone())
        }
    }

    fn wait_stopped_during_read(predicate: Predicate, timeout_ms: u32) -> ProtocolError {
        let token = token();
        let executor = BatchActionExecutor::new(
            Arc::new(CountingExecutor::default()),
            Arc::new(StoppedDuringRead {
                snapshot: snapshot(),
                stop: token.clone(),
            }),
            Arc::new(UnavailableCapturer),
            None,
            grounding(),
            BTreeMap::new(),
        );
        executor
            .execute(
                &Action::Wait {
                    predicate,
                    timeout_ms,
                },
                &token,
            )
            .expect_err("a wait whose read a Stop interrupted is not receipted as executed")
            .error()
            .clone()
    }

    #[test]
    fn a_window_read_that_holds_after_a_stop_reports_the_wait_cancelled() {
        for predicate in [
            Predicate::WindowExists {
                window_id: WindowId("17".into()),
            },
            Predicate::FocusedWindow {
                window_id: WindowId("17".into()),
            },
        ] {
            assert_eq!(
                wait_stopped_during_read(predicate, 1_000).code,
                ErrorCode::Cancelled
            );
        }
    }

    #[test]
    fn a_window_read_that_fails_at_the_deadline_after_a_stop_reports_the_wait_cancelled() {
        for predicate in [
            Predicate::WindowExists {
                window_id: WindowId("99".into()),
            },
            Predicate::FocusedWindow {
                window_id: WindowId("99".into()),
            },
        ] {
            assert_eq!(
                wait_stopped_during_read(predicate, 0).code,
                ErrorCode::Cancelled
            );
        }
    }

    fn grounding() -> ObservationGrounding {
        ObservationGrounding {
            source: SourceSelector::Output {
                output_id: OutputId("DP-1".into()),
            },
            output_id: OutputId("DP-1".into()),
            output_logical_bounds: bounds(1920.0, 1080.0),
            observed_logical_bounds: bounds(1920.0, 1080.0),
            scale: 1.0,
            transform: OutputTransform::Normal,
            focused_window: Some(WindowId("17".into())),
            include_accessibility: false,
            accessibility_window: None,
            cursor_position: Some(LogicalPoint { x: 10.0, y: 10.0 }),
            frame_fingerprint: 0,
            application_frame_fingerprint: 0,
            application_pixels: None,
        }
    }

    fn snapshot() -> NiriSnapshot {
        let mut snapshot = NiriSnapshot::unavailable("test fixture");
        snapshot.outputs = vec![OutputState {
            id: OutputId("DP-1".into()),
            name: "DP-1".into(),
            logical_bounds: bounds(1920.0, 1080.0),
            pixel_size: None,
            scale: 1.0,
            transform: OutputTransform::Normal,
            focused: true,
        }];
        snapshot.windows = vec![WindowState {
            id: WindowId("17".into()),
            title: None,
            application_id: None,
            pid: None,
            logical_size: None,
            logical_bounds: None,
            is_floating: true,
            capture: waldo_protocol::WindowCaptureCapability {
                available: true,
                limitation: None,
            },
            focused: true,
            workspace_id: None,
            output_id: Some(OutputId("DP-1".into())),
        }];
        snapshot.focused_window = Some(WindowId("17".into()));
        snapshot
    }

    fn bounds(width: f64, height: f64) -> LogicalRect {
        LogicalRect {
            origin: LogicalPoint { x: 0.0, y: 0.0 },
            width,
            height,
        }
    }
}
