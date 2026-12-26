//! How long an application is waited for, by its own pace.
//!
//! An application on a computer that is short of memory or of processor time
//! can take a good part of a second over each answer. A wait by the clock
//! alone would then end when it had hardly been asked, and take that for an
//! application with nothing to show.

use std::time::{Duration, Instant};

/// How many answers an application gives, at the least, before it counts as
/// having had the time to show something. One that is not slow gives more of
/// them within the shortest wait there is.
const ANSWERS: u32 = 20;

/// How much longer than another an application is waited for that goes on
/// answering, but slowly.
pub const SLOW_LIMIT: Duration = Duration::from_secs(10);

/// A wait for an application to show something new.
#[derive(Debug)]
pub struct Patience {
    time: Duration,
    since: Instant,
    answers: u32,
}

impl Patience {
    /// A wait of `time`, or of as long as a slow application takes to give
    /// [`ANSWERS`], but no longer than [`SLOW_LIMIT`] on top of `time`.
    pub fn new(time: Duration) -> Self {
        Self {
            time,
            since: Instant::now(),
            answers: 0,
        }
    }

    /// Notes that the application answered, and showed nothing new.
    pub fn answered(&mut self) {
        self.answers += 1;
    }

    /// Begins the wait afresh, as the application showed something new.
    pub fn restart(&mut self) {
        *self = Self::new(self.time);
    }

    /// How long the application has shown nothing new.
    pub fn waited(&self) -> Duration {
        self.since.elapsed()
    }

    /// Whether the application has had its time.
    pub fn is_spent(&self) -> bool {
        self.waited() >= self.time
            && (self.answers >= ANSWERS || self.waited() >= self.time + SLOW_LIMIT)
    }

    /// How much of the wait is left at the most, however slow the application.
    pub fn left(&self) -> Duration {
        (self.time + SLOW_LIMIT).saturating_sub(self.waited())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wait(waited: Duration, answers: u32) -> Patience {
        Patience {
            time: Duration::from_secs(1),
            since: Instant::now().checked_sub(waited).unwrap(),
            answers,
        }
    }

    #[test]
    fn an_application_has_had_its_time_once_it_has_answered_often_enough_too() {
        let time = Duration::from_secs(1);
        assert!(!wait(Duration::ZERO, 10 * ANSWERS).is_spent());
        assert!(wait(time, ANSWERS).is_spent());
        assert!(!wait(time, ANSWERS - 1).is_spent());
        assert!(wait(time + SLOW_LIMIT, 0).is_spent());
        assert_eq!(wait(time + SLOW_LIMIT, 0).left(), Duration::ZERO);

        let mut wait = wait(time, ANSWERS);
        wait.restart();
        wait.answered();
        assert!(!wait.is_spent());
    }
}
