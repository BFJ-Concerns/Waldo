//! Deciding when an application's frame has settled after a batch.
//!
//! Act captures its result source repeatedly and compares each frame with the
//! one before it. A frame that changed is `settled` once a later frame matches
//! it after a short quiet period, and `changing` where the sampling window
//! closes first. The window is one second, and it never closes before a frame
//! has been compared with one before it. Once a change has been seen it is
//! longer where frames are slow to capture: it leaves room for
//! [`SETTLE_WINDOW_CAPTURES`] of the slowest frame capture seen from the
//! start, and for the quiet period and two more captures after the first
//! change however late that came, so a change can be confirmed by a later
//! frame however long capturing one takes on the machine. The window is a
//! cutoff for starting another capture, so the last one may end after it. A
//! frame that has not changed is waited on for no longer than a
//! second, as on a fast machine, and the window still closes on a frame that
//! never stops changing.
//!
//! Where a frame's application pixels differ from the one before it only as
//! narrowly as a text caret, or as a terminal's block cursor does,
//! [`crate::caret`] says whether that is a change:
//! a field with the focus settles once its text has stopped changing, one
//! where only the caret blinked is unchanged, one where a block cursor blinks
//! in a cell first seen empty is changing, and a frame does not settle
//! while a narrow difference is still undecided. The window is held open
//! for one begun inside it until a caret would have turned back, and one
//! capture more. Where captures are too far apart to follow a caret, and the
//! frames go on differing, it is held for as many as a change then takes to
//! show.

use std::time::{Duration, Instant};

use waldo_protocol::ApplicationFrameState;

