use std::{
    os::unix::net::UnixStream,
    thread,
    time::{Duration, Instant},
};

use waldo_controller::Controller;
use waldo_protocol::ErrorCode;
use zbus::{
    Guid, blocking::MessageIterator, blocking::connection::Builder as ConnectionBuilder, fdo,
};

use super::*;
use crate::bus::CALL_LIMIT;

mod gtk;

const NAME: &str = ":1.42";
const PATH: &str = "/org/a11y/atspi/accessible/42";
const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// How the peer answers one call.
enum Reply {
    Text(&'static str),
    Names(&'static [&'static str]),
    Error(fdo::Error),
    Bool(bool),
    /// An `i32` property value, as `org.freedesktop.DBus.Properties.Get`
    /// answers.
    Count(i32),
    /// The same length to this property read and every later call of the
    /// same method, until the client goes: a field that keeps what it holds.
    RepeatedCount(i32),
    /// A plain `i32` return value.
    Int(i32),
    /// The element's actions, as `GetActions` answers: each a name, a
    /// description and a key binding.
    Actions(&'static [(&'static str, &'static str, &'static str)]),
    /// The element's states, as `GetState` answers.
    States(StateSet),
    /// A reference to the peer's own object, as a method returns it.
    Itself,
    /// The object's properties, as `GetAll` answers, with the peer's own
    /// object as its `Parent`.
    ItselfAsParent,
    /// No answer at all, as from an application stopped by SIGSTOP.
    Silence,
    /// Cancel only after the peer has received the expected call.
    Cancel(ExecutionToken),
}

impl From<fdo::Result<&'static str>> for Reply {
    fn from(result: fdo::Result<&'static str>) -> Self {
        match result {
            Ok(text) => Self::Text(text),
            Err(error) => Self::Error(error),
        }
    }
}

/// An isolated peer that checks the destination, path and order of each
/// request before replying. Dropping the client ends a script early if the
/// code under test skips a call. The client's calls end at Waldo's limit,
/// as they do on the accessibility bus.
fn with_peer<const N: usize, R: Into<Reply> + Send>(
    script: [(&str, &str, R); N],
    read: impl FnOnce(Connection),
) {
    with_script(Vec::from(script), read);
}

/// [`with_peer`] for a script assembled as it runs.
fn with_script<R: Into<Reply> + Send>(script: Vec<(&str, &str, R)>, read: impl FnOnce(Connection)) {
    let (client, server) = UnixStream::pair().unwrap();
    let (listening, peer_listening) = std::sync::mpsc::channel();
    thread::scope(|scope| {
        let server = scope.spawn(move || {
            let connection = ConnectionBuilder::unix_stream(server)
                .server(Guid::generate())
                .unwrap()
                .p2p()
                .build()
                .unwrap();
            let mut incoming = MessageIterator::from(&connection);
            listening.send(()).unwrap();
            for (interface, method, result) in script {
                let message = incoming
                    .next()
                    .expect("expected another D-Bus call")
                    .unwrap();
                let header = message.header();
                assert_eq!(header.destination().unwrap().as_str(), NAME);
                assert_eq!(header.path().unwrap().as_str(), PATH);
                assert_eq!(header.interface().unwrap().as_str(), interface);
                assert_eq!(header.member().unwrap().as_str(), method);
                match result.into() {
                    Reply::Text(value) => connection.reply(&header, &value).unwrap(),
                    Reply::Names(names) => connection.reply(&header, &names).unwrap(),
                    Reply::Error(error) => connection.reply_dbus_error(&header, error).unwrap(),
                    Reply::Bool(value) => connection.reply(&header, &value).unwrap(),
                    Reply::Count(value) => connection
                        .reply(&header, &zbus::zvariant::Value::from(value))
                        .unwrap(),
                    Reply::RepeatedCount(value) => {
                        let value = zbus::zvariant::Value::from(value);
                        connection.reply(&header, &value).unwrap();
                        while let Some(Ok(message)) = incoming.next() {
                            let header = message.header();
                            assert_eq!(header.member().unwrap().as_str(), method);
                            connection.reply(&header, &value).unwrap();
                        }
                    }
                    Reply::Int(value) => connection.reply(&header, &value).unwrap(),
                    Reply::Actions(actions) => connection.reply(&header, &actions).unwrap(),
                    Reply::States(states) => connection.reply(&header, &states).unwrap(),
                    Reply::Itself => connection.reply(&header, &itself()).unwrap(),
                    Reply::ItselfAsParent => {
                        let properties = std::collections::HashMap::from([(
                            "Parent",
                            zbus::zvariant::Value::from(itself()),
                        )]);
                        connection.reply(&header, &properties).unwrap();
                    }
                    Reply::Silence => {}
                    Reply::Cancel(cancellation) => cancellation.cancel(),
                }
            }
            if let Some(Ok(extra)) = incoming.next() {
                panic!("unexpected additional D-Bus message: {extra:?}");
            }
        });
        let client = ConnectionBuilder::unix_stream(client)
            .p2p()
            .method_timeout(CALL_LIMIT)
            .build()
            .unwrap();
        // zbus drops a message that arrives while no iterator exists.
        peer_listening.recv().expect("the peer listens");
        read(client);
        server.join().unwrap();
    });
}

