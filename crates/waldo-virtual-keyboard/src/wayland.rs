//! The Wayland side: the seat's keyboard, whose keymap event reports the
//! compositor's actual keymap, and the virtual keyboard that keymap is
//! uploaded to.

use std::{
    fs::File,
    io::Write,
    os::{
        fd::{AsFd, OwnedFd},
        unix::fs::FileExt,
    },
    time::{Duration, Instant},
};

use nix::sys::memfd::{MFdFlags, memfd_create};
use waldo_endpoints::{
    DesktopEndpoints,
    wayland_wait::{bind_global, flush_unless, roundtrip, roundtrip_unless, update_globals},
};
use waldo_protocol::ProtocolError;
use wayland_client::{
    Connection, Dispatch, EventQueue, QueueHandle, WEnum,
    globals::Global,
    protocol::{wl_keyboard, wl_registry, wl_seat},
};

mod protocol {
    pub mod client {
        use wayland_client;
        use wayland_client::protocol::*;

        pub mod __interfaces {
            use wayland_client::protocol::__interfaces::*;
            wayland_scanner::generate_interfaces!("./protocol/virtual-keyboard-unstable-v1.xml");
        }
        use self::__interfaces::*;

        wayland_scanner::generate_client_code!("./protocol/virtual-keyboard-unstable-v1.xml");
    }
}

use protocol::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};

const SETUP_TIMEOUT: Duration = Duration::from_secs(1);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(1);
/// How long a compositor that has fallen behind is waited for partway
/// through an action's keys, each time it falls behind.
const CATCH_UP_TIMEOUT: Duration = Duration::from_secs(10);
const KEYMAP_FORMAT_XKB_V1: u32 = 1;
const KEY_RELEASED: u32 = 0;
const KEY_PRESSED: u32 = 1;

/// The connection, the seat keyboard listened to for keymap events, and the
/// virtual keyboard driven.
pub(crate) struct Device {
    connection: Connection,
    queue: EventQueue<WaylandState>,
    state: WaylandState,
    keyboard: ZwpVirtualKeyboardV1,
    _seat_keyboard: Option<wl_keyboard::WlKeyboard>,
    /// [`CATCH_UP_TIMEOUT`], which a test shortens.
    pub(crate) catch_up_timeout: Duration,
    /// Called with each key as it is queued, so a test can act partway
    /// through a dispatch.
    #[cfg(test)]
    pub(crate) on_key: Option<Box<dyn Fn(u32, bool) + Send>>,
}

#[derive(Default)]
pub(crate) struct WaylandState {
    globals: Vec<Global>,
    has_keyboard: bool,
    /// The most recent keymap the seat reported, not yet taken.
    pending_keymap: Option<Result<String, ProtocolError>>,
}

impl Device {
    /// Connects, listens to the seat's keyboard, and creates the virtual
    /// keyboard. Returns the compositor's keymap text when the seat
    /// reported one.
    pub(crate) fn connect(
        endpoints: &DesktopEndpoints,
    ) -> Result<(Self, Option<String>), ProtocolError> {
        let deadline = Instant::now() + SETUP_TIMEOUT;
        let connection = endpoints.connect_wayland_until(deadline).map_err(|error| {
            ProtocolError::backend_failure(format!("connect to Wayland: {error}"), true)
        })?;
        Self::connect_on(connection, deadline)
    }

    pub(crate) fn connect_on(
        connection: Connection,
        deadline: Instant,
    ) -> Result<(Self, Option<String>), ProtocolError> {
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        let registry = connection.display().get_registry(&qh, ());
        let mut state = WaylandState::default();
        roundtrip(&connection, &mut queue, &mut state, deadline).map_err(|error| {
            ProtocolError::backend_failure(format!("read Wayland globals: {error}"), true)
        })?;
        let manager: ZwpVirtualKeyboardManagerV1 =
            bind_global(&registry, &state.globals, &qh, 1..=1).map_err(|error| {
                ProtocolError::backend_failure(
                    format!("bind virtual-keyboard manager: {error}"),
                    false,
                )
            })?;
        let seat: wl_seat::WlSeat =
            bind_global(&registry, &state.globals, &qh, 1..=9).map_err(|error| {
                ProtocolError::backend_failure(format!("bind Wayland seat: {error}"), false)
            })?;

        roundtrip(&connection, &mut queue, &mut state, deadline).map_err(|error| {
            ProtocolError::backend_failure(format!("read seat capabilities: {error}"), true)
        })?;
        let seat_keyboard = state.has_keyboard.then(|| seat.get_keyboard(&qh, ()));
        if seat_keyboard.is_some() {
            roundtrip(&connection, &mut queue, &mut state, deadline).map_err(|error| {
                ProtocolError::backend_failure(format!("read seat keymap: {error}"), true)
            })?;
        }
        let compositor_keymap = state.pending_keymap.take().transpose()?;

        let keyboard = manager.create_virtual_keyboard(&seat, &qh, ());
        Ok((
            Self {
                connection,
                queue,
                state,
                keyboard,
                _seat_keyboard: seat_keyboard,
                catch_up_timeout: CATCH_UP_TIMEOUT,
                #[cfg(test)]
                on_key: None,
            },
            compositor_keymap,
        ))
    }

