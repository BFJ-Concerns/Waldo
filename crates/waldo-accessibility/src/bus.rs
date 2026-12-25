//! Calls on the accessibility bus that end in time. An application that has
//! stopped answering holds no call longer than [`CALL_LIMIT`], and a call
//! made for a request that is cancelled is given up within
//! [`CANCELLATION_POLL`] of the cancellation, whether or not it has been
//! answered.

use std::{fmt, future::Future, io, sync::Arc, time::Duration};

use futures_lite::future;
use zbus::{
    blocking::{Connection, Proxy, proxy},
    names::MemberName,
    proxy::CacheProperties,
    zvariant::{self, OwnedValue, Value},
};

use waldo_protocol::ProtocolError;

/// How long any call on the accessibility bus waits for its answer. An
/// application that answers no sooner is treated as not answering.
pub(crate) const CALL_LIMIT: Duration = Duration::from_secs(2);

/// How often a call made for a cancellable request looks for the
/// cancellation while it waits.
const CANCELLATION_POLL: Duration = Duration::from_millis(20);

/// A connection to the bus at `address` whose every method call ends at
/// [`CALL_LIMIT`].
pub(crate) fn connect(address: &str) -> zbus::Result<Connection> {
    zbus::blocking::connection::Builder::address(address)?
        .method_timeout(CALL_LIMIT)
        .build()
}

/// The accessibility bus as one request uses it: every call ends with the
/// application's answer, at [`CALL_LIMIT`], or when `cancelled` says the
/// request was cancelled.
#[derive(Clone, Copy)]
pub(crate) struct Bus<'a> {
    pub(crate) connection: &'a Connection,
    cancelled: Option<&'a (dyn Fn() -> bool + Sync)>,
}

impl<'a> Bus<'a> {
    /// The bus for a request that nothing cancels, such as an observation.
    pub(crate) fn uncancelled(connection: &'a Connection) -> Self {
        Self {
            connection,
            cancelled: None,
        }
    }

    /// The bus for a request whose calls are given up once `cancelled`
    /// says so.
    pub(crate) fn cancellable(
        connection: &'a Connection,
        cancelled: &'a (dyn Fn() -> bool + Sync),
    ) -> Self {
        Self {
            connection,
            cancelled: Some(cancelled),
        }
    }

    /// `interface` of the object at `path` on the bus connection `name`.
    /// Each property is asked for by itself: a proxy that caches them asks
    /// for them all first, which Qt answers with an error for its elements.
    pub(crate) fn object(
        &self,
        name: &'a str,
        path: &'a str,
        interface: &'static str,
    ) -> Result<Object<'a>, ProtocolError> {
        let open = || {
            proxy::Builder::new(self.connection)
                .destination(name)?
                .path(path)?
                .interface(interface)?
                .cache_properties(CacheProperties::No)
                .build()
        };
        let proxy = open().map_err(|error: zbus::Error| {
            ProtocolError::backend_failure(
                format!("open accessibility object proxy: {error}"),
                true,
            )
        })?;
        Ok(Object {
            proxy,
            cancelled: self.cancelled,
        })
    }
}

/// One interface of one object on the accessibility bus, whose calls end
/// as the [`Bus`] it came from says.
pub(crate) struct Object<'a> {
    proxy: Proxy<'a>,
    cancelled: Option<&'a (dyn Fn() -> bool + Sync)>,
}

