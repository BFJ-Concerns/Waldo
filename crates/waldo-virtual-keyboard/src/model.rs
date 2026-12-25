//! The keyboard's own account of what it is holding down, and the ordered
//! transitions that carry out one prepared action from that state.

use std::collections::{BTreeMap, BTreeSet};

use waldo_protocol::{InputState, ProtocolError};

use crate::keymap::{KeySequence, KeyStroke};

/// The most key and modifier events sent before the compositor is waited for.
/// The Wayland client drops the connection where a request finds both the
/// socket and its own 4096-byte buffer full, so a burst, at 24 bytes an event
/// at most, has to leave that buffer room for the releases a Stop sends.
const BURST: usize = 128;
/// The most events of text sent before the focus is looked at again, save
/// where one character takes more: some eight characters. The compositor can
/// move the focus between a look and the burst that follows, so this is the
/// most that can go astray.
pub(crate) const TEXT_BURST: usize = 16;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum KeyboardTransition {
    Key {
        keycode: u32,
        state: InputState,
    },
    Modifiers {
        depressed: u32,
        latched: u32,
        locked: u32,
        group: u32,
    },
}

pub(crate) enum PreparedKeyboardAction {
    Key {
        keycode: u32,
        state: InputState,
    },
    Chord(Vec<u32>),
    Text(Vec<KeySequence>),
    /// Text whose last character is a line break.
    Line(Vec<KeySequence>),
}

/// The events that carry out an action, and where they may be waited between.
pub(crate) struct Plan {
    pub transitions: Vec<KeyboardTransition>,
    pub bursts: Vec<Burst>,
    /// Whether the last burst is the line break that ends a text, which can
    /// close or change its own window.
    pub ends_a_line: bool,
}

/// Events sent together. Text is parted between characters with every key it
/// types with up, so an application has none to repeat, and a person's own
/// input meets no held Shift, however long the next burst waits.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Burst {
    /// How many of the plan's transitions are sent by its end.
    pub end: usize,
    /// How many of the text's characters are typed by its end.
    pub characters: usize,
}

impl Plan {
    /// Closes the burst that takes in every transition so far.
    fn end_burst(&mut self, characters: usize) {
        self.bursts.push(Burst {
            end: self.transitions.len(),
            characters,
        });
    }

    /// How many events the burst still open holds.
    fn in_burst(&self) -> usize {
        self.transitions.len() - self.bursts.last().map_or(0, |burst| burst.end)
    }
}

/// The most events that typing `sequence` takes: each key and each held
/// modifier goes down and up, and a modifier announces its state each time.
fn most_events(sequence: &KeySequence) -> usize {
    sequence
        .iter()
        .map(|stroke| 2 + 4 * stroke.held.len())
        .sum()
}

#[derive(Clone)]
pub(crate) struct KeyboardModel {
    modifiers_by_keycode: BTreeMap<u32, u32>,
    locking_modifiers_by_keycode: BTreeMap<u32, u32>,
    depressed_modifiers: u32,
    locked_modifiers: u32,
    held_keys: BTreeSet<u32>,
    /// The layout group every modifiers event names; the compositor's
    /// active group, refreshed before each action.
    group: u32,
    /// The group the last emitted modifiers event carried, so a group
    /// change is announced before the next key.
    announced_group: Option<u32>,
}

impl KeyboardModel {
    pub(crate) fn new(
        modifiers_by_keycode: BTreeMap<u32, u32>,
        locking_modifiers_by_keycode: BTreeMap<u32, u32>,
        group: u32,
    ) -> Self {
        Self {
            modifiers_by_keycode,
            locking_modifiers_by_keycode,
            depressed_modifiers: 0,
            locked_modifiers: 0,
            held_keys: BTreeSet::new(),
            group,
            announced_group: None,
        }
    }

    pub(crate) fn set_group(&mut self, group: u32) {
        self.group = group;
    }

    pub(crate) fn has_active_modifiers(&self) -> bool {
        self.depressed_modifiers != 0 || self.locked_modifiers != 0
    }

    pub(crate) fn held_keys(&self) -> Vec<u32> {
        self.held_keys.iter().copied().collect()
    }

    pub(crate) fn clear_modifier_state(&mut self) -> Option<KeyboardTransition> {
        if !self.has_active_modifiers() {
            return None;
        }
        self.depressed_modifiers = 0;
        self.locked_modifiers = 0;
        Some(self.modifiers_transition())
    }