use crate::caret::{CaretBlinks, Difference, Verdict};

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
    first_change: Option<Instant>,
    last_change: Instant,
    previous: Option<Fingerprints>,
    caret: CaretBlinks,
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
            first_change: None,
            last_change: started,
            previous: baseline,
            caret: CaretBlinks::default(),
            frame_state: ApplicationFrameState::Unchanged,
            frames_compared: 0,
            deadline_reached: false,
        }
    }

    /// The fingerprint without the pointer of the frame the next one is
    /// compared with, where there is one.
    pub(crate) fn previous_application_frame(&self) -> Option<u64> {
        self.previous
            .map(|(_, application_frame)| application_frame)
    }

    /// Takes into account a frame returned at `now` whose pixels took
    /// `frame_capture` to capture, and says whether to capture again.
    /// `pixels` says how its application pixels differ from the frame before
    /// it where they were compared; where they differ by fingerprint and
    /// were not compared, the difference is a change.
    pub(crate) fn observe(
        &mut self,
        now: Instant,
        frame_capture: Duration,
        frame: Fingerprints,
        pixels: Option<Difference>,
    ) -> Next {
        self.slowest_frame_capture = self.slowest_frame_capture.max(frame_capture);
        let previous = self.previous.replace(frame);
        if previous.is_some() {
            self.frames_compared += 1;
        }
        if let Some((previous_frame, previous_application_frame)) = previous {
            let same_application_frame = frame.1 == previous_application_frame;
            let difference = if same_application_frame {
                Difference::None
            } else {
                pixels.unwrap_or(Difference::Wider)
            };
            let changed_at = match self.caret.classify(difference, now) {
                Verdict::Change => Some(now),
                // It has held still since it changed, not since it was told
                // from a cursor.
                Verdict::ChangeSince(changed) => Some(changed),
                Verdict::NoChange | Verdict::Undecided => None,
            };
            if let Some(changed_at) = changed_at {
                self.first_change.get_or_insert(changed_at);
                self.last_change = self.last_change.max(changed_at);
                self.frame_state = ApplicationFrameState::Changing;
            } else if same_application_frame
                && self.frame_state == ApplicationFrameState::Unchanged
                && frame.0 != previous_frame
            {
                self.frame_state = ApplicationFrameState::CursorOnly;
            }
        }
        if self.frame_state == ApplicationFrameState::Changing
            && self.caret.undecided_since().is_none()
            && now.saturating_duration_since(self.last_change) >= SETTLE_QUIET_PERIOD
        {
            self.frame_state = ApplicationFrameState::Settled;
            return Next::Stop;
        }
        // The window has closed where the next capture would start after it.
        if self.frames_compared > 0 && now + SETTLE_POLL_INTERVAL >= self.deadline() {
            self.deadline_reached = true;
            // A cursor blinks where the frame before shows none, and may have
            // come there: that is neither no change nor a settled one.
            if self.first_change.is_none() && self.caret.block_appeared() {
                self.frame_state = ApplicationFrameState::Changing;
            }
            return Next::Stop;
        }
        Next::Capture
    }

    /// When the sampling window closes, given what has been seen so far.
    fn deadline(&self) -> Instant {
        let window_end = self.started + MIN_SETTLE_WINDOW;
        let next_capture = self.slowest_frame_capture + SETTLE_POLL_INTERVAL;
        let deadline = match self.first_change {
            Some(first_change) if self.frame_state == ApplicationFrameState::Changing => window_end
                .max(self.started + self.slowest_frame_capture * SETTLE_WINDOW_CAPTURES)
                .max(first_change + SETTLE_QUIET_PERIOD + next_capture * 2),
            _ => window_end,
        };
        // A narrow difference first seen inside the window, however wide
        // slow captures have made it, is followed until it is a blink or a
        // change.
        self.caret.decided_by(deadline, next_capture)
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use waldo_protocol::ApplicationFrameState;

    use super::{Fingerprints, FrameSettling, Next, SETTLE_POLL_INTERVAL};
    use crate::caret::difference;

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
            if settling.observe(now, now - capture_started, frame, None) == Next::Stop {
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
            if settling.observe(now, now - capture_started, frame, None) == Next::Stop {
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
            settling.observe(fast_end, fast_end - started, CHANGED, None),
            Next::Capture
        );
        let slow_start = fast_end + SETTLE_POLL_INTERVAL;
        let slow_end = slow_start + Duration::from_millis(1_500);
        assert_eq!(
            settling.observe(slow_end, slow_end - slow_start, (3, 3), None),
            Next::Capture
        );
        let last_start = slow_end + SETTLE_POLL_INTERVAL;
        let last_end = last_start + Duration::from_millis(1_500);

        assert_eq!(
            settling.observe(last_end, last_end - last_start, (3, 3), None),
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
            settling.observe(now, Duration::from_secs(3), CHANGED, None),
            Next::Capture
        );
        let mut taken = 1;
        for frame in changing_frames() {
            now += SETTLE_POLL_INTERVAL + Duration::from_millis(50);
            taken += 1;
            if settling.observe(now, Duration::from_millis(50), frame, None) == Next::Stop {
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
    fn a_change_first_seen_late_in_the_window_gets_a_confirming_frame() {
        let (settling, taken) = sample(
            Some(CITED),
            Duration::from_millis(300),
            [CITED, CITED, CITED, CHANGED, CHANGED, CHANGED],
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
        assert!(!settling.deadline_reached);
        assert_eq!(taken, 5);
    }

    #[test]
    fn an_unchanged_frame_on_fast_captures_is_waited_on_for_one_second() {
        let started = Instant::now();
        let mut settling = FrameSettling::new(started, Some(CITED));
        let mut now = started;
        loop {
            now += Duration::from_millis(30);
            if settling.observe(now, Duration::from_millis(30), CITED, None) == Next::Stop {
                break;
            }
            now += SETTLE_POLL_INTERVAL;
        }
        let elapsed = now - started;

        assert_eq!(settling.frame_state, ApplicationFrameState::Unchanged);
        assert!(settling.deadline_reached);
        assert!(
            elapsed + SETTLE_POLL_INTERVAL >= Duration::from_secs(1),
            "{elapsed:?}"
        );
        assert!(elapsed < Duration::from_secs(1), "{elapsed:?}");
    }

    #[test]
    fn a_slow_baseline_before_the_first_change_widens_the_window() {
        let started = Instant::now();
        let mut settling = FrameSettling::new(started, None);
        let mut now = started + Duration::from_secs(2);
        assert_eq!(
            settling.observe(now, Duration::from_secs(2), CITED, None),
            Next::Capture
        );
        for frame in changing_frames() {
            now += SETTLE_POLL_INTERVAL + Duration::from_millis(50);
            if settling.observe(now, Duration::from_millis(50), frame, None) == Next::Stop {
                break;
            }
        }

        // Four of the two-second baseline capture.
        assert_eq!(settling.frame_state, ApplicationFrameState::Changing);
        assert!(
            now - started >= Duration::from_secs(8),
            "{:?}",
            now - started
        );
    }

    #[test]
    fn time_between_frames_beyond_their_capture_does_not_widen_the_window() {
        let started = Instant::now();
        let mut settling = FrameSettling::new(started, Some(CITED));
        let capture = Duration::from_millis(100);
        let first = started + Duration::from_millis(2_100);
        assert_eq!(
            settling.observe(first, capture, CHANGED, None),
            Next::Capture
        );
        assert_eq!(
            settling.observe(first + Duration::from_millis(200), capture, (3, 3), None),
            Next::Capture
        );

        // The quiet period and two 100 ms captures after the first change,
        // not four of the 2.1 s that passed before it.
        assert_eq!(
            settling.observe(first + Duration::from_millis(400), capture, (4, 4), None),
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
                CITED,
                None
            ),
            Next::Capture
        );
        assert_eq!(settling.frames_compared, 0);
        assert_eq!(settling.frame_state, ApplicationFrameState::Unchanged);
    }

    /// A field, with text in it where `text` is set, and its caret drawn at
    /// `caret` intensity, 0 for none, and a line one pixel wide at x 150 of
    /// `line` shade, 250 for none.
    fn field(text: bool, caret: u8, line: u8) -> image::RgbaImage {
        let paper = image::Rgba([250, 250, 250, 255]);
        let mut image = image::RgbaImage::from_pixel(200, 60, paper);
        let caret_x = if text { 60 } else { 10 };
        for x in 10..caret_x {
            for y in 25..35 {
                if x % 3 != 0 {
                    image.put_pixel(x, y, image::Rgba([20, 20, 20, 255]));
                }
            }
        }
        for y in 20..40 {
            let shade = 250 - caret;
            image.put_pixel(caret_x, y, image::Rgba([shade, shade, shade, 255]));
            image.put_pixel(150, y, image::Rgba([line, line, line, 255]));
        }
        image
    }

    /// Feeds `frames` after the cited `first`, one every 50 milliseconds,
    /// comparing each frame's pixels with the one before it as Act does,
    /// and returns the run once it stops, with how many frames it took.
    fn sample_pixels(
        first: image::RgbaImage,
        frames: impl IntoIterator<Item = image::RgbaImage>,
    ) -> (FrameSettling, usize) {
        sample_pixels_captured_in(Duration::from_millis(30), first, frames)
    }

    /// As [`sample_pixels`], with each capture taking `capture`.
    fn sample_pixels_captured_in(
        capture: Duration,
        first: image::RgbaImage,
        frames: impl IntoIterator<Item = image::RgbaImage>,
    ) -> (FrameSettling, usize) {
        let png = |image: &image::RgbaImage| {
            let mut encoded = std::io::Cursor::new(Vec::new());
            image
                .write_to(&mut encoded, image::ImageFormat::Png)
                .unwrap();
            encoded.into_inner()
        };
        let fingerprint = |png: &[u8]| {
            use std::hash::{DefaultHasher, Hash, Hasher};
            let mut hasher = DefaultHasher::new();
            png.hash(&mut hasher);
            let fingerprint = hasher.finish();
            (fingerprint, fingerprint)
        };
        let mut previous = png(&first);
        let started = Instant::now();
        let mut settling = FrameSettling::new(started, Some(fingerprint(&previous)));
        let mut now = started;
        for (taken, frame) in frames.into_iter().enumerate() {
            now += capture;
            let current = png(&frame);
            let pixels = crate::caret::difference(&previous, &current, 1.0, || false);
            if settling.observe(now, capture, fingerprint(&current), pixels) == Next::Stop {
                return (settling, taken + 1);
            }
            previous = current;
            now += SETTLE_POLL_INTERVAL;
        }
        panic!("sampling did not stop");
    }

    /// A GTK 4 caret's intensity across successive frames once it blinks:
    /// solid, then fading out and in again.
    fn fading_caret() -> impl Iterator<Item = u8> {
        [
            230, 230, 230, 230, 180, 90, 0, 0, 0, 0, 60, 150, 230, 230, 230,
        ]
        .into_iter()
        .cycle()
    }

    #[test]
    fn typed_text_whose_caret_goes_on_blinking_settles() {
        let (settling, _) = sample_pixels(
            field(false, 230, 250),
            fading_caret().map(|caret| field(true, caret, 250)),
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
        assert!(!settling.deadline_reached);
    }

    #[test]
    fn typed_text_settles_once_its_caret_turns_where_it_fades_from_the_first_frame() {
        let (settling, _) = sample_pixels(
            field(false, 230, 250),
            fading_caret().skip(4).map(|caret| field(true, caret, 250)),
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
        assert!(!settling.deadline_reached);
    }

    #[test]
    fn a_caret_that_only_blinks_is_unchanged_and_not_cursor_only() {
        let (settling, taken) = sample_pixels(
            field(true, 230, 250),
            fading_caret().skip(4).map(|caret| field(true, caret, 250)),
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::Unchanged);
        assert!(settling.deadline_reached);
        assert_eq!(settling.frames_compared as usize, taken);
    }

    #[test]
    fn a_narrow_line_that_keeps_darkening_after_typed_text_keeps_the_frame_changing() {
        let (settling, _) = sample_pixels(
            field(false, 230, 250),
            (0..).map(|step: u32| field(true, 230, 240 - (step % 120) as u8 * 2)),
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::Changing);
        assert!(settling.deadline_reached);
    }

    #[test]
    fn a_narrow_line_that_darkens_for_over_a_second_then_holds_still_settles() {
        // The line darkens one step a frame until just after it has gone on
        // for as long as a caret takes to turn, then holds still.
        let line = (1..=22)
            .map(|step| 250 - 2 * step)
            .chain(std::iter::repeat(206));
        let (settling, _) = sample_pixels(
            field(true, 230, 250),
            line.map(|line| field(true, 230, line)),
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
        assert!(!settling.deadline_reached);
    }

    #[test]
    fn a_caret_blink_after_a_separate_narrow_update_does_not_settle_the_frame() {
        // After the typed text, the caret blinks once, a thin line beside it
        // darkens once and holds, and the caret goes on blinking.
        let caret = [230, 0, 230, 230]
            .into_iter()
            .chain([0, 0, 0, 230, 230, 230].into_iter().cycle());
        let line = [250, 250, 250, 200]
            .into_iter()
            .chain(std::iter::repeat(200));
        let (settling, _) = sample_pixels(
            field(false, 230, 250),
            caret
                .zip(line)
                .map(|(caret, line)| field(true, caret, line)),
        );

        // The line never turns back, so it is never shown to be a blink:
        // it is still undecided from its update, the fourth frame, taken
        // 30 milliseconds after each of three 20-millisecond pauses.
        assert_eq!(settling.frame_state, ApplicationFrameState::Changing);
        assert!(settling.deadline_reached);
        assert_eq!(
            settling.caret.undecided_since(),
            Some(settling.started + Duration::from_millis(4 * 30 + 3 * 20))
        );
    }

    #[test]
    fn a_thin_line_whose_green_climbs_while_its_red_alternates_does_not_settle() {
        // After the typed text, a line one pixel wide at x 100 takes red by
        // turns 200 and 100 while its green climbs every other frame.
        let line = |red: u8, green: u8| {
            let mut image = field(true, 230, 250);
            for y in 10..50 {
                image.put_pixel(100, y, image::Rgba([red, green, 0, 255]));
            }
            image
        };
        let frames = (0..).map(|step: u32| {
            let red = if step.is_multiple_of(2) { 200 } else { 100 };
            line(red, (100 + 4 * (step / 2)).min(250) as u8)
        });
        let (settling, _) = sample_pixels(line(200, 100), {
            let mut first = Some(field(false, 230, 250));
            std::iter::from_fn(move || first.take()).chain(frames)
        });

        assert_eq!(settling.frame_state, ApplicationFrameState::Changing);
        assert!(settling.deadline_reached);
    }

    #[test]
    fn a_caret_first_fading_late_in_a_window_widened_by_slow_captures_is_followed() {
        // Captures of 400 ms end at 0.4, 0.82, 1.24, 1.66 and 2.08 seconds:
        // the text changes at the first two, the caret first fades at the
        // third, past the one-second minimum but inside the window four
        // such captures make, and turns back at the fifth.
        let frames = [
            field(true, 230, 250),
            field(false, 230, 250),
            field(false, 0, 250),
            field(false, 0, 250),
            field(false, 230, 250),
            field(false, 230, 250),
        ];
        let (settling, taken) =
            sample_pixels_captured_in(Duration::from_millis(400), field(false, 230, 250), frames);

        assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
        assert!(!settling.deadline_reached);
        assert_eq!(taken, 5);
    }

    #[test]
    fn a_caret_blinking_faster_than_slow_captures_can_follow_is_unchanged() {
        // Captures of 400 ms catch the caret of five blinks each further on
        // as it fades in, and then a sixth faded out.
        let caret = [60, 100, 140, 180, 230, 0, 0, 0];
        let (settling, taken) = sample_pixels_captured_in(
            Duration::from_millis(400),
            field(true, 20, 250),
            caret.map(|caret| field(true, caret, 250)),
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::Unchanged);
        assert_eq!(taken, 6);
    }

    #[test]
    fn a_narrow_line_that_keeps_darkening_is_a_change_on_slow_captures() {
        let (settling, _) = sample_pixels_captured_in(
            Duration::from_millis(800),
            field(true, 230, 250),
            (1..).map(|step: u32| field(true, 230, 250 - (step % 20) as u8 * 10)),
        );

        assert_eq!(settling.frame_state, ApplicationFrameState::Changing);
    }

    #[test]
    fn a_narrow_difference_undecided_at_the_window_end_holds_it_open_until_decided() {
        // The caret holds solid for most of the second, then begins to fade
        // just before the window closes and turns well after it.
        let caret = std::iter::repeat_n(230, 17)
            .chain([180, 90, 0, 0, 0, 0, 0, 0, 60, 150, 230])
            .chain(std::iter::repeat(230));
        let (settling, taken) = sample_pixels(
            field(true, 230, 250),
            caret.map(|caret| field(true, caret, 250)),
        );

        // The caret turns at the 26th frame, half a second after the window
        // would have closed at the 21st.
        assert_eq!(settling.frame_state, ApplicationFrameState::Unchanged);
        assert_eq!(taken, 26);
    }

    /// A bar `width` wide, a block cursor and a text caret, each apart from
    /// the others.
    fn drawn(width: u32, cursor: bool, caret: bool) -> Vec<u8> {
        let ink = image::Rgba([20, 20, 20, 255]);
        let mut frame = image::RgbaImage::from_pixel(100, 40, image::Rgba([250; 4]));
        for y in 5..35 {
            let bar = 5..5 + width;
            let cursor = if cursor { 80..89 } else { 0..0 };
            let caret = if caret { 95..96 } else { 0..0 };
            for x in bar.chain(cursor).chain(caret) {
                frame.put_pixel(x, y, ink);
            }
        }
        let mut encoded = std::io::Cursor::new(Vec::new());
        frame
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        encoded.into_inner()
    }

    /// Runs over the frames `shown` answers by how long after the cited one
    /// each is taken, 50 milliseconds apart.
    fn sample_drawn(shown: impl Fn(Duration) -> (u32, bool, bool)) -> FrameSettling {
        const STEP: Duration = Duration::from_millis(50);
        let started = Instant::now();
        let mut settling = FrameSettling::new(started, Some((0, 0)));
        let mut previous = shown(Duration::ZERO);
        let mut same = 0;
        for index in 1..100 {
            let elapsed = STEP * index;
            let current = shown(elapsed);
            let pixels = (current != previous).then(|| {
                same = u64::from(index);
                let png = |(width, cursor, caret)| drawn(width, cursor, caret);
                difference(&png(previous), &png(current), 1.0, || false).unwrap()
            });
            previous = current;
            let capture = STEP - SETTLE_POLL_INTERVAL;
            if settling.observe(started + elapsed, capture, (same, same), pixels) == Next::Stop {
                return settling;
            }
        }
        panic!("sampling did not stop");
    }

    #[test]
    fn a_flat_step_settles_wherever_a_cursor_or_a_caret_is_in_its_blink() {
        // The bar takes two steps, the second as a caret may be turning too.
        for phase in (0..900).step_by(50) {
            for (cursor, caret) in [(true, false), (false, true)] {
                let settling = sample_drawn(|elapsed| {
                    let elapsed = elapsed.as_millis();
                    let on = (elapsed + phase) / 450 % 2 == 0;
                    let width = match elapsed {
                        0 => 60,
                        1..150 => 50,
                        _ => 30,
                    };
                    (width, cursor && on, caret && on)
                });
                assert_eq!(
                    (settling.frame_state, settling.deadline_reached),
                    (ApplicationFrameState::Settled, false),
                    "cursor {cursor}, caret {caret}, phase {phase}"
                );
            }
        }
    }

    #[test]
    fn a_flat_cell_that_changes_again_settles_only_once_it_holds_still() {
        // The last change comes just before the first has stood for a second.
        let settling = sample_drawn(|elapsed| {
            let width = match elapsed.as_millis() {
                0 => 60,
                1..1000 => 40,
                _ => 50,
            };
            (width, false, false)
        });

        assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
        // Twenty frames to the change, then the quiet period's three.
        assert_eq!(settling.frames_compared, 23);
    }
}