    /// Uploads keymap text to the virtual keyboard.
    pub(crate) fn upload_keymap(&mut self, text: &str) -> Result<(), ProtocolError> {
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        let size = u32::try_from(bytes.len())
            .map_err(|_| ProtocolError::backend_failure("keymap exceeds protocol size", false))?;
        let fd =
            memfd_create("waldo-virtual-keyboard", MFdFlags::MFD_CLOEXEC).map_err(|error| {
                ProtocolError::backend_failure(format!("create keymap memory file: {error}"), true)
            })?;
        let mut file = File::from(fd);
        file.write_all(&bytes).map_err(|error| {
            ProtocolError::backend_failure(format!("write virtual keymap: {error}"), true)
        })?;
        self.keyboard
            .keymap(KEYMAP_FORMAT_XKB_V1, file.as_fd(), size);
        self.connection.flush().map_err(|error| {
            ProtocolError::backend_failure(format!("upload virtual keymap: {error}"), true)
        })
    }

    /// Reads any events the compositor has sent since the last call and
    /// returns a keymap the seat reported in the meantime.
    pub(crate) fn poll_keymap(
        &mut self,
    ) -> Result<Option<Result<String, ProtocolError>>, ProtocolError> {
        self.connection.flush().map_err(|error| {
            ProtocolError::backend_failure(format!("flush Wayland connection: {error}"), true)
        })?;
        if let Some(guard) = self.queue.prepare_read() {
            // Nothing to read is the ordinary case; any other failure means
            // the connection is gone and the keyboard state is stale.
            match guard.read() {
                Ok(_) => {}
                Err(wayland_client::backend::WaylandError::Io(error))
                    if error.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(error) => {
                    return Err(ProtocolError::backend_failure(
                        format!("read Wayland events: {error}"),
                        true,
                    ));
                }
            }
        }
        self.queue
            .dispatch_pending(&mut self.state)
            .map_err(|error| {
                ProtocolError::backend_failure(format!("dispatch Wayland events: {error}"), true)
            })?;
        Ok(self.state.pending_keymap.take())
    }

    pub(crate) fn key(&self, keycode: u32, pressed: bool) {
        self.keyboard.key(
            waldo_action::input_event_time_ms(),
            keycode,
            if pressed { KEY_PRESSED } else { KEY_RELEASED },
        );
        #[cfg(test)]
        if let Some(on_key) = &self.on_key {
            on_key(keycode, pressed);
        }
    }

    pub(crate) fn modifiers(&self, depressed: u32, latched: u32, locked: u32, group: u32) {
        self.keyboard.modifiers(depressed, latched, locked, group);
    }

    #[cfg(any(test, feature = "scripted-compositor"))]
    pub(crate) fn disconnect_for_test(&self) {
        use std::os::fd::AsRawFd;
        nix::sys::socket::shutdown(
            self.connection.as_fd().as_raw_fd(),
            nix::sys::socket::Shutdown::Both,
        )
        .unwrap();
    }

    /// Waits for the compositor to have read everything sent to it. A flush
    /// alone leaves requests unread where the connection closes before the
    /// compositor comes to it.
    pub(crate) fn confirm(&mut self) -> Result<(), ProtocolError> {
        roundtrip(
            &self.connection,
            &mut self.queue,
            &mut self.state,
            Instant::now() + CONFIRM_TIMEOUT,
        )
        .map_err(|error| {
            ProtocolError::backend_failure(format!("confirm virtual-keyboard input: {error}"), true)
        })
    }

    /// Waits for the compositor to have read the keys queued so far, so that
    /// a long action never outruns it. Returns false where `stopped` ended
    /// the wait first.
    pub(crate) fn catch_up(&mut self, stopped: &dyn Fn() -> bool) -> Result<bool, ProtocolError> {
        roundtrip_unless(
            &self.connection,
            &mut self.queue,
            &mut self.state,
            Instant::now() + self.catch_up_timeout,
            Some(stopped),
        )
        .map_err(|error| undelivered("wait for the compositor to take the keys", &error))
    }