    /// The transitions of [`Self::plan_bursts`] alone.
    pub(crate) fn plan(
        &mut self,
        prepared: PreparedKeyboardAction,
        check_stopped: impl FnMut() -> Result<(), ProtocolError>,
    ) -> Result<Vec<KeyboardTransition>, ProtocolError> {
        self.plan_bursts(prepared, check_stopped)
            .map(|plan| plan.transitions)
    }

    pub(crate) fn plan_bursts(
        &mut self,
        prepared: PreparedKeyboardAction,
        mut check_stopped: impl FnMut() -> Result<(), ProtocolError>,
    ) -> Result<Plan, ProtocolError> {
        // A Stop is looked for at each key, chord key and stroke as it is
        // planned, so one that arrives partway ends the plan there.
        // Refuse before recording anything: a plan that fails emits no
        // transition, so it must leave no announcement behind either.
        if matches!(
            prepared,
            PreparedKeyboardAction::Text(_) | PreparedKeyboardAction::Line(_)
        ) && self.has_active_modifiers()
        {
            return Err(ProtocolError::unsupported_capability(
                "virtual-keyboard text is unavailable while an explicit modifier or lock state is active",
            ));
        }
        // Text presses and releases every key it types with, so a key an
        // earlier action holds would come up partway through the text.
        if let PreparedKeyboardAction::Text(sequences) | PreparedKeyboardAction::Line(sequences) =
            &prepared
            && sequences
                .iter()
                .flatten()
                .any(|stroke| self.holds_any(stroke))
        {
            return Err(ProtocolError::unsupported_capability(
                "virtual-keyboard text is unavailable while an earlier action holds a key the text is typed with; release that key first",
            ));
        }
        let mut plan = Plan {
            transitions: Vec::new(),
            bursts: Vec::new(),
            ends_a_line: matches!(prepared, PreparedKeyboardAction::Line(_)),
        };
        let mut typed = 0;
        if self.announced_group != Some(self.group) {
            plan.transitions.push(self.modifiers_transition());
        }
        match prepared {
            PreparedKeyboardAction::Key { keycode, state } => {
                check_stopped()?;
                self.push_key(&mut plan.transitions, keycode, state);
            }
            PreparedKeyboardAction::Chord(keycodes) => {
                let mut seen = self.held_keys.clone();
                let mut pressed = Vec::new();
                for keycode in keycodes {
                    check_stopped()?;
                    if seen.insert(keycode) {
                        pressed.push(keycode);
                    }
                }
                pressed.sort_by_key(|keycode| !self.modifiers_by_keycode.contains_key(keycode));
                for keycode in &pressed {
                    self.push_key(&mut plan.transitions, *keycode, InputState::Pressed);
                }
                for keycode in pressed.iter().rev() {
                    self.push_key(&mut plan.transitions, *keycode, InputState::Released);
                }
                // A chord goes out whole, as its keys are down together, save
                // one of more keys than the connection has room for at once.
                let length = plan.transitions.len();
                plan.bursts.extend(
                    (BURST..length)
                        .step_by(BURST)
                        .map(|end| Burst { end, characters: 0 }),
                );
            }
            PreparedKeyboardAction::Text(sequences) | PreparedKeyboardAction::Line(sequences) => {
                let mut shift_held = false;
                let mut parted_at = 0;
                for (index, sequence) in sequences.iter().enumerate() {
                    let next = sequences.get(index + 1);
                    // The line break that ends the text goes by itself, once
                    // the window is seen to have the focus still: gone
                    // astray, it could send what a person was writing.
                    let ends_a_line = plan.ends_a_line;
                    let alone = |index| ends_a_line && index + 1 == sequences.len();
                    let full = plan.in_burst() + most_events(sequence) > TEXT_BURST;
                    // A layout announced ahead of the first character goes
                    // out with it, as nothing is typed until then. A Shift is
                    // kept only where the next character fits.
                    if !shift_held && index > parted_at && (full || alone(index)) {
                        plan.end_burst(index);
                        parted_at = index;
                    }
                    // Compose sequences get their own complete strokes.
                    let keep_shift = match (sequence.as_slice(), next.map(Vec::as_slice)) {
                        ([stroke], Some([next])) => {
                            let presses = if shift_held { 0 } else { 2 * stroke.held.len() };
                            let both = presses + 2 + 2 + 2 * stroke.held.len();
                            stroke.can_share_shift
                                && next.can_share_shift
                                && stroke.held == next.held
                                && !alone(index + 1)
                                && plan.in_burst() + both <= TEXT_BURST
                        }
                        _ => false,
                    };
                    for stroke in sequence {
                        check_stopped()?;
                        if !shift_held {
                            for &held in &stroke.held {
                                self.push_key(&mut plan.transitions, held, InputState::Pressed);
                            }
                        }
                        self.push_key(&mut plan.transitions, stroke.keycode, InputState::Pressed);
                        self.push_key(&mut plan.transitions, stroke.keycode, InputState::Released);
                        if !keep_shift {
                            for &held in stroke.held.iter().rev() {
                                self.push_key(&mut plan.transitions, held, InputState::Released);
                            }
                        }
                        shift_held = keep_shift;
                    }
                }
                typed = sequences.len();
            }
        }
        if plan.in_burst() > 0 {
            plan.end_burst(typed);
        }
        Ok(plan)
    }