/// The peer's object as AT-SPI refers to an object: its bus name and path.
fn itself() -> (String, zbus::zvariant::ObjectPath<'static>) {
    (
        NAME.to_owned(),
        zbus::zvariant::ObjectPath::from_static_str(PATH).unwrap(),
    )
}

fn key() -> ObjectKey {
    ObjectKey {
        name: NAME.into(),
        path: PATH.into(),
    }
}

/// The Niri window the peer's object was observed in.
fn window() -> WindowId {
    WindowId("7".into())
}

/// A backend on `connection` that has issued a handle for the peer's
/// object, with that handle.
fn backend(connection: Connection) -> (AccessibilityBackend, ElementHandle) {
    let mut registry = HandleRegistry::new();
    let handle = registry.handle_for(key(), key(), &window(), None);
    let backend = AccessibilityBackend {
        state: Mutex::new(BackendState {
            connection,
            registry,
        }),
        endpoints: DesktopEndpoints::new("unused".into(), "unused".into(), "unused".into()),
    };
    (backend, handle)
}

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

fn invoke() -> AccessibilityOperation {
    AccessibilityOperation::Invoke {
        action: "click".into(),
    }
}

#[test]
fn an_element_of_a_window_the_batch_is_not_grounded_on_is_refused_before_any_call() {
    let other = WindowId("8".into());
    for grounded in [Some(&other), None] {
        for operation in [
            invoke(),
            set_text(),
            AccessibilityOperation::SetValue { value: "1".into() },
            AccessibilityOperation::Select {},
            AccessibilityOperation::Focus {},
        ] {
            with_peer::<0, Reply>([], |connection| {
                let (backend, handle) = backend(connection);
                let action = Action::Accessibility {
                    element: handle,
                    operation,
                };
                let error = backend
                    .execute_in_window(&action, grounded, &|| Ok(()), &token())
                    .unwrap_err();
                assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
                assert_eq!(error.error().code, ErrorCode::StaleAccessibilityTarget);
                assert!(error.error().message.contains("window 7"), "{error:?}");
            });
        }
    }
}

#[test]
fn an_action_without_a_grounded_window_is_refused() {
    with_peer::<0, Reply>([], |connection| {
        let (backend, handle) = backend(connection);
        let action = Action::Accessibility {
            element: handle,
            operation: invoke(),
        };
        let error = backend.execute(&action, &token()).unwrap_err();
        assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
        assert_eq!(error.error().code, ErrorCode::StaleAccessibilityTarget);
    });
}

#[test]
fn an_element_lost_after_confirmation_is_stale_before_action() {
    with_peer(
        [
            (ACCESSIBLE, "GetRoleName", Ok("button")),
            (ACCESSIBLE, "GetRoleName", Ok("button")),
            (
                ACCESSIBLE,
                "GetInterfaces",
                Err(fdo::Error::UnknownMethod("Méthode inconnue".into())),
            ),
            (INTROSPECTABLE, "Introspect", Ok("<node/>")),
        ],
        |connection| {
            let (backend, handle) = backend(connection);
            let error = backend
                .execute_accessibility(&handle, &invoke(), Some(&window()), &|| Ok(()), &token())
                .unwrap_err();
            assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
            assert_eq!(error.error().code, ErrorCode::StaleAccessibilityTarget);
        },
    );
}

