//! Deciding when an application's frame has settled after a batch.
//!
//! Act captures its result source repeatedly and compares each frame with the
//! one before it. A frame that changed is `settled` once a later frame matches
//! it after a short quiet period, and `changing` where the sampling window
//! closes first. The window is one second, or longer where captures are slow:
//! it always leaves room for [`SETTLE_WINDOW_CAPTURES`] of the slowest capture
//! seen, so a change can be seen and then confirmed by a later frame however
//! long one capture takes on the machine. The window still closes on a frame
//! that never stops changing.

use std::time::{Duration, Instant};

use waldo_protocol::ApplicationFrameState;

/// The least time the sampling window lasts, from just before the first
/// capture.
pub(crate) const MIN_SETTLE_WINDOW: Duration = Duration::from_secs(1);
/// How many of the slowest capture seen the sampling window lasts at least,
/// so that it lets that many captures be taken: for a source the batch did not cite, one to set a baseline, one to see a
/// change and one to see it hold still, with one to spare for a change still
/// under way at the second.
pub(crate) const SETTLE_WINDOW_CAPTURES: u32 = 4;
/// The pause between one capture's end and the next one's start.
pub(crate) const SETTLE_POLL_INTERVAL: Duration = Duration::from_millis(20);
/// How long a frame that changed must go on matching before it is settled.
pub(crate) const SETTLE_QUIET_PERIOD: Duration = Duration::from_millis(150);

/// A pair of frame fingerprints: the whole frame, and the frame without the
/// pointer's own image.
pub(crate) type Fingerprints = (u64, u64);

/// What to do after a frame has been taken into account.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Next {
    /// Capture again after [`SETTLE_POLL_INTERVAL`].
    Capture,
    /// Stop sampling: the frame settled or the window closed.
    Stop,
}

/// The state of one post-action sampling run.
#[derive(Debug)]
pub(crate) struct FrameSettling {
    started: Instant,
    longest_capture: Duration,
    last_change: Instant,
    previous: Option<Fingerprints>,
    pub(crate) frame_state: ApplicationFrameState,
    pub(crate) frames_compared: u32,
    pub(crate) deadline_reached: bool,
}

impl FrameSettling {
    /// Starts sampling at `started`, just before the first capture, comparing
    /// the first frame with `baseline` where there is one.
    pub(crate) fn new(started: Instant, baseline: Option<Fingerprints>) -> Self {
        Self {
            started,
            longest_capture: Duration::ZERO,
            last_change: started,
            previous: baseline,
            frame_state: ApplicationFrameState::Unchanged,
            frames_compared: 0,
            deadline_reached: false,
        }
    }

    /// Takes into account a frame whose capture began at `capture_started`
    /// and ended at `now`, and says whether to capture again.
    pub(crate) fn observe(
        &mut self,
        capture_started: Instant,
        now: Instant,
        frame: Fingerprints,
    ) -> Next {
        self.longest_capture = self
            .longest_capture
            .max(now.saturating_duration_since(capture_started));
        if let Some((previous_frame, previous_application_frame)) = self.previous.replace(frame) {
            self.frames_compared += 1;
            if frame.1 != previous_application_frame {
                self.last_change = now;
                self.frame_state = ApplicationFrameState::Changing;
            } else if self.frame_state == ApplicationFrameState::Unchanged
                && frame.0 != previous_frame
            {
                self.frame_state = ApplicationFrameState::CursorOnly;
            }
        }
        if self.frame_state == ApplicationFrameState::Changing
            && now.saturating_duration_since(self.last_change) >= SETTLE_QUIET_PERIOD
        {
            self.frame_state = ApplicationFrameState::Settled;
            return Next::Stop;
        }
        if now >= self.deadline() {
            self.deadline_reached = true;
            return Next::Stop;
        }
        Next::Capture
    }

