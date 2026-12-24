//! A virtual keyboard on a compositor a test scripts by hand, which records
//! every key and modifiers request the keyboard sends, so a test sees what
//! reached the compositor rather than what the keyboard says it holds.

use std::{
    fs::File,
    io::Write,
    os::fd::AsFd,
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use nix::sys::memfd::{MFdFlags, memfd_create};
use waldo_endpoints::{DesktopEndpoints, scripted_compositor::ScriptedCompositor};

use crate::{
    ActiveLayout, ActiveLayoutSource, KeyboardState, VirtualKeyboardExecutor,
    keymap::CompiledKeymap, names::named_keysym, wayland::Device,
};

/// One request the virtual keyboard sent the compositor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SentInput {
    Key {
        keycode: u32,
        pressed: bool,
    },
    Modifiers {
        depressed: u32,
        latched: u32,
        locked: u32,
        group: u32,
    },
}

/// A keyboard typing with an XKB keymap of `layouts` on its first layout,
/// connected to a scripted compositor that records what it is sent.
pub struct ScriptedKeyboard {
    executor: Arc<VirtualKeyboardExecutor>,
    recorder: JoinHandle<()>,
    sent: Arc<(Mutex<Vec<SentInput>>, Condvar)>,
    seat: SeatKeyboard,
    answering: Arc<AtomicBool>,
    #[cfg(test)]
    reading: Arc<(Mutex<bool>, Condvar)>,
}

/// The seat's keyboard as the compositor holds it, through which it reports
/// keymaps.
struct SeatKeyboard {
    compositor: ScriptedCompositor,
    object: u32,
}

/// `wl_keyboard.keymap_format`: the seat has no keymap.
#[cfg(test)]
pub(crate) const NO_KEYMAP: u32 = 0;
/// `wl_keyboard.keymap_format`: an XKB keymap.
pub(crate) const XKB_V1: u32 = 1;

impl SeatKeyboard {
    fn report_keymap(&mut self, format: u32, text: &str) {
        let shared = memfd_create("scripted-keymap", MFdFlags::MFD_CLOEXEC).unwrap();
        let mut file = File::from(shared);
        file.write_all(text.as_bytes()).unwrap();
        file.write_all(&[0]).unwrap();
        let mut words = format.to_ne_bytes().to_vec();
        words.extend_from_slice(&u32::try_from(text.len() + 1).unwrap().to_ne_bytes());
        self.compositor
            .event_with_descriptor(self.object, 0, &words, file.as_fd())
            .unwrap();
    }
}

/// Answers a keyboard's set-up up to its last round trip: the globals, a
/// seat that has a keyboard, and the keymap that keyboard reports. Returns
/// the virtual-keyboard manager's object and the seat's keyboard.
fn answer_setup(
    compositor: &mut ScriptedCompositor,
    format: u32,
    keymap: &str,
) -> (u32, SeatKeyboard) {
    let globals = compositor.read_until_sync().unwrap();
    let registry = globals.registry().unwrap();
    compositor
        .global(registry, 1, "zwp_virtual_keyboard_manager_v1", 1)
        .unwrap();
    compositor.global(registry, 2, "wl_seat", 7).unwrap();
    compositor.done(&globals).unwrap();
    let bound = compositor.read_until_sync().unwrap();
    let manager = bound.bound("zwp_virtual_keyboard_manager_v1").unwrap();
    let seat = bound.bound("wl_seat").unwrap();
    // Capabilities: a keyboard.
    compositor.event(seat, 0, &2u32.to_ne_bytes()).unwrap();
    compositor.done(&bound).unwrap();
    let asked = compositor.read_until_sync().unwrap();
    let object = asked
        .before
        .iter()
        .find(|request| request.object == seat && request.opcode == SEAT_GET_KEYBOARD)
        .expect("the client asked for the seat's keyboard")
        .word(0);
    let mut keyboard = SeatKeyboard {
        compositor: compositor.try_clone().unwrap(),
        object,
    };
    keyboard.report_keymap(format, keymap);
    compositor.done(&asked).unwrap();
    (manager, keyboard)
}

const SEAT_GET_KEYBOARD: u16 = 1;
const MANAGER_CREATE: u16 = 0;
const KEY: u16 = 1;
const MODIFIERS: u16 = 2;

impl ScriptedKeyboard {
    pub fn start(layouts: &str) -> Self {
        Self::with_layout_source(
            layouts,
            Arc::new(|| {
                Ok(ActiveLayout {
                    index: 0,
                    name: None,
                })
            }),
        )
    }