#[test]
fn unknown_method_probes_the_same_object_in_required_and_optional_reads() {
    let absent_method = || Err(fdo::Error::UnknownMethod("Méthode inconnue".into()));
    with_peer(
        [
            (ACCESSIBLE, "GetRoleName", absent_method()),
            (
                INTROSPECTABLE,
                "Introspect",
                Ok("<node><node name='child'/></node>"),
            ),
            (ACCESSIBLE, "GetRoleName", absent_method()),
            (
                INTROSPECTABLE,
                "Introspect",
                Ok("<node><interface name='org.a11y.atspi.Accessible'/></node>"),
            ),
            (ACCESSIBLE, "GetRoleName", absent_method()),
            (INTROSPECTABLE, "Introspect", Ok("<node name=broken/>")),
        ],
        |connection| {
            let key = key();
            let bus = Bus::uncancelled(&connection);
            let object = proxy(&bus, &key, ACCESSIBLE).unwrap();
            let read = || object.call::<_, _, String>("GetRoleName", &());
            assert!(matches!(
                required(&object, read(), "read role"),
                Err(ReadError::Gone)
            ));
            assert!(matches!(optional(&object, read(), "read role"), Ok(None)));
            let Err(ReadError::Failed(error)) = optional(&object, read(), "read role") else {
                panic!("a malformed reply must preserve the original error");
            };
            assert_eq!(error.code, ErrorCode::BackendFailure);
            assert!(error.message.contains("Méthode inconnue"));
        },
    );
}

#[test]
fn an_unknown_object_from_the_probe_means_the_element_is_gone() {
    with_peer(
        [
            (
                ACCESSIBLE,
                "GetRoleName",
                Err(fdo::Error::UnknownMethod("Méthode inconnue".into())),
            ),
            (
                INTROSPECTABLE,
                "Introspect",
                Err(fdo::Error::UnknownObject("removed".into())),
            ),
        ],
        |connection| {
            let key = key();
            let bus = Bus::uncancelled(&connection);
            let object = proxy(&bus, &key, ACCESSIBLE).unwrap();
            assert!(matches!(
                required(
                    &object,
                    object.call::<_, _, String>("GetRoleName", &()),
                    "read role",
                ),
                Err(ReadError::Gone)
            ));
        },
    );
}

#[test]
fn an_inconclusive_dbus_probe_preserves_the_original_read_error() {
    with_peer(
        [
            (
                ACCESSIBLE,
                "GetRoleName",
                Err(fdo::Error::UnknownMethod("Méthode inconnue".into())),
            ),
            (
                INTROSPECTABLE,
                "Introspect",
                Err(fdo::Error::Timeout("probe timed out".into())),
            ),
        ],
        |connection| {
            let key = key();
            let bus = Bus::uncancelled(&connection);
            let object = proxy(&bus, &key, ACCESSIBLE).unwrap();
            let Err(ReadError::Failed(error)) = required(
                &object,
                object.call::<_, _, String>("GetRoleName", &()),
                "read role",
            ) else {
                panic!("an inconclusive probe must preserve the original error");
            };
            assert_eq!(error.code, ErrorCode::BackendFailure);
            assert!(error.message.contains("Méthode inconnue"), "{error:?}");
        },
    );
}

#[test]
fn invalid_arguments_mean_absence_only_for_a_property_read() {
    with_peer::<0, Reply>([], |connection| {
        let key = key();
        let bus = Bus::uncancelled(&connection);
        let object = proxy(&bus, &key, ACCESSIBLE).unwrap();
        let invalid = || {
            Err::<String, _>(zbus::Error::FDO(Box::new(fdo::Error::InvalidArgs(
                "No such property \"AccessibleId\"".into(),
            ))))
        };
        assert!(matches!(
            optional_property(&object, invalid(), "read identity"),
            Ok(None)
        ));
        assert!(matches!(
            optional(&object, invalid(), "read role"),
            Err(ReadError::Failed(_))
        ));
        assert!(matches!(
            required(&object, invalid(), "read role"),
            Err(ReadError::Failed(_))
        ));
    });
}