    /// When the sampling window closes, given the captures seen so far.
    fn deadline(&self) -> Instant {
        self.started + MIN_SETTLE_WINDOW.max(self.longest_capture * SETTLE_WINDOW_CAPTURES)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use waldo_protocol::ApplicationFrameState;

    use super::{Fingerprints, FrameSettling, Next, SETTLE_POLL_INTERVAL};

    const CITED: Fingerprints = (1, 1);
    const CHANGED: Fingerprints = (2, 2);

    /// Feeds `frames` to a run whose captures each take `capture`, and returns
    /// the run once it stops, with how many frames it took.
    fn sample(
        baseline: Option<Fingerprints>,
        capture: Duration,
        frames: impl IntoIterator<Item = Fingerprints>,
    ) -> (FrameSettling, usize) {
        let started = Instant::now();
        let mut settling = FrameSettling::new(started, baseline);
        let mut capture_started = started;
        for (taken, frame) in frames.into_iter().enumerate() {
            let now = capture_started + capture;
            if settling.observe(capture_started, now, frame) == Next::Stop {
                return (settling, taken + 1);
            }
            capture_started = now + SETTLE_POLL_INTERVAL;
        }
        panic!("sampling did not stop");
    }

    fn changing_frames() -> impl Iterator<Item = Fingerprints> {
        (10..).map(|n| (n, n))
    }

    #[test]
    fn a_change_that_holds_still_settles_when_a_capture_takes_two_seconds() {
        let (settling, taken) = sample(
            Some(CITED),
            Duration::from_secs(2),
            [CHANGED, CHANGED, CHANGED],
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
        assert!(!settling.deadline_reached);
        assert_eq!((settling.frames_compared, taken), (2, 2));
    }

    #[test]
    fn a_change_still_under_way_at_the_second_slow_frame_settles_at_the_third() {
        let (settling, taken) = sample(
            Some(CITED),
            Duration::from_secs(2),
            [CHANGED, (3, 3), (3, 3), (3, 3)],
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
        assert_eq!(taken, 3);
    }

    #[test]
    fn another_sources_change_settles_when_a_capture_takes_two_seconds() {
        let (settling, taken) = sample(
            None,
            Duration::from_secs(2),
            [CITED, CHANGED, CHANGED, CHANGED],
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
        assert_eq!((settling.frames_compared, taken), (2, 3));
    }

    #[test]
    fn a_change_that_holds_still_settles_after_the_quiet_period_on_fast_captures() {
        let (settling, taken) = sample(
            Some(CITED),
            Duration::from_millis(30),
            std::iter::once(CHANGED).chain(std::iter::repeat(CHANGED)),
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
        assert!(!settling.deadline_reached);
        // The quiet period of 150 ms at 50 ms a frame takes three frames more.
        assert_eq!(taken, 4);
    }

    #[test]
    fn a_frame_that_never_stops_changing_ends_changing_at_one_second_on_fast_captures() {
        let started = Instant::now();
        let mut settling = FrameSettling::new(started, Some(CITED));
        let mut capture_started = started;
        let mut stopped_at = None;
        for frame in changing_frames().take(1_000) {
            let now = capture_started + Duration::from_millis(30);
            if settling.observe(capture_started, now, frame) == Next::Stop {
                stopped_at = Some(now);
                break;
            }
            capture_started = now + SETTLE_POLL_INTERVAL;
        }
        let elapsed = stopped_at.expect("sampling stopped") - started;

        assert_eq!(settling.frame_state, ApplicationFrameState::Changing);
        assert!(settling.deadline_reached);
        assert!(elapsed >= Duration::from_secs(1));
        assert!(elapsed < Duration::from_millis(1_100), "{elapsed:?}");
    }

    #[test]
    fn a_frame_that_never_stops_changing_is_bounded_by_four_slow_captures() {
        let (settling, taken) = sample(Some(CITED), Duration::from_secs(2), changing_frames());

        assert_eq!(settling.frame_state, ApplicationFrameState::Changing);
        assert!(settling.deadline_reached);
        assert_eq!(settling.frames_compared as usize, taken);
        assert_eq!(taken, 4);
    }

    #[test]
    fn a_capture_that_grows_slower_widens_the_window() {
        let started = Instant::now();
        let mut settling = FrameSettling::new(started, Some(CITED));
        let fast_end = started + Duration::from_millis(100);
        assert_eq!(settling.observe(started, fast_end, CHANGED), Next::Capture);
        let slow_start = fast_end + SETTLE_POLL_INTERVAL;
        let slow_end = slow_start + Duration::from_millis(1_500);
        assert_eq!(
            settling.observe(slow_start, slow_end, (3, 3)),
            Next::Capture
        );
        let last_start = slow_end + SETTLE_POLL_INTERVAL;
        let last_end = last_start + Duration::from_millis(1_500);

        assert_eq!(settling.observe(last_start, last_end, (3, 3)), Next::Stop);
        assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
    }

    #[test]
    fn only_the_pointer_changing_is_cursor_only_and_never_settled() {
        let (settling, _) = sample(
            Some(CITED),
            Duration::from_secs(2),
            std::iter::repeat((5, 1)),
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::CursorOnly);
        assert!(settling.deadline_reached);
    }

    #[test]
    fn a_frame_with_nothing_to_compare_with_counts_no_comparison() {
        let started = Instant::now();
        let mut settling = FrameSettling::new(started, None);

        assert_eq!(
            settling.observe(started, started + Duration::from_secs(2), CITED),
            Next::Capture
        );
        assert_eq!(settling.frames_compared, 0);
        assert_eq!(settling.frame_state, ApplicationFrameState::Unchanged);
    }
}