impl Object<'_> {
    pub(crate) fn call<'m, M, B, R>(&self, method_name: M, body: &B) -> zbus::Result<R>
    where
        M: TryInto<MemberName<'m>>,
        M::Error: Into<zbus::Error>,
        B: zbus::export::serde::ser::Serialize + zvariant::DynamicType,
        R: for<'d> zvariant::DynamicDeserialize<'d>,
    {
        self.run(self.proxy.inner().call(method_name, body))
    }

    pub(crate) fn get_property<T>(&self, property_name: &str) -> zbus::Result<T>
    where
        T: TryFrom<OwnedValue>,
        T::Error: Into<zbus::Error>,
    {
        self.run(self.proxy.inner().get_property(property_name))
    }

    pub(crate) fn set_property<'t, T>(&self, property_name: &str, value: T) -> zbus::fdo::Result<()>
    where
        T: 't + Into<Value<'t>>,
    {
        self.run(self.proxy.inner().set_property(property_name, value))
    }

    pub(crate) fn introspect(&self) -> zbus::fdo::Result<String> {
        self.run(self.proxy.inner().introspect())
    }

    /// Waits for `call`, which the connection's method timeout ends at
    /// [`CALL_LIMIT`], and gives it up once the request is cancelled. A
    /// call cancelled before it starts sends nothing.
    fn run<T, E: From<zbus::Error>>(
        &self,
        call: impl Future<Output = Result<T, E>>,
    ) -> Result<T, E> {
        let Some(cancelled) = self.cancelled else {
            return async_io::block_on(call);
        };
        if cancelled() {
            return Err(abandoned(false).into());
        }
        async_io::block_on(future::or(call, async {
            loop {
                async_io::Timer::after(CANCELLATION_POLL).await;
                if cancelled() {
                    return Err(abandoned(true).into());
                }
            }
        }))
    }
}

/// A call given up because its request was cancelled.
#[derive(Debug)]
struct Abandoned {
    /// Whether the call may have reached the application before it was
    /// given up.
    sent: bool,
}

impl fmt::Display for Abandoned {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("the request was cancelled before the application answered")
    }
}

impl std::error::Error for Abandoned {}

pub(crate) fn abandoned(sent: bool) -> zbus::Error {
    zbus::Error::InputOutput(Arc::new(io::Error::new(
        io::ErrorKind::Interrupted,
        Abandoned { sent },
    )))
}

/// How a call ended without the application's answer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Unfinished {
    /// The application did not answer within [`CALL_LIMIT`].
    Unanswered,
    /// The request was cancelled first; `sent` says whether the call may
    /// have reached the application.
    Abandoned { sent: bool },
}

/// Whether `error` ended a call without the application's answer, and how.
pub(crate) fn unfinished(error: &zbus::Error) -> Option<Unfinished> {
    match error {
        zbus::Error::InputOutput(error) => {
            if let Some(Abandoned { sent }) = error
                .get_ref()
                .and_then(|inner| inner.downcast_ref::<Abandoned>())
            {
                Some(Unfinished::Abandoned { sent: *sent })
            } else if error.kind() == io::ErrorKind::TimedOut {
                Some(Unfinished::Unanswered)
            } else {
                None
            }
        }
        zbus::Error::FDO(error) => match error.as_ref() {
            zbus::fdo::Error::ZBus(error) => unfinished(error),
            _ => None,
        },
        _ => None,
    }
}

/// What an agent is told of an application that did not answer `operation`.
pub(crate) fn unanswered(operation: &str) -> ProtocolError {
    ProtocolError::backend_failure(
        format!(
            "{operation}: the application did not answer its accessibility bus within {} ms",
            CALL_LIMIT.as_millis()
        ),
        true,
    )
}

/// What an agent is told of a call its request's cancellation gave up.
pub(crate) fn abandoned_call(operation: &str) -> ProtocolError {
    ProtocolError::cancelled(format!(
        "{operation}: the action batch was cancelled before the application answered"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scripted::{Answer, ScriptedBus};

    #[test]
    fn every_connection_waits_no_longer_than_the_limit_for_an_answer() {
        let bus = ScriptedBus::start("", (0, 0), |_, _| Answer::AsUsual);
        let connection = connect(bus.endpoints().session_bus().unwrap()).unwrap();
        assert_eq!(connection.method_timeout(), Some(CALL_LIMIT));
    }
}
