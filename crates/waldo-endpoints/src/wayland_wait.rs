//! Deadline-bound Wayland discovery and dispatch on a dedicated connection.

use std::{
    io,
    ops::RangeInclusive,
    os::fd::{AsFd, BorrowedFd, OwnedFd},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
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
/// How often a wait that a Stop also ends looks for one.
const STOP_POLL_INTERVAL: Duration = Duration::from_millis(10);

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
    roundtrip_unless(connection, queue, state, deadline, None).map(drop)
}

/// As [`roundtrip`], and gives up as soon as `stopped` says so. Returns
/// whether the compositor had processed the requests by then.
pub fn roundtrip_unless<State>(
    connection: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
    stopped: Option<&dyn Fn() -> bool>,
) -> io::Result<bool> {
    let acknowledged = Arc::new(SyncReply::default());
    connection
        .send_request(
            &connection.display(),
            wl_display::Request::Sync {},
            Some(acknowledged.clone()),
        )
        .map_err(io::Error::other)?;
    dispatch_unless(queue, state, deadline, stopped, |_| {
        acknowledged.0.load(Ordering::Relaxed)
    })
}

/// Sends every request queued on `connection`, waiting for room where the
/// compositor has fallen behind, unless `stopped` says to give up. Returns
/// whether all of them were sent.
pub fn flush_unless(
    connection: &Connection,
    deadline: Instant,
    stopped: Option<&dyn Fn() -> bool>,
) -> io::Result<bool> {
    loop {
        match connection.flush() {
            Ok(()) => return Ok(true),
            Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(io::Error::other(error)),
        }
        if stopped.is_some_and(|stopped| stopped()) {
            return Ok(false);
        }
        wait_or_look(
            connection.as_fd(),
            PollFlags::POLLOUT,
            deadline,
            stopped.is_some(),
        )?;
    }
}

/// Waits for `descriptor` as [`wait_ready`] does. Where the caller also looks
/// for a Stop, the wait returns early for it to look again.
fn wait_or_look(
    descriptor: BorrowedFd<'_>,
    events: PollFlags,
    deadline: Instant,
    looks_for_stop: bool,
) -> io::Result<()> {
    let look_at = Instant::now() + STOP_POLL_INTERVAL;
    if !looks_for_stop || deadline <= look_at {
        return wait_ready(descriptor, events, deadline, ELAPSED);
    }
    match wait_ready(descriptor, events, look_at, ELAPSED) {
        Err(error) if error.kind() == io::ErrorKind::TimedOut => Ok(()),
        waited => waited,
    }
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
    dispatch_unless(queue, state, deadline, None, done).map(drop)
}

/// As [`dispatch_until`], returning false once `stopped` says to give up.
fn dispatch_unless<State>(
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
    stopped: Option<&dyn Fn() -> bool>,
    done: impl Fn(&State) -> bool,
) -> io::Result<bool> {
    loop {
        time_left(deadline, ELAPSED)?;
        queue.dispatch_pending(state).map_err(io::Error::other)?;
        if done(state) {
            return Ok(true);
        }
        if stopped.is_some_and(|stopped| stopped()) {
            return Ok(false);
        }

        if let Err(error) = queue.flush() {
            match error {
                WaylandError::Io(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    wait_or_look(
                        queue.as_fd(),
                        PollFlags::POLLOUT,
                        deadline,
                        stopped.is_some(),
                    )?;
                    continue;
                }
                error => return Err(io::Error::other(error)),
            }
        }
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        wait_or_look(
            guard.connection_fd(),
            PollFlags::POLLIN,
            deadline,
            stopped.is_some(),
        )?;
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

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::scripted_compositor::ScriptedCompositor;

    #[test]
    fn a_full_connection_is_waited_for_until_there_is_room_a_stop_or_the_deadline() {
        let (connection, mut compositor) =
            ScriptedCompositor::pair(Duration::from_secs(10)).unwrap();
        let mut asked = 0;
        // Each flush empties the client's own buffer until the socket is full.
        while connection.flush().is_ok() {
            for _ in 0..64 {
                connection
                    .display()
                    .sync(&connection.new_event_queue::<Registry>().handle(), Callback);
                asked += 1;
            }
        }
        let soon = || Instant::now() + Duration::from_millis(30);
        let late = flush_unless(&connection, soon(), None).unwrap_err();
        assert_eq!(late.kind(), io::ErrorKind::TimedOut);

        let looks = Cell::new(0);
        let stopped = || {
            looks.set(looks.get() + 1);
            looks.get() == 3
        };
        let patient = Instant::now() + Duration::from_secs(30);
        assert!(!flush_unless(&connection, patient, Some(&stopped)).unwrap());

        let reader = std::thread::spawn(move || {
            for _ in 0..asked {
                compositor.read_request().unwrap();
            }
        });
        assert!(flush_unless(&connection, patient, Some(&|| false)).unwrap());
        reader.join().unwrap();
    }

    struct Callback;

    impl Dispatch<wayland_client::protocol::wl_callback::WlCallback, Callback> for Registry {
        fn event(
            _: &mut Self,
            _: &wayland_client::protocol::wl_callback::WlCallback,
            _: wayland_client::protocol::wl_callback::Event,
            _: &Callback,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
        }
    }
}
