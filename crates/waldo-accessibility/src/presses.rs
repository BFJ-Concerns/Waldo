//! Keeps two presses of one button apart.
//!
//! A button that is pressed through accessibility shows it: GTK holds it down
//! for a quarter of a second and Qt for a tenth, and each reports the click
//! only as it lets go. Another press before that is accepted and then dropped,
//! or put in place of the one before. So a press waits until the button has
//! let go of the last.

use std::{
    collections::BTreeMap,
    sync::{Mutex, PoisonError},
    thread,
    time::{Duration, Instant},
};

use waldo_action::ActionExecutionFailure;
use waldo_controller::ExecutionToken;
use waldo_protocol::ProtocolError;

use super::ObjectKey;

/// How long after an application has taken a press the next may follow. An
/// application that has answered any question asked after this has let the
/// button go, since that came first.
pub(super) const HELD_DOWN: Duration = Duration::from_millis(300);
const CANCELLATION_POLL: Duration = Duration::from_millis(20);

/// The elements pressed last, and when.
#[derive(Default)]
pub(super) struct Presses(Mutex<BTreeMap<ObjectKey, Instant>>);

impl Presses {
    /// Notes that `key` has just been pressed.
    pub(super) fn sent(&self, key: &ObjectKey) {
        let now = Instant::now();
        let mut pressed = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        pressed.retain(|_, at| now.duration_since(*at) < HELD_DOWN);
        pressed.insert(key.clone(), now);
    }

    /// Waits until `key` can no longer be held down by a press sent before.
    pub(super) fn wait_let_go(
        &self,
        key: &ObjectKey,
        cancellation: &ExecutionToken,
    ) -> Result<(), ActionExecutionFailure> {
        let pressed = self
            .0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(key)
            .copied();
        while let Some(left) = pressed.and_then(|at| HELD_DOWN.checked_sub(at.elapsed())) {
            if cancellation.is_cancelled() {
                return Err(ActionExecutionFailure::not_executed(
                    ProtocolError::cancelled(
                        "the action batch was cancelled while the element was still held down by the press before; it was not pressed again",
                    ),
                ));
            }
            thread::sleep(left.min(CANCELLATION_POLL));
        }
        Ok(())
    }
}
