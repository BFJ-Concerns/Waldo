//! Wayland virtual-keyboard execution with the session's actual keymap.
//!
//! The keymap is the one the compositor reports through the seat's keyboard,
//! so what Waldo types is what the operator's own keys would type. Where the
//! compositor reports none, the keymap the operator's XKB configuration
//! (`XKB_DEFAULT_LAYOUT` and friends) compiles to is used instead; a
//! session that offers neither gets a distinct unsupported report, never a
//! guess. The active layout group is read from the compositor before every
//! action, so a layout switched mid-session is honoured or the mismatch is
//! reported.

mod keymap;
mod model;
mod names;
#[cfg(any(test, feature = "scripted-compositor"))]
pub mod scripted;
mod wayland;

pub use names::{is_chord, is_modifier};

use std::{env, fmt, sync::Arc, sync::Mutex, time::Instant};

use crate::{
    keymap::{CompiledKeymap, GroupTable, KeySequence, KeymapError},
    model::{KeyboardModel, KeyboardTransition, Plan, PreparedKeyboardAction},
    names::{named_keysym, text_keysym},
    wayland::Device,
};
use waldo_action::{ActionExecution, ActionExecutionFailure, ActionExecutor};
use waldo_endpoints::DesktopEndpoints;
use xkbcommon::xkb;

/// Longest text the virtual keyboard types in one action. Each character
/// expands into key transitions planned before any is sent, so the bound
/// keeps a large request from exhausting memory; the clipboard route has
/// its own, larger limit.
const MAX_TEXT_CHARACTERS: usize = 65_536;

fn require_typeable_length(text: &str) -> Result<(), ProtocolError> {
    let length = text.chars().count();
    if length > MAX_TEXT_CHARACTERS {
        return Err(ProtocolError::invalid_request(format!(
            "text of {length} characters exceeds the virtual keyboard's {MAX_TEXT_CHARACTERS}-character limit; paste longer text through the clipboard"
        )));
    }
    Ok(())
}
fn require_text_controls(text: &str) -> Result<(), ProtocolError> {
    if let Some(character) = text
        .chars()
        .find(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
    {
        return Err(ProtocolError::invalid_request(format!(
            "text contains control character U+{:04X}; use an explicit Key action for control keys",
            u32::from(character)
        )));
    }
    Ok(())
}

use waldo_controller::ExecutionToken;
use waldo_protocol::{
    Action, ActionRoute, ErrorCode, InputState, ProtocolError, TextRoutePreference,
};

/// Checks keyboard arguments independently of the compositor's keymap.
pub fn validate_action_shape(action: &Action) -> Result<(), ProtocolError> {
    match action {
        Action::Key { key, .. } => require_named_keysym(key).map(|_| ()),
        Action::KeyChord { keys } => {
            require_chord_keys(keys)?;
            keys.iter()
                .try_for_each(|key| require_named_keysym(key).map(|_| ()))
        }
        Action::Text {
            text,
            route: TextRoutePreference::VirtualKeyboard,
        } => validate_text(text),
        _ => Ok(()),
    }
}

fn require_chord_keys(keys: &[String]) -> Result<(), ProtocolError> {
    if keys.is_empty() {
        return Err(ProtocolError::invalid_request(
            "key chord must contain at least one key",
        ));
    }
    Ok(())
}

fn require_named_keysym(name: &str) -> Result<xkb::Keysym, ProtocolError> {
    named_keysym(name).ok_or_else(|| {
        ProtocolError::invalid_request(format!(
            "key name {name:?} is not recognised by the virtual keyboard"
        ))
    })
}

fn validate_text(text: &str) -> Result<(), ProtocolError> {
    require_typeable_length(text)?;
    require_text_controls(text)
}

/// The compositor's currently active layout: the group index into the
/// keymap and, where the compositor names it, the layout's name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveLayout {
    pub index: u32,
    pub name: Option<String>,
}

/// Reads the active layout from the compositor; called before every
/// keyboard action.
pub type ActiveLayoutSource = Arc<dyn Fn() -> Result<ActiveLayout, ProtocolError> + Send + Sync>;

/// Why the keyboard route is unavailable for this session, in words Query
/// can disclose as the capability's limitation.
#[derive(Clone, Debug, PartialEq)]
pub struct KeyboardUnavailable {
    pub limitation: String,
    pub error: ProtocolError,
    /// A later compositor keymap can restore the route independently of
    /// whether retrying the action against the current keymap can help.
    pub recheck_keymap: bool,
}

impl fmt::Display for KeyboardUnavailable {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.limitation)
    }
}

/// Executes key, chord, and supported text actions through virtual keyboard v1.
pub struct VirtualKeyboardExecutor {
    endpoints: DesktopEndpoints,
    active_layout: ActiveLayoutSource,
    state: Mutex<Option<KeyboardState>>,
    /// What a device given up partway through the lease may have left held,
    /// kept for the end of the lease to report.
    left_held: Mutex<Option<String>>,
}

impl VirtualKeyboardExecutor {
    /// Connects, establishes the keymap, uploads it, and reads the active
    /// layout once, so support is advertised only for a keyboard that can
    /// type.
    pub fn initialise(
        endpoints: DesktopEndpoints,
        active_layout: ActiveLayoutSource,
    ) -> Result<Self, KeyboardUnavailable> {
        let state = KeyboardState::connect(&endpoints, &active_layout)?;
        Ok(Self {
            endpoints,
            active_layout,
            state: Mutex::new(Some(state)),
            left_held: Mutex::new(None),
        })
    }

    fn with_state<T>(
        &self,
        operation: impl FnOnce(&mut KeyboardState) -> Result<T, ActionExecutionFailure>,
    ) -> Result<T, ActionExecutionFailure> {
        let mut guard = self.state.lock().map_err(|_| {
            ActionExecutionFailure::not_executed(ProtocolError::backend_failure(
                "virtual-keyboard state lock is poisoned",
                false,
            ))
        })?;
        if guard.is_none() {
            let state = KeyboardState::connect(&self.endpoints, &self.active_layout)
                .map_err(|unavailable| ActionExecutionFailure::not_executed(unavailable.error))?;
            *guard = Some(state);
        }
        let result = operation(guard.as_mut().expect("keyboard state was initialised"));
        // A keyboard that failed is given up, and what it held with it. One
        // that was stopped, or whose text lost its window, still works: what
        // earlier actions hold stays held until the lease ends, whose
        // cleanup can report any failure to release it.
        if matches!(
            &result,
            Err(ActionExecutionFailure::Indeterminate { error, .. })
                if !matches!(error.code, ErrorCode::Cancelled | ErrorCode::FocusChanged)
        ) && let Some(state) = guard.take()
            && let Some(left) = state.let_go()
        {
            self.left_held().get_or_insert(left);
        }
        result
    }

