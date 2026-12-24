//! A virtual keyboard on a compositor a test scripts by hand, which records
//! every key and modifiers request the keyboard sends, so a test sees what
//! reached the compositor rather than what the keyboard says it holds.

use std::{
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use waldo_endpoints::{DesktopEndpoints, scripted_compositor::ScriptedCompositor};

use crate::{
    ActiveLayout, ActiveLayoutSource, KeyboardModel, KeyboardState, VirtualKeyboardExecutor,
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
}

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
        let recorder = thread::spawn(move || {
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
            // Capabilities: none, so the set-up asks for no seat keymap.
            compositor.event(seat, 0, &0u32.to_ne_bytes()).unwrap();
            compositor.done(&bound).unwrap();
            let mut keyboard = None;
            // The client closing its end, or going quiet past the
            // compositor's patience, ends the record.
            while let Ok(request) = compositor.read_request() {
                if request.object == manager && request.opcode == MANAGER_CREATE {
                    keyboard = Some(request.word(1));
                } else if request.object == 1 && request.opcode == 0 {
                    // Answer a checkpoint only once all preceding requests
                    // have been recorded.
                    compositor
                        .event(request.word(0), 0, &0u32.to_ne_bytes())
                        .unwrap();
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
        let (device, _) = Device::connect_on(connection, Instant::now() + Duration::from_secs(2))
            .expect("set up against the scripted compositor");
        let keymap = CompiledKeymap::from_names("evdev", "pc105", layouts, "", None)
            .expect("compile the scripted keyboard's keymap");
        let model = KeyboardModel::new(
            keymap.modifiers_by_keycode.clone(),
            keymap.locking_modifiers_by_keycode.clone(),
            0,
        );
        let state = KeyboardState {
            device,
            keymap,
            group: 0,
            model,
            stale: None,
            pending_upload: None,
        };
        let executor = Arc::new(VirtualKeyboardExecutor {
            endpoints: DesktopEndpoints::new("unused".into(), "unused".into(), "unused".into()),
            active_layout,
            state: Mutex::new(Some(state)),
        });
        Self {
            executor,
            recorder,
            sent,
        }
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
                    .checkpoint_for_test()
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
        drop(self.executor);
        self.recorder.join().expect("the scripted compositor ran");
        Arc::try_unwrap(self.sent).unwrap().0.into_inner().unwrap()
    }
}