#[test]
fn an_application_that_does_not_answer_refuses_the_action_at_the_limit() {
    with_peer(
        [(ACCESSIBLE, "GetRoleName", Reply::Silence)],
        |connection| {
            let (backend, handle) = backend(connection);
            let started = Instant::now();
            let error = backend
                .execute_accessibility(&handle, &invoke(), Some(&window()), &|| Ok(()), &token())
                .unwrap_err();
            let waited = started.elapsed();
            assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
            assert_eq!(error.error().code, ErrorCode::BackendFailure);
            assert!(
                error.error().message.contains("did not answer"),
                "{error:?}"
            );
            assert!(
                waited >= CALL_LIMIT && waited < CALL_LIMIT + Duration::from_secs(1),
                "{waited:?}"
            );
        },
    );
}

#[test]
fn a_cancelled_batch_gives_up_an_unanswered_call_without_waiting_for_it() {
    let cancellation = token();
    with_peer(
        [(
            ACCESSIBLE,
            "GetRoleName",
            Reply::Cancel(cancellation.clone()),
        )],
        |connection| {
            let (backend, handle) = backend(connection);
            let error = backend
                .execute_accessibility(
                    &handle,
                    &invoke(),
                    Some(&window()),
                    &|| Ok(()),
                    &cancellation,
                )
                .unwrap_err();
            assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
            assert_eq!(error.error().code, ErrorCode::Cancelled);
        },
    );
}

#[test]
fn an_unanswered_dbus_probe_reports_that_the_probe_timed_out() {
    with_peer(
        [
            (
                ACCESSIBLE,
                "GetRoleName",
                Reply::Error(fdo::Error::UnknownMethod("missing method".into())),
            ),
            (INTROSPECTABLE, "Introspect", Reply::Silence),
        ],
        |connection| {
            let key = key();
            let bus = Bus::uncancelled(&connection);
            let object = proxy(&bus, &key, ACCESSIBLE).unwrap();
            let Err(ReadError::Unanswered(error)) = required(
                &object,
                object.call::<_, _, String>("GetRoleName", &()),
                "read role",
            ) else {
                panic!("a silent peer must report the unanswered probe");
            };
            assert_eq!(error, bus::unanswered("introspect accessibility object"));
        },
    );
}

#[test]
fn a_cancelled_dbus_probe_reports_that_the_probe_was_cancelled() {
    let cancellation = token();
    with_peer(
        [
            (
                ACCESSIBLE,
                "GetRoleName",
                Reply::Error(fdo::Error::UnknownMethod("missing method".into())),
            ),
            (
                INTROSPECTABLE,
                "Introspect",
                Reply::Cancel(cancellation.clone()),
            ),
        ],
        |connection| {
            let (backend, handle) = backend(connection);
            let error = backend
                .execute_accessibility(
                    &handle,
                    &invoke(),
                    Some(&window()),
                    &|| Ok(()),
                    &cancellation,
                )
                .unwrap_err();
            assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
            assert_eq!(
                *error.error(),
                bus::abandoned_call("introspect accessibility object")
            );
        },
    );
}

#[test]
fn a_failed_read_ahead_of_the_action_leaves_it_not_executed() {
    with_peer(
        [
            (ACCESSIBLE, "GetRoleName", Reply::Text("button")),
            (ACCESSIBLE, "GetRoleName", Reply::Text("button")),
            (
                ACCESSIBLE,
                "GetInterfaces",
                Reply::Names(&[ACCESSIBLE, ACTION]),
            ),
            (
                ACTION,
                "GetActions",
                Reply::Error(fdo::Error::Failed("busy".into())),
            ),
        ],
        |connection| {
            let (backend, handle) = backend(connection);
            let error = backend
                .execute_accessibility(&handle, &invoke(), Some(&window()), &|| Ok(()), &token())
                .unwrap_err();
            assert!(
                matches!(error, ActionExecutionFailure::NotExecuted { .. }),
                "{error:?}"
            );
            assert!(error.error().message.contains("busy"), "{error:?}");
        },
    );
}

