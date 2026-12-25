//! Text entered into a field whose replies the test decides.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use waldo_controller::{Controller, ExecutionToken};
use waldo_protocol::ErrorCode;

use super::*;
use crate::scripted::{Answer, Field, ScriptedBus};

/// The cancellation of a batch that nothing has cancelled yet.
fn token() -> ExecutionToken {
    let mut controller = Controller::new(Duration::from_secs(30));
    let connection = controller.connect();
    controller
        .begin_execution(controller.live_desktop(), connection, Duration::ZERO)
        .unwrap()
        .cancellation()
        .clone()
}

/// The backend on `bus`, with the handle of the field that has focus.
fn focused_field(bus: &ScriptedBus) -> (AccessibilityBackend, ElementHandle) {
    let backend = AccessibilityBackend::initialise(&bus.endpoints()).unwrap();
    let window = bus.window("7");
    let field = backend
        .focused_element(&window, std::slice::from_ref(&window), &token())
        .unwrap()
        .expect("the scripted field has focus");
    (backend, field)
}

fn block_on<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap()
        .block_on(future)
}

fn enter(bus: &ScriptedBus, text: &str) -> Result<ActionExecution, ActionExecutionFailure> {
    let (backend, field) = focused_field(bus);
    block_on(backend.enter_focused_text(&field, text, &token(), || Ok(())))
}

/// A script that answers `after` as `then` says once `first` has been asked.
fn once_asked(
    first: &'static str,
    after: &'static str,
    then: impl Fn() -> Answer + Send + Sync + 'static,
) -> impl Fn(&str, &mut Field) -> Answer + Send + Sync + 'static {
    let asked = Mutex::new(false);
    move |call, _| {
        let mut asked = asked.lock().unwrap();
        *asked |= call == first;
        if *asked && call == after {
            then()
        } else {
            Answer::AsUsual
        }
    }
}

fn assert_nothing_entered(bus: &ScriptedBus, before: &str) {
    assert_eq!(bus.field().text, before);
    for edit in ["EditableText.InsertText", "EditableText.DeleteText"] {
        assert!(!bus.was_asked(edit), "{:?}", bus.calls());
    }
}

#[test]
fn text_goes_in_at_the_caret_or_over_the_selection_with_text_on_both_sides() {
    let cases = [
        // At the caret, and over "bc", each beside a character that is two
        // bytes long.
        ("λabcd", (2, 2), "λaXYbcd", 4),
        ("λabcd", (2, 4), "λaXYd", 4),
        ("λabcd", (5, 5), "λabcdXY", 7),
    ];
    for (before, selection, after, caret) in cases {
        let bus = ScriptedBus::start(before, selection, |_, _| Answer::AsUsual);
        let entered = enter(&bus, "XY").unwrap();
        assert_eq!(entered.route, ActionRoute::Accessibility);
        let field = bus.field();
        assert_eq!(
            (field.text.as_str(), field.selection),
            (after, (caret, caret))
        );
    }
}

#[test]
fn text_a_field_accepts_and_does_not_show_is_indeterminate() {
    let bus = ScriptedBus::start("before", (6, 6), |call, _| {
        if call == "EditableText.InsertText" {
            Answer::Unchanged
        } else {
            Answer::AsUsual
        }
    });
    let failure = enter(&bus, "XY").unwrap_err();
    let ActionExecutionFailure::Indeterminate { route, error } = &failure else {
        panic!("the application took the text: {failure:?}");
    };
    assert_eq!(*route, ActionRoute::Accessibility);
    assert_eq!(error.code, ErrorCode::VerificationFailed);
    assert!(error.message.contains("did not show it"), "{error:?}");
}

#[test]
fn focus_that_leaves_while_the_selection_is_read_refuses_the_text() {
    // Focus goes to another field of the window, and to another window.
    for leaves in [(|field| field.focused = false) as fn(&mut Field), |field| {
        field.active = false
    }] {
        for selection in [(3, 3), (1, 3)] {
            let bus = ScriptedBus::start("before", selection, move |call, field| {
                if matches!(call, "Text.CaretOffset" | "Text.GetSelection") {
                    leaves(field);
                }
                Answer::AsUsual
            });
            let failure = enter(&bus, "XY").unwrap_err();
            assert!(matches!(
                failure,
                ActionExecutionFailure::NotExecuted { .. }
            ));
            assert_eq!(failure.error().code, ErrorCode::FocusChanged);
            assert_nothing_entered(&bus, "before");

            // A paste is refused by the same reading, before it is sent.
            bus.change(|field| (field.focused, field.active) = (true, true));
            let (backend, field) = focused_field(&bus);
            let Err(refused) = block_on(backend.prepare_paste(&field, "XY")) else {
                panic!("the field lost focus as it was read");
            };
            assert_eq!(refused.code, ErrorCode::FocusChanged);
        }
    }
}