    /// Records the queued prefix of an interrupted plan for device cleanup.
    pub(crate) fn record_emitted(&mut self, transition: KeyboardTransition) {
        match transition {
            KeyboardTransition::Key { keycode, state } => {
                self.record_key(keycode, state);
            }
            KeyboardTransition::Modifiers {
                depressed,
                locked,
                group,
                ..
            } => {
                self.depressed_modifiers = depressed;
                self.locked_modifiers = locked;
                self.group = group;
                self.announced_group = Some(group);
            }
        }
    }

    fn modifiers_transition(&mut self) -> KeyboardTransition {
        self.announced_group = Some(self.group);
        KeyboardTransition::Modifiers {
            depressed: self.depressed_modifiers,
            latched: 0,
            locked: self.locked_modifiers,
            group: self.group,
        }
    }

    fn push_key(
        &mut self,
        transitions: &mut Vec<KeyboardTransition>,
        keycode: u32,
        state: InputState,
    ) {
        let was_held = self.record_key(keycode, state);
        transitions.push(KeyboardTransition::Key { keycode, state });

        let mut modifiers_changed = self.modifiers_by_keycode.contains_key(&keycode);
        if state == InputState::Pressed
            && !was_held
            && let Some(mask) = self.locking_modifiers_by_keycode.get(&keycode)
        {
            self.locked_modifiers ^= mask;
            modifiers_changed = true;
        }
        if modifiers_changed {
            self.depressed_modifiers = self
                .held_keys
                .iter()
                .filter_map(|held| self.modifiers_by_keycode.get(held))
                .fold(0, |state, mask| state | mask);
            transitions.push(self.modifiers_transition());
        }
    }

    fn holds_any(&self, stroke: &KeyStroke) -> bool {
        self.held_keys.contains(&stroke.keycode)
            || stroke.held.iter().any(|key| self.held_keys.contains(key))
    }

