//! Text sent into a window whose one field answers as the test decides.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};

use waldo_accessibility::{
    AccessibilityBackend,
    scripted::{Answer, Field, ScriptedBus},
};
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_controller::{ExecutionToken, test_batch::token};
use waldo_niri::{InspectionError, NiriSnapshot, SessionInspector};
use waldo_protocol::{
    Action, ActionRoute, ErrorCode, ProtocolError, TextRoutePreference, WindowId, WindowState,
};

use super::{TestClipboard, TestKeyboard};
use crate::executor::DesktopActionExecutor;

/// A desktop of these windows, the first of which has focus.
struct Windows(Vec<WindowState>);

impl SessionInspector for Windows {
    fn inspect(&self, _: bool) -> Result<NiriSnapshot, InspectionError> {
        let mut snapshot = NiriSnapshot::unavailable("test fixture");
        snapshot.focused_window = Some(self.0[0].id.clone());
        snapshot.windows = self.0.clone();
        Ok(snapshot)
    }
}

struct Desktop {
    executor: DesktopActionExecutor<TestClipboard, TestKeyboard>,
    keys: Arc<Mutex<Vec<Action>>>,
    runtime: tokio::runtime::Runtime,
    /// Declared after the executor, which is connected to it.
    bus: ScriptedBus,
}

impl Desktop {
    fn new(
        script: impl Fn(&str, &mut Field) -> Answer + Send + Sync + 'static,
        beside: impl FnOnce(&ScriptedBus) -> Vec<WindowState>,
    ) -> Self {
        let bus = ScriptedBus::start("before", (6, 6), script);
        let mut windows = vec![bus.window("17")];
        windows.extend(beside(&bus));
        let keys = Arc::new(Mutex::new(Vec::new()));
        let executor = DesktopActionExecutor::with_backends(
            bus.endpoints(),
            Arc::new(Windows(windows)),
            Some(Arc::new(
                AccessibilityBackend::initialise(&bus.endpoints()).unwrap(),
            )),
            Arc::new(|| panic!("the injected keyboard needs no layout discovery")),
            &waldo_settings::Settings::from_sources(None, [], None).unwrap(),
            Err(ProtocolError::internal("this test needs no pointer")),
            Ok(TestKeyboard {
                observed: keys.clone(),
                refusal: None,
                release_limitation: None,
            }),
            Ok(TestClipboard::default()),
        )
        .unwrap();
        Self {
            executor,
            keys,
            runtime: tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .unwrap(),
            bus,
        }
    }

    fn text(
        &self,
        route: TextRoutePreference,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.enter("XY", route, cancellation)
    }

    fn enter(
        &self,
        text: &str,
        route: TextRoutePreference,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let _runtime = self.runtime.enter();
        self.executor.execute_with_focus(
            &Action::Text {
                text: text.into(),
                route,
            },
            Some(&WindowId("17".into())),
            cancellation,
        )
    }

    /// Enters text that follows other input in its batch.
    fn enter_behind_input(
        &self,
        text: &str,
        route: TextRoutePreference,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let _runtime = self.runtime.enter();
        self.executor.execute_behind_input(
            &Action::Text {
                text: text.into(),
                route,
            },
            Some(&WindowId("17".into())),
            &token(),
        )
    }

    /// Whether the keyboard was given text to type, and not only a chord.
    fn typed(&self) -> bool {
        self.keys
            .lock()
            .unwrap()
            .iter()
            .any(|action| matches!(action, Action::Text { .. }))
    }

    fn clipboard(&self) -> &TestClipboard {
        self.executor.clipboard.as_ref().unwrap()
    }

    fn sent_keys(&self) -> usize {
        self.keys.lock().unwrap().len()
    }
}

/// A script under which whether the field has focus cannot be read once
/// `last` has been asked `times` times.
fn focus_unread_after(
    last: &'static str,
    times: usize,
    never: bool,
) -> impl Fn(&str, &mut Field) -> Answer + Send + Sync + 'static {
    let asked = AtomicUsize::new(0);
    move |call, _| {
        if call == last {
            asked.fetch_add(1, Ordering::Relaxed);
        }
        match call {
            "Accessible.GetState" if asked.load(Ordering::Relaxed) >= times => {
                if never {
                    Answer::Never
                } else {
                    Answer::Error
                }
            }
            _ => Answer::AsUsual,
        }
    }
}

