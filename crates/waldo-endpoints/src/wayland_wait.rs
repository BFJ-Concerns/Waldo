//! Deadline-bound Wayland discovery and dispatch on a dedicated connection.

use std::{
    io,
    ops::RangeInclusive,
    os::fd::{AsFd, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use nix::poll::PollFlags;
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle,
    backend::{Backend, ObjectData, ObjectId, WaylandError, protocol::Message},
    globals::Global,
    protocol::{wl_display, wl_registry},
};

use crate::deadline::{time_left, wait_ready};

const ELAPSED: &str = "Wayland reply deadline elapsed";

/// Read the initial registry, including the compositor's acknowledgement
/// that it has sent all initial globals.
pub fn read_registry(
    connection: &Connection,
    deadline: Instant,
) -> io::Result<(wl_registry::WlRegistry, Vec<Global>)> {
    let mut queue = connection.new_event_queue::<Registry>();
    let handle = queue.handle();
    let registry = connection.display().get_registry(&handle, ());
    let mut state = Registry::default();
    roundtrip(connection, &mut queue, &mut state, deadline)?;
    Ok((registry, state.globals))
}

/// Wait for the compositor to process requests already sent on this connection.
pub fn roundtrip<State>(
    connection: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
) -> io::Result<()> {
    let acknowledged = Arc::new(SyncReply::default());
    connection
        .send_request(
            &connection.display(),
            wl_display::Request::Sync {},
            Some(acknowledged.clone()),
        )
        .map_err(io::Error::other)?;
    dispatch_until(queue, state, deadline, |_| {
        acknowledged.0.load(Ordering::Relaxed)
    })
}

#[derive(Default)]
struct SyncReply(AtomicBool);

impl ObjectData for SyncReply {
    fn event(
        self: Arc<Self>,
        _: &Backend,
        _: Message<ObjectId, OwnedFd>,
    ) -> Option<Arc<dyn ObjectData>> {
        self.0.store(true, Ordering::Relaxed);
        None
    }

    fn destroyed(&self, _: ObjectId) {}
}

/// Keep the current registry advertisements in message order.
pub fn update_globals(globals: &mut Vec<Global>, event: wl_registry::Event) {
    match event {
        wl_registry::Event::Global {
            name,
            interface,
            version,
        } => {
            globals.push(Global {
                name,
                interface,
                version,
            });
        }
        wl_registry::Event::GlobalRemove { name } => {
            globals.retain(|global| global.name != name);
        }
        _ => {}
    }
}

/// Bind the first advertisement for an interface within the supported range.
pub fn bind_global<I, State>(
    registry: &wl_registry::WlRegistry,
    globals: &[Global],
    queue: &QueueHandle<State>,
    versions: RangeInclusive<u32>,
) -> io::Result<I>
where
    I: Proxy + 'static,
    State: Dispatch<I, ()> + 'static,
{
    let interface = I::interface();
    let global = globals
        .iter()
        .find(|global| global.interface == interface.name)
        .ok_or_else(|| {
            io::Error::other(format!(
                "the compositor did not advertise {}",
                interface.name
            ))
        })?;
    if global.version < *versions.start() {
        return Err(io::Error::other(format!(
            "{} version {} is below the required version {}",
            interface.name,
            global.version,
            versions.start()
        )));
    }
    Ok(registry.bind(global.name, global.version.min(*versions.end()), queue, ()))
}

/// Wait for an event-driven condition on a connection used by one caller.
pub fn dispatch_until<State>(
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
    done: impl Fn(&State) -> bool,
) -> io::Result<()> {
    loop {
        time_left(deadline, ELAPSED)?;
        queue.dispatch_pending(state).map_err(io::Error::other)?;
        if done(state) {
            return Ok(());
        }

        if let Err(error) = queue.flush() {
            match error {
                WaylandError::Io(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    wait_ready(queue.as_fd(), PollFlags::POLLOUT, deadline, ELAPSED)?;
                    continue;
                }
                error => return Err(io::Error::other(error)),
            }
        }
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        wait_ready(guard.connection_fd(), PollFlags::POLLIN, deadline, ELAPSED)?;
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(io::Error::other(error)),
        }
    }
}

#[derive(Default)]
struct Registry {
    globals: Vec<Global>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for Registry {
    fn event(
        state: &mut Self,
        _registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        update_globals(&mut state.globals, event);
    }
}