    /// Returns whether the key was already held.
    fn record_key(&mut self, keycode: u32, state: InputState) -> bool {
        match state {
            InputState::Pressed => !self.held_keys.insert(keycode),
            InputState::Released => self.held_keys.remove(&keycode),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Burst, KeyboardModel, KeyboardTransition, PreparedKeyboardAction, TEXT_BURST};
    use crate::keymap::{CompiledKeymap, KeyStroke, tests::keymap};
    use waldo_protocol::{ErrorCode, InputState};
    use xkbcommon::xkb;

    fn model(keymap: &CompiledKeymap, group: u32) -> KeyboardModel {
        KeyboardModel::new(
            keymap.modifiers_by_keycode.clone(),
            keymap.locking_modifiers_by_keycode.clone(),
            group,
        )
    }

    fn named(keymap: &CompiledKeymap, keysym: u32) -> u32 {
        keymap.group(0).unwrap().named_keycodes[&keysym]
    }

    fn pressed(keycode: u32) -> KeyboardTransition {
        KeyboardTransition::Key {
            keycode,
            state: InputState::Pressed,
        }
    }

    fn released(keycode: u32) -> KeyboardTransition {
        KeyboardTransition::Key {
            keycode,
            state: InputState::Released,
        }
    }

    fn modifiers(depressed: u32, locked: u32, group: u32) -> KeyboardTransition {
        KeyboardTransition::Modifiers {
            depressed,
            latched: 0,
            locked,
            group,
        }
    }

    #[test]
    fn the_active_group_is_announced_before_the_first_key() {
        let keymap = keymap("gb,us");
        let mut model = model(&keymap, 1);
        let a = named(&keymap, xkb::Keysym::from_char('a').raw());
        let transitions = model
            .plan(
                PreparedKeyboardAction::Key {
                    keycode: a,
                    state: InputState::Pressed,
                },
                || Ok(()),
            )
            .unwrap();
        assert_eq!(transitions, vec![modifiers(0, 0, 1), pressed(a)]);
        // Announced once; a later action on the same group needs no repeat.
        let again = model
            .plan(
                PreparedKeyboardAction::Key {
                    keycode: a,
                    state: InputState::Released,
                },
                || Ok(()),
            )
            .unwrap();
        assert_eq!(again, vec![released(a)]);
        model.set_group(0);
        let switched = model
            .plan(
                PreparedKeyboardAction::Key {
                    keycode: a,
                    state: InputState::Pressed,
                },
                || Ok(()),
            )
            .unwrap();
        assert_eq!(switched[0], modifiers(0, 0, 0));
    }

    #[test]
    fn a_chord_presses_modifiers_first_and_releases_in_reverse() {
        let keymap = keymap("gb");
        let mut model = model(&keymap, 0);
        model.announced_group = Some(0);
        let shift = keymap.level_keys.shift.unwrap();
        let shift_mask = keymap.modifiers_by_keycode[&shift];
        let at = named(&keymap, xkb::Keysym::from_char('@').raw());
        let transitions = model
            .plan(PreparedKeyboardAction::Chord(vec![at, shift]), || Ok(()))
            .unwrap();
        assert_eq!(
            transitions,
            vec![
                pressed(shift),
                modifiers(shift_mask, 0, 0),
                pressed(at),
                released(at),
                released(shift),
                modifiers(0, 0, 0),
            ]
        );
        assert!(model.held_keys().is_empty());
    }

    #[test]
    fn a_chord_releases_only_keys_it_pressed() {
        let keymap = keymap("gb");
        let mut model = model(&keymap, 0);
        let ctrl = named(&keymap, xkb::keysyms::KEY_Control_L);
        let a = named(&keymap, xkb::Keysym::from_char('a').raw());
        model
            .plan(
                PreparedKeyboardAction::Key {
                    keycode: ctrl,
                    state: InputState::Pressed,
                },
                || Ok(()),
            )
            .unwrap();

        let transitions = model
            .plan(PreparedKeyboardAction::Chord(vec![a, ctrl, a]), || Ok(()))
            .unwrap();
        assert_eq!(transitions, vec![pressed(a), released(a)]);
        assert_eq!(model.held_keys(), vec![ctrl]);
        assert!(model.has_active_modifiers());

        // An ordinary key held as well is neither pressed again nor
        // released by a chord that names it.
        let shift = keymap.level_keys.shift.unwrap();
        model
            .plan(
                PreparedKeyboardAction::Key {
                    keycode: a,
                    state: InputState::Pressed,
                },
                || Ok(()),
            )
            .unwrap();
        let transitions = model
            .plan(PreparedKeyboardAction::Chord(vec![shift, a]), || Ok(()))
            .unwrap();
        assert!(
            transitions
                .iter()
                .all(|transition| !matches!(transition, KeyboardTransition::Key { keycode, .. } if *keycode == a)),
            "{transitions:?}"
        );
        assert!(transitions.contains(&pressed(shift)));
        assert!(transitions.contains(&released(shift)));
        let mut held = model.held_keys();
        held.sort_unstable();
        let mut expected = vec![ctrl, a];
        expected.sort_unstable();
        assert_eq!(held, expected);
    }

    #[test]
    fn text_holds_each_strokes_level_keys_around_the_key() {
        let keymap = keymap("gb");
        let mut model = model(&keymap, 0);
        model.announced_group = Some(0);
        let level3 = keymap.level_keys.level3.unwrap();
        let level3_mask = keymap.modifiers_by_keycode[&level3];
        let four = named(&keymap, xkb::Keysym::from_char('4').raw());
        let euro = vec![KeyStroke {
            keycode: four,
            held: vec![level3],
            can_share_shift: false,
        }];
        let plain = vec![KeyStroke {
            keycode: four,
            held: Vec::new(),
            can_share_shift: false,
        }];
        let transitions = model
            .plan(PreparedKeyboardAction::Text(vec![euro, plain]), || Ok(()))
            .unwrap();
        assert_eq!(
            transitions,
            vec![
                pressed(level3),
                modifiers(level3_mask, 0, 0),
                pressed(four),
                released(four),
                released(level3),
                modifiers(0, 0, 0),
                pressed(four),
                released(four),
            ]
        );
    }

    #[test]
    fn text_is_refused_while_an_earlier_action_holds_a_key_it_types_with() {
        let keymap = keymap("gb");
        let mut model = model(&keymap, 0);
        model.announced_group = Some(0);
        let a = named(&keymap, xkb::Keysym::from_char('a').raw());
        let b = named(&keymap, xkb::Keysym::from_char('b').raw());
        model
            .plan(
                PreparedKeyboardAction::Key {
                    keycode: a,
                    state: InputState::Pressed,
                },
                || Ok(()),
            )
            .unwrap();
        let stroke = |keycode| {
            vec![KeyStroke {
                keycode,
                held: Vec::new(),
                can_share_shift: false,
            }]
        };

        let refused = model
            .plan(
                PreparedKeyboardAction::Text(vec![stroke(b), stroke(a)]),
                || Ok(()),
            )
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::UnsupportedCapability);
        assert_eq!(model.held_keys(), vec![a]);

        // Text that needs none of the held keys goes out around them.
        let typed = model
            .plan(PreparedKeyboardAction::Text(vec![stroke(b)]), || Ok(()))
            .unwrap();
        assert_eq!(typed, vec![pressed(b), released(b)]);
        assert_eq!(model.held_keys(), vec![a]);
    }

