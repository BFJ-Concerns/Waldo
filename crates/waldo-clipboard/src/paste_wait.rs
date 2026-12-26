//! How long a paste's text stays on offer for the application it is for.
//!
//! An application asks for the text when it comes to the paste chord. One that
//! asks after the earlier clipboard was put back is given that instead, which
//! can be something private of the person's. So the text stays until it has
//! been seen in the application, or the application has had its time.
//!
//! That the offer was read shows neither. A clipboard history program reads
//! each new clipboard at once, and an application can keep a history of its
//! own and read for that before it comes to the chord.

use std::{
    sync::{
        Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

/// How long after its chord an application has to ask for a paste.
const TIME_TO_ASK: Duration = Duration::from_secs(5);

/// How far a paste has come.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PasteProgress {
    /// Some program has read the text, whichever it was and whatever for.
    pub read: bool,
    /// Nothing more is owed to the application: the text was seen in it or it
    /// has had its time, or the text is no longer on offer.
    pub over: bool,
}

/// What is known of the application's side of one paste.
#[derive(Debug, Default)]
pub(crate) struct PasteWait {
    /// When the chord was sent, or was about to be.
    chord: Mutex<Option<Instant>>,
    arrived: AtomicBool,
}

impl PasteWait {
    /// Starts the application's time, or starts it again.
    pub(crate) fn start(&self) {
        *self.chord.lock().unwrap_or_else(PoisonError::into_inner) = Some(Instant::now());
    }

    pub(crate) fn record_arrived(&self) {
        self.arrived.store(true, Ordering::Release);
    }

    /// Whether the text was seen in the application or that has had its time.
    /// A paste whose chord never went out owes it none.
    pub(crate) fn is_over(&self) -> bool {
        self.arrived.load(Ordering::Acquire)
            || self
                .chord
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .is_none_or(|chord| chord.elapsed() >= TIME_TO_ASK)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{PasteWait, TIME_TO_ASK};

    fn sent(ago: Duration) -> PasteWait {
        let wait = PasteWait::default();
        *wait.chord.lock().unwrap() = Instant::now().checked_sub(ago);
        wait
    }

    #[test]
    fn the_wait_lasts_until_the_text_arrived_or_the_application_has_had_its_time() {
        assert!(PasteWait::default().is_over(), "no chord was sent");
        let wait = sent(TIME_TO_ASK / 2);
        assert!(!wait.is_over());
        wait.record_arrived();
        assert!(wait.is_over());

        let wait = sent(TIME_TO_ASK);
        assert!(wait.is_over());
        wait.start();
        assert!(!wait.is_over(), "the time runs from when the chord went");
    }
}