    pub(super) fn with_layout_source(layouts: &str, active_layout: ActiveLayoutSource) -> Self {
        let (connection, mut compositor) =
            ScriptedCompositor::pair(Duration::from_secs(5)).expect("open a socket pair");
        let sent = Arc::new((Mutex::new(Vec::new()), Condvar::new()));
        let recorded = Arc::clone(&sent);
        let reported = CompiledKeymap::from_names("evdev", "pc105", layouts, "", None)
            .expect("compile the scripted seat's keymap")
            .text;
        let (seat_tx, seat_rx) = mpsc::channel();
        let answering = Arc::new(AtomicBool::new(true));
        let still_answering = Arc::clone(&answering);
        let reading = Arc::new((Mutex::new(true), Condvar::new()));
        let may_read = Arc::clone(&reading);
        let recorder = thread::spawn(move || {
            let (manager, seat) = answer_setup(&mut compositor, XKB_V1, &reported);
            seat_tx.send(seat).unwrap();
            let mut keyboard = None;
            // The client closing its end, or going quiet past the
            // compositor's patience, ends the record.
            while let Ok(request) = compositor.read_request() {
                let (reading, resumed) = &*may_read;
                drop(
                    resumed
                        .wait_while(reading.lock().unwrap(), |reading| !*reading)
                        .unwrap(),
                );
                if request.object == manager && request.opcode == MANAGER_CREATE {
                    keyboard = Some(request.word(1));
                } else if request.object == 1 && request.opcode == 0 {
                    // Answer a checkpoint only once all preceding requests
                    // have been recorded.
                    if still_answering.load(Ordering::SeqCst) {
                        compositor
                            .event(request.word(0), 0, &0u32.to_ne_bytes())
                            .unwrap();
                    }
                } else if Some(request.object) == keyboard {
                    let (sent, ready) = &*recorded;
                    let mut sent = sent.lock().unwrap();
                    match request.opcode {
                        KEY => sent.push(SentInput::Key {
                            keycode: request.word(1),
                            pressed: request.word(2) == 1,
                        }),
                        MODIFIERS => sent.push(SentInput::Modifiers {
                            depressed: request.word(0),
                            latched: request.word(1),
                            locked: request.word(2),
                            group: request.word(3),
                        }),
                        _ => {}
                    }
                    ready.notify_all();
                }
            }
        });
        let (device, keymap) =
            Device::connect_on(connection, Instant::now() + Duration::from_secs(10))
                .expect("set up against the scripted compositor");
        let state = KeyboardState::on_device(device, keymap, &active_layout)
            .expect("type with the scripted seat's keymap");
        let seat = seat_rx.recv().expect("the compositor answered the set-up");
        let executor = Arc::new(VirtualKeyboardExecutor {
            endpoints: DesktopEndpoints::new("unused".into(), "unused".into(), "unused".into()),
            active_layout,
            state: Mutex::new(Some(state)),
            left_held: Mutex::new(None),
        });
        Self {
            executor,
            recorder,
            sent,
            seat,
            answering,
            #[cfg(test)]
            reading,
        }
    }

    /// Has the compositor stop reading what it is sent, or go on again, as
    /// one that has fallen behind and one that has caught up.
    #[cfg(test)]
    pub(super) fn set_reading(&self, reads: bool) {
        let (reading, resumed) = &*self.reading;
        *reading.lock().unwrap() = reads;
        resumed.notify_all();
    }

    /// From here on the compositor reads what it is sent and answers no
    /// round trip, as one that has stalled.
    pub fn stop_answering(&self) {
        self.answering.store(false, Ordering::SeqCst);
    }

    /// Has the seat report a keymap, which the keyboard reads when it next
    /// looks for one.
    #[cfg(test)]
    pub(super) fn report_keymap(&mut self, format: u32, text: &str) {
        self.seat.report_keymap(format, text);
    }

    pub fn executor(&self) -> Arc<VirtualKeyboardExecutor> {
        Arc::clone(&self.executor)
    }

    /// The keycode the keymap's first layout gives the key `name`.
    pub fn keycode(&self, name: &str) -> u32 {
        let keysym = named_keysym(name).expect("a key name the keyboard knows");
        self.executor
            .with_state(|state| Ok(state.group_table().named_keycodes[&keysym.raw()]))
            .expect("the scripted keyboard is connected")
    }

    /// Shuts down the keyboard's transport, so the next flush fails.
    pub fn disconnect(&self) {
        self.executor
            .with_state(|state| {
                state.device.disconnect_for_test();
                Ok(())
            })
            .expect("the scripted keyboard is connected");
    }

    /// Reads requests already queued while the keyboard is still connected.
    #[cfg(test)]
    pub(super) fn checkpoint(&self) -> Vec<SentInput> {
        self.executor
            .with_state(|state| {
                state
                    .device
                    .confirm()
                    .map_err(waldo_action::ActionExecutionFailure::not_executed)
            })
            .expect("round trip to the recording compositor");
        self.sent.0.lock().unwrap().clone()
    }

    /// Waits on the recorder alone, leaving the client's queue untouched.
    #[cfg(test)]
    pub(super) fn expect_sent(&self, expected: &[SentInput]) {
        let (sent, ready) = &*self.sent;
        let (sent, _) = ready
            .wait_timeout_while(sent.lock().unwrap(), Duration::from_secs(2), |sent| {
                sent.len() < expected.len()
            })
            .unwrap();
        assert_eq!(sent.as_slice(), expected);
    }

    /// Everything the keyboard sent, once every handle on its executor has
    /// gone and the keyboard has closed its connection.
    pub fn finish(self) -> Vec<SentInput> {
        drop(self.seat);
        drop(self.executor);
        self.recorder.join().expect("the scripted compositor ran");
        Arc::try_unwrap(self.sent).unwrap().0.into_inner().unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What set-up takes from a seat whose keyboard reports `keymap`.
    fn keymap_at_setup(format: u32, keymap: &'static str) -> Option<String> {
        let (connection, mut compositor) =
            ScriptedCompositor::pair(Duration::from_secs(30)).unwrap();
        let peer = thread::spawn(move || {
            answer_setup(&mut compositor, format, keymap);
            compositor
        });
        let (_device, reported) =
            Device::connect_on(connection, Instant::now() + Duration::from_secs(30)).unwrap();
        drop(peer.join().unwrap());
        reported
    }

    #[test]
    fn setup_takes_the_seats_keymap_and_none_from_a_seat_that_has_none() {
        assert_eq!(
            keymap_at_setup(XKB_V1, "a keymap").as_deref(),
            Some("a keymap")
        );
        assert_eq!(keymap_at_setup(NO_KEYMAP, ""), None);
    }
}