    #[test]
    fn a_stop_ends_the_plan_of_a_key_a_chord_and_text_alike() {
        let keymap = keymap("us(intl)");
        let a = named(&keymap, xkb::Keysym::from_char('a').raw());
        let b = named(&keymap, xkb::Keysym::from_char('b').raw());
        let composed = text_plan(&keymap, 0, "ê");
        assert_eq!(composed[0].len(), 2);
        let shifted = text_plan(&keymap, 0, "AB");
        assert!(shifted.iter().all(|sequence| matches!(
            sequence.as_slice(), [stroke] if stroke.can_share_shift
        )));
        for (prepared, stop_at) in [
            (
                PreparedKeyboardAction::Key {
                    keycode: a,
                    state: InputState::Pressed,
                },
                1,
            ),
            (PreparedKeyboardAction::Chord(vec![a, b]), 1),
            (PreparedKeyboardAction::Chord(vec![a, b]), 2),
            (PreparedKeyboardAction::Text(composed.clone()), 1),
            (PreparedKeyboardAction::Text(composed), 2),
            (PreparedKeyboardAction::Text(shifted), 2),
            (
                PreparedKeyboardAction::Text(text_plan(&keymap, 0, "abc")),
                1,
            ),
            (
                PreparedKeyboardAction::Text(text_plan(&keymap, 0, "abc")),
                2,
            ),
            (
                PreparedKeyboardAction::Text(text_plan(&keymap, 0, "abc")),
                3,
            ),
        ] {
            let mut model = model(&keymap, 0);
            model.announced_group = Some(0);
            let mut controller =
                waldo_controller::Controller::new(std::time::Duration::from_secs(30));
            let connection = controller.connect();
            let authority = controller
                .begin_execution(
                    controller.live_desktop(),
                    connection,
                    std::time::Duration::ZERO,
                )
                .unwrap();
            let stop = authority.cancellation();
            let mut checked = 0;
            let refused = model
                .plan(prepared, || {
                    checked += 1;
                    if checked == stop_at {
                        stop.cancel();
                    }
                    crate::check_cancellation(stop)
                })
                .unwrap_err();
            assert_eq!(refused.code, ErrorCode::Cancelled);
            assert_eq!(checked, stop_at);
        }
    }

    #[test]
    fn an_interrupted_plans_queued_modifiers_locks_and_group_are_recorded() {
        let keymap = keymap("gb,us");
        let mut model = model(&keymap, 0);
        let ctrl = named(&keymap, xkb::keysyms::KEY_Control_L);
        let ctrl_mask = keymap.modifiers_by_keycode[&ctrl];
        let caps = named(&keymap, xkb::keysyms::KEY_Caps_Lock);
        let lock_mask = keymap.locking_modifiers_by_keycode[&caps];

        model.record_emitted(modifiers(0, 0, 1));
        model.record_emitted(pressed(ctrl));
        model.record_emitted(modifiers(ctrl_mask, lock_mask, 1));

        assert_eq!(model.held_keys(), vec![ctrl]);
        assert!(model.has_active_modifiers());
        // The group the prefix announced is the one the model goes on with,
        // so the next key needs no announcement of it.
        let a = named(&keymap, xkb::Keysym::from_char('a').raw());
        let next = model
            .plan(
                PreparedKeyboardAction::Key {
                    keycode: a,
                    state: InputState::Released,
                },
                || Ok(()),
            )
            .unwrap();
        assert_eq!(next, vec![released(a)]);
        // Cleanup clears the depressed mask and the lock on that group.
        assert_eq!(model.clear_modifier_state(), Some(modifiers(0, 0, 1)));

        // A lock alone, with no key held, is still state to clear.
        let mut locked = self::model(&keymap, 0);
        locked.record_emitted(modifiers(0, lock_mask, 0));
        assert!(locked.has_active_modifiers());
    }