/// The paste was refused as `reason` says, by the check that says so.
fn assert_stale(result: Result<ActionExecution, ActionExecutionFailure>, reason: &str) {
    let failure = result.unwrap_err();
    assert!(
        matches!(failure, ActionExecutionFailure::NotExecuted { .. }),
        "{failure:?}"
    );
    assert_eq!(
        failure.error().code,
        ErrorCode::StaleAccessibilityTarget,
        "{failure:?}"
    );
    assert!(failure.error().message.contains(reason), "{failure:?}");
}

#[test]
fn a_paste_is_refused_where_the_field_does_not_show_it_still_has_focus() {
    for never in [false, true] {
        // The search asks for the identity of the application, the window
        // and last the field, and nothing after that shows the field's
        // focus: the clipboard is left alone.
        let desktop = Desktop::new(
            focus_unread_after("Accessible.AccessibleId", 3, never),
            |_| vec![],
        );
        assert_stale(
            desktop.text(TextRoutePreference::ClipboardPaste, &token()),
            "before text dispatch",
        );
        assert!(!desktop.clipboard().offered.load(Ordering::Relaxed));
        assert_eq!(desktop.sent_keys(), 0);

        // Focus is shown before the clipboard is replaced and not as the
        // paste is prepared: the clipboard is put back.
        let desktop = Desktop::new(
            focus_unread_after("Text.CharacterCount", 1, never),
            |_| vec![],
        );
        assert_stale(
            desktop.text(TextRoutePreference::ClipboardPaste, &token()),
            "nothing was pasted",
        );
        assert!(desktop.clipboard().offered.load(Ordering::Relaxed));
        assert!(desktop.clipboard().restored.load(Ordering::Relaxed));
        assert_eq!(desktop.sent_keys(), 0);
    }
}

/// A script under which the application is slow to say whether the field has
/// focus, once the search for the field is over.
fn slow_to_show_focus() -> impl Fn(&str) + Send + Sync + 'static {
    let searched = AtomicUsize::new(0);
    move |call| match call {
        "Accessible.AccessibleId" => {
            searched.fetch_add(1, Ordering::Relaxed);
        }
        "Accessible.GetState" if searched.load(Ordering::Relaxed) >= 3 => {
            thread::sleep(Duration::from_millis(120));
        }
        _ => {}
    }
}

#[test]
fn text_goes_into_a_field_whose_application_is_slow_to_answer() {
    let slow = slow_to_show_focus();
    let reads = AtomicUsize::new(0);
    // The field shows the paste more than a second after it was taken.
    let desktop = Desktop::new(
        move |call, field| {
            slow(call);
            if call == "Text.CharacterCount" && reads.fetch_add(1, Ordering::Relaxed) == 7 {
                field.text = "beforeXY".into();
                field.selection = (8, 8);
            }
            Answer::AsUsual
        },
        |_| vec![],
    );
    let pasted = desktop
        .text(TextRoutePreference::ClipboardPaste, &token())
        .unwrap();
    assert_eq!(pasted.route, ActionRoute::ClipboardPaste);
    assert!(desktop.clipboard().restored.load(Ordering::Relaxed));

    // A password field gives no text to confirm a paste by.
    let slow = slow_to_show_focus();
    let desktop = Desktop::new(
        move |call, _| {
            slow(call);
            Answer::AsUsual
        },
        |_| vec![],
    );
    desktop.bus.change(|field| {
        field.editable_text = false;
        field.password = true;
    });
    let typed = desktop
        .text(TextRoutePreference::Automatic, &token())
        .unwrap();
    assert_eq!(typed.route, ActionRoute::VirtualKeyboard);
}