    /// Sends what an action queued, waiting for room where the connection is
    /// full. Returns false where `stopped` ended the wait first; an error
    /// means the action's delivery is unknown.
    pub(crate) fn settle(&mut self, stopped: &dyn Fn() -> bool) -> Result<bool, ProtocolError> {
        let sent = flush_unless(
            &self.connection,
            Instant::now() + self.catch_up_timeout,
            Some(stopped),
        )
        .map_err(|error| undelivered("flush virtual-keyboard action", &error))?;
        self.dispatch_events()?;
        Ok(sent)
    }

    /// Sends the releases queued, without the wait of [`Self::confirm`] for
    /// the compositor to have read them.
    pub(crate) fn flush_release(&mut self) -> Result<(), ProtocolError> {
        flush_unless(&self.connection, Instant::now() + CONFIRM_TIMEOUT, None)
            .map_err(|error| undelivered("flush virtual-keyboard release", &error))?;
        self.dispatch_events()
    }

    fn dispatch_events(&mut self) -> Result<(), ProtocolError> {
        self.queue
            .dispatch_pending(&mut self.state)
            .map(drop)
            .map_err(|error| undelivered("dispatch virtual-keyboard protocol state", &error))
    }
}

/// A failure once keys were queued. Some may have arrived, so the action is
/// never one to repeat as it stands.
fn undelivered(doing: &str, error: &dyn std::fmt::Display) -> ProtocolError {
    ProtocolError::backend_failure(
        format!("{doing}: {error}; some of the keys may have arrived"),
        false,
    )
}

impl Drop for Device {
    fn drop(&mut self) {
        self.keyboard.destroy();
        let _ = self.connection.flush();
    }
}

/// Largest keymap accepted from the compositor. Real XKB keymaps are tens
/// of kilobytes; the bound keeps a malformed size from exhausting memory.
const MAX_KEYMAP_BYTES: u32 = 4 * 1024 * 1024;

/// Reads the keymap the compositor shared. The descriptor may be a
/// duplicate whose file offset is not at the start, so the read names its
/// offset rather than trusting the shared position.
fn read_keymap(fd: OwnedFd, size: u32) -> Result<String, ProtocolError> {
    if size == 0 || size > MAX_KEYMAP_BYTES {
        return Err(ProtocolError::backend_failure(
            format!("the compositor keymap size {size} is outside 1..={MAX_KEYMAP_BYTES} bytes"),
            false,
        ));
    }
    let file = File::from(fd);
    let mut bytes = vec![0; size as usize];
    file.read_exact_at(&mut bytes, 0).map_err(|error| {
        ProtocolError::backend_failure(format!("read the compositor keymap: {error}"), true)
    })?;
    let text = String::from_utf8(bytes)
        .map_err(|_| ProtocolError::backend_failure("the compositor keymap is not UTF-8", false))?;
    Ok(text.trim_end_matches('\0').to_owned())
}

impl Dispatch<wl_registry::WlRegistry, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        update_globals(&mut state.globals, event);
    }
}

impl Dispatch<wl_seat::WlSeat, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &wl_seat::WlSeat,
        event: wl_seat::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_seat::Event::Capabilities {
            capabilities: WEnum::Value(capabilities),
        } = event
        {
            state.has_keyboard = capabilities.contains(wl_seat::Capability::Keyboard);
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for WaylandState {
    fn event(
        state: &mut Self,
        _proxy: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format, fd, size } = event {
            state.pending_keymap = reported_keymap(format, fd, size);
        }
    }
}

/// The keymap a seat's keymap event reports. A seat that says it has no
/// keymap reports none, as a seat that sends no keymap event does, so the
/// keyboard keeps to the keymap it would otherwise use.
fn reported_keymap(
    format: WEnum<wl_keyboard::KeymapFormat>,
    fd: OwnedFd,
    size: u32,
) -> Option<Result<String, ProtocolError>> {
    match format {
        WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) => Some(read_keymap(fd, size)),
        WEnum::Value(wl_keyboard::KeymapFormat::NoKeymap) => None,
        other => Some(Err(ProtocolError::unsupported_capability(format!(
            "the compositor keymap format {other:?} is not XKB v1"
        )))),
    }
}