    #[test]
    fn lock_keys_toggle_on_press_and_block_text_until_cleared() {
        let keymap = keymap("gb");
        let mut model = model(&keymap, 0);
        model.announced_group = Some(0);
        let caps = named(&keymap, xkb::keysyms::KEY_Caps_Lock);
        let lock_mask = keymap.locking_modifiers_by_keycode[&caps];
        let transitions = model
            .plan(PreparedKeyboardAction::Chord(vec![caps]), || Ok(()))
            .unwrap();
        assert_eq!(transitions[1], modifiers(0, lock_mask, 0));
        assert!(model.has_active_modifiers());
        let refused = model
            .plan(PreparedKeyboardAction::Text(Vec::new()), || Ok(()))
            .unwrap_err();
        assert_eq!(refused.code, ErrorCode::UnsupportedCapability);
        assert_eq!(model.clear_modifier_state(), Some(modifiers(0, 0, 0)));
        assert!(!model.has_active_modifiers());
    }

    /// An independent consumer: xkbcommon's own state machine fed the
    /// planned transitions exactly as the compositor would receive them,
    /// reporting what each non-modifier press would type.
    struct Consumer {
        state: xkb::State,
        compose: xkb::compose::State,
    }

    impl Consumer {
        fn new(keymap: &CompiledKeymap) -> Self {
            let context = xkb::Context::new(xkb::CONTEXT_NO_ENVIRONMENT_NAMES);
            let compiled = xkb::Keymap::new_from_string(
                &context,
                keymap.text.clone(),
                xkb::KEYMAP_FORMAT_TEXT_V1,
                xkb::COMPILE_NO_FLAGS,
            )
            .expect("the uploaded keymap text compiles for the consumer");
            let table = xkb::compose::Table::new_from_locale(
                &context,
                std::ffi::OsStr::new("C.UTF-8"),
                xkb::compose::COMPILE_NO_FLAGS,
            )
            .expect("X11 locale data provides the consumer Compose table");
            Self {
                state: xkb::State::new(&compiled),
                compose: xkb::compose::State::new(&table, xkb::compose::STATE_NO_FLAGS),
            }
        }

        /// Applies the transitions and returns the text the presses typed.
        fn consume(&mut self, transitions: &[KeyboardTransition]) -> String {
            let mut typed = String::new();
            for transition in transitions {
                match *transition {
                    KeyboardTransition::Key { keycode, state } => {
                        let xkb_keycode =
                            xkb::Keycode::new(keycode + crate::keymap::XKB_EVDEV_OFFSET);
                        if state == InputState::Pressed {
                            self.compose.feed(self.state.key_get_one_sym(xkb_keycode));
                            match self.compose.status() {
                                xkb::compose::Status::Nothing => {
                                    typed.push_str(&self.state.key_get_utf8(xkb_keycode));
                                }
                                xkb::compose::Status::Composed => {
                                    typed.push_str(&self.compose.utf8().unwrap_or_default());
                                    self.compose.reset();
                                }
                                xkb::compose::Status::Cancelled => self.compose.reset(),
                                xkb::compose::Status::Composing => {}
                            }
                        }
                        self.state.update_key(
                            xkb_keycode,
                            match state {
                                InputState::Pressed => xkb::KeyDirection::Down,
                                InputState::Released => xkb::KeyDirection::Up,
                            },
                        );
                    }
                    KeyboardTransition::Modifiers {
                        depressed,
                        latched,
                        locked,
                        group,
                    } => {
                        self.state
                            .update_mask(depressed, latched, locked, 0, 0, group);
                    }
                }
            }
            typed
        }
    }

    fn text_plan(
        keymap: &CompiledKeymap,
        group: u32,
        text: &str,
    ) -> Vec<crate::keymap::KeySequence> {
        let table = keymap.group(group).unwrap();
        text.chars()
            .map(|character| table.sequences[&crate::names::text_keysym(character).raw()].clone())
            .collect()
    }

    #[test]
    fn shift_runs_type_exactly_through_plain_altgr_and_compose_boundaries() {
        let keymap = keymap("gb,us(intl)");
        for (group, text, shift_presses) in [(0, "AAa€BB", 2), (1, "AAêBB", 3)] {
            let mut model = model(&keymap, group);
            let transitions = model
                .plan(
                    PreparedKeyboardAction::Text(text_plan(&keymap, group, text)),
                    || Ok(()),
                )
                .unwrap();
            let shift = keymap.level_keys.shift.unwrap();
            assert_eq!(
                transitions
                    .iter()
                    .filter(|&&event| event == pressed(shift))
                    .count(),
                shift_presses,
                "{transitions:?}"
            );
            assert_eq!(
                transitions
                    .iter()
                    .filter(|&&event| event == released(shift))
                    .count(),
                shift_presses,
                "{transitions:?}"
            );
            assert_eq!(Consumer::new(&keymap).consume(&transitions), text);
            assert!(model.held_keys().is_empty());
            assert!(!model.has_active_modifiers());
        }
    }