#[test]
fn a_field_is_watched_for_as_long_as_its_application_may_yet_ask_for_the_paste() {
    // The text was read, perhaps by a clipboard history program.
    let desktop = Desktop::new(|_, _| Answer::AsUsual, |_| vec![]);
    let clipboard = desktop.clipboard();
    clipboard.owed.store(200, Ordering::Relaxed);
    let failure = desktop
        .text(TextRoutePreference::ClipboardPaste, &token())
        .unwrap_err();
    let message = &failure.error().message;
    assert!(message.contains("could not confirm"), "{failure:?}");
    assert_eq!(clipboard.owed.load(Ordering::Relaxed), 0);
    assert!(!clipboard.arrived.load(Ordering::Relaxed));

    // A field that shows the paste needs no more time.
    let reads = AtomicUsize::new(0);
    let desktop = Desktop::new(
        move |call, field| {
            if call == "Text.CharacterCount" && reads.fetch_add(1, Ordering::Relaxed) == 7 {
                field.text = "beforeXY".into();
                field.selection = (8, 8);
            }
            Answer::AsUsual
        },
        |_| vec![],
    );
    let clipboard = desktop.clipboard();
    clipboard.owed.store(usize::MAX, Ordering::Relaxed);
    desktop
        .text(TextRoutePreference::ClipboardPaste, &token())
        .unwrap();
    assert!(clipboard.arrived.load(Ordering::Relaxed));

    // A password field shows nothing, so there is nothing to wait for. The
    // clipboard is told that the paste was not seen, and keeps the text.
    let desktop = Desktop::new(|_, _| Answer::AsUsual, |_| vec![]);
    desktop.bus.change(|field| field.password = true);
    let clipboard = desktop.clipboard();
    clipboard.owed.store(usize::MAX, Ordering::Relaxed);
    desktop
        .text(TextRoutePreference::ClipboardPaste, &token())
        .unwrap_err();
    assert!(clipboard.restored.load(Ordering::Relaxed));
    assert!(!clipboard.arrived.load(Ordering::Relaxed));
}

#[test]
fn a_stop_ends_the_wait_for_the_field_to_show_its_focus() {
    let cancellation = token();
    let stop = cancellation.clone();
    let unread = focus_unread_after("Accessible.AccessibleId", 3, true);
    let desktop = Desktop::new(
        move |call, field| {
            let answer = unread(call, field);
            if matches!(answer, Answer::Never) {
                stop.cancel();
            }
            answer
        },
        |_| vec![],
    );
    let failure = desktop
        .text(TextRoutePreference::ClipboardPaste, &cancellation)
        .unwrap_err();
    assert!(matches!(
        failure,
        ActionExecutionFailure::NotExecuted { .. }
    ));
    assert_eq!(failure.error().code, ErrorCode::Cancelled, "{failure:?}");
    assert!(!desktop.clipboard().offered.load(Ordering::Relaxed));
    assert_eq!(desktop.sent_keys(), 0);
}

#[test]
fn automatic_goes_on_where_the_field_offers_no_editable_text() {
    let desktop = Desktop::new(|_, _| Answer::AsUsual, |_| vec![]);
    desktop.bus.change(|field| field.editable_text = false);
    let failure = desktop
        .text(TextRoutePreference::Automatic, &token())
        .unwrap_err();
    // The field can be read, so the text is pasted; no application is here
    // to take the paste.
    let ActionExecutionFailure::Indeterminate { route, .. } = failure else {
        panic!("the paste was never sent: {failure:?}");
    };
    assert_eq!(route, ActionRoute::ClipboardPaste);
    assert_eq!(desktop.sent_keys(), 1);
    assert_eq!(desktop.bus.field().text, "before");
}

#[test]
fn automatic_types_where_the_application_does_not_answer() {
    let desktop = Desktop::new(
        |call, _| {
            if call == "Accessible.GetInterfaces" {
                Answer::Never
            } else {
                Answer::AsUsual
            }
        },
        |_| vec![],
    );
    let typed = desktop
        .text(TextRoutePreference::Automatic, &token())
        .unwrap();
    assert_eq!(typed.route, ActionRoute::VirtualKeyboard);
    assert_eq!(desktop.sent_keys(), 1);
}

#[test]
fn a_stop_ends_the_search_for_the_field_text_goes_into() {
    for route in [
        TextRoutePreference::Accessibility,
        TextRoutePreference::Automatic,
        TextRoutePreference::ClipboardPaste,
    ] {
        let cancellation = token();
        let stop = cancellation.clone();
        // The application receives the first call and answers none.
        let desktop = Desktop::new(
            move |_, _| {
                stop.cancel();
                Answer::Never
            },
            |_| vec![],
        );
        assert!(!cancellation.is_cancelled());
        let failure = desktop.text(route, &cancellation).unwrap_err();
        assert!(matches!(
            failure,
            ActionExecutionFailure::NotExecuted { .. }
        ));
        assert_eq!(failure.error().code, ErrorCode::Cancelled);
        // Each route ends at the search, which says so.
        assert!(
            failure
                .error()
                .message
                .contains("search for the focused element"),
            "{failure:?}"
        );
        assert_eq!(desktop.sent_keys(), 0);
    }
}