impl Dispatch<ZwpVirtualKeyboardManagerV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpVirtualKeyboardManagerV1,
        _event: protocol::client::zwp_virtual_keyboard_manager_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpVirtualKeyboardV1, ()> for WaylandState {
    fn event(
        _state: &mut Self,
        _proxy: &ZwpVirtualKeyboardV1,
        _event: protocol::client::zwp_virtual_keyboard_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_KEYMAP_BYTES, WEnum, read_keymap, reported_keymap, wl_keyboard};

    #[test]
    fn a_seat_with_no_keymap_reports_none_and_an_unknown_format_is_unsupported() {
        let null = || std::fs::File::open("/dev/null").unwrap().into();
        assert!(
            reported_keymap(WEnum::Value(wl_keyboard::KeymapFormat::NoKeymap), null(), 0).is_none()
        );
        let unknown = reported_keymap(WEnum::Unknown(7), null(), 0)
            .expect("an unknown format is reported")
            .unwrap_err();
        assert_eq!(
            unknown.code,
            waldo_protocol::ErrorCode::UnsupportedCapability
        );
    }

    #[test]
    fn setup_times_out_when_the_compositor_keeps_the_socket_open() {
        use std::{
            os::unix::net::UnixStream,
            time::{Duration, Instant},
        };

        let (client, silent_peer) = UnixStream::pair().unwrap();
        let connection = super::Connection::from_socket(client).unwrap();
        let (finished, hold_open) = std::sync::mpsc::channel::<()>();
        let peer = std::thread::spawn(move || {
            let _ = hold_open.recv_timeout(Duration::from_secs(2));
            drop(silent_peer);
        });
        let deadline = Instant::now() + Duration::from_millis(40);
        let error = super::Device::connect_on(connection, deadline)
            .err()
            .unwrap();
        drop(finished);
        peer.join().unwrap();
        assert!(error.message.contains("read Wayland globals"), "{error:?}");
        assert!(
            error.message.contains("reply deadline elapsed"),
            "{error:?}"
        );
    }

    /// Runs the keyboard's set-up against a compositor that answers its
    /// first `answered` round trips, the first of them late, and the next
    /// only after the deadline they share.
    fn stall_after(answered: usize) -> super::ProtocolError {
        use std::time::{Duration, Instant};
        use waldo_endpoints::scripted_compositor::ScriptedCompositor;

        let (connection, mut compositor) =
            ScriptedCompositor::pair(Duration::from_secs(5)).unwrap();
        let (finished, hold_open) = std::sync::mpsc::channel::<()>();
        let started = Instant::now();
        let deadline = started + Duration::from_secs(3);
        // Late, so that a later stage given a fresh SETUP_TIMEOUT would still
        // be waiting when its answer comes, and early enough that a peer
        // thread started late still answers within the deadline.
        let answer_at = started + Duration::from_millis(2300);
        let peer = std::thread::spawn(move || {
            let registry = compositor.read_until_sync().unwrap();
            let id = registry.registry().unwrap();
            compositor
                .global(id, 1, "zwp_virtual_keyboard_manager_v1", 1)
                .unwrap();
            compositor.global(id, 2, "wl_seat", 7).unwrap();
            std::thread::sleep(answer_at.saturating_duration_since(Instant::now()));
            compositor.done(&registry).unwrap();
            if answered >= 2 {
                let bound = compositor.read_until_sync().unwrap();
                let seat = bound.bound("wl_seat").unwrap();
                // Capabilities: a keyboard.
                compositor.event(seat, 0, &2u32.to_ne_bytes()).unwrap();
                compositor.done(&bound).unwrap();
            }
            let late = compositor.read_until_sync().unwrap();
            let answer_at = deadline + Duration::from_millis(150);
            if hold_open.recv_timeout(answer_at.saturating_duration_since(Instant::now()))
                == Err(std::sync::mpsc::RecvTimeoutError::Timeout)
            {
                // Taken, this answer would end the stage without an error.
                compositor.done(&late).unwrap();
                let _ = hold_open.recv_timeout(Duration::from_secs(30));
            }
        });
        let error = super::Device::connect_on(connection, deadline)
            .err()
            .expect("an answer after the shared deadline was taken");
        drop(finished);
        peer.join().unwrap();
        error
    }

    #[test]
    fn each_setup_stage_shares_one_deadline() {
        for (answered, stage) in [(1, "read seat capabilities"), (2, "read seat keymap")] {
            let error = stall_after(answered);
            assert!(error.message.contains(stage), "{error:?}");
            assert!(
                error.message.contains("reply deadline elapsed"),
                "{error:?}"
            );
        }
    }

    #[test]
    fn keymap_sizes_outside_the_bound_are_refused_before_reading() {
        for size in [0, MAX_KEYMAP_BYTES + 1, u32::MAX] {
            let file = std::fs::File::open("/dev/null").unwrap();
            let error = read_keymap(file.into(), size).unwrap_err();
            assert!(
                error.message.contains("outside"),
                "{size}: {}",
                error.message
            );
        }
    }
}