#[test]
fn a_call_given_up_after_it_was_sent_leaves_the_action_indeterminate() {
    let sent = action_error("invoke accessibility action", bus::abandoned(true));
    assert!(matches!(sent, ActionExecutionFailure::Indeterminate { .. }));
    assert_eq!(sent.error().code, ErrorCode::Cancelled);

    let unsent = action_error("invoke accessibility action", bus::abandoned(false));
    assert!(matches!(unsent, ActionExecutionFailure::NotExecuted { .. }));
    assert_eq!(unsent.error().code, ErrorCode::Cancelled);

    let unanswered = action_error(
        "invoke accessibility action",
        zbus::Error::InputOutput(std::sync::Arc::new(std::io::ErrorKind::TimedOut.into())),
    );
    assert!(matches!(
        unanswered,
        ActionExecutionFailure::Indeterminate { .. }
    ));
    assert!(unanswered.error().message.contains("did not answer"));
}

fn set_text() -> AccessibilityOperation {
    AccessibilityOperation::SetText {
        text: "Waldo".into(),
    }
}

/// The calls that find an editable field and ask it to take "Waldo",
/// which it accepts.
fn set_text_script(
    interfaces: &'static [&'static str],
) -> [(&'static str, &'static str, Reply); 4] {
    [
        (ACCESSIBLE, "GetRoleName", Reply::Text("entry")),
        (ACCESSIBLE, "GetRoleName", Reply::Text("entry")),
        (ACCESSIBLE, "GetInterfaces", Reply::Names(interfaces)),
        (EDITABLE_TEXT, "SetTextContents", Reply::Bool(true)),
    ]
}

/// The calls a peer expects, in order, each with its answer.
type Script = Vec<(&'static str, &'static str, Reply)>;

/// The reads each operation makes of the peer's object before the one call
/// that changes it, which the peer is never asked for. A selection reads
/// the element's parent, which the peer answers with the element itself:
/// the peer is one object, and the selection only asks that the parent's
/// child at the element's index is the element.
fn reads_before_the_change() -> Vec<(AccessibilityOperation, Script)> {
    let confirmed = |interfaces: &'static [&'static str]| {
        vec![
            (ACCESSIBLE, "GetRoleName", Reply::Text("button")),
            (ACCESSIBLE, "GetRoleName", Reply::Text("button")),
            (ACCESSIBLE, "GetInterfaces", Reply::Names(interfaces)),
        ]
    };
    let mut invoke_reads = confirmed(&[ACCESSIBLE, ACTION]);
    invoke_reads.push((
        ACTION,
        "GetActions",
        Reply::Actions(&[("click", "Clicks the button", "")]),
    ));
    let mut focus_reads = confirmed(&[ACCESSIBLE, COMPONENT]);
    focus_reads.push((
        ACCESSIBLE,
        "GetState",
        Reply::States(StateSet::new(atspi_common::State::Focusable)),
    ));
    let mut select_reads = confirmed(&[ACCESSIBLE, SELECTION]);
    select_reads.extend([
        (PROPERTIES, "GetAll", Reply::ItselfAsParent),
        (ACCESSIBLE, "GetIndexInParent", Reply::Int(0)),
        (
            ACCESSIBLE,
            "GetInterfaces",
            Reply::Names(&[ACCESSIBLE, SELECTION]),
        ),
        (ACCESSIBLE, "GetChildAtIndex", Reply::Itself),
    ]);
    let [role, confirm, interfaces, _] = set_text_script(&[ACCESSIBLE, EDITABLE_TEXT, TEXT]);
    let [value_role, value_confirm, value_interfaces, _] = set_text_script(&[ACCESSIBLE, VALUE]);
    vec![
        (invoke(), invoke_reads),
        (set_text(), vec![role, confirm, interfaces]),
        (
            AccessibilityOperation::SetValue { value: "1".into() },
            vec![value_role, value_confirm, value_interfaces],
        ),
        (AccessibilityOperation::Focus {}, focus_reads),
        (AccessibilityOperation::Select {}, select_reads),
    ]
}