#[test]
fn text_never_goes_into_a_field_that_may_be_in_another_window() {
    // Two windows alike, and the tree of one: the field may be in the other.
    let desktop = Desktop::new(|_, _| Answer::AsUsual, |bus| vec![bus.window("18")]);
    let failure = desktop
        .text(TextRoutePreference::Accessibility, &token())
        .unwrap_err();
    assert_eq!(failure.error().code, ErrorCode::UnsupportedCapability);
    assert!(
        failure
            .error()
            .message
            .contains("may be another window of the process"),
        "{failure:?}"
    );
    assert_eq!(desktop.bus.field().text, "before");

    let alone = Desktop::new(|_, _| Answer::AsUsual, |_| vec![]);
    alone
        .text(TextRoutePreference::Accessibility, &token())
        .unwrap();
    assert_eq!(alone.bus.field().text, "beforeXY");
}

#[test]
fn text_behind_other_input_is_keyboard_input_and_never_set_on_the_field() {
    let desktop = Desktop::new(|_, _| Answer::AsUsual, |_| vec![]);
    let typed = desktop
        .enter_behind_input("XY", TextRoutePreference::Automatic)
        .unwrap();
    assert_eq!(typed.route, ActionRoute::VirtualKeyboard);
    assert_eq!(desktop.sent_keys(), 1);
    assert_eq!(desktop.bus.field().text, "before");

    let failure = desktop
        .enter_behind_input("XY", TextRoutePreference::Accessibility)
        .unwrap_err();
    assert!(
        matches!(failure, ActionExecutionFailure::NotExecuted { .. }),
        "{failure:?}"
    );
    assert_eq!(failure.error().code, ErrorCode::UnsupportedCapability);
    assert_eq!(desktop.sent_keys(), 1);
    assert_eq!(desktop.bus.field().text, "before");
}

/// The clipboard here says that a paste was taken and the field never shows
/// it, so a paste that was sent ends indeterminate.
#[test]
fn automatic_never_presses_a_line_break_or_a_tab() {
    for text in [
        "one\ntwo",
        "one\rtwo",
        "one\r\ntwo",
        "one\ttwo",
        "drie\u{eb}n\n",
    ] {
        // The field takes text by accessibility, all of it as characters.
        if text.is_ascii() {
            let desktop = Desktop::new(|_, _| Answer::AsUsual, |_| vec![]);
            let set = desktop
                .enter(text, TextRoutePreference::Automatic, &token())
                .unwrap();
            assert_eq!(set.route, ActionRoute::Accessibility, "{text:?}");
            assert_eq!(desktop.bus.field().text, format!("before{text}"));
            assert_eq!(desktop.sent_keys(), 0);
        }

        // It cannot be read, where text without them is typed.
        let unread = Desktop::new(
            |call, _| {
                if call == "Accessible.GetInterfaces" {
                    Answer::Never
                } else {
                    Answer::AsUsual
                }
            },
            |_| vec![],
        );
        // It can, and the text comes behind other input.
        let behind = Desktop::new(|_, _| Answer::AsUsual, |_| vec![]);
        for (desktop, sent) in [
            (
                &unread,
                unread.enter(text, TextRoutePreference::Automatic, &token()),
            ),
            (
                &behind,
                behind.enter_behind_input(text, TextRoutePreference::Automatic),
            ),
        ] {
            let Err(ActionExecutionFailure::Indeterminate { route, .. }) = sent else {
                panic!("{text:?} was not pasted: {sent:?}")
            };
            assert_eq!(route, ActionRoute::ClipboardPaste, "{text:?}");
            let sent = desktop.keys.lock().unwrap();
            assert!(
                matches!(sent[..], [Action::KeyChord { .. }]),
                "{text:?} was not sent by the paste chord alone: {sent:?}"
            );
        }

        // An agent that names the keyboard has the keys pressed.
        let named = Desktop::new(|_, _| Answer::AsUsual, |_| vec![]);
        named
            .enter(text, TextRoutePreference::VirtualKeyboard, &token())
            .unwrap();
        assert!(named.typed());
    }
}