    #[test]
    fn a_state_changing_character_breaks_shift_on_both_sides() {
        let keymap = crate::keymap::tests::with_shifted_a_action("us", "LockMods(modifiers=Mod2)");
        let shift = keymap.level_keys.shift.unwrap();
        let mut model = model(&keymap, 0);
        let transitions = model
            .plan(
                PreparedKeyboardAction::Text(text_plan(&keymap, 0, "BAB")),
                || Ok(()),
            )
            .unwrap();
        let shift_events: Vec<_> = transitions
            .into_iter()
            .filter(|&event| event == pressed(shift) || event == released(shift))
            .collect();
        assert_eq!(shift_events, [pressed(shift), released(shift)].repeat(3));
    }

    #[test]
    fn every_typeable_character_types_back_to_itself_through_an_xkb_consumer() {
        for layouts in ["gb", "us", "de", "fr", "us(intl)"] {
            let keymap = keymap(layouts);
            let table = keymap.group(0).unwrap();
            for (&keysym, sequence) in &table.sequences {
                let Some(character) = xkb::Keysym::new(keysym).key_char() else {
                    continue;
                };
                if character.is_control() {
                    continue;
                }
                let mut model = model(&keymap, 0);
                let transitions = model
                    .plan(PreparedKeyboardAction::Text(vec![sequence.clone()]), || {
                        Ok(())
                    })
                    .unwrap();
                let typed = Consumer::new(&keymap).consume(&transitions);
                assert_eq!(
                    typed,
                    character.to_string(),
                    "{layouts}: keysym {keysym:#x} planned as {transitions:?}"
                );
                assert!(
                    model.held_keys().is_empty(),
                    "{layouts}: {character:?} left keys held"
                );
            }
        }
    }

    #[test]
    fn the_announced_group_selects_which_layout_the_consumer_types_with() {
        let keymap = keymap("gb,us");
        for (group, text) in [(0, "Waldo €42! \"#"), (1, "Waldo $42! \"#")] {
            let mut model = model(&keymap, group);
            let transitions = model
                .plan(
                    PreparedKeyboardAction::Text(text_plan(&keymap, group, text)),
                    || Ok(()),
                )
                .unwrap();
            assert_eq!(Consumer::new(&keymap).consume(&transitions), text);
        }
    }

    #[test]
    fn a_chord_reaches_the_consumer_with_its_modifiers_active() {
        let keymap = keymap("gb");
        let mut model = model(&keymap, 0);
        let ctrl = named(&keymap, xkb::keysyms::KEY_Control_L);
        let a = named(&keymap, xkb::Keysym::from_char('a').raw());
        let transitions = model
            .plan(PreparedKeyboardAction::Chord(vec![a, ctrl]), || Ok(()))
            .unwrap();
        let mut consumer = Consumer::new(&keymap);
        let mut control_active_at_a = None;
        for transition in &transitions {
            if let KeyboardTransition::Key {
                keycode,
                state: InputState::Pressed,
            } = transition
                && *keycode == a
            {
                control_active_at_a = Some(
                    consumer
                        .state
                        .mod_name_is_active(xkb::MOD_NAME_CTRL, xkb::STATE_MODS_EFFECTIVE),
                );
            }
            consumer.consume(std::slice::from_ref(transition));
        }
        assert_eq!(control_active_at_a, Some(true));
        assert!(
            !consumer
                .state
                .mod_name_is_active(xkb::MOD_NAME_CTRL, xkb::STATE_MODS_EFFECTIVE)
        );
    }

    #[test]
    fn a_refused_text_plan_leaves_no_group_announcement_behind() {
        let keymap = keymap("gb,us");
        let mut model = model(&keymap, 0);
        model.announced_group = Some(0);
        let caps = named(&keymap, xkb::keysyms::KEY_Caps_Lock);
        model
            .plan(PreparedKeyboardAction::Chord(vec![caps]), || Ok(()))
            .unwrap();
        let lock_mask = keymap.locking_modifiers_by_keycode[&caps];
        model.set_group(1);
        assert!(
            model
                .plan(PreparedKeyboardAction::Text(Vec::new()), || Ok(()))
                .is_err()
        );
        assert_eq!(model.announced_group, Some(0));
        let a = named(&keymap, xkb::Keysym::from_char('a').raw());
        let transitions = model
            .plan(
                PreparedKeyboardAction::Key {
                    keycode: a,
                    state: InputState::Pressed,
                },
                || Ok(()),
            )
            .unwrap();
        assert_eq!(transitions[0], modifiers(0, lock_mask, 1));
    }

