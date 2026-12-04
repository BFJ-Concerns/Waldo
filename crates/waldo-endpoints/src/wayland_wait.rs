//! Deadline-bound Wayland discovery and dispatch on a dedicated connection.

use std::{io, os::fd::AsFd, time::Instant};

use nix::{
    errno::Errno,
    poll::{PollFd, PollFlags, poll},
};
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle,
    backend::WaylandError,
    globals::Global,
    protocol::{wl_callback, wl_registry},
};

/// Read the initial registry, including the compositor's acknowledgement
/// that it has sent all initial globals.
pub fn read_registry(
    connection: &Connection,
    deadline: Instant,
) -> io::Result<(wl_registry::WlRegistry, Vec<Global>)> {
    let mut queue = connection.new_event_queue::<Registry>();
    let handle = queue.handle();
    let registry = connection.display().get_registry(&handle, ());
    connection.display().sync(&handle, ());
    let mut state = Registry::default();
    dispatch_until(&mut queue, &mut state, deadline, |state| state.synced)?;
    Ok((registry, state.globals))
}

/// Wait for an event-driven condition on a connection used by one caller.
pub fn dispatch_until<State>(
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
    done: impl Fn(&State) -> bool,
) -> io::Result<()> {
    loop {
        if Instant::now() >= deadline {
            return Err(deadline_elapsed());
        }
        queue.dispatch_pending(state).map_err(io::Error::other)?;
        if done(state) {
            return Ok(());
        }

        if let Err(error) = queue.flush() {
            match error {
                WaylandError::Io(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    wait_for(queue.as_fd(), PollFlags::POLLOUT, deadline)?;
                    continue;
                }
                error => return Err(io::Error::other(error)),
            }
        }
        let Some(guard) = queue.prepare_read() else {
            continue;
        };
        wait_for(guard.connection_fd(), PollFlags::POLLIN, deadline)?;
        match guard.read() {
            Ok(_) => {}
            Err(WaylandError::Io(error)) if error.kind() == io::ErrorKind::WouldBlock => {}
            Err(error) => return Err(io::Error::other(error)),
        }
    }
}

fn wait_for(
    fd: std::os::fd::BorrowedFd<'_>,
    events: PollFlags,
    deadline: Instant,
) -> io::Result<()> {
    let mut descriptors = [PollFd::new(fd, events)];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(deadline_elapsed());
        }
        let timeout = remaining.as_millis().clamp(1, u128::from(u16::MAX)) as u16;
        match poll(&mut descriptors, timeout) {
            Ok(0) | Err(Errno::EINTR) => continue,
            Ok(_) => return Ok(()),
            Err(error) => return Err(error.into()),
        }
    }
}

fn deadline_elapsed() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "Wayland reply deadline elapsed")
}

#[derive(Default)]
struct Registry {
    globals: Vec<Global>,
    synced: bool,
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
        match event {
            wl_registry::Event::Global {
                name,
                interface,
                version,
            } => {
                state.globals.push(Global {
                    name,
                    interface,
                    version,
                });
            }
            wl_registry::Event::GlobalRemove { name } => {
                state.globals.retain(|global| global.name != name);
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_callback::WlCallback, ()> for Registry {
    fn event(
        state: &mut Self,
        _: &wl_callback::WlCallback,
        _: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.synced = true;
    }
}