    fn left_held(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.left_held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl VirtualKeyboardExecutor {
    /// Plans keys and checks the target on either side of the layout and
    /// keymap refresh. The final callback checks already observed state
    /// without waiting for another backend.
    ///
    /// Text goes out in bursts of a few characters, with no key down between
    /// them, for as long as the window the target check passed keeps the
    /// focus. Where it loses it, the failure says how much was sent. The
    /// bursts keep to a pace that an application can fall behind for some
    /// seconds and come through.
    pub fn execute_after_refresh(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
        prepare: impl FnOnce() -> Result<(), ActionExecutionFailure>,
        check_target: impl Fn() -> Result<(), ActionExecutionFailure>,
        confirm: impl FnOnce() -> Result<(), ActionExecutionFailure>,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        let refuse = ActionExecutionFailure::not_executed;
        let stopped = || check_cancellation(cancellation);
        let check_stopped = || stopped().map_err(refuse);
        check_stopped()?;
        self.with_state(|state| {
            check_stopped()?;
            state.refresh_keymap().map_err(refuse)?;
            check_stopped()?;
            let layout = active_group(&self.active_layout, &state.keymap).map_err(refuse)?;
            state.group = layout.index;
            let mut model = state.model.clone();
            model.set_group(layout.index);
            let prepared = KeyboardState::prepare(action, state.group_table(), stopped)
                .map_err(refuse)?;
            let plan = model.plan_bursts(prepared, stopped).map_err(refuse)?;
            check_stopped()?;
            prepare()?;
            check_stopped()?;
            check_target()?;
            check_stopped()?;
            let current = (self.active_layout)().map_err(ActionExecutionFailure::not_executed)?;
            check_stopped()?;
            let keymap_changed = state
                .refresh_keymap()
                .map_err(ActionExecutionFailure::not_executed)?;
            check_stopped()?;
            if keymap_changed || current != layout {
                return Err(ActionExecutionFailure::not_executed(
                    ProtocolError::backend_failure(
                        "the keyboard layout changed before key dispatch; retry on the current layout",
                        true,
                    ),
                ));
            }
            // Watched from before the check, so that a focus that moves as
            // the check is answered is seen to have moved. The watch ends
            // here however the action does, one that failed to begin too.
            let watched = if matches!(action, Action::Text { .. }) {
                state.device.watch_focus(&|| cancellation.is_cancelled())
            } else {
                Ok(true)
            };
            let outcome = watched
                .map_err(refuse)
                .and_then(|_| check_stopped())
                .and_then(|()| check_target())
                .and_then(|()| check_stopped())
                .and_then(|()| confirm())
                .and_then(|()| state.emit_plan(model, &plan, cancellation, KeyboardState::emit));
            state.device.stop_watching();
            outcome
        })?;
        Ok(ActionRoute::VirtualKeyboard.into())
    }
}

impl ActionExecutor for VirtualKeyboardExecutor {
    fn execute(
        &self,
        action: &Action,
        cancellation: &ExecutionToken,
    ) -> Result<ActionExecution, ActionExecutionFailure> {
        self.execute_after_refresh(action, cancellation, || Ok(()), || Ok(()), || Ok(()))
    }

    fn supports(&self, route: ActionRoute) -> bool {
        route == ActionRoute::VirtualKeyboard
    }

    fn release_all(&self) -> Option<String> {
        // A poisoned lock still holds the device, so recover the guard
        // rather than leave keys held. The keys are released explicitly,
        // not through Drop, so a release the compositor did not confirm is
        // reported rather than lost: it may still see those keys as down.
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let now = guard.take().and_then(KeyboardState::let_go);
        // A device that failed earlier in the lease left what it held to no
        // later release, whatever its replacement confirms.
        self.left_held().take().or(now)
    }
}

struct KeyboardState {
    device: Device,
    keymap: CompiledKeymap,
    group: u32,
    model: KeyboardModel,
    /// Set when the compositor changed to a keymap that could not be
    /// adopted: the tables no longer match the compositor, so every action
    /// is refused with this until a usable keymap arrives.
    stale: Option<ProtocolError>,
    pending_upload: Option<CompiledKeymap>,
    /// Whether keys were sent that the compositor has not been seen to have
    /// read. Their releases can be among them, so a keyboard whose model
    /// holds nothing may still have one down.
    unconfirmed: bool,
}

impl KeyboardState {
    fn connect(
        endpoints: &DesktopEndpoints,
        active_layout: &ActiveLayoutSource,
    ) -> Result<Self, KeyboardUnavailable> {
        let (device, compositor_keymap) =
            Device::connect(endpoints).map_err(|error| KeyboardUnavailable {
                limitation: format!("virtual keyboard is unavailable: {}", error.message),
                error,
                recheck_keymap: false,
            })?;
        Self::on_device(device, compositor_keymap, active_layout)
    }

    fn on_device(
        mut device: Device,
        compositor_keymap: Option<String>,
        active_layout: &ActiveLayoutSource,
    ) -> Result<Self, KeyboardUnavailable> {
        let keymap = match compositor_keymap {
            Some(text) => {
                compile_compositor_keymap(&text).map_err(|error| KeyboardUnavailable {
                    limitation: error.message.clone(),
                    error,
                    recheck_keymap: true,
                })?
            }
            None => xkb_environment_keymap()?,
        };
        device
            .upload_keymap(&keymap.text)
            .map_err(|error| KeyboardUnavailable {
                limitation: format!("virtual keyboard is unavailable: {}", error.message),
                error,
                recheck_keymap: false,
            })?;
        let group = active_group(active_layout, &keymap).map_err(|error| KeyboardUnavailable {
            limitation: error.message.clone(),
            error,
            recheck_keymap: false,
        })?;
        let model = KeyboardModel::new(
            keymap.modifiers_by_keycode.clone(),
            keymap.locking_modifiers_by_keycode.clone(),
            group.index,
        );
        Ok(Self {
            device,
            keymap,
            group: group.index,
            model,
            stale: None,
            pending_upload: None,
            unconfirmed: false,
        })
    }

    /// Adopts a replacement keymap, returning whether it changed.
    fn refresh_keymap(&mut self) -> Result<bool, ProtocolError> {
        self.refresh_keymap_with(Device::upload_keymap)
    }

    fn refresh_keymap_with(
        &mut self,
        upload: impl FnOnce(&mut Device, &str) -> Result<(), ProtocolError>,
    ) -> Result<bool, ProtocolError> {
        if let Some(event) = self.device.poll_keymap()? {
            // An upload that failed to flush may still have queued a map
            // on the virtual device. Confirm the next map with an upload,
            // even if it matches the last acknowledged one.
            let needs_upload = self.pending_upload.take().is_some() || self.stale.is_some();
            match event.and_then(|text| {
                if !needs_upload
                    && text.trim_end_matches('\0') == self.keymap.text.trim_end_matches('\0')
                {
                    Ok(None)
                } else {
                    compile_compositor_keymap(&text).map(Some)
                }
            }) {
                Ok(keymap) => {
                    self.pending_upload = keymap;
                    self.stale = None;
                }
                Err(error) => {
                    self.stale = Some(error.clone());
                    return Err(error);
                }
            }
        }
        if let Some(keymap) = self.pending_upload.take() {
            // Release held keys using the tables that recorded them.
            let released = self.release_held();
            if let Err(error) = upload(&mut self.device, &keymap.text) {
                self.pending_upload = Some(keymap);
                return Err(error);
            }
            self.model = KeyboardModel::new(
                keymap.modifiers_by_keycode.clone(),
                keymap.locking_modifiers_by_keycode.clone(),
                self.group,
            );
            self.keymap = keymap;
            self.stale = None;
            released?;
            return Ok(true);
        }
        if let Some(error) = &self.stale {
            return Err(error.clone());
        }
        Ok(false)
    }

    fn group_table(&self) -> &GroupTable {
        self.keymap
            .group(self.group)
            .expect("refresh keeps the group inside the keymap")
    }

    fn emit_plan(
        &mut self,
        model: KeyboardModel,
        plan: &Plan,
        cancellation: &ExecutionToken,
        mut emit: impl FnMut(&Self, KeyboardTransition),
    ) -> Result<(), ActionExecutionFailure> {
        let Plan {
            transitions,
            bursts,
            ends_a_line,
        } = plan;
        let watching = self.device.watching();
        let stopped = || cancellation.is_cancelled();
        let mut sent = 0;
        let mut typed = 0;
        // The characters typed as the window was last seen to have the focus.
        let mut in_place = 0;
        let mut pending = bursts.iter();
        let mut burst_sent = None::<Instant>;
        let outcome = loop {
            let burst = pending.next();
            // Nor is there anything to look after where no character was typed.
            if burst.is_none() && (!watching || *ends_a_line || typed == 0) {
                break self.device.settle(&stopped);
            }
            if let (Some(sent_at), Some(_)) = (burst_sent, burst) {
                std::thread::sleep(self.device.burst_interval.saturating_sub(sent_at.elapsed()));
            }
            if sent > 0 || watching {
                match self.device.catch_up_with_focus(&stopped) {
                    Ok(true) => {}
                    ended => break ended,
                }
                if !self.device.focus_kept() {
                    let total = bursts.last().map_or(0, |last| last.characters);
                    break Err(focus_lost(in_place, typed, total));
                }
                in_place = typed;
            }
            let Some(burst) = burst else {
                break Ok(true);
            };
            let events = &transitions[sent..burst.end];
            let queued = emit_until_cancelled(events, cancellation, |event| emit(self, event));
            sent += queued.err().unwrap_or(events.len());
            typed = burst.characters;
            burst_sent = Some(Instant::now());
            self.unconfirmed |= sent > 0;
            if queued.is_err() {
                break Ok(false);
            }
        };
        if sent == 0 {
            match outcome {
                Ok(true) => {}
                Ok(false) => return Err(ActionExecutionFailure::not_executed(cancelled())),
                Err(error) if error.code == ErrorCode::FocusChanged => {
                    return Err(ActionExecutionFailure::not_executed(error));
                }
                Err(_) => {
                    return Err(ActionExecutionFailure::not_executed(
                        ProtocolError::backend_failure(
                            "the compositor stopped answering before the text was typed; no key was sent",
                            true,
                        ),
                    ));
                }
            }
        }
        if sent == transitions.len() {
            self.model = model;
        } else {
            // The queued prefix may have been delivered, so it is recorded
            // for the release that follows.
            for &transition in &transitions[..sent] {
                self.model.record_emitted(transition);
            }
        }
        let error = match outcome {
            Ok(true) => return Ok(()),
            Ok(false) => ProtocolError::cancelled(
                "the action batch was cancelled during virtual-keyboard dispatch",
            ),
            Err(error) => error,
        };
        Err(ActionExecutionFailure::indeterminate(
            ActionRoute::VirtualKeyboard,
            error,
        ))
    }

    /// Resolves an action's keys on `table`, the active layout's, looking
    /// for a Stop at each key and character as it goes.
    fn prepare(
        action: &Action,
        table: &GroupTable,
        mut check_stopped: impl FnMut() -> Result<(), ProtocolError>,
    ) -> Result<PreparedKeyboardAction, ProtocolError> {
        let mut resolve = |key: &str| {
            check_stopped()?;
            Self::resolve_key(key, table)
        };
        match action {
            Action::Key { key, state } => Ok(PreparedKeyboardAction::Key {
                keycode: resolve(key)?,
                state: *state,
            }),
            Action::KeyChord { keys } => {
                require_chord_keys(keys)?;
                Ok(PreparedKeyboardAction::Chord(
                    keys.iter()
                        .map(|key| resolve(key))
                        .collect::<Result<Vec<_>, _>>()?,
                ))
            }
            Action::Text { text, route } => {
                if !matches!(route, TextRoutePreference::VirtualKeyboard) {
                    return Err(ProtocolError::unsupported_capability(format!(
                        "requested text route {route:?} is not initialised"
                    )));
                }
                let sequences = Self::resolve_text(text, table, check_stopped)?;
                Ok(if text.ends_with(['\n', '\r']) {
                    PreparedKeyboardAction::Line(sequences)
                } else {
                    PreparedKeyboardAction::Text(sequences)
                })
            }
            _ => Err(ProtocolError::unsupported_capability(
                "this action has no virtual-keyboard route",
            )),
        }
    }

    fn resolve_key(name: &str, table: &GroupTable) -> Result<u32, ProtocolError> {
        let keysym = require_named_keysym(name)?;
        table
            .named_keycodes
            .get(&keysym.raw())
            .copied()
            .ok_or_else(|| {
                ProtocolError::unsupported_capability(format!(
                    "key {name:?} is absent from the active keyboard layout {:?}",
                    table.name
                ))
            })
    }

    fn resolve_text(
        text: &str,
        table: &GroupTable,
        mut check_stopped: impl FnMut() -> Result<(), ProtocolError>,
    ) -> Result<Vec<KeySequence>, ProtocolError> {
        validate_text(text)?;
        let mut characters = text.chars().peekable();
        let mut sequences = Vec::with_capacity(text.chars().count());
        while let Some(mut character) = characters.next() {
            check_stopped()?;
            if character == '\r' && characters.peek() == Some(&'\n') {
                characters.next();
                character = '\n';
            }
            sequences.push(table.sequences.get(&text_keysym(character).raw()).cloned().ok_or_else(|| {
                ProtocolError::unsupported_capability(format!(
                    "character {character:?} cannot be typed exactly on the active keyboard layout {:?}",
                    table.name
                ))
            })?);
        }
        Ok(sequences)
    }

    fn emit(&self, transition: KeyboardTransition) {
        match transition {
            KeyboardTransition::Key { keycode, state } => {
                self.device.key(keycode, state == InputState::Pressed);
            }
            KeyboardTransition::Modifiers {
                depressed,
                latched,
                locked,
                group,
            } => self.device.modifiers(depressed, latched, locked, group),
        }
    }
}

impl KeyboardState {
    /// Releases every key the model records as held and clears modifier
    /// and lock state on the compositor. The model forgets the keys as
    /// their releases are planned, so the error names a flush that did not
    /// complete: the compositor may still hold what was released.
    fn release_held(&mut self) -> Result<(), ProtocolError> {
        self.queue_release();
        self.device.flush_release()
    }

    /// Lets go of the keyboard: releases what it holds and waits for the
    /// compositor to have read that and every key sent before it. Returns
    /// why a key may still be down where it was not seen to.
    fn let_go(mut self) -> Option<String> {
        self.queue_release();
        if !self.unconfirmed {
            return None;
        }
        self.device.confirm().err().map(|error| {
            format!(
                "virtual-keyboard release did not complete, so keys may still be held: {}",
                error.message
            )
        })
    }

    /// Queues the releases [`Self::release_held`] and [`Self::let_go`] send.
    fn queue_release(&mut self) {
        for keycode in self.model.held_keys() {
            let transitions = self
                .model
                .plan(
                    PreparedKeyboardAction::Key {
                        keycode,
                        state: InputState::Released,
                    },
                    || Ok(()),
                )
                .expect("a key release never needs text modifiers");
            for transition in transitions {
                self.emit(transition);
            }
            self.unconfirmed = true;
        }
        if let Some(transition) = self.model.clear_modifier_state() {
            self.emit(transition);
            self.unconfirmed = true;
        }
    }
}

impl Drop for KeyboardState {
    /// Best effort only: a caller that needs to know whether the release
    /// reached the compositor calls `release_held` before dropping.
    fn drop(&mut self) {
        let _ = self.release_held();
    }
}

fn compile_compositor_keymap(text: &str) -> Result<CompiledKeymap, ProtocolError> {
    CompiledKeymap::compile(text).map_err(|error| {
        ProtocolError::unsupported_capability(format!(
            "the compositor's keymap cannot be used: {error}"
        ))
    })
}

/// The keymap the operator's XKB configuration compiles to, taken only when
/// `XKB_DEFAULT_LAYOUT` is set explicitly; an unset environment is an
/// unsupported report, not a default layout.
fn xkb_environment_keymap() -> Result<CompiledKeymap, KeyboardUnavailable> {
    let layout = env::var("XKB_DEFAULT_LAYOUT")
        .ok()
        .filter(|value| !value.is_empty());
    let Some(layout) = layout else {
        return Err(unsupported_layout(
            "the compositor reported no keyboard keymap and XKB_DEFAULT_LAYOUT is not set",
        ));
    };
    CompiledKeymap::from_names("", "", "", "", None).map_err(|error| match error {
        KeymapError::Uncompilable => unsupported_layout(format!(
            "xkbcommon cannot compile the XKB_DEFAULT_* configuration (layout {layout:?})"
        )),
        other => unsupported_layout(format!(
            "the XKB_DEFAULT_* configuration (layout {layout:?}) cannot be used: {other}"
        )),
    })
}

/// The compositor's active group, checked against the keymap it must index.
/// A later action can succeed once the active layout and available keymap
/// agree. The current map may come from the compositor or XKB settings.
fn active_group(
    active_layout: &ActiveLayoutSource,
    keymap: &CompiledKeymap,
) -> Result<ActiveLayout, ProtocolError> {
    let active = active_layout()?;
    let groups = keymap.groups.len();
    if (active.index as usize) < groups {
        return Ok(active);
    }
    Err(ProtocolError::backend_failure(
        format!(
            "the active keyboard layout (index {}{}) is outside the {groups} layout(s) of the keymap in use; retry once the active layout and the available keymap agree",
            active.index,
            active
                .name
                .as_deref()
                .map(|name| format!(", {name:?}"))
                .unwrap_or_default()
        ),
        true,
    ))
}

fn unsupported_layout(limitation: impl Into<String>) -> KeyboardUnavailable {
    let limitation = limitation.into();
    KeyboardUnavailable {
        error: ProtocolError::unsupported_capability(limitation.clone()),
        recheck_keymap: false,
        limitation,
    }
}

/// The failure of text whose window had the focus after `in_place` of its
/// `total` characters and had lost it after `typed` of them.
fn focus_lost(in_place: usize, typed: usize, total: usize) -> ProtocolError {
    if typed == 0 {
        return ProtocolError::focus_changed(
            "focus left the window before any of the text was typed",
        );
    }
    ProtocolError {
        // The text sent again would enter its start twice.
        retryable: false,
        ..ProtocolError::focus_changed(format!(
            "focus left the window while the text was being typed; {typed} of its {total} characters were sent and no more will be, and the last {} of those may have gone to another window",
            typed - in_place
        ))
    }
}

/// Returns the number of transitions already queued if cancellation intervened.
fn emit_until_cancelled(
    transitions: &[KeyboardTransition],
    cancellation: &ExecutionToken,
    mut emit: impl FnMut(KeyboardTransition),
) -> Result<(), usize> {
    for (sent, &transition) in transitions.iter().enumerate() {
        if cancellation.is_cancelled() {
            return Err(sent);
        }
        emit(transition);
    }
    if cancellation.is_cancelled() {
        return Err(transitions.len());
    }
    Ok(())
}

fn check_cancellation(cancellation: &ExecutionToken) -> Result<(), ProtocolError> {
    if cancellation.is_cancelled() {
        return Err(cancelled());
    }
    Ok(())
}

fn cancelled() -> ProtocolError {
    ProtocolError::cancelled("the action batch was cancelled before virtual-keyboard dispatch")
}

#[cfg(test)]
mod active_group_tests {
    use std::sync::Arc;

    use waldo_protocol::ErrorCode;

    use super::{ActiveLayout, active_group, keymap::tests::keymap};

    #[test]
    fn an_uncompilable_compositor_keymap_is_unsupported() {
        let error = super::compile_compositor_keymap("invalid keymap")
            .err()
            .unwrap();
        assert_eq!(error.code, waldo_protocol::ErrorCode::UnsupportedCapability);
        assert!(!error.retryable);
    }

    #[test]
    fn a_layout_outside_the_keymap_is_refused_as_retryable() {
        let keymap = keymap("us,de");
        let layout = |index| -> super::ActiveLayoutSource {
            Arc::new(move || {
                Ok(ActiveLayout {
                    index,
                    name: Some("Imaginary".into()),
                })
            })
        };

        assert_eq!(active_group(&layout(1), &keymap).unwrap().index, 1);
        let refused = active_group(&layout(2), &keymap).unwrap_err();
        assert_eq!(refused.code, ErrorCode::BackendFailure);
        assert!(refused.retryable);
        assert!(refused.message.contains("Imaginary"), "{}", refused.message);
    }
}

#[cfg(test)]
mod text_limit_tests {
    use super::{MAX_TEXT_CHARACTERS, require_text_controls, require_typeable_length};

    #[test]
    fn destructive_text_controls_are_invalid_requests_naming_the_codepoint() {
        let keymap = super::CompiledKeymap::from_names("evdev", "pc105", "us", "", None).unwrap();
        for character in ['\u{8}', '\u{1b}', '\u{7f}', '\u{85}'] {
            let text = format!("a{character}");
            let error =
                super::KeyboardState::resolve_text(&text, keymap.group(0).unwrap(), || Ok(()))
                    .unwrap_err();
            assert_eq!(error.code, waldo_protocol::ErrorCode::InvalidRequest);
            assert!(
                error
                    .message
                    .contains(&format!("U+{:04X}", u32::from(character))),
                "{}",
                error.message
            );
        }
    }

    #[test]
    fn text_line_breaks_tabs_and_printable_unicode_remain_allowed() {
        assert!(require_text_controls("éλ\n\r\t").is_ok());
    }

    #[test]
    fn text_beyond_the_character_limit_is_refused_before_planning() {
        assert!(require_typeable_length(&"é".repeat(MAX_TEXT_CHARACTERS)).is_ok());
        let error = require_typeable_length(&"é".repeat(MAX_TEXT_CHARACTERS + 1)).unwrap_err();
        assert_eq!(error.code, waldo_protocol::ErrorCode::InvalidRequest);
        assert!(error.message.contains("clipboard"));
    }
}

#[cfg(test)]
mod preparation_tests {
    use std::time::Duration;

    use waldo_protocol::{Action, ErrorCode, InputState, TextRoutePreference};

    use super::{KeyboardState, check_cancellation, keymap::tests::keymap};

    #[test]
    fn a_stop_is_looked_for_at_each_key_and_character_as_an_action_is_prepared() {
        let keymap = keymap("gb");
        let table = keymap.group(0).unwrap();
        for (action, items) in [
            (
                Action::Key {
                    key: "a".into(),
                    state: InputState::Pressed,
                },
                1,
            ),
            (
                Action::KeyChord {
                    keys: vec!["ctrl".into(), "a".into(), "b".into()],
                },
                3,
            ),
            (
                Action::Text {
                    text: "abc".into(),
                    route: TextRoutePreference::VirtualKeyboard,
                },
                3,
            ),
        ] {
            for stop_at in 1..=items {
                let mut controller = waldo_controller::Controller::new(Duration::from_secs(30));
                let connection = controller.connect();
                let authority = controller
                    .begin_execution(controller.live_desktop(), connection, Duration::ZERO)
                    .unwrap();
                let stop = authority.cancellation();
                let mut checked = 0;
                let refused = KeyboardState::prepare(&action, table, || {
                    checked += 1;
                    if checked == stop_at {
                        stop.cancel();
                    }
                    check_cancellation(stop)
                })
                .err()
                .unwrap_or_else(|| panic!("{action:?} was prepared after a Stop"));
                assert_eq!(refused.code, ErrorCode::Cancelled, "{action:?}");
                assert_eq!(checked, stop_at);
            }
        }
    }
}

#[cfg(test)]
mod recorded_dispatch_tests {
    use std::{
        cell::{Cell, RefCell},
        sync::{
            Arc,
            atomic::{AtomicU32, Ordering},
            mpsc,
        },
        time::{Duration, Instant},
    };

    use waldo_action::{ActionExecutionFailure, ActionExecutor};
    use waldo_controller::{Controller, ExecutionToken};
    use waldo_protocol::{Action, ErrorCode, InputState, ProtocolError, TextRoutePreference};

    use crate::scripted::{NO_KEYMAP, ScriptedKeyboard, SentInput, XKB_V1};
    use crate::{ActiveLayout, keymap::CompiledKeymap};

    fn keys(sent: &[SentInput]) -> Vec<(u32, bool)> {
        sent.iter()
            .filter_map(|input| match *input {
                SentInput::Key { keycode, pressed } => Some((keycode, pressed)),
                SentInput::Modifiers { .. } => None,
            })
            .collect()
    }

    fn token(controller: &mut Controller) -> ExecutionToken {
        let connection = controller.connect();
        controller
            .begin_execution(controller.live_desktop(), connection, Duration::ZERO)
            .unwrap()
            .cancellation()
            .clone()
    }

    fn chord() -> Action {
        Action::KeyChord {
            keys: vec!["ctrl".into(), "a".into()],
        }
    }

    #[test]
    fn an_action_through_the_entry_point_reaches_the_compositor() {
        let keyboard = ScriptedKeyboard::start("us");
        let (ctrl, a) = (keyboard.keycode("ctrl"), keyboard.keycode("a"));
        let mut controller = Controller::new(Duration::from_secs(30));
        keyboard
            .executor()
            .execute(&chord(), &token(&mut controller))
            .unwrap();
        assert_eq!(
            keys(&keyboard.finish()),
            vec![(ctrl, true), (a, true), (a, false), (ctrl, false)]
        );
    }

    fn key(keycode: u32, pressed: bool) -> SentInput {
        SentInput::Key { keycode, pressed }
    }

    fn modifiers(depressed: u32, group: u32) -> SentInput {
        SentInput::Modifiers {
            depressed,
            latched: 0,
            locked: 0,
            group,
        }
    }

    #[test]
    fn shifted_text_reuses_one_shift_press_and_release_on_the_wire() {
        let keyboard = ScriptedKeyboard::start("us");
        let (shift, a, b) = (
            keyboard.keycode("shift"),
            keyboard.keycode("a"),
            keyboard.keycode("b"),
        );
        let text = Action::Text {
            text: "AAB".into(),
            route: TextRoutePreference::VirtualKeyboard,
        };
        let mut controller = Controller::new(Duration::from_secs(30));
        keyboard
            .executor()
            .execute(&text, &token(&mut controller))
            .unwrap();
        let shift_mask = 1
            << xkbcommon::xkb::Keymap::new_from_names(
                &xkbcommon::xkb::Context::new(xkbcommon::xkb::CONTEXT_NO_ENVIRONMENT_NAMES),
                "evdev",
                "pc105",
                "us",
                "",
                None,
                xkbcommon::xkb::COMPILE_NO_FLAGS,
            )
            .unwrap()
            .mod_get_index("Shift");
        keyboard.expect_sent(&[
            modifiers(0, 0),
            key(shift, true),
            modifiers(shift_mask, 0),
            key(a, true),
            key(a, false),
            key(a, true),
            key(a, false),
            key(b, true),
            key(b, false),
            key(shift, false),
            modifiers(0, 0),
        ]);
        assert_eq!(keyboard.checkpoint().len(), 11);
    }

    #[test]
    fn a_stop_during_shifted_text_leaves_only_the_delivered_prefix_for_cleanup() {
        let keyboard = ScriptedKeyboard::start("us");
        let (shift, a, b) = (
            keyboard.keycode("shift"),
            keyboard.keycode("a"),
            keyboard.keycode("b"),
        );
        let executor = keyboard.executor();
        let mut controller = Controller::new(Duration::from_secs(30));
        let stop = token(&mut controller);
        executor
            .with_state(|state| {
                let stop = stop.clone();
                state.device.on_key = Some(Box::new(move |key, pressed| {
                    if key == a && !pressed {
                        stop.cancel();
                    }
                }));
                Ok(())
            })
            .unwrap();
        let text = Action::Text {
            text: "AB".into(),
            route: TextRoutePreference::VirtualKeyboard,
        };
        let interrupted = executor.execute(&text, &stop).unwrap_err();
        assert!(matches!(
            interrupted,
            ActionExecutionFailure::Indeterminate { error, .. } if error.code == ErrorCode::Cancelled
        ));
        let prefix = keyboard.checkpoint();
        assert_eq!(keys(&prefix), [(shift, true), (a, true), (a, false)]);
        assert_eq!(executor.release_all(), None);
        let sent = keyboard.finish();
        assert_eq!(sent[..prefix.len()], prefix);
        assert_eq!(
            keys(&sent[prefix.len()..]),
            [(shift, false)],
            "the later key {b} must stay up"
        );
        assert!(matches!(
            sent.last(),
            Some(SentInput::Modifiers { depressed: 0, .. })
        ));
    }

    #[test]
    fn switching_between_valid_layouts_refuses_and_replans_on_retry() {
        let layout = Arc::new(AtomicU32::new(0));
        let keyboard = ScriptedKeyboard::with_layout_source(
            "us,de",
            Arc::new({
                let layout = Arc::clone(&layout);
                move || {
                    Ok(ActiveLayout {
                        index: layout.load(Ordering::Relaxed),
                        name: None,
                    })
                }
            }),
        );
        // The German layout types z on the key that types y on US.
        let german_z = keyboard.keycode("y");
        let text = Action::Text {
            text: "z".into(),
            route: TextRoutePreference::VirtualKeyboard,
        };
        let executor = keyboard.executor();
        let mut controller = Controller::new(Duration::from_secs(30));
        let stop = token(&mut controller);
        let checks = Cell::new(0);
        let refusal = executor
            .execute_after_refresh(
                &text,
                &stop,
                || Ok(()),
                || {
                    checks.set(checks.get() + 1);
                    layout.store(1, Ordering::Relaxed);
                    Ok(())
                },
                || panic!("a layout change must refuse before final confirmation"),
            )
            .unwrap_err();
        assert!(
            matches!(
                &refusal,
                ActionExecutionFailure::NotExecuted { error }
                    if error.retryable && error.message.contains("layout changed")
            ),
            "{refusal:?}"
        );
        assert_eq!(checks.get(), 1);
        assert!(keyboard.checkpoint().is_empty());

        executor.execute(&text, &stop).unwrap();
        let expected = [modifiers(0, 1), key(german_z, true), key(german_z, false)];
        keyboard.expect_sent(&expected);
        assert_eq!(keyboard.checkpoint(), expected);
    }

    #[test]
    fn stop_during_the_post_refresh_target_check_prevents_confirmation_and_input() {
        let layout_reads = Arc::new(AtomicU32::new(0));
        let keyboard = ScriptedKeyboard::with_layout_source(
            "us",
            Arc::new({
                let layout_reads = Arc::clone(&layout_reads);
                move || {
                    layout_reads.fetch_add(1, Ordering::Relaxed);
                    Ok(ActiveLayout {
                        index: 0,
                        name: None,
                    })
                }
            }),
        );
        // Set-up read the layout once.
        layout_reads.store(0, Ordering::Relaxed);
        let mut controller = Controller::new(Duration::from_secs(30));
        let stop = token(&mut controller);
        let checks = Cell::new(0);
        let refusal = keyboard
            .executor()
            .execute_after_refresh(
                &chord(),
                &stop,
                || {
                    assert_eq!(layout_reads.load(Ordering::Relaxed), 1);
                    Ok(())
                },
                || {
                    let check = checks.get() + 1;
                    checks.set(check);
                    assert_eq!(layout_reads.load(Ordering::Relaxed), check);
                    if check == 2 {
                        stop.cancel();
                    }
                    Ok(())
                },
                || panic!("a Stop during the second check must prevent confirmation"),
            )
            .unwrap_err();
        assert_eq!(checks.get(), 2);
        assert!(matches!(
            refusal,
            ActionExecutionFailure::NotExecuted { error } if error.code == ErrorCode::Cancelled
        ));
        assert!(keyboard.checkpoint().is_empty());
    }

    #[test]
    fn a_keymap_refresh_failure_prevents_the_second_target_check() {
        let mut keyboard = ScriptedKeyboard::start("us");
        let executor = keyboard.executor();
        let report_keymap = RefCell::new(|| keyboard.report_keymap(XKB_V1, "invalid keymap"));
        let mut controller = Controller::new(Duration::from_secs(30));
        let checked = Cell::new(false);
        let refusal = executor
            .execute_after_refresh(
                &chord(),
                &token(&mut controller),
                || Ok(()),
                || {
                    assert!(
                        !checked.replace(true),
                        "target checked again before the refresh"
                    );
                    report_keymap.borrow_mut()();
                    Ok(())
                },
                || panic!("the keymap refresh refused the action"),
            )
            .unwrap_err();
        assert!(checked.get());
        assert!(matches!(
            refusal,
            ActionExecutionFailure::NotExecuted { error }
                if error.code == ErrorCode::UnsupportedCapability
        ));
        assert!(keyboard.checkpoint().is_empty());
    }

    #[test]
    fn a_keymap_the_seat_reports_before_dispatch_refuses_the_action_and_is_adopted() {
        let mut keyboard = ScriptedKeyboard::start("us");
        let replacement = CompiledKeymap::from_names("evdev", "pc105", "de", "", None)
            .unwrap()
            .text;
        // The German layout types z on the key that types y on US.
        let german_z = keyboard.keycode("y");
        let text = Action::Text {
            text: "z".into(),
            route: TextRoutePreference::VirtualKeyboard,
        };
        let executor = keyboard.executor();
        let mut controller = Controller::new(Duration::from_secs(30));
        let stop = token(&mut controller);
        let report_keymap = RefCell::new(|| keyboard.report_keymap(XKB_V1, &replacement));
        let refusal = executor
            .execute_after_refresh(
                &text,
                &stop,
                || Ok(()),
                || {
                    report_keymap.borrow_mut()();
                    Ok(())
                },
                || panic!("a late keymap must refuse before final confirmation"),
            )
            .unwrap_err();
        assert!(
            matches!(
                &refusal,
                ActionExecutionFailure::NotExecuted { error }
                    if error.retryable && error.message.contains("changed before key dispatch")
            ),
            "{refusal:?}"
        );
        assert!(keyboard.checkpoint().is_empty());

        executor.execute(&text, &stop).unwrap();
        assert_eq!(
            keys(&keyboard.checkpoint()),
            [(german_z, true), (german_z, false)]
        );
    }

    #[test]
    fn a_reported_keymap_is_taken_up_once_and_a_failed_one_is_recovered_from() {
        let mut keyboard = ScriptedKeyboard::start("us");
        let executor = keyboard.executor();
        let compile = |layouts| {
            CompiledKeymap::from_names("evdev", "pc105", layouts, "", None)
                .unwrap()
                .text
        };
        let (original, replacement) = (compile("us"), compile("de"));
        let refresh = || {
            let mut refreshed = None;
            executor
                .with_state(|state| {
                    refreshed = Some((state.refresh_keymap(), state.keymap.text.clone()));
                    Ok(())
                })
                .unwrap();
            refreshed.unwrap()
        };

        keyboard.report_keymap(XKB_V1, &original);
        assert_eq!(refresh(), (Ok(false), original.clone()));
        keyboard.report_keymap(NO_KEYMAP, "");
        assert_eq!(refresh(), (Ok(false), original.clone()));
        keyboard.report_keymap(XKB_V1, &replacement);
        assert_eq!(refresh(), (Ok(true), replacement.clone()));
        assert_eq!(refresh(), (Ok(false), replacement.clone()));

        // One that cannot be used refuses every action until another comes.
        keyboard.report_keymap(XKB_V1, "invalid keymap");
        for _ in 0..2 {
            assert_eq!(
                refresh().0.unwrap_err().code,
                ErrorCode::UnsupportedCapability
            );
        }

        // An upload that failed is made again without another report.
        keyboard.report_keymap(XKB_V1, &original);
        executor
            .with_state(|state| {
                let error = state
                    .refresh_keymap_with(|_, _| {
                        Err(ProtocolError::backend_failure(
                            "injected memory file failure",
                            true,
                        ))
                    })
                    .unwrap_err();
                assert!(error.retryable);
                assert_eq!(state.keymap.text, replacement);
                Ok(())
            })
            .unwrap();
        assert_eq!(refresh(), (Ok(true), original.clone()));
        assert_eq!(refresh(), (Ok(false), original));
    }

    #[test]
    fn refusal_at_the_second_target_check_prevents_confirmation_and_input() {
        let keyboard = ScriptedKeyboard::start("us");
        let mut controller = Controller::new(Duration::from_secs(30));
        let failure = ProtocolError::focus_changed("the target moved during refresh");
        let checked = Cell::new(false);
        let refusal = keyboard
            .executor()
            .execute_after_refresh(
                &chord(),
                &token(&mut controller),
                || Ok(()),
                || {
                    if checked.replace(true) {
                        Err(ActionExecutionFailure::not_executed(failure.clone()))
                    } else {
                        Ok(())
                    }
                },
                || panic!("the second target check refused the action"),
            )
            .unwrap_err();
        assert!(
            matches!(refusal, ActionExecutionFailure::NotExecuted { error } if error == failure)
        );
        assert!(keyboard.checkpoint().is_empty());
    }

    #[test]
    fn a_final_confirmation_refusal_sends_no_input() {
        let keyboard = ScriptedKeyboard::start("us");
        let mut controller = Controller::new(Duration::from_secs(30));
        let failure = ProtocolError::focus_changed("the final check refused dispatch");
        let refusal = keyboard
            .executor()
            .execute_after_refresh(
                &chord(),
                &token(&mut controller),
                || Ok(()),
                || Ok(()),
                || Err(ActionExecutionFailure::not_executed(failure.clone())),
            )
            .unwrap_err();
        assert_eq!(refusal.error(), &failure);
        assert!(keyboard.checkpoint().is_empty());
    }

    #[test]
    fn a_release_is_reported_done_only_once_the_compositor_has_read_it() {
        for answers in [true, false] {
            let keyboard = ScriptedKeyboard::start("us");
            let shift = keyboard.keycode("shift");
            let executor = keyboard.executor();
            let mut controller = Controller::new(Duration::from_secs(30));
            executor
                .execute(
                    &Action::Key {
                        key: "shift".into(),
                        state: InputState::Pressed,
                    },
                    &token(&mut controller),
                )
                .unwrap();
            if !answers {
                keyboard.stop_answering();
            }
            let limitation = executor.release_all();
            if answers {
                assert_eq!(limitation, None);
            } else {
                let limitation = limitation.expect("an unread release was reported done");
                assert!(
                    limitation.contains("keys may still be held")
                        && limitation.contains("deadline elapsed"),
                    "{limitation}"
                );
            }
            drop(executor);
            assert_eq!(keys(&keyboard.finish()), [(shift, true), (shift, false)]);
        }
    }

    #[test]
    fn a_keyboard_that_holds_nothing_is_let_go_without_waiting_on_the_compositor() {
        let keyboard = ScriptedKeyboard::start("us");
        keyboard.stop_answering();
        assert_eq!(keyboard.executor().release_all(), None);
        assert!(keyboard.finish().is_empty());
    }

    fn typed(text: &str) -> Action {
        Action::Text {
            text: text.into(),
            route: TextRoutePreference::VirtualKeyboard,
        }
    }

    /// Runs `after` once the keyboard has queued `count` key events.
    fn once_queued(keyboard: &ScriptedKeyboard, count: usize, after: impl Fn() + Send + 'static) {
        let queued = AtomicU32::new(0);
        keyboard
            .executor()
            .with_state(|state| {
                state.device.on_key = Some(Box::new(move |_, _| {
                    if queued.fetch_add(1, Ordering::Relaxed) as usize + 1 == count {
                        after();
                    }
                }));
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn long_text_waits_for_a_compositor_that_falls_behind_and_arrives_whole() {
        let keyboard = ScriptedKeyboard::start("us");
        let (a, b) = (keyboard.keycode("a"), keyboard.keycode("b"));
        let text = "ab".repeat(10_000);
        keyboard
            .executor()
            .with_state(|state| {
                state.device.burst_interval = Duration::ZERO;
                Ok(())
            })
            .unwrap();
        let mut controller = Controller::new(Duration::from_secs(30));
        let stop = token(&mut controller);
        let (queued, burst_queued) = mpsc::channel();
        let reads = keyboard.reading_switch();
        // The first burst is seven letters.
        once_queued(&keyboard, 14, {
            let reads = keyboard.reading_switch();
            move || {
                reads(false);
                queued.send(()).unwrap();
            }
        });
        std::thread::scope(|scope| {
            let executor = keyboard.executor();
            let (stop, text) = (&stop, typed(&text));
            let typing = scope.spawn(move || executor.execute(&text, stop));
            burst_queued.recv().unwrap();
            std::thread::sleep(Duration::from_millis(200));
            assert!(!typing.is_finished(), "the keyboard outran the compositor");
            reads(true);
            typing.join().unwrap().unwrap();
        });
        let expected = [(a, true), (a, false), (b, true), (b, false)];
        let sent = keys(&keyboard.checkpoint());
        assert_eq!(sent.len(), 40_000);
        assert!(sent.chunks(4).all(|pair| pair == expected));
    }

    #[test]
    fn long_text_goes_out_no_faster_than_its_pace() {
        let keyboard = ScriptedKeyboard::start("us");
        let mut controller = Controller::new(Duration::from_secs(30));
        let began = Instant::now();
        keyboard
            .executor()
            .execute(&typed(&"a".repeat(800)), &token(&mut controller))
            .unwrap();
        // The layout is announced in the first burst, so there are 101.
        assert!(began.elapsed() >= crate::wayland::BURST_INTERVAL * 100);
        assert_eq!(keys(&keyboard.finish()).len(), 1_600);
    }

    #[test]
    fn text_stops_where_its_window_loses_the_focus_and_says_how_much_went() {
        // Each lower-case letter is two events, and the layout is announced
        // before the first, so 7 fit the first burst and 8 the others.
        for (moves_at, sent, doubtful) in [(1, 7, 7), (17, 23, 8), (200, 200, 1)] {
            let keyboard = ScriptedKeyboard::start("us");
            let mut controller = Controller::new(Duration::from_secs(30));
            once_queued(&keyboard, moves_at * 2, keyboard.focus_switch());
            let failure = keyboard
                .executor()
                .execute(&typed(&"a".repeat(200)), &token(&mut controller))
                .unwrap_err();
            let ActionExecutionFailure::Indeterminate { error, .. } = failure else {
                panic!("part of the text was sent: {failure:?}");
            };
            assert_eq!(error.code, ErrorCode::FocusChanged);
            assert!(!error.retryable, "a retry would enter the start twice");
            assert_eq!(
                error.message,
                format!(
                    "focus left the window while the text was being typed; {sent} of its 200 characters were sent and no more will be, and the last {doubtful} of those may have gone to another window"
                )
            );
            assert_eq!(keyboard.executor().release_all(), None);
            let sent_keys = keys(&keyboard.finish());
            assert_eq!(sent_keys.len(), sent * 2);
            assert!(!sent_keys.last().unwrap().1, "the last key was left down");
        }
    }

    #[test]
    fn a_focus_that_went_and_came_back_within_a_burst_still_stops_the_text() {
        let keyboard = ScriptedKeyboard::start("us");
        let mut controller = Controller::new(Duration::from_secs(30));
        let move_focus = keyboard.focus_switch();
        once_queued(&keyboard, 2, move || {
            move_focus();
            move_focus();
        });
        let failure = keyboard
            .executor()
            .execute(&typed(&"a".repeat(200)), &token(&mut controller))
            .unwrap_err();
        assert_eq!(failure.error().code, ErrorCode::FocusChanged);
        assert!(
            failure
                .error()
                .message
                .contains("the last 7 of those may have gone to another window"),
            "{failure:?}"
        );
        assert_eq!(keys(&keyboard.finish()).len(), 14);
    }

    #[test]
    fn text_that_loses_its_window_leaves_an_earlier_actions_key_held() {
        let keyboard = ScriptedKeyboard::start("us");
        let b = keyboard.keycode("b");
        let of_b = |sent: Vec<SentInput>| {
            let mut sent = keys(&sent);
            sent.retain(|&(key, _)| key == b);
            sent
        };
        let executor = keyboard.executor();
        let mut controller = Controller::new(Duration::from_secs(30));
        let stop = token(&mut controller);
        let hold = Action::Key {
            key: "b".into(),
            state: InputState::Pressed,
        };
        executor.execute(&hold, &stop).unwrap();

        once_queued(&keyboard, 2, keyboard.focus_switch());
        let failure = executor
            .execute(&typed(&"a".repeat(200)), &stop)
            .unwrap_err();
        assert_eq!(failure.error().code, ErrorCode::FocusChanged);
        assert_eq!(of_b(keyboard.once_quiet()), [(b, true)]);

        // The same keyboard types on, and the end of the lease lets go.
        executor.execute(&typed("a"), &stop).unwrap();
        assert_eq!(of_b(keyboard.checkpoint()), [(b, true)]);
        assert_eq!(executor.release_all(), None);
        drop(executor);
        assert_eq!(of_b(keyboard.finish()), [(b, true), (b, false)]);
    }

    #[test]
    fn a_focus_that_moved_while_the_compositor_was_busy_gets_no_more_text() {
        let keyboard = ScriptedKeyboard::start("us");
        let mut controller = Controller::new(Duration::from_secs(30));
        once_queued(&keyboard, 14, keyboard.busy_switch());
        let failure = keyboard
            .executor()
            .execute(&typed(&"a".repeat(200)), &token(&mut controller))
            .unwrap_err();
        assert_eq!(failure.error().code, ErrorCode::FocusChanged);
        assert_eq!(keys(&keyboard.finish()).len(), 14);
    }

    #[test]
    fn text_whose_window_loses_the_focus_as_it_is_checked_is_not_typed() {
        let keyboard = ScriptedKeyboard::start("us");
        let mut controller = Controller::new(Duration::from_secs(30));
        let stop = token(&mut controller);
        let move_focus = keyboard.focus_switch();
        let refused = keyboard
            .executor()
            .execute_after_refresh(
                &typed("text"),
                &stop,
                || Ok(()),
                || Ok(()),
                || {
                    move_focus();
                    Ok(())
                },
            )
            .unwrap_err();
        assert!(
            matches!(
                &refused,
                ActionExecutionFailure::NotExecuted { error }
                    if error.code == ErrorCode::FocusChanged && error.retryable
            ),
            "{refused:?}"
        );
        assert!(keyboard.checkpoint().is_empty());
        // The next text goes to the window that has the focus now.
        keyboard.executor().execute(&typed("text"), &stop).unwrap();
        assert_eq!(keys(&keyboard.checkpoint()).len(), 8);
    }

    #[test]
    fn a_failed_look_at_the_focus_leaves_nothing_in_the_way_of_the_next_action() {
        for next in [chord(), typed("text")] {
            let keyboard = ScriptedKeyboard::start("us");
            let executor = keyboard.executor();
            let set_timeout = |timeout| {
                executor
                    .with_state(|state| {
                        state.device.catch_up_timeout = timeout;
                        Ok(())
                    })
                    .unwrap();
            };
            let mut controller = Controller::new(Duration::from_secs(30));
            let stop = token(&mut controller);
            keyboard.stop_answering();
            set_timeout(Duration::from_millis(50));
            executor.execute(&typed("text"), &stop).unwrap_err();
            keyboard.answer_again();
            set_timeout(Duration::from_secs(10));
            assert!(keyboard.checkpoint().is_empty());
            executor.execute(&next, &stop).unwrap();
        }
    }

    #[test]
    fn a_focus_lost_as_the_layout_is_announced_is_told_by_what_was_typed() {
        // The announcement goes out ahead of a fresh keyboard's first key.
        for text in ["", "\n"] {
            let keyboard = ScriptedKeyboard::start("us(intl)");
            let mut controller = Controller::new(Duration::from_secs(30));
            keyboard.move_focus_on_modifiers();
            let done = keyboard
                .executor()
                .execute(&typed(text), &token(&mut controller));
            assert!(done.is_ok(), "{text:?}: {done:?}");
        }
        let keyboard = ScriptedKeyboard::start("us(intl)");
        let mut controller = Controller::new(Duration::from_secs(30));
        keyboard.move_focus_on_modifiers();
        let failure = keyboard
            .executor()
            .execute(&typed("Êa"), &token(&mut controller))
            .unwrap_err();
        assert!(
            matches!(
                &failure,
                ActionExecutionFailure::Indeterminate { error, .. }
                    if !error.retryable && error.message.contains("2 of its 2 characters")
            ),
            "{failure:?}"
        );
    }

    #[test]
    fn a_line_break_that_changes_its_own_window_leaves_the_text_executed() {
        let keyboard = ScriptedKeyboard::start("us");
        let mut controller = Controller::new(Duration::from_secs(30));
        once_queued(&keyboard, 13, keyboard.focus_switch());
        keyboard
            .executor()
            .execute(&typed("a line\n"), &token(&mut controller))
            .unwrap();
        let enter = keyboard.keycode("Return");
        let sent = keys(&keyboard.finish());
        assert_eq!(sent.len(), 14);
        assert_eq!(sent[12..], [(enter, true), (enter, false)]);
    }

    #[test]
    fn no_key_is_down_while_a_compositor_that_has_fallen_behind_is_waited_for() {
        for text in ["a", "A", "aB", "ê"] {
            let keyboard = ScriptedKeyboard::start("us(intl)");
            let mut controller = Controller::new(Duration::from_secs(30));
            let stop = token(&mut controller);
            once_queued(&keyboard, 1, keyboard.answering_switch());
            std::thread::scope(|scope| {
                let executor = keyboard.executor();
                let (stop, action) = (&stop, typed(&text.repeat(500)));
                let typing = scope.spawn(move || executor.execute(&action, stop));
                // The keyboard waits here for an answer that does not come.
                let sent = keyboard.once_quiet();
                assert!(!typing.is_finished());
                let mut down = std::collections::BTreeSet::new();
                for (keycode, pressed) in keys(&sent) {
                    if pressed {
                        down.insert(keycode);
                    } else {
                        down.remove(&keycode);
                    }
                }
                assert!(!sent.is_empty() && down.is_empty(), "{text}: {down:?} down");
                stop.cancel();
                typing.join().unwrap().unwrap_err();
            });
        }
    }

    #[test]
    fn a_stop_ends_the_wait_for_a_compositor_that_has_fallen_behind() {
        let keyboard = ScriptedKeyboard::start("us");
        let mut controller = Controller::new(Duration::from_secs(30));
        let stop = token(&mut controller);
        // The first burst of lower-case letters is seven of them.
        let (queued, burst_queued) = mpsc::channel();
        let reads = keyboard.reading_switch();
        once_queued(&keyboard, 14, move || {
            reads(false);
            queued.send(()).unwrap();
        });
        std::thread::scope(|scope| {
            let executor = keyboard.executor();
            let (stop, text) = (&stop, typed(&"a".repeat(5_000)));
            let typing = scope.spawn(move || executor.execute(&text, stop));
            burst_queued.recv().unwrap();
            // On into the wait, which nothing slow comes before.
            std::thread::sleep(Duration::from_millis(50));
            let stopped = Instant::now();
            stop.cancel();
            let interrupted = typing.join().unwrap().unwrap_err();
            assert!(
                stopped.elapsed() < Duration::from_secs(5),
                "the Stop waited {:?} for the compositor",
                stopped.elapsed()
            );
            assert!(
                matches!(
                    &interrupted,
                    ActionExecutionFailure::Indeterminate { error, .. }
                        if error.code == ErrorCode::Cancelled && !error.retryable
                ),
                "{interrupted:?}"
            );
        });
        keyboard.reading_switch()(true);
        assert_eq!(keyboard.executor().release_all(), None);
        let sent = keys(&keyboard.finish());
        assert_eq!(sent.len(), 14, "{sent:?}");
        assert!(!sent.last().unwrap().1, "the last key was left down");
    }

    #[test]
    fn a_compositor_that_takes_no_more_keys_fails_the_text_and_the_lease_end_says_so() {
        let keyboard = ScriptedKeyboard::start("us");
        let executor = keyboard.executor();
        once_queued(&keyboard, 1, keyboard.answering_switch());
        executor
            .with_state(|state| {
                state.device.catch_up_timeout = Duration::from_millis(500);
                Ok(())
            })
            .unwrap();
        let mut controller = Controller::new(Duration::from_secs(30));
        let failure = executor
            .execute(&typed(&"a".repeat(1_000)), &token(&mut controller))
            .unwrap_err();
        let ActionExecutionFailure::Indeterminate { error, .. } = failure else {
            panic!("part of the text was sent: {failure:?}");
        };
        assert_eq!(error.code, ErrorCode::BackendFailure);
        assert!(!error.retryable, "a retry would enter the start twice");
        assert!(error.message.contains("may have arrived"), "{error:?}");
        // The device was given up with the failure, and what it may have left
        // down is still told at the end of the lease, once.
        let limitation = executor.release_all().expect("the lost release is told");
        assert!(
            limitation.contains("keys may still be held"),
            "{limitation}"
        );
        assert_eq!(executor.release_all(), None);
    }

    #[test]
    fn text_a_silent_compositor_never_answers_for_is_not_typed() {
        let keyboard = ScriptedKeyboard::start("us");
        let executor = keyboard.executor();
        executor
            .with_state(|state| {
                state.device.catch_up_timeout = Duration::from_millis(50);
                Ok(())
            })
            .unwrap();
        keyboard.stop_answering();
        let mut controller = Controller::new(Duration::from_secs(30));
        let refused = executor
            .execute(&typed("text"), &token(&mut controller))
            .unwrap_err();
        assert!(
            matches!(
                &refused,
                ActionExecutionFailure::NotExecuted { error }
                    if error.retryable && error.message.contains("no key was sent")
            ),
            "{refused:?}"
        );
        drop(executor);
        assert!(keyboard.finish().is_empty());
    }

    #[test]
    fn a_stop_just_after_the_last_release_is_queued_still_waits_for_it_to_be_read() {
        for answers in [true, false] {
            let keyboard = ScriptedKeyboard::start("us");
            let a = keyboard.keycode("a");
            let mut controller = Controller::new(Duration::from_secs(30));
            let stop = token(&mut controller);
            once_queued(&keyboard, 2, {
                let stop = stop.clone();
                let stop_answering = keyboard.answering_switch();
                move || {
                    if !answers {
                        stop_answering();
                    }
                    stop.cancel();
                }
            });
            let executor = keyboard.executor();
            executor.execute(&typed("a"), &stop).unwrap_err();
            let limitation = executor.release_all();
            assert_eq!(limitation.is_some(), !answers, "{limitation:?}");
            drop(executor);
            assert_eq!(keys(&keyboard.finish()), [(a, true), (a, false)]);
        }
    }

    #[test]
    fn a_stop_after_the_last_check_sends_none_of_the_actions_keys() {
        let keyboard = ScriptedKeyboard::start("us");
        let mut controller = Controller::new(Duration::from_secs(30));
        let stop = token(&mut controller);
        let refused = keyboard
            .executor()
            .execute_after_refresh(
                &chord(),
                &stop,
                || Ok(()),
                || Ok(()),
                || {
                    stop.cancel();
                    Ok(())
                },
            )
            .unwrap_err();
        assert!(
            matches!(
                &refused,
                ActionExecutionFailure::NotExecuted { error } if error.code == ErrorCode::Cancelled
            ),
            "{refused:?}"
        );
        assert!(keyboard.checkpoint().is_empty());
    }

    #[test]
    fn a_stop_during_dispatch_through_the_entry_point_queues_no_more_keys_and_releases_the_rest() {
        let keyboard = ScriptedKeyboard::start("us");
        let (shift, ctrl, a) = (
            keyboard.keycode("shift"),
            keyboard.keycode("ctrl"),
            keyboard.keycode("a"),
        );
        let executor = keyboard.executor();
        let mut controller = Controller::new(Duration::from_secs(30));
        let stop = token(&mut controller);
        executor
            .execute(
                &Action::Key {
                    key: "shift".into(),
                    state: InputState::Pressed,
                },
                &stop,
            )
            .unwrap();
        // The Stop arrives as the chord's `a` is queued, with the releases
        // of `a` and Control still to go.
        executor
            .with_state(|state| {
                let stop = stop.clone();
                state.device.on_key = Some(Box::new(move |keycode, pressed| {
                    if keycode == a && pressed {
                        stop.cancel();
                    }
                }));
                Ok(())
            })
            .unwrap();
        let interrupted = executor.execute(&chord(), &stop).unwrap_err();
        assert!(
            matches!(
                &interrupted,
                ActionExecutionFailure::Indeterminate { error, .. }
                    if error.code == ErrorCode::Cancelled
            ),
            "{interrupted:?}"
        );
        let before_cleanup = keyboard.checkpoint();
        let pressed = keys(&before_cleanup);
        assert_eq!(pressed, [(shift, true), (ctrl, true), (a, true)]);

        assert_eq!(executor.release_all(), None);
        drop(executor);
        let sent = keyboard.finish();
        assert_eq!(sent[..before_cleanup.len()], before_cleanup);
        let mut released = keys(&sent[before_cleanup.len()..]);
        released.sort_unstable();
        let mut expected = vec![(shift, false), (ctrl, false), (a, false)];
        expected.sort_unstable();
        assert_eq!(released, expected);
        assert!(
            matches!(
                sent.last(),
                Some(SentInput::Modifiers {
                    depressed: 0,
                    latched: 0,
                    locked: 0,
                    ..
                })
            ),
            "{sent:?}"
        );
    }
}

#[cfg(test)]
mod release_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn dispatch_stops_queuing_at_the_first_cancellation_checkpoint() {
        let pressed = KeyboardTransition::Key {
            keycode: 30,
            state: InputState::Pressed,
        };
        let released = KeyboardTransition::Key {
            keycode: 30,
            state: InputState::Released,
        };
        let transitions = [pressed, released];
        for stop_after in 0..=transitions.len() {
            let mut controller = waldo_controller::Controller::new(Duration::from_secs(30));
            let connection = controller.connect();
            let authority = controller
                .begin_execution(controller.live_desktop(), connection, Duration::ZERO)
                .unwrap();
            let token = authority.cancellation();
            if stop_after == 0 {
                token.cancel();
            }
            let mut queued = Vec::new();
            let result = emit_until_cancelled(&transitions, token, |transition| {
                queued.push(transition);
                if queued.len() == stop_after {
                    token.cancel();
                }
            });
            assert_eq!(result, Err(stop_after));
            assert_eq!(queued, transitions[..stop_after]);
        }
    }

    #[test]
    #[ignore = "requires a live Niri session"]
    fn live_dispatch_types_with_the_compositors_keymap_and_honours_refusal() {
        let layout = Arc::new(std::sync::atomic::AtomicU32::new(0));
        let endpoints = DesktopEndpoints::from_process_environment();
        let (_, compositor_keymap) = Device::connect(&endpoints).unwrap();
        let compositor_keymap = compositor_keymap.expect("the live seat reports a keymap");
        let executor = VirtualKeyboardExecutor::initialise(
            endpoints,
            Arc::new({
                let layout = Arc::clone(&layout);
                move || {
                    Ok(ActiveLayout {
                        index: layout.load(std::sync::atomic::Ordering::Relaxed),
                        name: None,
                    })
                }
            }),
        )
        .unwrap();
        let mut controller = waldo_controller::Controller::new(Duration::from_secs(30));
        let connection = controller.connect();
        let authority = controller
            .begin_execution(controller.live_desktop(), connection, Duration::ZERO)
            .unwrap();
        let action = Action::Key {
            key: "shift".into(),
            state: InputState::Pressed,
        };
        let cancellation = authority.cancellation();
        let fail = ProtocolError::focus_changed("the final check refused dispatch");
        let refused = executor
            .execute_after_refresh(
                &action,
                cancellation,
                || Ok(()),
                || Ok(()),
                || Err(ActionExecutionFailure::not_executed(fail.clone())),
            )
            .unwrap_err();
        assert_eq!(refused.error(), &fail);
        let changed = executor
            .execute_after_refresh(
                &action,
                cancellation,
                || Ok(()),
                || {
                    layout.store(99, std::sync::atomic::Ordering::Relaxed);
                    Ok(())
                },
                || panic!("layout change must refuse before final confirmation"),
            )
            .unwrap_err();
        assert!(
            changed
                .error()
                .message
                .contains("changed before key dispatch")
        );

        layout.store(0, std::sync::atomic::Ordering::Relaxed);
        executor
            .with_state(|state| {
                assert!(state.model.held_keys().is_empty());
                assert_eq!(state.keymap.text, compositor_keymap);
                Ok(())
            })
            .unwrap();
        executor.execute(&action, cancellation).unwrap();
        assert_eq!(executor.release_all(), None);
        let stopped = executor
            .execute_after_refresh(
                &action,
                cancellation,
                || Ok(()),
                || {
                    cancellation.cancel();
                    Ok(())
                },
                || panic!("Stop during the target check must refuse before final confirmation"),
            )
            .unwrap_err();
        assert_eq!(stopped.error().code, waldo_protocol::ErrorCode::Cancelled);
    }

    #[test]
    #[ignore = "requires a live Niri session"]
    fn live_release_flush_failure_is_reported_by_explicit_cleanup() {
        let executor = VirtualKeyboardExecutor::initialise(
            DesktopEndpoints::from_process_environment(),
            Arc::new(|| {
                Ok(ActiveLayout {
                    index: 0,
                    name: None,
                })
            }),
        )
        .unwrap();
        let mut controller = waldo_controller::Controller::new(Duration::from_secs(30));
        let connection = controller.connect();
        let authority = controller
            .begin_execution(controller.live_desktop(), connection, Duration::ZERO)
            .unwrap();
        executor
            .execute(
                &Action::Key {
                    key: "shift".into(),
                    state: InputState::Pressed,
                },
                authority.cancellation(),
            )
            .unwrap();
        let cancellation = authority.cancellation();
        let mut cleanup = None;
        let interrupted_key = 30;
        let failure = executor
            .with_state(|state| {
                let mut model = state.model.clone();
                let plan = model
                    .plan_bursts(PreparedKeyboardAction::Chord(vec![interrupted_key]), || {
                        Ok(())
                    })
                    .unwrap();
                state.emit_plan(model, &plan, cancellation, |state, event| {
                    state.emit(event);
                    if matches!(
                        event,
                        KeyboardTransition::Key {
                            state: InputState::Pressed,
                            ..
                        }
                    ) {
                        cleanup = Some(
                            controller
                                .begin_session_cleanup(controller.live_desktop(), connection)
                                .unwrap(),
                        );
                    }
                })
            })
            .unwrap_err();
        assert!(matches!(
            failure,
            ActionExecutionFailure::Indeterminate { error, .. }
                if error.code == waldo_protocol::ErrorCode::Cancelled
        ));
        let state = executor.state.lock().unwrap();
        let held = state.as_ref().expect("keyboard retained for lease cleanup");
        assert!(held.model.held_keys().contains(&interrupted_key));
        assert!(held.model.has_active_modifiers());
        drop(state);
        // Shut down only this client's transport. The kernel, rather than a
        // mock result, makes flushing the queued key releases fail.
        executor
            .with_state(|state| {
                state.device.disconnect_for_test();
                Ok(())
            })
            .unwrap();
        let limitation = executor
            .release_all()
            .expect("a failed release flush must not disappear");
        assert!(
            limitation.contains("keys may still be held") && limitation.contains("confirm"),
            "{limitation}"
        );
        controller.end_lease(cleanup.expect("cancellation granted lease cleanup"));
        eprintln!("explicit cleanup reported: {limitation}");
    }
}
