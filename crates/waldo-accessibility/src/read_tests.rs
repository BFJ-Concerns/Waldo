use std::{
    os::unix::net::UnixStream,
    thread,
    time::{Duration, Instant},
};

use waldo_controller::test_batch::token;
use waldo_protocol::ErrorCode;
use zbus::{
    Guid, blocking::MessageIterator, blocking::connection::Builder as ConnectionBuilder, fdo,
};

use super::*;
use crate::{
    bus::CALL_LIMIT,
    handles::ElementOwners as _,
    scripted::{Answer, ScriptedBus},
};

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
    /// The same states to this call and every later one, until the client
    /// goes: an element that never changes.
    RepeatedStates(StateSet),
    /// A reference to the peer's own object, as a method returns it.
    Itself,
    /// A reference to the peer's own object, as `Get` answers for a
    /// property that holds one.
    ItselfAsProperty,
    /// A string property value, as `Get` answers.
    Property(&'static str),
    /// An empty set of attributes, as `GetAttributes` answers.
    NoAttributes,
    /// The same `bool` to this call and every later one, until the client
    /// goes.
    RepeatedBool(bool),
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
                assert!([PATH, APPLICATION_ROOT].contains(&header.path().unwrap().as_str()));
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
                    Reply::RepeatedStates(states) => {
                        connection.reply(&header, &states).unwrap();
                        while let Some(Ok(message)) = incoming.next() {
                            let header = message.header();
                            assert_eq!(header.member().unwrap().as_str(), method);
                            connection.reply(&header, &states).unwrap();
                        }
                    }
                    Reply::Itself => connection.reply(&header, &itself()).unwrap(),
                    Reply::ItselfAsProperty => connection
                        .reply(&header, &zbus::zvariant::Value::from(itself()))
                        .unwrap(),
                    Reply::Property(value) => connection
                        .reply(&header, &zbus::zvariant::Value::from(value))
                        .unwrap(),
                    Reply::NoAttributes => connection
                        .reply(&header, &HashMap::<String, String>::new())
                        .unwrap(),
                    Reply::RepeatedBool(value) => {
                        connection.reply(&header, &value).unwrap();
                        while let Some(Ok(message)) = incoming.next() {
                            let header = message.header();
                            assert_eq!(header.member().unwrap().as_str(), method);
                            connection.reply(&header, &value).unwrap();
                        }
                    }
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
        presses: Presses::default(),
    };
    (backend, handle)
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
fn an_element_exists_until_its_application_says_it_does_not() {
    let unknown = || Reply::Error(fdo::Error::UnknownObject("removed".into()));
    let failed = || Reply::Error(fdo::Error::Failed("busy".into()));
    with_peer(
        [
            (ACCESSIBLE, "GetState", Reply::States(StateSet::empty())),
            (
                ACCESSIBLE,
                "GetState",
                Reply::States(StateSet::new(atspi_common::State::Defunct)),
            ),
            (ACCESSIBLE, "GetState", unknown()),
            (ACCESSIBLE, "GetState", failed()),
        ],
        |connection| {
            let endpoints =
                DesktopEndpoints::new("unused".into(), "unused".into(), "unused".into());
            let source = BusSource {
                bus: Bus::uncancelled(&connection),
                endpoints: &endpoints,
            };
            let exists = || source.exists(&key());
            assert!(matches!(exists(), Ok(true)));
            assert!(matches!(exists(), Ok(false)));
            assert!(matches!(exists(), Ok(false)));
            assert!(matches!(exists(), Err(ReadError::Failed(_))));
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

#[test]
fn a_text_shorter_than_what_is_asked_for_is_read_from_a_browser_that_answers_with_nothing() {
    let read = |script: Script| {
        let text = std::sync::Mutex::new(None);
        with_script(script, |connection| {
            *text.lock().unwrap() = read_text(&Bus::uncancelled(&connection), &key())
                .ok()
                .flatten();
        });
        text.into_inner().unwrap()
    };
    let up_to = |end: fn(&zbus::message::Body), text| {
        let reply = Reply::given(end, Reply::Text(text));
        (TEXT, "GetText", reply)
    };
    let limit: fn(&zbus::message::Body) = |body| {
        assert_eq!(body.deserialize::<(i32, i32)>().unwrap(), (0, 512));
    };
    let end: fn(&zbus::message::Body) = |body| {
        assert_eq!(body.deserialize::<(i32, i32)>().unwrap(), (0, -1));
    };
    assert_eq!(read(vec![up_to(limit, "words")]).unwrap(), "words");
    let short = vec![up_to(limit, ""), up_to(end, "words")];
    assert_eq!(read(short).unwrap(), "words");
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

/// What a browser lists on whatever is not disabled.
const ENABLED: atspi_common::State = atspi_common::State::Enabled;

/// One call a peer expects, with its answer.
type Expected = (&'static str, &'static str, Reply);
/// The calls a peer expects, in order, each with its answer.
type Script = Vec<Expected>;

/// The reads that find an option, in `states`, that takes actions.
fn option_script(states: StateSet) -> Script {
    vec![
        (ACCESSIBLE, "GetRoleName", Reply::Text("list item")),
        (ACCESSIBLE, "GetRoleName", Reply::Text("list item")),
        (
            ACCESSIBLE,
            "GetInterfaces",
            Reply::Names(&[ACCESSIBLE, ACTION]),
        ),
        (ACCESSIBLE, "GetState", Reply::States(states)),
    ]
}

/// The reads that learn a browser's names for an option's actions. Where it
/// gives them all at once, it leaves a name out or gives the action's keyboard
/// shortcut in its place. An action that has both is asked for nothing more.
fn select_action_reads() -> Script {
    vec![
        (
            ACTION,
            "GetActions",
            Reply::Actions(&[
                ("", "", ""),
                ("<Alt>s;", "<Alt>s;", "<Alt>s;"),
                ("menu", "Opens the menu", ";;"),
            ]),
        ),
        (ACTION, "GetName", Reply::Text("showContextMenu")),
        (ACTION, "GetName", Reply::Text("select")),
    ]
}

/// The reads that find an element of a browser, `toolkit`, in `states` and
/// `role`, before the names of its actions.
fn browser_reads(states: StateSet, toolkit: &'static str, role: &'static str) -> Script {
    let mut script = option_script(states);
    script.push((PROPERTIES, "Get", Reply::Property(toolkit)));
    script.push((ACCESSIBLE, "GetRoleName", Reply::Text(role)));
    script
}

/// The reads that find an option of a page, in `states`, and its actions.
fn page_option(states: StateSet) -> Script {
    let mut script = browser_reads(states, "Chromium", "list item");
    script.extend(select_action_reads());
    script
}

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
        (ACCESSIBLE, "GetState", Reply::States(StateSet::empty())),
        (PROPERTIES, "Get", Reply::Property("gtk")),
        (PROPERTIES, "Get", parent),
        (ACCESSIBLE, "GetRoleName", Reply::Text("list")),
        (PROPERTIES, "Get", Reply::NoneAsProperty),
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
            reads: browser_reads(ENABLED.into(), "Chromium", "list item"),
            place: select_action_reads(),
            change: (ACTION, "DoAction"),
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

/// The calls of one press of the peer's object.
fn press_script() -> Script {
    let mut script = confirmed(&[ACCESSIBLE, ACTION]);
    script.extend([
        (
            ACTION,
            "GetActions",
            Reply::Actions(&[("click", "Clicks the button", "")]),
        ),
        (ACTION, "DoAction", Reply::Bool(true)),
    ]);
    script
}

#[test]
fn a_button_is_pressed_again_only_once_it_has_let_go() {
    let mut script = press_script();
    script.extend(press_script());
    with_script(script, |connection| {
        let (backend, handle) = backend(connection);
        let press = || {
            backend
                .execute_accessibility(&handle, &invoke(), &[&window()], &|_| Ok(()), &token())
                .unwrap();
        };
        press();
        // The press was noted a moment before this.
        let first = Instant::now();
        press();
        assert!(first.elapsed() > presses::HELD_DOWN - Duration::from_millis(50));
    });
}

#[test]
fn only_the_button_held_down_is_waited_for_and_a_stop_ends_the_wait() {
    let presses = Presses::default();
    presses.sent(&key());
    let started = Instant::now();
    let other = ObjectKey {
        path: "/org/a11y/atspi/accessible/43".into(),
        ..key()
    };
    presses.wait_let_go(&other, &token()).unwrap();
    let stopped = token();
    stopped.cancel();
    let error = presses.wait_let_go(&key(), &stopped).unwrap_err();
    assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
    assert_eq!(error.error().code, ErrorCode::Cancelled);
    assert!(started.elapsed() < presses::HELD_DOWN / 2);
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
        vec![(SELECTION, "IsChildSelected", Reply::RepeatedBool(false))],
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
            up_to(6, selection_reads(Reply::NoneAsProperty, 0)),
            ErrorCode::UnsupportedCapability,
            "no parent",
        ),
        (
            up_to(9, selection_reads(Reply::ItselfAsProperty, -1)),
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

fn select(
    connection: Connection,
    cancellation: &ExecutionToken,
) -> Result<ActionExecution, ActionExecutionFailure> {
    carry_out(connection, &AccessibilityOperation::Select {}, cancellation)
}

#[test]
fn an_option_is_chosen_by_its_own_action_and_waited_for() {
    let selected = StateSet::new(atspi_common::State::Selected);
    let mut script = page_option(ENABLED.into());
    script.extend([
        (ACTION, "DoAction", Reply::Bool(true)),
        (ACCESSIBLE, "GetState", Reply::States(StateSet::empty())),
        (ACCESSIBLE, "GetState", Reply::States(selected)),
    ]);
    with_script(script, |connection| {
        select(connection, &token()).unwrap();
    });
}

#[test]
fn an_option_already_chosen_is_left_alone() {
    // The peer fails the test at any call after these.
    let selected = StateSet::new(atspi_common::State::Selected);
    let mut script = option_script(selected);
    script.push((PROPERTIES, "Get", Reply::Property("Chromium")));
    with_script(script, |connection| {
        select(connection, &token()).unwrap();
    });
}

#[test]
fn an_option_that_never_shows_as_chosen_is_indeterminate_at_the_deadline() {
    let mut script = page_option(ENABLED.into());
    script.extend([
        (ACTION, "DoAction", Reply::Bool(true)),
        (
            ACCESSIBLE,
            "GetState",
            Reply::RepeatedStates(StateSet::empty()),
        ),
    ]);
    with_script(script, |connection| {
        let started = Instant::now();
        let error = select(connection, &token()).unwrap_err();
        assert!(started.elapsed() >= Duration::from_secs(1));
        assert!(matches!(
            error,
            ActionExecutionFailure::Indeterminate { .. }
        ));
        assert_eq!(error.error().code, ErrorCode::VerificationFailed);
    });
}

#[test]
fn an_element_selected_through_its_parent_is_waited_for() {
    let mut script = selection_script();
    script.extend([
        (SELECTION, "IsChildSelected", Reply::Bool(false)),
        (SELECTION, "IsChildSelected", Reply::Bool(true)),
        (ACCESSIBLE, "GetChildAtIndex", Reply::Itself),
    ]);
    with_script(script, |connection| {
        select(connection, &token()).unwrap();
    });
}

#[test]
fn an_option_that_would_only_be_highlighted_is_refused_and_nothing_sent() {
    // What holds the option in Qt, in GTK 4 and in GTK 3, from its parent up.
    let held: [&[&str]; 3] = [
        &["list", "combo box"],
        &[
            "list",
            "generic",
            "generic",
            "generic",
            "list box",
            "combo box",
        ],
        &["menu"],
    ];
    let selected = StateSet::new(atspi_common::State::Selected);
    for above in held {
        for states in [StateSet::empty(), selected] {
            let mut script = option_script(states);
            script.push((PROPERTIES, "Get", Reply::Property("Qt")));
            for role in above {
                script.push((PROPERTIES, "Get", Reply::ItselfAsProperty));
                script.push((ACCESSIBLE, "GetRoleName", Reply::Text(role)));
            }
            with_script(script, |connection| {
                let error = select(connection, &token()).unwrap_err();
                assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
                assert_eq!(error.error().code, ErrorCode::UnsupportedCapability);
            });
        }
    }
}

#[test]
fn an_action_is_invoked_at_the_index_its_own_name_has() {
    let mut script = option_script(StateSet::empty());
    script.pop();
    script.extend(select_action_reads());
    script.push((ACTION, "DoAction", Reply::Bool(true)));
    with_script(script, |connection| {
        let (backend, handle) = backend(connection);
        let operation = AccessibilityOperation::Invoke {
            action: "select".into(),
        };
        backend
            .execute_accessibility(&handle, &operation, &[&window()], &|_| Ok(()), &token())
            .unwrap();
    });
}

#[test]
fn chromium_alone_is_asked_for_its_page() {
    let asked = |script: Script| {
        let answer = std::sync::Mutex::new(None);
        with_script(script, |connection| {
            let peer = key();
            *answer.lock().unwrap() = ask_for_page(&Bus::uncancelled(&connection), &peer).ok();
        });
        answer.into_inner().unwrap()
    };
    let toolkit = |name| (PROPERTIES, "Get", Reply::Property(name));
    assert_eq!(asked(vec![toolkit("Gecko")]), Some(false));
    assert_eq!(
        asked(vec![
            toolkit("Chromium"),
            (ACCESSIBLE, "GetAttributes", Reply::NoAttributes),
        ]),
        Some(true)
    );
}

#[test]
fn a_browser_chooses_what_it_lists_as_selectable_by_its_click() {
    use atspi_common::State;
    let selectable = StateSet::new(State::Selectable | ENABLED);
    let chosen: [(&'static str, &'static [_], StateSet, _); 5] = [
        ("Gecko", &[("press", "", ";;")], selectable, "page tab"),
        ("Gecko", &[("activate", "", ";;")], selectable, "tree item"),
        (
            "Chromium",
            &[("clickAncestor", "", ";;")],
            selectable,
            "table row",
        ),
        // An item of a menu the page draws.
        ("Gecko", &[("click", "", ";;")], ENABLED.into(), "menu item"),
        // A tab of the browser's own window.
        (
            "Chromium",
            &[("doDefault", "", ";;")],
            ENABLED.into(),
            "page tab",
        ),
    ];
    for (toolkit, action, states, role) in chosen {
        let mut script = browser_reads(states, toolkit, role);
        script.extend([
            (ACTION, "GetActions", Reply::Actions(action)),
            (ACTION, "DoAction", Reply::Bool(true)),
            (
                ACCESSIBLE,
                "GetState",
                Reply::States(StateSet::new(State::Selected)),
            ),
        ]);
        with_script(script, |connection| {
            select(connection, &token()).unwrap();
        });
    }
}

#[test]
fn a_browser_is_not_asked_to_choose_what_it_does_not_list_as_selectable() {
    let mut script = browser_reads(ENABLED.into(), "Gecko", "button");
    script.push((ACTION, "GetActions", Reply::Actions(&[("press", "", ";;")])));
    with_script(script, |connection| {
        let error = select(connection, &token()).unwrap_err();
        assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
        assert_eq!(error.error().code, ErrorCode::UnsupportedCapability);
    });
}

#[test]
fn a_row_that_leaves_the_screen_when_clicked_was_not_seen_chosen() {
    use atspi_common::State;
    let states = StateSet::new(State::Selectable | State::Showing | ENABLED);
    let mut script = browser_reads(states, "Chromium", "table row");
    script.extend(held_in(&[("table", None), ("document web", None)]));
    script.extend([
        (ACTION, "GetActions", Reply::Actions(&[("click", "", ";;")])),
        (ACTION, "DoAction", Reply::Bool(true)),
        (
            ACCESSIBLE,
            "GetState",
            Reply::Error(fdo::Error::UnknownObject("opened".into())),
        ),
    ]);
    with_script(script, |connection| {
        let error = select(connection, &token()).unwrap_err();
        assert!(matches!(
            error,
            ActionExecutionFailure::Indeterminate { .. }
        ));
    });
}

/// The reads that go up from an option, or from what holds it, through the
/// elements above it, each in a role and, where its states are read, in those.
fn held_in(above: &[(&'static str, Option<StateSet>)]) -> Script {
    let mut script = vec![(PROPERTIES, "Get", Reply::ItselfAsProperty)];
    for (role, states) in above {
        script.push((ACCESSIBLE, "GetRoleName", Reply::Text(role)));
        if let Some(states) = states {
            script.push((ACCESSIBLE, "GetState", Reply::States(*states)));
        }
        if *role != "application" {
            script.push((PROPERTIES, "Get", Reply::ItselfAsProperty));
        }
    }
    script
}

/// The calls that choose an option showing in `above`, up to its choice.
fn option_chosen_in(above: &[(&'static str, Option<StateSet>)]) -> Script {
    let mut script = browser_reads(
        StateSet::new(atspi_common::State::Showing | ENABLED),
        "Chromium",
        "menu item",
    );
    script.extend(held_in(above));
    script.extend(select_action_reads());
    script.push((ACTION, "DoAction", Reply::Bool(true)));
    script
}

fn states_read(states: StateSet) -> Expected {
    (ACCESSIBLE, "GetState", Reply::States(states))
}

fn gone() -> Expected {
    let gone = fdo::Error::UnknownObject("closed".into());
    (ACCESSIBLE, "GetState", Reply::Error(gone))
}

#[test]
fn an_option_that_leaves_the_screen_with_its_menu_was_chosen() {
    use atspi_common::State;
    let showing = StateSet::new(State::Showing);
    let left: [fn() -> Expected; 3] = [
        || states_read(StateSet::new(State::Showing | State::Defunct)),
        || states_read(StateSet::empty()),
        gone,
    ];
    // A menu of a page, and one of the browser's own.
    let page: &[_] = &[
        ("section", None),
        ("menu", Some(showing)),
        ("section", None),
        ("document web", None),
    ];
    let browser: &[_] = &[
        ("menu bar", Some(showing)),
        ("frame", None),
        ("application", None),
    ];
    for above in [page, browser] {
        for left in left {
            let mut script = option_chosen_in(above);
            // The option goes before its menu does.
            script.extend([states_read(showing), left(), states_read(showing)]);
            script.extend([left(), left(), states_read(showing)]);
            with_script(script, |connection| {
                select(connection, &token()).unwrap();
            });
        }
    }
}

#[test]
fn an_option_that_leaves_for_another_reason_was_not_seen_chosen() {
    use atspi_common::State;
    let showing = StateSet::new(State::Showing);
    let in_a_list = [("list box", Some(showing)), ("document web", None)];
    let not_seen = |script: Script, reason: &str| {
        with_script(script, |connection| {
            let error = select(connection, &token()).unwrap_err();
            let ActionExecutionFailure::Indeterminate { .. } = error else {
                panic!("{error:?}");
            };
            assert_eq!(error.error().code, ErrorCode::VerificationFailed);
            assert!(error.error().message.contains(reason), "{error:?}");
        });
    };

    // The page removes it from a list that stays, which is looked at until
    // the deadline.
    let mut removed = option_chosen_in(&in_a_list);
    removed.push((ACCESSIBLE, "GetState", Reply::States(StateSet::empty())));
    removed.push((ACCESSIBLE, "GetState", Reply::RepeatedStates(showing)));
    not_seen(removed, "before the deadline");

    // The page it was in goes, or the browser does.
    let mut away = option_chosen_in(&in_a_list);
    away.extend([gone(), gone(), gone()]);
    not_seen(away, "went away");

    // One that was off the screen to begin with has not left it.
    let mut hidden = page_option(ENABLED.into());
    hidden.push((ACTION, "DoAction", Reply::Bool(true)));
    hidden.push(gone());
    with_script(hidden, |connection| {
        let error = select(connection, &token()).unwrap_err();
        assert!(matches!(
            error,
            ActionExecutionFailure::Indeterminate { .. }
        ));
    });
}

#[test]
fn a_disabled_option_is_refused_and_nothing_sent() {
    use atspi_common::State;
    // As Chromium lists one of a closed drop-down, and either browser one
    // of a list.
    for states in [StateSet::empty(), StateSet::new(State::Showing)] {
        for toolkit in ["Chromium", "Gecko"] {
            let mut script = option_script(states);
            script.push((PROPERTIES, "Get", Reply::Property(toolkit)));
            with_script(script, |connection| {
                let error = select(connection, &token()).unwrap_err();
                assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
                assert_eq!(error.error().code, ErrorCode::UnsupportedCapability);
                assert!(error.error().message.contains("disabled"), "{error:?}");
            });
        }
    }
}

#[test]
fn an_option_already_chosen_in_a_window_out_of_sight_is_refused() {
    let selected = StateSet::new(atspi_common::State::Selected);
    let mut in_a_browser = option_script(selected);
    in_a_browser.push((PROPERTIES, "Get", Reply::Property("Chromium")));
    let mut elsewhere = option_script(selected);
    elsewhere.push((PROPERTIES, "Get", Reply::Property("gtk")));
    elsewhere.push((PROPERTIES, "Get", Reply::ItselfAsProperty));
    elsewhere.push((ACCESSIBLE, "GetRoleName", Reply::Text("list")));
    elsewhere.push((PROPERTIES, "Get", Reply::NoneAsProperty));
    for script in [in_a_browser, elsewhere] {
        with_script(script, |connection| {
            let (backend, handle) = backend(connection);
            let error = backend
                .execute_accessibility(
                    &handle,
                    &AccessibilityOperation::Select {},
                    &[&window()],
                    &|_| {
                        Err(ActionExecutionFailure::not_executed(
                            ProtocolError::focus_changed("the window is out of sight"),
                        ))
                    },
                    &token(),
                )
                .unwrap_err();
            assert!(matches!(error, ActionExecutionFailure::NotExecuted { .. }));
            assert_eq!(error.error().code, ErrorCode::FocusChanged);
        });
    }
}

#[test]
fn a_stop_while_a_choice_is_waited_for_is_reported_as_one() {
    let cancellation = token();
    let error = crate::choice::confirm_selected(&cancellation, || {
        cancellation.cancel();
        Ok(false)
    })
    .unwrap_err();
    assert!(matches!(
        error,
        ActionExecutionFailure::Indeterminate { .. }
    ));
    assert_eq!(error.error().code, ErrorCode::Cancelled);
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

/// The window and the field of a scripted bus, over and over.
fn many_elements() -> Vec<ObjectKey> {
    let named = |path: &str| ObjectKey {
        name: ":1.9".into(),
        path: path.into(),
    };
    (0..40)
        .map(|place| named(["/window", "/field", "/field"][place % 3]))
        .collect()
}

#[test]
fn elements_read_together_are_answered_for_in_their_order() {
    let bus = ScriptedBus::start("words", (0, 0), |_, _| Answer::AsUsual);
    let connection = bus::connect(bus.endpoints().session_bus().unwrap()).unwrap();
    let nodes = read_nodes(&Bus::uncancelled(&connection), &many_elements()).unwrap();
    let texts: Vec<_> = nodes
        .iter()
        .map(|node| node.as_ref().unwrap().text.as_deref())
        .collect();
    let expected: Vec<_> = (0..40)
        .map(|place| (place % 3 != 0).then_some("words"))
        .collect();
    assert_eq!(texts, expected);
}

#[test]
fn an_application_that_stops_answering_is_waited_for_once_however_much_is_read() {
    let answered = std::sync::atomic::AtomicUsize::new(0);
    let bus = ScriptedBus::start("words", (0, 0), move |_, _| {
        if answered.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 50 {
            Answer::AsUsual
        } else {
            Answer::Never
        }
    });
    let connection = bus::connect(bus.endpoints().session_bus().unwrap()).unwrap();
    let started = Instant::now();
    let error = read_nodes(&Bus::uncancelled(&connection), &many_elements()).unwrap_err();
    assert!(error.message.contains("did not answer"), "{error:?}");
    assert!(started.elapsed() < CALL_LIMIT * 2);

    // A Stop ends the wait of every one of them.
    let cancellation = token();
    let cancelled = || cancellation.is_cancelled();
    let asked = bus.calls().len();
    thread::scope(|scope| {
        let reading = scope.spawn(|| {
            let started = Instant::now();
            let bus = Bus::cancellable(&connection, &cancelled);
            (read_nodes(&bus, &many_elements()), started.elapsed())
        });
        while bus.calls().len() == asked {
            thread::sleep(Duration::from_millis(1));
        }
        cancellation.cancel();
        let (read, took) = reading.join().unwrap();
        assert_eq!(read.unwrap_err().code, ErrorCode::Cancelled);
        assert!(took < CALL_LIMIT);
    });
}