#[test]
fn focus_that_leaves_the_window_while_the_element_is_read_sends_nothing() {
    for (operation, reads) in reads_before_the_change() {
        // The peer answers the reads and receives nothing after them.
        with_script(reads, |connection| {
            let (backend, handle) = backend(connection);
            let checks = std::cell::Cell::new(0);
            let window_held = || {
                checks.set(checks.get() + 1);
                Err(ActionExecutionFailure::not_executed(
                    ProtocolError::focus_changed("focus moved to another window"),
                ))
            };
            let action = Action::Accessibility {
                element: handle,
                operation,
            };
            let error = backend
                .execute_in_window(&action, Some(&window()), &window_held, &token())
                .unwrap_err();
            assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
            assert_eq!(error.error().code, ErrorCode::FocusChanged);
            assert_eq!(checks.get(), 1);
        });
    }
}

#[test]
fn set_text_is_executed_when_the_field_holds_the_text() {
    let [role, confirm, interfaces, set] = set_text_script(&[ACCESSIBLE, EDITABLE_TEXT, TEXT]);
    with_peer(
        [
            role,
            confirm,
            interfaces,
            set,
            (PROPERTIES, "Get", Reply::Count(5)),
            (TEXT, "GetText", Reply::Text("Waldo")),
        ],
        |connection| {
            let (backend, handle) = backend(connection);
            let execution = backend
                .execute_accessibility(&handle, &set_text(), Some(&window()), &|| Ok(()), &token())
                .unwrap();
            assert_eq!(execution.route, ActionRoute::Accessibility);
        },
    );
}

#[test]
fn set_text_accepted_but_not_held_is_indeterminate_at_the_deadline() {
    // Lengths of "old text" and of "Waldo!", neither the text's own.
    for held in [8, 6] {
        let [role, confirm, interfaces, set] = set_text_script(&[ACCESSIBLE, EDITABLE_TEXT, TEXT]);
        with_peer(
            [
                role,
                confirm,
                interfaces,
                set,
                (PROPERTIES, "Get", Reply::RepeatedCount(held)),
            ],
            |connection| {
                let (backend, handle) = backend(connection);
                let started = Instant::now();
                let error = backend
                    .execute_accessibility(
                        &handle,
                        &set_text(),
                        Some(&window()),
                        &|| Ok(()),
                        &token(),
                    )
                    .unwrap_err();
                let waited = started.elapsed();
                assert!(
                    matches!(error, ActionExecutionFailure::Indeterminate { .. }),
                    "{held}: {error:?}"
                );
                assert_eq!(error.error().code, ErrorCode::VerificationFailed);
                assert!(
                    waited >= SET_TEXT_READBACK_DEADLINE
                        && waited < SET_TEXT_READBACK_DEADLINE + Duration::from_secs(1),
                    "{waited:?}"
                );
            },
        );
    }
}

#[test]
fn set_text_on_a_field_that_gives_no_text_is_indeterminate() {
    with_peer(
        set_text_script(&[ACCESSIBLE, EDITABLE_TEXT]),
        |connection| {
            let (backend, handle) = backend(connection);
            let error = backend
                .execute_accessibility(&handle, &set_text(), Some(&window()), &|| Ok(()), &token())
                .unwrap_err();
            assert!(
                matches!(error, ActionExecutionFailure::Indeterminate { .. }),
                "{error:?}"
            );
            assert_eq!(error.error().code, ErrorCode::VerificationFailed);
        },
    );
}

#[test]
fn set_text_accepted_by_a_field_holding_other_text_of_its_length_is_indeterminate() {
    let [role, confirm, interfaces, set] = set_text_script(&[ACCESSIBLE, EDITABLE_TEXT, TEXT]);
    with_peer(
        [
            role,
            confirm,
            interfaces,
            set,
            (PROPERTIES, "Get", Reply::Count(5)),
            (TEXT, "GetText", Reply::Text("Walda")),
            (PROPERTIES, "Get", Reply::RepeatedCount(4)),
        ],
        |connection| {
            let (backend, handle) = backend(connection);
            let error = backend
                .execute_accessibility(&handle, &set_text(), Some(&window()), &|| Ok(()), &token())
                .unwrap_err();
            assert!(
                matches!(error, ActionExecutionFailure::Indeterminate { .. }),
                "{error:?}"
            );
            assert_eq!(error.error().code, ErrorCode::VerificationFailed);
        },
    );
}
