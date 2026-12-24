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
    /// A reference to the peer's own object, as `Get` answers for a
    /// property that holds one.
    ItselfAsProperty,
    /// A reference to another object of the application.
    Sibling,
    /// AT-SPI's reference to no object, as `Get` answers for a property.
    NoneAsProperty,
    /// The reply given only to a call whose arguments pass the check.
    Given(fn(&zbus::message::Body), Box<Reply>),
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

impl Reply {
    fn given(arguments: fn(&zbus::message::Body), reply: Self) -> Self {
        Self::Given(arguments, Box::new(reply))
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
                let mut reply = result.into();
                if let Reply::Given(arguments, given) = reply {
                    arguments(&message.body());
                    reply = *given;
                }
                match reply {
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
                    Reply::ItselfAsProperty => connection
                        .reply(&header, &zbus::zvariant::Value::from(itself()))
                        .unwrap(),
                    Reply::Sibling => connection
                        .reply(&header, &object("/org/a11y/atspi/accessible/43"))
                        .unwrap(),
                    Reply::NoneAsProperty => connection
                        .reply(
                            &header,
                            &zbus::zvariant::Value::from((
                                "",
                                zbus::zvariant::ObjectPath::from_static_str_unchecked(
                                    "/org/a11y/atspi/null",
                                ),
                            )),
                        )
                        .unwrap(),
                    Reply::Given(..) => panic!("a reply is checked against one call"),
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
    object(PATH)
}

fn object(path: &'static str) -> (String, zbus::zvariant::ObjectPath<'static>) {
    (
        NAME.to_owned(),
        zbus::zvariant::ObjectPath::from_static_str(path).unwrap(),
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
    for grounded in [&[&other][..], &[]] {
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
                    .execute_on_element(&action, grounded, &|_| Ok(()), &token())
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
                .execute_accessibility(&handle, &invoke(), &[&window()], &|_| Ok(()), &token())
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
                .execute_accessibility(&handle, &invoke(), &[&window()], &|_| Ok(()), &token())
                .unwrap_err();
            let waited = started.elapsed();
            assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
            assert_eq!(error.error().code, ErrorCode::BackendFailure);
            assert!(
                error.error().message.contains("did not answer"),
                "{error:?}"
            );
            assert!(waited >= CALL_LIMIT, "{waited:?}");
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
            let started = Instant::now();
            let error = backend
                .execute_accessibility(&handle, &invoke(), &[&window()], &|_| Ok(()), &cancellation)
                .unwrap_err();
            // The peer never answers, so only the limit could end the call
            // otherwise.
            assert!(started.elapsed() < CALL_LIMIT);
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
            let started = Instant::now();
            let error = backend
                .execute_accessibility(&handle, &invoke(), &[&window()], &|_| Ok(()), &cancellation)
                .unwrap_err();
            // The peer never answers, so only the limit could end the call
            // otherwise.
            assert!(started.elapsed() < CALL_LIMIT);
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
                .execute_accessibility(&handle, &invoke(), &[&window()], &|_| Ok(()), &token())
                .unwrap_err();
            assert!(
                matches!(error, ActionExecutionFailure::NotExecuted { .. }),
                "{error:?}"
            );
            assert!(error.error().message.contains("busy"), "{error:?}");
        },
    );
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

/// One operation on the peer's object and the calls it makes there. A
/// selection reads the element's parent, which the peer answers with the
/// element itself: the peer is one object, and the selection only asks that
/// the parent's child at the element's index is the element.
struct Dispatch {
    operation: AccessibilityOperation,
    /// What is read before the element's window is checked.
    reads: Script,
    /// What is read after it, where the change names its target by a place
    /// in a list.
    place: Script,
    /// The one call that changes the element.
    change: (&'static str, &'static str),
}

impl Dispatch {
    /// Every call up to the change.
    fn before_the_change(self) -> Script {
        self.reads.into_iter().chain(self.place).collect()
    }
}

fn confirmed(interfaces: &'static [&'static str]) -> Script {
    vec![
        (ACCESSIBLE, "GetRoleName", Reply::Text("button")),
        (ACCESSIBLE, "GetRoleName", Reply::Text("button")),
        (ACCESSIBLE, "GetInterfaces", Reply::Names(interfaces)),
    ]
}

fn selection_reads(parent: Reply, index: i32) -> Script {
    let mut reads = confirmed(&[ACCESSIBLE, SELECTION]);
    reads.extend([
        (PROPERTIES, "Get", parent),
        (ACCESSIBLE, "GetIndexInParent", Reply::Int(index)),
        (
            ACCESSIBLE,
            "GetInterfaces",
            Reply::Names(&[ACCESSIBLE, SELECTION]),
        ),
    ]);
    reads
}

fn dispatches() -> Vec<Dispatch> {
    let mut focus_reads = confirmed(&[ACCESSIBLE, COMPONENT]);
    focus_reads.push((
        ACCESSIBLE,
        "GetState",
        Reply::States(StateSet::new(atspi_common::State::Focusable)),
    ));
    vec![
        Dispatch {
            operation: invoke(),
            reads: confirmed(&[ACCESSIBLE, ACTION]),
            place: vec![(
                ACTION,
                "GetActions",
                Reply::Actions(&[("click", "Clicks the button", "")]),
            )],
            change: (ACTION, "DoAction"),
        },
        Dispatch {
            operation: set_text(),
            reads: confirmed(&[ACCESSIBLE, EDITABLE_TEXT, TEXT]),
            place: vec![],
            change: (EDITABLE_TEXT, "SetTextContents"),
        },
        Dispatch {
            operation: AccessibilityOperation::SetValue { value: "1".into() },
            reads: confirmed(&[ACCESSIBLE, VALUE]),
            place: vec![],
            change: (PROPERTIES, "Set"),
        },
        Dispatch {
            operation: AccessibilityOperation::Focus {},
            reads: focus_reads,
            place: vec![],
            change: (COMPONENT, "GrabFocus"),
        },
        Dispatch {
            operation: AccessibilityOperation::Select {},
            reads: selection_reads(Reply::ItselfAsProperty, 0),
            place: vec![(ACCESSIBLE, "GetChildAtIndex", Reply::Itself)],
            change: (SELECTION, "SelectChild"),
        },
    ]
}

/// Carries out `operation` on the peer's object, its window held.
fn carry_out(
    connection: Connection,
    operation: &AccessibilityOperation,
    cancellation: &ExecutionToken,
) -> Result<ActionExecution, ActionExecutionFailure> {
    let (backend, handle) = backend(connection);
    backend.execute_accessibility(&handle, operation, &[&window()], &|_| Ok(()), cancellation)
}

#[test]
fn a_window_lost_or_a_stop_while_the_element_is_read_sends_nothing() {
    let focus_moved = || {
        Err(ActionExecutionFailure::not_executed(
            ProtocolError::focus_changed("focus moved to another window"),
        ))
    };
    for (stopped, moved, code) in [
        (false, true, ErrorCode::FocusChanged),
        // A Stop is what ended the action, whatever the check then finds.
        (true, true, ErrorCode::Cancelled),
        (true, false, ErrorCode::Cancelled),
    ] {
        for dispatch in dispatches() {
            // The peer answers the reads and receives nothing after them.
            with_script(dispatch.reads, |connection| {
                let (backend, handle) = backend(connection);
                let cancellation = token();
                let checks = std::cell::Cell::new(0);
                let window_held = |held: &WindowId| {
                    assert_eq!(held, &window());
                    checks.set(checks.get() + 1);
                    if stopped {
                        cancellation.cancel();
                    }
                    if moved { focus_moved() } else { Ok(()) }
                };
                let action = Action::Accessibility {
                    element: handle,
                    operation: dispatch.operation,
                };
                let error = backend
                    .execute_on_element(&action, &[&window()], &window_held, &cancellation)
                    .unwrap_err();
                assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
                assert_eq!(error.error().code, code);
                assert_eq!(checks.get(), 1);
            });
        }
    }
}

#[test]
fn a_change_sent_and_not_answered_is_indeterminate() {
    // Each waits out the limit, so they wait together.
    thread::scope(|scope| {
        for dispatch in dispatches() {
            scope.spawn(|| {
                let operation = dispatch.operation.clone();
                let (interface, method) = dispatch.change;
                let mut script = dispatch.before_the_change();
                script.push((interface, method, Reply::Silence));
                with_script(script, |connection| {
                    let error = carry_out(connection, &operation, &token()).unwrap_err();
                    assert!(
                        matches!(error, ActionExecutionFailure::Indeterminate { .. }),
                        "{operation:?}: {error:?}"
                    );
                    assert!(
                        error.error().message.contains("did not answer"),
                        "{error:?}"
                    );
                });
            });
        }
    });
}

#[test]
fn a_stop_leaves_a_change_already_sent_indeterminate_and_one_not_sent_undone() {
    for dispatch in dispatches() {
        let operation = dispatch.operation.clone();
        let (interface, method) = dispatch.change;
        let cancellation = token();
        let mut script = dispatch.before_the_change();
        script.push((interface, method, Reply::Cancel(cancellation.clone())));
        with_script(script, |connection| {
            let started = Instant::now();
            let error = carry_out(connection, &operation, &cancellation).unwrap_err();
            assert!(started.elapsed() < CALL_LIMIT);
            assert!(
                matches!(error, ActionExecutionFailure::Indeterminate { .. }),
                "{operation:?}: {error:?}"
            );
            assert_eq!(error.error().code, ErrorCode::Cancelled);
        });
    }

    for dispatch in dispatches() {
        let operation = dispatch.operation.clone();
        let cancellation = token();
        // The Stop comes at the last read, and the peer receives no more.
        let mut script = dispatch.before_the_change();
        let last = script.last_mut().unwrap();
        last.2 = Reply::Cancel(cancellation.clone());
        with_script(script, |connection| {
            let error = carry_out(connection, &operation, &cancellation).unwrap_err();
            assert!(
                matches!(error, ActionExecutionFailure::NotExecuted { .. }),
                "{operation:?}: {error:?}"
            );
            assert_eq!(error.error().code, ErrorCode::Cancelled);
        });
    }
}

/// A Stop between the last read and the change gives the call up unsent.
#[test]
fn a_change_a_stop_kept_from_being_sent_is_not_executed() {
    let unsent = action_error("invoke accessibility action", bus::abandoned(false));
    assert!(matches!(unsent, ActionExecutionFailure::NotExecuted { .. }));
    assert_eq!(unsent.error().code, ErrorCode::Cancelled);
}

/// The calls of a selection as far as the parent accepting it.
fn selection_script() -> Script {
    let select = dispatches().pop().unwrap();
    let (interface, method) = select.change;
    let mut script = select.before_the_change();
    script.push((interface, method, Reply::Bool(true)));
    script
}

#[test]
fn a_selection_is_executed_only_where_its_child_is_seen_selected() {
    let selected = (SELECTION, "IsChildSelected", Reply::Bool(true));
    let select = AccessibilityOperation::Select {};

    let mut script = selection_script();
    script.extend([selected, (ACCESSIBLE, "GetChildAtIndex", Reply::Itself)]);
    with_script(script, |connection| {
        let execution = carry_out(connection, &select, &token()).unwrap();
        assert_eq!(execution.route, ActionRoute::Accessibility);
    });

    let unconfirmed: [Script; 4] = [
        // The child is not selected.
        vec![(SELECTION, "IsChildSelected", Reply::Bool(false))],
        // Another child has the index by the time the first is selected.
        vec![
            (SELECTION, "IsChildSelected", Reply::Bool(true)),
            (ACCESSIBLE, "GetChildAtIndex", Reply::Sibling),
        ],
        // The application stops answering after the change.
        vec![(SELECTION, "IsChildSelected", Reply::Silence)],
        vec![
            (SELECTION, "IsChildSelected", Reply::Bool(true)),
            (ACCESSIBLE, "GetChildAtIndex", Reply::Silence),
        ],
    ];
    thread::scope(|scope| {
        for (case, after) in unconfirmed.into_iter().enumerate() {
            let select = &select;
            scope.spawn(move || {
                let mut script = selection_script();
                script.extend(after);
                with_script(script, |connection| {
                    let error = carry_out(connection, select, &token()).unwrap_err();
                    assert!(
                        matches!(error, ActionExecutionFailure::Indeterminate { .. }),
                        "{case}: {error:?}"
                    );
                    let expected = if case < 2 {
                        ErrorCode::VerificationFailed
                    } else {
                        ErrorCode::BackendFailure
                    };
                    assert_eq!(error.error().code, expected, "{case}");
                });
            });
        }
    });
}

#[test]
fn a_selection_nothing_can_make_is_told_from_one_whose_child_has_moved() {
    let up_to = |calls: usize, script: Script| script.into_iter().take(calls).collect::<Script>();
    let mut no_selection = selection_reads(Reply::ItselfAsProperty, 0);
    no_selection.last_mut().unwrap().2 = Reply::Names(&[ACCESSIBLE]);
    let mut moved = selection_reads(Reply::ItselfAsProperty, 0);
    moved.push((ACCESSIBLE, "GetChildAtIndex", Reply::Sibling));
    for (script, code, reason) in [
        (
            up_to(4, selection_reads(Reply::NoneAsProperty, 0)),
            ErrorCode::UnsupportedCapability,
            "no parent",
        ),
        (
            up_to(5, selection_reads(Reply::ItselfAsProperty, -1)),
            ErrorCode::UnsupportedCapability,
            "no index",
        ),
        (
            no_selection,
            ErrorCode::UnsupportedCapability,
            "does not expose selection",
        ),
        (
            moved,
            ErrorCode::StaleAccessibilityTarget,
            "no longer contains",
        ),
    ] {
        with_script(script, |connection| {
            let error =
                carry_out(connection, &AccessibilityOperation::Select {}, &token()).unwrap_err();
            assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
            assert_eq!(error.error().code, code, "{error:?}");
            // A fresh handle helps only where the child has moved.
            assert_eq!(
                error.error().retryable,
                code == ErrorCode::StaleAccessibilityTarget
            );
            assert!(error.error().message.contains(reason), "{error:?}");
        });
    }
}

#[test]
fn an_action_is_invoked_by_the_place_it_has_after_the_window_is_checked() {
    // The application has put another action first since the element was
    // observed.
    let mut script = confirmed(&[ACCESSIBLE, ACTION]);
    script.extend([
        (
            ACTION,
            "GetActions",
            Reply::Actions(&[("delete", "", ""), ("click", "", "")]),
        ),
        (
            ACTION,
            "DoAction",
            Reply::given(
                |body| assert_eq!(body.deserialize::<i32>().unwrap(), 1),
                Reply::Bool(true),
            ),
        ),
    ]);
    with_script(script, |connection| {
        carry_out(connection, &invoke(), &token()).unwrap();
    });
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
                .execute_accessibility(&handle, &set_text(), &[&window()], &|_| Ok(()), &token())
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
                        &[&window()],
                        &|_| Ok(()),
                        &token(),
                    )
                    .unwrap_err();
                let waited = started.elapsed();
                assert!(
                    matches!(error, ActionExecutionFailure::Indeterminate { .. }),
                    "{held}: {error:?}"
                );
                assert_eq!(error.error().code, ErrorCode::VerificationFailed);
                assert!(waited >= SET_TEXT_READBACK_DEADLINE, "{waited:?}");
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
                .execute_accessibility(&handle, &set_text(), &[&window()], &|_| Ok(()), &token())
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
                .execute_accessibility(&handle, &set_text(), &[&window()], &|_| Ok(()), &token())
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
fn set_text_is_read_back_until_the_field_holds_it_counted_in_characters() {
    // Its characters are fewer than its bytes. The field first reports the length it
    // had, then a text of the right length that is not yet the one set.
    const TEXT_SET: &str = "λ’s café";
    fn whole(body: &zbus::message::Body) {
        let length = TEXT_SET.chars().count() as i32;
        assert_eq!(body.deserialize::<(i32, i32)>().unwrap(), (0, length));
    }
    let length = TEXT_SET.chars().count() as i32;
    let mut script = confirmed(&[ACCESSIBLE, EDITABLE_TEXT, TEXT]);
    script.extend([
        (
            EDITABLE_TEXT,
            "SetTextContents",
            Reply::given(
                |body| assert_eq!(body.deserialize::<&str>().unwrap(), TEXT_SET),
                Reply::Bool(true),
            ),
        ),
        (PROPERTIES, "Get", Reply::Count(3)),
        (PROPERTIES, "Get", Reply::Count(length)),
        (
            TEXT,
            "GetText",
            Reply::given(whole, Reply::Text("old café")),
        ),
        (PROPERTIES, "Get", Reply::Count(length)),
        (TEXT, "GetText", Reply::given(whole, Reply::Text(TEXT_SET))),
    ]);
    with_script(script, |connection| {
        let set = AccessibilityOperation::SetText {
            text: TEXT_SET.into(),
        };
        let execution = carry_out(connection, &set, &token()).unwrap();
        assert_eq!(execution.route, ActionRoute::Accessibility);
    });
}
