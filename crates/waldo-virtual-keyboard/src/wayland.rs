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
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::ObjectId,
    event_created_child,
    globals::Global,
    protocol::{wl_keyboard, wl_registry, wl_seat},
};

use wayland_protocols_wlr::foreign_toplevel::v1::client::{
    zwlr_foreign_toplevel_handle_v1::{self, ZwlrForeignToplevelHandleV1},
    zwlr_foreign_toplevel_manager_v1::{self, ZwlrForeignToplevelManagerV1},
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
/// How long after one burst of an action's keys the next goes out, at the
/// soonest. A compositor takes keys in far faster than an application may, and
/// disconnects one that leaves too many unread, which ends it with whatever
/// was open in it. Niri was seen to keep a frozen GTK window that 10,000
/// characters were typed into, and to disconnect one at 30,000. At this pace,
/// some 2,000 characters a second, an application can stand still for about
/// five seconds.
pub(crate) const BURST_INTERVAL: Duration = Duration::from_millis(4);
/// How soon a compositor with nothing else in hand answers. One that takes
/// longer was busy, as with a frame, and has the input that came meanwhile to
/// see to next.
const PROMPT_ANSWER: Duration = Duration::from_millis(1);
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
    registry: wl_registry::WlRegistry,
    _seat_keyboard: Option<wl_keyboard::WlKeyboard>,
    /// [`CATCH_UP_TIMEOUT`], which a test shortens.
    pub(crate) catch_up_timeout: Duration,
    /// [`BURST_INTERVAL`], which a test of something else shortens.
    pub(crate) burst_interval: Duration,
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
    /// The windows, while text is being typed into one of them.
    windows: Option<WatchedWindows>,
}

/// The desktop's windows as the compositor reports them on the connection the
/// keys go out on. It tells of a focus that moved no later than it answers
/// for the keys sent before, so nothing sent after that answer goes by an
/// earlier focus. A question on another connection has no such order.
struct WatchedWindows {
    manager: ZwlrForeignToplevelManagerV1,
    handles: Vec<ZwlrForeignToplevelHandleV1>,
    focused: Option<ObjectId>,
    /// Whether the focus has moved since the watch began, even if it has
    /// come back: what was typed meanwhile went elsewhere.
    moved: bool,
}

impl WatchedWindows {
    fn end(self) {
        for handle in self.handles {
            handle.destroy();
        }
        self.manager.stop();
    }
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
        // Bound only while text is typed: a client that leaves what it is told
        // of every window unread is in the end disconnected.
        let windows = ZwlrForeignToplevelManagerV1::interface().name;
        if !state
            .globals
            .iter()
            .any(|global| global.interface == windows)
        {
            return Err(ProtocolError::backend_failure(
                format!(
                    "the compositor did not advertise {windows}, which shows whether the window being typed into keeps the focus"
                ),
                false,
            ));
        }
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
                registry,
                _seat_keyboard: seat_keyboard,
                catch_up_timeout: CATCH_UP_TIMEOUT,
                burst_interval: BURST_INTERVAL,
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

    /// Begins watching whether the window that has the focus keeps it. Returns
    /// false where `stopped` ended the wait first.
    pub(crate) fn watch_focus(
        &mut self,
        stopped: &dyn Fn() -> bool,
    ) -> Result<bool, ProtocolError> {
        self.stop_watching();
        let unread = |error: std::io::Error| {
            ProtocolError::backend_failure(
                format!("read which window has the focus: {error}; no key was sent"),
                true,
            )
        };
        let manager = bind_global(
            &self.registry,
            &self.state.globals,
            &self.queue.handle(),
            1..=3,
        )
        .map_err(unread)?;
        self.state.windows = Some(WatchedWindows {
            manager,
            handles: Vec::new(),
            focused: None,
            moved: false,
        });
        let read = roundtrip_unless(
            &self.connection,
            &mut self.queue,
            &mut self.state,
            Instant::now() + self.catch_up_timeout,
            Some(stopped),
        )
        .map_err(unread)?;
        if let Some(windows) = &mut self.state.windows {
            // The first reports say where the focus is, not that it moved.
            windows.moved = false;
        }
        Ok(read)
    }

    /// Whether the focus is watched.
    pub(crate) fn watching(&self) -> bool {
        self.state.windows.is_some()
    }

    /// Waits as [`Self::catch_up`] does before more text goes out, and says by
    /// [`Self::focus_kept`] whether it may. What a person did as the
    /// compositor was busy is dealt with only after a late answer, and would
    /// be before keys sent on the strength of it, so that one is asked again.
    pub(crate) fn catch_up_with_focus(
        &mut self,
        stopped: &dyn Fn() -> bool,
    ) -> Result<bool, ProtocolError> {
        let asked = Instant::now();
        let caught_up = self.catch_up(stopped)?;
        if caught_up && self.watching() && asked.elapsed() > PROMPT_ANSWER && self.focus_kept() {
            return self.catch_up(stopped);
        }
        Ok(caught_up)
    }

    /// Whether the window that had the focus as the watch began has had it
    /// ever since, up to the last answer from the compositor.
    pub(crate) fn focus_kept(&self) -> bool {
        self.state
            .windows
            .as_ref()
            .is_none_or(|windows| !windows.moved)
    }

    pub(crate) fn stop_watching(&mut self) {
        if let Some(windows) = self.state.windows.take() {
            windows.end();
            // Sent with whatever comes next where there is no room now.
            let _ = self.connection.flush();
        }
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

impl Dispatch<ZwlrForeignToplevelManagerV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        manager: &ZwlrForeignToplevelManagerV1,
        event: zwlr_foreign_toplevel_manager_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        if let zwlr_foreign_toplevel_manager_v1::Event::Toplevel { toplevel } = event {
            match &mut state.windows {
                Some(windows) if windows.manager == *manager => windows.handles.push(toplevel),
                // Sent before the compositor read that the watch had ended.
                _ => toplevel.destroy(),
            }
        }
    }

    event_created_child!(WaylandState, ZwlrForeignToplevelManagerV1, [
        zwlr_foreign_toplevel_manager_v1::EVT_TOPLEVEL_OPCODE => (ZwlrForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ZwlrForeignToplevelHandleV1, ()> for WaylandState {
    fn event(
        state: &mut Self,
        handle: &ZwlrForeignToplevelHandleV1,
        event: zwlr_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _connection: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        // A handle of a watch that has ended says nothing of this one.
        let Some(windows) = state
            .windows
            .as_mut()
            .filter(|windows| windows.handles.contains(handle))
        else {
            return;
        };
        let focused = match event {
            zwlr_foreign_toplevel_handle_v1::Event::State { state } => {
                let activated = zwlr_foreign_toplevel_handle_v1::State::Activated as u32;
                state.as_chunks::<4>().0.contains(&activated.to_ne_bytes())
            }
            zwlr_foreign_toplevel_handle_v1::Event::Closed => {
                windows.handles.retain(|known| known != handle);
                handle.destroy();
                false
            }
            _ => return,
        };
        let has_focus = windows.focused == Some(handle.id());
        if focused != has_focus {
            windows.focused = focused.then(|| handle.id());
            windows.moved = true;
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
            compositor
                .global(id, 3, "zwlr_foreign_toplevel_manager_v1", 3)
                .unwrap();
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