    /// Bursts leave room on the connection, end between characters with every
    /// key and modifier up, and say how many characters each has typed.
    #[test]
    fn text_is_parted_between_characters_with_every_key_up() {
        let keymap = keymap("us(intl)");
        let shift = keymap.level_keys.shift.unwrap();
        for pattern in ["a", "A", "ab", "aB", "ABc", "ê", "Ê", "aÊB"] {
            let sequences: Vec<_> = pattern
                .chars()
                .cycle()
                .take(1000)
                .map(|character| {
                    let keysym = xkb::Keysym::from_char(character).raw();
                    keymap.group(0).unwrap().sequences[&keysym].clone()
                })
                .collect();
            let mut model = model(&keymap, 0);
            let plan = model
                .plan_bursts(PreparedKeyboardAction::Text(sequences.clone()), || Ok(()))
                .unwrap();
            let (mut start, mut characters) = (0, 0);
            for burst in &plan.bursts {
                let events = &plan.transitions[start..burst.end];
                assert!(
                    !events.is_empty() && events.len() <= TEXT_BURST,
                    "{pattern}"
                );
                let mut down = std::collections::BTreeSet::new();
                let mut modifiers = 0;
                let mut strokes = 0;
                for event in events {
                    match *event {
                        KeyboardTransition::Key { keycode, state } => {
                            if state == InputState::Pressed {
                                down.insert(keycode);
                                strokes += usize::from(keycode != shift);
                            } else {
                                down.remove(&keycode);
                            }
                        }
                        KeyboardTransition::Modifiers { depressed, .. } => modifiers = depressed,
                    }
                }
                assert!(down.is_empty() && modifiers == 0, "{pattern}: {down:?}");
                let typed = &sequences[characters..burst.characters];
                assert_eq!(
                    strokes,
                    typed.iter().map(Vec::len).sum::<usize>(),
                    "{pattern}"
                );
                (start, characters) = (burst.end, burst.characters);
            }
            assert_eq!((start, characters), (plan.transitions.len(), 1000));
        }
    }

    #[test]
    fn a_first_character_larger_than_a_burst_goes_out_with_the_layout() {
        let keymap = keymap("us");
        let stroke = |keycode| KeyStroke {
            keycode,
            held: vec![42, 100],
            can_share_shift: false,
        };
        let large = vec![stroke(30), stroke(31)];
        assert!(super::most_events(&large) > TEXT_BURST);
        let plan = model(&keymap, 0)
            .plan_bursts(
                PreparedKeyboardAction::Text(vec![large.clone(), large]),
                || Ok(()),
            )
            .unwrap();
        let typed: Vec<_> = plan.bursts.iter().map(|burst| burst.characters).collect();
        assert_eq!(typed, [1, 2]);
    }

    #[test]
    fn a_chord_goes_out_whole() {
        let keymap = keymap("us");
        let mut model = model(&keymap, 0);
        let keys = vec![keymap.level_keys.shift.unwrap(), 30, 31];
        let plan = model
            .plan_bursts(PreparedKeyboardAction::Chord(keys), || Ok(()))
            .unwrap();
        let whole = Burst {
            end: plan.transitions.len(),
            characters: 0,
        };
        assert_eq!(plan.bursts, [whole]);
    }

    #[test]
    fn the_line_break_that_ends_a_text_goes_by_itself() {
        let keymap = keymap("us");
        for (text, before) in [("AB", 1), ("\nabcdefghijkl", 2), ("", 0)] {
            let mut model = model(&keymap, 0);
            let line = format!("{text}\n");
            let plan = model
                .plan_bursts(
                    PreparedKeyboardAction::Line(text_plan(&keymap, 0, &line)),
                    || Ok(()),
                )
                .unwrap();
            let (last, earlier) = plan.bursts.split_last().unwrap();
            assert!(plan.ends_a_line);
            assert_eq!(last.end, plan.transitions.len());
            assert_eq!(earlier.len(), before, "{text:?}");
            assert_eq!(
                earlier.last().map_or(0, |burst| burst.characters),
                text.chars().count()
            );
        }
    }
}
