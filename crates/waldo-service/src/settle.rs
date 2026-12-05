//! Deciding when an application's frame has settled after a batch.
//!
//! Act captures its result source repeatedly and compares each frame with the
//! one before it. A frame that changed is `settled` once a later frame matches
//! it after a short quiet period, and `changing` where the sampling window
//! closes first. The window is one second, and it never closes before a frame
//! has been compared with one before it. Once a change has been seen it is
//! longer where frames are slow to capture: it leaves room for
//! [`SETTLE_WINDOW_CAPTURES`] of the slowest frame capture seen, so a change
//! can be confirmed by a later frame however long capturing one takes on the
//! machine. A frame that has not changed is waited on for no longer than a
//! second, as on a fast machine, and the window still closes on a frame that
//! never stops changing.

use std::time::{Duration, Instant};

use waldo_protocol::ApplicationFrameState;

/// The least time the sampling window lasts, from just before the first
/// capture.
pub(crate) const MIN_SETTLE_WINDOW: Duration = Duration::from_secs(1);
/// How many of the slowest frame capture seen the sampling window lasts at
/// least once a change has been seen, so that it lets that many captures be
/// taken: for a source the batch did not cite, one to set a baseline, one to
/// see a change and one to see it hold still, with one to spare for a change
/// still under way at the second.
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
    slowest_frame_capture: Duration,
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
            slowest_frame_capture: Duration::ZERO,
            last_change: started,
            previous: baseline,
            frame_state: ApplicationFrameState::Unchanged,
            frames_compared: 0,
            deadline_reached: false,
        }
    }

    /// Takes into account a frame returned at `now` whose pixels took
    /// `frame_capture` to capture, and says whether to capture again.
    pub(crate) fn observe(
        &mut self,
        now: Instant,
        frame_capture: Duration,
        frame: Fingerprints,
    ) -> Next {
        self.slowest_frame_capture = self.slowest_frame_capture.max(frame_capture);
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
        // The window has closed where the next capture would start after it.
        if self.frames_compared > 0 && now + SETTLE_POLL_INTERVAL >= self.deadline() {
            self.deadline_reached = true;
            return Next::Stop;
        }
        Next::Capture
    }

    /// When the sampling window closes, given what has been seen so far.
    fn deadline(&self) -> Instant {
        let window = if self.frame_state == ApplicationFrameState::Changing {
            MIN_SETTLE_WINDOW.max(self.slowest_frame_capture * SETTLE_WINDOW_CAPTURES)
        } else {
            MIN_SETTLE_WINDOW
        };
        self.started + window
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
            if settling.observe(now, now - capture_started, frame) == Next::Stop {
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
            if settling.observe(now, now - capture_started, frame) == Next::Stop {
                stopped_at = Some(now);
                break;
            }
            capture_started = now + SETTLE_POLL_INTERVAL;
        }
        let elapsed = stopped_at.expect("sampling stopped") - started;

        assert_eq!(settling.frame_state, ApplicationFrameState::Changing);
        assert!(settling.deadline_reached);
        assert!(elapsed + SETTLE_POLL_INTERVAL >= Duration::from_secs(1));
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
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
        assert_eq!(
            settling.observe(fast_end, fast_end - started, CHANGED),
            Next::Capture
        );
        let slow_start = fast_end + SETTLE_POLL_INTERVAL;
        let slow_end = slow_start + Duration::from_millis(1_500);
        assert_eq!(
            settling.observe(slow_end, slow_end - slow_start, (3, 3)),
            Next::Capture
        );
        let last_start = slow_end + SETTLE_POLL_INTERVAL;
        let last_end = last_start + Duration::from_millis(1_500);

        assert_eq!(
            settling.observe(last_end, last_end - last_start, (3, 3)),
            Next::Stop
        );
        assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
    }

    #[test]
    fn a_slow_capture_keeps_the_window_wide_for_the_fast_ones_after_it() {
        let started = Instant::now();
        let mut settling = FrameSettling::new(started, Some(CITED));
        let mut now = started + Duration::from_secs(3);
        assert_eq!(
            settling.observe(now, Duration::from_secs(3), CHANGED),
            Next::Capture
        );
        let mut taken = 1;
        for frame in changing_frames() {
            now += SETTLE_POLL_INTERVAL + Duration::from_millis(50);
            taken += 1;
            if settling.observe(now, Duration::from_millis(50), frame) == Next::Stop {
                break;
            }
        }
        let elapsed = now - started;

        // Four of the three-second capture, not of the latest fast one.
        assert_eq!(settling.frame_state, ApplicationFrameState::Changing);
        assert!(settling.deadline_reached);
        // The last capture started inside the window and ended past it.
        assert!(elapsed >= Duration::from_secs(12), "{elapsed:?}");
        assert!(
            elapsed - Duration::from_millis(50) < Duration::from_secs(12),
            "{elapsed:?}"
        );
        assert!(taken > 100, "{taken}");
    }

    #[test]
    fn time_between_frames_beyond_their_capture_does_not_widen_the_window() {
        let started = Instant::now();
        let mut settling = FrameSettling::new(started, Some(CITED));
        let returned = started + Duration::from_millis(2_100);

        assert_eq!(
            settling.observe(returned, Duration::from_millis(100), CHANGED),
            Next::Stop
        );
        assert_eq!(settling.frame_state, ApplicationFrameState::Changing);
        assert!(settling.deadline_reached);
    }

    #[test]
    fn an_unchanged_frame_on_slow_captures_is_waited_on_for_one_comparison() {
        let (settling, taken) = sample(
            Some(CITED),
            Duration::from_secs(2),
            std::iter::repeat(CITED),
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::Unchanged);
        assert!(settling.deadline_reached);
        assert_eq!((settling.frames_compared, taken), (1, 1));
    }

    #[test]
    fn another_sources_unchanged_frame_on_slow_captures_gets_one_comparison() {
        let (settling, taken) = sample(None, Duration::from_secs(2), std::iter::repeat(CITED));

        assert_eq!(settling.frame_state, ApplicationFrameState::Unchanged);
        assert!(settling.deadline_reached);
        assert_eq!((settling.frames_compared, taken), (1, 2));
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
            settling.observe(
                started + Duration::from_secs(2),
                started + Duration::from_secs(2) - started,
                CITED
            ),
            Next::Capture
        );
        assert_eq!(settling.frames_compared, 0);
        assert_eq!(settling.frame_state, ApplicationFrameState::Unchanged);
    }
}
