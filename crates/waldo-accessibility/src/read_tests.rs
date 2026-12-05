use std::{os::unix::net::UnixStream, thread, time::Duration};

use waldo_protocol::ErrorCode;
use zbus::{Guid, blocking::MessageIterator, fdo};

use super::*;

const NAME: &str = ":1.42";
const PATH: &str = "/org/a11y/atspi/accessible/42";
const INTROSPECTABLE: &str = "org.freedesktop.DBus.Introspectable";

/// An isolated peer that checks the destination, path and order of each
/// request before replying. Dropping the client ends a script early if the
/// code under test skips a call.
fn with_peer<const N: usize>(
    script: [(&str, &str, fdo::Result<&str>); N],
    read: impl FnOnce(Connection),
) {
    let (client, server) = UnixStream::pair().unwrap();
    thread::scope(|scope| {
        let server = scope.spawn(move || {
            let connection = ConnectionBuilder::unix_stream(server)
                .server(Guid::generate())
                .unwrap()
                .p2p()
                .build()
                .unwrap();
            let mut incoming = MessageIterator::from(&connection);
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
                match result {
                    Ok(value) => connection.reply(&header, &value).unwrap(),
                    Err(error) => connection.reply_dbus_error(&header, error).unwrap(),
                }
            }
            if let Some(Ok(extra)) = incoming.next() {
                panic!("unexpected additional D-Bus message: {extra:?}");
            }
        });
        let client = ConnectionBuilder::unix_stream(client)
            .p2p()
            .method_timeout(Duration::from_secs(5))
            .build()
            .unwrap();
        read(client);
        server.join().unwrap();
    });
}

fn key() -> ObjectKey {
    ObjectKey {
        name: NAME.into(),
        path: PATH.into(),
    }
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
                Err(fdo::Error::UnknownObject("removed".into())),
            ),
        ],
        |connection| {
            let mut registry = HandleRegistry::new();
            let handle = registry.handle_for(key(), key(), None);
            let backend = AccessibilityBackend {
                state: Mutex::new(BackendState {
                    connection,
                    registry,
                }),
                endpoints: DesktopEndpoints::new("unused".into(), "unused".into(), "unused".into()),
            };
            let error = backend
                .execute_accessibility(
                    &handle,
                    &AccessibilityOperation::Invoke {
                        action: "click".into(),
                    },
                )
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
            let object = proxy(&connection, &key, ACCESSIBLE).unwrap();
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
fn invalid_arguments_mean_absence_only_for_a_property_read() {
    with_peer([], |connection| {
        let key = key();
        let object = proxy(&connection, &key, ACCESSIBLE).unwrap();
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