#[test]
fn a_chromium_window_that_does_not_say_it_is_active_takes_a_paste_where_its_field_has_the_focus() {
    let bus = ScriptedBus::start("before", (6, 6), |_, _| Answer::AsUsual);
    bus.change(|field| (field.active, field.toolkit) = (false, crate::CHROMIUM));
    let (backend, field) = focused_field(&bus);
    assert_eq!(block_on(backend.focused_element_held(&field)), Some(true));
    let Ok(PasteReadback::Expected(_)) = block_on(backend.prepare_paste(&field, "XY")) else {
        panic!("the field has the focus");
    };
    bus.change(|field| field.focused = false);
    assert_eq!(block_on(backend.focused_element_held(&field)), Some(false));
}

#[test]
fn focus_that_cannot_be_read_refuses_the_text_and_the_paste() {
    // The field's place is read, and then not whether it has focus.
    for never in [false, true] {
        let unread = move || {
            if never { Answer::Never } else { Answer::Error }
        };
        let script = once_asked("Text.CaretOffset", "Accessible.GetState", unread);
        let bus = ScriptedBus::start("before", (6, 6), script);
        let failure = enter(&bus, "XY").unwrap_err();
        assert!(matches!(
            failure,
            ActionExecutionFailure::NotExecuted { .. }
        ));
        assert_eq!(
            failure.error().code,
            ErrorCode::StaleAccessibilityTarget,
            "{failure:?}"
        );
        assert_nothing_entered(&bus, "before");
    }

    let script = once_asked("Text.CaretOffset", "Accessible.GetState", || Answer::Error);
    let bus = ScriptedBus::start("before", (6, 6), script);
    let (backend, field) = focused_field(&bus);
    let Err(refused) = block_on(backend.prepare_paste(&field, "XY")) else {
        panic!("whether the field had focus was not read");
    };
    assert_eq!(refused.code, ErrorCode::StaleAccessibilityTarget);
}

#[test]
fn a_field_without_editable_text_is_refused_before_any_edit() {
    let bus = ScriptedBus::start("before", (6, 6), |_, _| Answer::AsUsual);
    bus.change(|field| field.editable_text = false);
    let failure = enter(&bus, "XY").unwrap_err();
    assert!(matches!(
        failure,
        ActionExecutionFailure::NotExecuted { .. }
    ));
    assert_eq!(failure.error().code, ErrorCode::UnsupportedCapability);
    assert_nothing_entered(&bus, "before");
}

#[test]
fn a_read_that_failed_is_told_apart_from_an_edit_nothing_answered() {
    // The interfaces are read once focus has been found, and that fails.
    let failing = Arc::new(AtomicBool::new(false));
    let bus = ScriptedBus::start("before", (6, 6), {
        let failing = failing.clone();
        move |call, _| {
            if call == "Accessible.GetInterfaces" && failing.load(Ordering::Relaxed) {
                Answer::Error
            } else {
                Answer::AsUsual
            }
        }
    });
    let (backend, field) = focused_field(&bus);
    failing.store(true, Ordering::Relaxed);
    let failure =
        block_on(backend.enter_focused_text(&field, "XY", &token(), || Ok(()))).unwrap_err();
    assert!(matches!(
        failure,
        ActionExecutionFailure::NotExecuted { .. }
    ));
    assert_eq!(failure.error().code, ErrorCode::BackendFailure);
    assert_nothing_entered(&bus, "before");

    for never in [false, true] {
        let bus = ScriptedBus::start("before", (6, 6), move |call, _| match call {
            "EditableText.InsertText" if never => Answer::Never,
            "EditableText.InsertText" => Answer::Error,
            _ => Answer::AsUsual,
        });
        let failure = enter(&bus, "XY").unwrap_err();
        assert!(
            matches!(failure, ActionExecutionFailure::Indeterminate { .. }),
            "{failure:?}"
        );
        assert_eq!(failure.error().code, ErrorCode::VerificationFailed);
    }
}
