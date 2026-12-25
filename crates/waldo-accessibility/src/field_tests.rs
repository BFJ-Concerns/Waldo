//! Text entered into a field whose replies the test decides.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use waldo_controller::test_batch::token;
use waldo_protocol::ErrorCode;

use super::*;
use crate::scripted::{Answer, Embedded, Field, ScriptedBus};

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
fn a_press_that_waits_for_the_last_reaches_only_the_element_it_is_for() {
    // The application does what the press asks once it has let the button go,
    // which can put another control in its place.
    for replaced in [false, true] {
        let pressed = Mutex::new(None::<Instant>);
        let bus = ScriptedBus::start("", (0, 0), move |call, field| {
            let mut pressed = pressed.lock().unwrap();
            if call == "Action.DoAction" {
                pressed.get_or_insert_with(Instant::now);
            }
            if replaced && pressed.is_some_and(|at| at.elapsed() >= Duration::from_millis(250)) {
                field.accessible_id = "delete".into();
            }
            Answer::AsUsual
        });
        bus.change(|field| field.accessible_id = "send".into());
        let (backend, element) = focused_field(&bus);
        let window = WindowId("7".into());
        let press = || {
            let press = AccessibilityOperation::Invoke {
                action: "activate".into(),
            };
            backend.execute_accessibility(&element, &press, &[&window], &|_| Ok(()), &token())
        };
        press().unwrap();
        let second = press();
        let presses = bus.calls();
        let presses = presses.iter().filter(|call| *call == "Action.DoAction");
        if replaced {
            assert_eq!(presses.count(), 1, "the other control was pressed");
            let refusal = second.unwrap_err();
            assert!(matches!(
                refusal,
                ActionExecutionFailure::NotExecuted { .. }
            ));
            assert_eq!(refusal.error().code, ErrorCode::StaleAccessibilityTarget);
        } else {
            second.unwrap();
            assert_eq!(presses.count(), 2);
        }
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

/// A field that answers an edit before it has made it, as Firefox does: it
/// shows the text only when read for the third time since, with the caret
/// after it, and a caret sent to it before then goes to the start.
fn late(call: &str, field: &mut Field, waiting: &mut Option<(String, i32, i32)>) -> Answer {
    if let Some((text, caret, reads)) = waiting {
        match call {
            "Text.SetCaretOffset" => {
                *caret = 0;
                return Answer::Unchanged;
            }
            "Text.CharacterCount" if *reads == 0 => {
                field.text = text.clone();
                field.selection = (*caret, *caret);
                *waiting = None;
            }
            "Text.CharacterCount" => *reads -= 1,
            _ => {}
        }
    } else if call == "EditableText.InsertText" {
        *waiting = Some((format!("{}XY", field.text), field.selection.1 + 2, 2));
        return Answer::Unchanged;
    }
    Answer::AsUsual
}

#[test]
fn an_entry_a_field_shows_late_leaves_the_caret_after_it() {
    for password in [false, true] {
        let waiting = Mutex::new(None);
        let bus = ScriptedBus::start("before", (6, 6), move |call, field| {
            late(call, field, &mut waiting.lock().unwrap())
        });
        bus.change(|field| field.password = password);
        for (text, caret) in [("beforeXY", 8), ("beforeXYXY", 10)] {
            let entered = enter(&bus, "XY");
            // A password field shows no text to confirm the entry by.
            assert_eq!(entered.is_ok(), !password, "{entered:?}");
            let field = bus.field();
            assert_eq!(
                (field.text.as_str(), field.selection),
                (text, (caret, caret))
            );
        }
    }
}

#[test]
fn a_field_that_moves_no_caret_by_itself_has_it_moved_even_where_it_is_masked() {
    let bus = ScriptedBus::start("ab", (1, 1), |_, _| Answer::AsUsual);
    bus.change(|field| field.password = true);
    let failure = enter(&bus, "XY").unwrap_err();
    assert!(
        failure.error().message.contains("password"),
        "a password field gives no text: {failure:?}"
    );
    let field = bus.field();
    assert_eq!((field.text.as_str(), field.selection), ("aXYb", (3, 3)));
}

#[test]
fn an_entry_answered_slowly_is_confirmed_and_one_never_answered_ends() {
    let slow = Duration::from_millis(1_200);
    for slow_call in ["EditableText.InsertText", "Text.GetText"] {
        let slowed = Mutex::new(false);
        let bus = ScriptedBus::start("before", (6, 6), move |call, field| {
            let mut slowed = slowed.lock().unwrap();
            if call == slow_call && (field.text != "before" || call.ends_with("InsertText")) {
                if !*slowed {
                    thread::sleep(slow);
                }
                *slowed = true;
            }
            Answer::AsUsual
        });
        enter(&bus, "XY").unwrap();
        assert_eq!(bus.field().text, "beforeXY");
    }
}

#[test]
fn an_entry_waits_for_an_application_that_is_slow_over_every_answer() {
    // The field's place takes longer to read than half a second, and the text
    // shows more than two seconds after it was entered.
    let shown_after = Mutex::new(None);
    let bus = ScriptedBus::start("before", (6, 6), move |call, field| {
        let mut shown_after = shown_after.lock().unwrap();
        match (call, &mut *shown_after) {
            ("EditableText.InsertText", _) => {
                *shown_after = Some(9);
                return Answer::Unchanged;
            }
            ("Text.CharacterCount", Some(0)) => {
                (field.text, field.selection) = ("beforeXY".into(), (8, 8));
            }
            ("Text.CharacterCount", Some(reads)) => {
                *reads -= 1;
                thread::sleep(Duration::from_millis(250));
            }
            ("Text.CharacterCount", None) => thread::sleep(Duration::from_millis(600)),
            _ => {}
        }
        Answer::AsUsual
    });
    enter(&bus, "XY").unwrap();
    assert_eq!(bus.field().text, "beforeXY");
}

#[test]
fn a_stop_gives_up_an_entry_the_field_does_not_answer() {
    let bus = ScriptedBus::start("before", (6, 6), |call, _| match call {
        "EditableText.InsertText" => Answer::Never,
        _ => Answer::AsUsual,
    });
    let (backend, field) = focused_field(&bus);
    let token = token();
    let failure = thread::scope(|scope| {
        let entry = scope.spawn(|| {
            block_on(backend.enter_focused_text(&field, "XY", &token, || Ok(()))).unwrap_err()
        });
        bus.wait_for("EditableText.InsertText");
        let stopped = Instant::now();
        token.cancel();
        let failure = entry.join().unwrap();
        assert!(stopped.elapsed() < Duration::from_secs(1));
        failure
    });
    assert!(
        matches!(failure, ActionExecutionFailure::Indeterminate { .. }),
        "the application was asked: {failure:?}"
    );
    assert_eq!(failure.error().code, ErrorCode::Cancelled);
}

#[test]
fn a_stop_seen_at_any_step_of_an_entry_takes_no_step_after_it() {
    // The caret has to be moved once the field shows the text.
    for (stopped_at, after, later) in [
        (
            "EditableText.DeleteText",
            "abef",
            &["EditableText.InsertText", "Text.SetCaretOffset"][..],
        ),
        (
            "EditableText.InsertText",
            "abXYef",
            &["Text.SetCaretOffset"],
        ),
        ("Text.GetText", "abXYef", &["Text.SetCaretOffset"]),
    ] {
        for password in [false, true] {
            // A password field is read back by its length alone.
            let stopped_at = match stopped_at {
                "Text.GetText" if password => "Text.CharacterCount",
                call => call,
            };
            let token = token();
            let stop = token.clone();
            let edited = Mutex::new(false);
            let bus = ScriptedBus::start("abcdef", (2, 4), move |call, _| {
                let mut edited = edited.lock().unwrap();
                let edits = call.starts_with("EditableText.");
                if call == stopped_at && (edits || *edited) {
                    stop.cancel();
                }
                *edited |= call == "EditableText.InsertText";
                Answer::AsUsual
            });
            bus.change(|field| field.password = password);
            let (backend, field) = focused_field(&bus);
            let failure =
                block_on(backend.enter_focused_text(&field, "XY", &token, || Ok(()))).unwrap_err();
            assert!(
                matches!(failure, ActionExecutionFailure::Indeterminate { .. }),
                "the field was changed: {failure:?}"
            );
            assert_eq!(failure.error().code, ErrorCode::Cancelled, "{failure:?}");
            assert_eq!(bus.field().text, after);
            for call in later {
                assert!(!bus.was_asked(call), "{stopped_at}: {:?}", bus.calls());
            }
        }
    }
}

#[test]
fn a_field_read_as_it_changes_is_read_again() {
    // Two characters go in over two, so the length is right before the edit
    // and after it, and not while the field is without either.
    let shown = Mutex::new(0);
    let bus = ScriptedBus::start("abcd", (2, 4), move |call, field| {
        let mut shown = shown.lock().unwrap();
        if call == "EditableText.InsertText" {
            *shown = 1;
            return Answer::Unchanged;
        }
        match (call, *shown) {
            ("Text.CharacterCount", 1) => field.text = "abcd".into(),
            ("Text.GetText", 1) => {
                field.text = "ab".into();
                *shown = 2;
            }
            ("Text.CharacterCount", 2) => (field.text, field.selection) = ("abXY".into(), (4, 4)),
            _ => {}
        }
        Answer::AsUsual
    });
    enter(&bus, "XY").unwrap();
    assert_eq!(bus.field().text, "abXY");
}

#[test]
fn a_call_given_up_after_it_changed_the_field_is_followed_by_none() {
    let after_edit = |bus: &ScriptedBus, last: &str| {
        let calls = bus.calls();
        let at = calls.iter().rposition(|call| call == last).unwrap();
        calls[at + 1..].to_vec()
    };
    // A Stop gives up an edit the field has made and not answered.
    for (unanswered, left) in [
        ("EditableText.DeleteText", "abef"),
        ("EditableText.InsertText", "abXYef"),
    ] {
        let bus = ScriptedBus::start("abcdef", (2, 4), move |call, _| {
            if call == unanswered {
                Answer::Unanswered
            } else {
                Answer::AsUsual
            }
        });
        let (backend, field) = focused_field(&bus);
        let token = token();
        let failure = thread::scope(|scope| {
            let entry = scope.spawn(|| {
                block_on(backend.enter_focused_text(&field, "XY", &token, || Ok(()))).unwrap_err()
            });
            bus.wait_for(unanswered);
            token.cancel();
            entry.join().unwrap()
        });
        assert!(
            matches!(failure, ActionExecutionFailure::Indeterminate { .. }),
            "{failure:?}"
        );
        assert_eq!(failure.error().code, ErrorCode::Cancelled);
        assert_eq!(bus.field().text, left);
        assert!(after_edit(&bus, unanswered).is_empty(), "{:?}", bus.calls());
    }

    // A caret the field has moved and not answered is seen where it was sent,
    // and is not sent again.
    let bus = ScriptedBus::start("ab", (1, 1), |call, _| match call {
        "Text.SetCaretOffset" => Answer::Unanswered,
        _ => Answer::AsUsual,
    });
    enter(&bus, "XY").unwrap();
    let field = bus.field();
    assert_eq!((field.text.as_str(), field.selection), ("aXYb", (3, 3)));
    let sent = |call: &&String| *call == "Text.SetCaretOffset";
    assert_eq!(bus.calls().iter().filter(sent).count(), 1);
}

#[test]
fn text_equal_to_what_it_replaces_is_confirmed_only_once_the_selection_is_gone() {
    // The field answers both edits, and makes them only some reads later.
    for password in [false, true] {
        let reads = Mutex::new(None);
        let bus = ScriptedBus::start("beforeXY", (6, 8), move |call, field| {
            let mut reads = reads.lock().unwrap();
            match (call, *reads) {
                ("EditableText.DeleteText" | "EditableText.InsertText", _) => {
                    *reads = Some(3);
                    return Answer::Unchanged;
                }
                ("Text.CharacterCount", Some(0)) => field.selection = (8, 8),
                ("Text.CharacterCount", Some(left)) => *reads = Some(left - 1),
                _ => {}
            }
            Answer::AsUsual
        });
        bus.change(|field| field.password = password);
        assert_eq!(enter(&bus, "XY").is_ok(), !password);
        assert_eq!(bus.field().selection, (8, 8));
        assert!(!bus.was_asked("Text.SetCaretOffset"), "{:?}", bus.calls());
    }
}

#[test]
fn a_line_break_a_field_does_not_take_is_not_confirmed_by_the_one_it_held() {
    let bus = ScriptedBus::start("\n", (0, 0), |call, _| match call {
        "EditableText.InsertText" => Answer::Unchanged,
        _ => Answer::AsUsual,
    });
    let failure = enter(&bus, "\n").unwrap_err();
    assert_eq!(failure.error().code, ErrorCode::VerificationFailed);
    assert!(!bus.was_asked("Text.SetCaretOffset"), "{:?}", bus.calls());
}

#[test]
fn rich_text_emptied_to_a_line_break_shows_what_takes_its_place() {
    let bus = ScriptedBus::start("\n", (0, 0), |call, field| {
        if call == "EditableText.InsertText" {
            (field.text, field.selection) = ("XY".into(), (2, 2));
            return Answer::Unchanged;
        }
        Answer::AsUsual
    });
    enter(&bus, "XY").unwrap();
}

#[test]
fn text_that_may_belong_inside_something_embedded_is_refused() {
    let long = format!("\u{fffc}{}", "a".repeat(600));
    for (text, selection, refused) in [
        // Two paragraphs, with the caret in the second.
        ("\u{fffc}\u{fffc}", (1, 1), true),
        ("a\u{fffc}b", (0, 1), true),
        ("a\u{fffc}b", (1, 3), true),
        (&long, (0, 0), true),
        ("a\u{fffc}b", (0, 0), false),
        ("a\u{fffc}b", (2, 2), false),
        (&long, (5, 5), false),
    ] {
        let bus = ScriptedBus::start(text, selection, |_, _| Answer::AsUsual);
        let entered = enter(&bus, "XY");
        if !refused {
            entered.unwrap();
            continue;
        }
        let failure = entered.unwrap_err();
        assert!(
            matches!(failure, ActionExecutionFailure::NotExecuted { .. }),
            "{failure:?}"
        );
        // Which leaves the automatic route another to try.
        assert_eq!(failure.error().code, ErrorCode::UnsupportedCapability);
        assert_nothing_entered(&bus, text);
    }
}

/// A paragraph with the caret at `caret`, or without it at -1.
fn paragraph(text: &str, caret: i32) -> Embedded {
    Embedded {
        text: text.into(),
        caret,
        selection: None,
        role: atspi_common::Role::Paragraph,
    }
}

/// A field whose text holds `embedded` alone, with its own caret or selection
/// at `selection`.
fn rich_text(
    selection: (i32, i32),
    embedded: Vec<Embedded>,
    script: impl Fn(&str, &mut Field) -> Answer + Send + Sync + 'static,
) -> ScriptedBus {
    let bus = ScriptedBus::start(&"\u{fffc}".repeat(embedded.len()), selection, script);
    bus.change(|field| field.embedded = embedded);
    bus
}

/// Whether a paste of `text` is confirmed once it has left the field on `bus`
/// holding `after`.
fn pasted(bus: &ScriptedBus, text: &str, after: Vec<Embedded>) -> bool {
    let (backend, field) = focused_field(bus);
    let Ok(PasteReadback::Expected(paste)) = block_on(backend.prepare_paste(&field, text)) else {
        panic!("no readback for {text:?}: {:?}", bus.calls());
    };
    assert!(!block_on(paste.confirmed()), "confirmed before the paste");
    bus.change(|field| {
        field.text = "\u{fffc}".repeat(after.len());
        field.embedded = after;
    });
    block_on(paste.confirmed())
}

#[test]
fn a_paste_into_a_paragraph_is_confirmed_by_what_the_paragraph_holds() {
    let long = "x".repeat(9);
    let paragraphs = |second: &[&str]| {
        let mut all = vec![paragraph(&long, -1)];
        all.extend(second.iter().map(|text| paragraph(text, -1)));
        all.push(paragraph("three", -1));
        all
    };
    let cases: [(&str, &[&str], bool); 6] = [
        ("XY", &["twXYo"], true),
        ("XY", &["XYtwo"], false),
        ("XY", &["twXY"], false),
        // Paragraphs of their own, and breaks within the one.
        ("A\n\nB", &["twA", "\n", "Bo"], true),
        ("A\n\nB", &["twA\n\nBo"], true),
        ("A\n\nB", &["twA", "\n"], false),
    ];
    for (text, after, confirmed) in cases {
        let mut before = paragraphs(&["two"]);
        before[1].caret = 2;
        let bus = rich_text((1, 1), before, |_, _| Answer::AsUsual);
        assert_eq!(
            pasted(&bus, text, paragraphs(after)),
            confirmed,
            "{after:?}"
        );
    }
}

#[test]
fn a_paste_over_a_selection_across_paragraphs_is_confirmed_by_the_one_it_leaves() {
    let selected = |text, caret, selection| Embedded {
        selection,
        ..paragraph(text, caret)
    };
    // "ne", what is between and "tw"; and "one" with the break after it.
    let across = vec![
        selected("one", -1, Some((1, 3))),
        selected("and", -1, Some((0, 3))),
        selected("two", 2, Some((0, 2))),
    ];
    let bus = rich_text((0, 3), across, |_, _| Answer::AsUsual);
    assert!(pasted(&bus, "XY", vec![paragraph("oXYo", 3)]));
    let first = vec![selected("one", -1, Some((0, 3))), selected("two", 0, None)];
    let bus = rich_text((0, 1), first, |_, _| Answer::AsUsual);
    assert!(pasted(&bus, "XY", vec![paragraph("XYtwo", 2)]));
}

#[test]
fn an_empty_editors_hint_goes_as_the_paste_arrives() {
    // As Chrome lists Quill's, and as Firefox lists Tiptap's.
    let beside = vec![paragraph("Write here", -1), paragraph("\n", 0)];
    let inside = vec![paragraph("Write here\n", 10)];
    for (caret, before) in [(1, beside), (0, inside)] {
        let bus = rich_text((caret, caret), before, |_, _| Answer::AsUsual);
        assert!(pasted(&bus, "XY", vec![paragraph("XY", 2)]));
    }
}

#[test]
fn rich_text_that_cannot_be_read_down_is_pasted_into_and_not_confirmed() {
    let unread = |answer: fn() -> Answer| {
        move |call: &str, _: &mut Field| match call {
            "Hypertext.GetLink" => answer(),
            _ => Answer::AsUsual,
        }
    };
    for script in [unread(|| Answer::Error), unread(|| Answer::Never)] {
        let bus = rich_text((0, 0), vec![paragraph("two", 2)], script);
        assert!(!pasted(&bus, "XY", vec![paragraph("twXYo", 4)]));
    }
}
