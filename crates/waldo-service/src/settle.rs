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
//!
//! A cell that goes from one flat colour to another may be a block cursor's
//! blink or a change, and takes up to a second to tell. Until then
//! [`FrameSettling`] weighs the frames both ways, and the window is held open
//! for it.

use std::time::{Duration, Instant};

use waldo_protocol::ApplicationFrameState;

use crate::caret::{CARET_TURN, CaretBlinks, ChangedPixels, Difference, StandingBlock, Verdict};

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

/// What the frames compared so far come to.
#[derive(Clone, Debug)]
struct Reading {
    first_change: Option<Instant>,
    last_change: Instant,
    caret: CaretBlinks,
    state: ApplicationFrameState,
}

impl Reading {
    /// Takes into account how the application's pixels in the frame returned
    /// at `now` differ from the frame before it, where `pointer_moved` says
    /// that the pointer's own image is all that does.
    fn observe(&mut self, now: Instant, difference: Difference, pointer_moved: bool) {
        if self.caret.classify(difference, now) == Verdict::Change {
            self.first_change.get_or_insert(now);
            self.last_change = now;
            self.state = ApplicationFrameState::Changing;
        } else if pointer_moved && self.state == ApplicationFrameState::Unchanged {
            self.state = ApplicationFrameState::CursorOnly;
        }
        // A frame that had settled is changing again while a narrow difference
        // begun since is undecided.
        if matches!(
            self.state,
            ApplicationFrameState::Changing | ApplicationFrameState::Settled
        ) {
            let quiet = now.saturating_duration_since(self.last_change) >= SETTLE_QUIET_PERIOD;
            self.state = if quiet && self.caret.undecided_since().is_none() {
                ApplicationFrameState::Settled
            } else {
                ApplicationFrameState::Changing
            };
        }
    }

    fn settled(&self) -> bool {
        self.state == ApplicationFrameState::Settled
    }

    /// When the sampling window, `started` then, closes on this reading where
    /// the slowest capture took `slowest_frame_capture`.
    fn deadline(&self, started: Instant, slowest_frame_capture: Duration) -> Instant {
        let window_end = started + MIN_SETTLE_WINDOW;
        let next_capture = slowest_frame_capture + SETTLE_POLL_INTERVAL;
        let deadline = match self.first_change {
            Some(first_change) if self.state == ApplicationFrameState::Changing => window_end
                .max(started + slowest_frame_capture * SETTLE_WINDOW_CAPTURES)
                .max(first_change + SETTLE_QUIET_PERIOD + next_capture * 2),
            _ => window_end,
        };
        // A narrow difference first seen inside the window, however wide
        // slow captures have made it, is followed until it is a blink or a
        // change.
        self.caret
            .undecided_since()
            .filter(|since| *since < deadline)
            .map_or(deadline, |since| {
                deadline.max(since + self.caret.time_to_decide(next_capture))
            })
    }
}

/// A block that may be a cursor's blink, and what the frames come to if it is
/// a change.
#[derive(Debug)]
struct Doubt {
    block: StandingBlock,
    if_changed: Reading,
}

/// The state of one post-action sampling run.
///
/// While a block may be a cursor's blink, `reading` leaves it out and its
/// [`Doubt`] counts it as any other change. A block that turns back takes its
/// doubt with it, and the first to stand for longer than a cursor would leaves
/// its own reading as the only one. So a cell that stays is reported as a
/// change wider than any cursor is, only later.
#[derive(Debug)]
pub(crate) struct FrameSettling {
    started: Instant,
    slowest_frame_capture: Duration,
    previous: Option<Fingerprints>,
    reading: Reading,
    /// The earliest block first.
    doubts: Vec<Doubt>,
    /// Whether a cursor blinked where the frame before shows an empty cell.
    unplaced_blink: bool,
    /// When the window closed while a doubt was still being followed.
    closed: Option<Instant>,
    /// Until when a change told only after the window closed may settle.
    settle_by: Option<Instant>,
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
            previous: baseline,
            reading: Reading {
                first_change: None,
                last_change: started,
                caret: CaretBlinks::default(),
                state: ApplicationFrameState::Unchanged,
            },
            doubts: Vec::new(),
            unplaced_blink: false,
            closed: None,
            settle_by: None,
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
        if let Some((previous_frame, previous_application_frame)) = self.previous.replace(frame) {
            self.frames_compared += 1;
            let same_application_frame = frame.1 == previous_application_frame;
            let difference = if same_application_frame {
                Difference::None
            } else {
                pixels.unwrap_or(Difference::Wider)
            };
            self.weigh(
                now,
                difference,
                same_application_frame && frame.0 != previous_frame,
            );
        }
        let next = self.next(now);
        self.frame_state = self.reading.state;
        if next == Next::Stop && !self.settled() {
            self.deadline_reached = true;
            // A block still in doubt is neither no change nor a settled one.
            // Nor is a cursor that blinks where the frame before shows none,
            // and may have come there.
            if !self.doubts.is_empty() || self.unplaced_blink {
                self.frame_state = ApplicationFrameState::Changing;
            }
        }
        next
    }

    /// Brings every reading up to the frame returned at `now`.
    fn weigh(&mut self, now: Instant, difference: Difference, pointer_moved: bool) {
        // What a block changed that no block in doubt holds: one that turns
        // another back is no further one.
        let further = match &difference {
            Difference::Block(block) => {
                let others = self.doubts.iter().map(|doubt| &doubt.block);
                StandingBlock::new(block, now, others)
            }
            _ => None,
        };
        match &difference {
            Difference::None => {}
            Difference::CaretSized(changed) => self.move_blocks(changed),
            Difference::Block(block) => self.move_blocks(&block.pixels),
            Difference::Wider => self.doubts.clear(),
        }
        let doubt = further.map(|block| {
            let mut if_changed = self.reading.clone();
            if_changed.observe(now, difference.clone(), pointer_moved);
            Doubt { block, if_changed }
        });
        for other in &mut self.doubts {
            other
                .if_changed
                .observe(now, difference.clone(), pointer_moved);
        }
        self.doubts.extend(doubt);
        let without_blocks = match difference {
            Difference::Block(_) => Difference::None,
            difference => difference,
        };
        self.reading.observe(now, without_blocks, pointer_moved);
        self.confirm(now);
    }

    /// Records what `changed` does to each block in doubt, and drops those that
    /// have turned back.
    fn move_blocks(&mut self, changed: &ChangedPixels) {
        let unplaced_blink = &mut self.unplaced_blink;
        self.doubts.retain_mut(|doubt| {
            let stands = doubt.block.stands_after(changed);
            if !stands {
                *unplaced_blink |= doubt.block.appeared();
            }
            stands
        });
    }

    /// Takes the earliest block in doubt for a change where it has outlasted a
    /// cursor. Its reading has counted every block since.
    fn confirm(&mut self, now: Instant) {
        let confirmed = self
            .doubts
            .first()
            .is_some_and(|doubt| doubt.block.outlasts_a_cursor(now));
        if confirmed {
            self.reading = self.doubts.swap_remove(0).if_changed;
            self.doubts.clear();
            // The window may have closed by now. The time is given once, so that
            // it does close.
            let next_capture = self.slowest_frame_capture + SETTLE_POLL_INTERVAL;
            self.settle_by
                .get_or_insert(now + SETTLE_QUIET_PERIOD + next_capture * 2);
        }
    }

    /// Whether the frame has settled, whichever way each doubt falls.
    fn settled(&self) -> bool {
        self.reading.settled() && self.doubts.iter().all(|doubt| doubt.if_changed.settled())
    }

    /// Whether to go on after the frame returned at `now`.
    fn next(&mut self, now: Instant) -> Next {
        if self.settled() {
            return Next::Stop;
        }
        let deadline = self
            .reading
            .deadline(self.started, self.slowest_frame_capture);
        let deadline = self.settle_by.map_or(deadline, |by| deadline.max(by));
        // The window has closed where the next capture would start after it.
        if self.frames_compared == 0 || now + SETTLE_POLL_INTERVAL < deadline {
            return Next::Capture;
        }
        // It is held open until no block is in doubt, though not for ever.
        let closed = *self.closed.get_or_insert(now);
        if !self.doubts.is_empty() && now < closed + CARET_TURN * 2 {
            Next::Capture
        } else {
            Next::Stop
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use waldo_protocol::ApplicationFrameState;

    use super::{Difference, Fingerprints, FrameSettling, Next, SETTLE_POLL_INTERVAL};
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
            settling.reading.caret.undecided_since(),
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

    /// What a script shows at one time: a bar this wide, a block cursor and a
    /// text caret, each apart from the others.
    type Shown = (u32, bool, bool);

    fn drawn((width, cursor, caret): Shown) -> Vec<u8> {
        let ink = image::Rgba([20, 20, 20, 255]);
        let mut frame = image::RgbaImage::from_pixel(100, 34, image::Rgba([250; 4]));
        for y in 2..32 {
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

    /// Runs scripts, remembering how each pair of looks differs.
    #[derive(Default)]
    struct Scripts(std::collections::HashMap<(Shown, Shown), Difference>);

    impl Scripts {
        /// Runs over what `shown` answers by the milliseconds since the cited
        /// frame, each capture taking `capture`. Where `tells_cursors` is not
        /// set, a block is as wide a change as any.
        fn run(
            &mut self,
            capture: u64,
            tells_cursors: bool,
            shown: impl Fn(u64) -> Shown,
        ) -> FrameSettling {
            let capture = Duration::from_millis(capture);
            let started = Instant::now();
            let mut settling = FrameSettling::new(started, Some((0, 0)));
            let mut previous = shown(0);
            let mut same = 0;
            for index in 1..1_000 {
                let elapsed = (capture + SETTLE_POLL_INTERVAL) * index;
                let current = shown(elapsed.as_millis() as u64);
                let pixels = (current != previous).then(|| {
                    same = u64::from(index);
                    let difference = self.0.entry((previous, current)).or_insert_with(|| {
                        difference(&drawn(previous), &drawn(current), 1.0, || false).unwrap()
                    });
                    match difference {
                        Difference::Block(_) if !tells_cursors => Difference::Wider,
                        difference => difference.clone(),
                    }
                });
                previous = current;
                if settling.observe(started + elapsed, capture, (same, same), pixels) == Next::Stop
                {
                    return settling;
                }
            }
            panic!("sampling did not stop");
        }
    }

    /// What blinks beside the bar.
    #[derive(Clone, Copy, Debug)]
    enum Beside {
        Nothing,
        /// A block cursor, on and off for as long as this.
        Cursor(u64),
        /// A text caret, on for the first of each and off for the second.
        Caret(u64, u64),
    }

    impl Beside {
        /// Whether a cursor and whether a caret shows at `at`.
        fn shown(self, at: u64) -> (bool, bool) {
            match self {
                Self::Nothing => (false, false),
                Self::Cursor(look) => ((at / look).is_multiple_of(2), false),
                Self::Caret(on, off) => (false, at % (on + off) < on),
            }
        }
    }

    #[test]
    fn a_flat_cell_that_stays_settles_wherever_a_wider_change_would() {
        let mut scripts = Scripts::default();
        let mut settled = 0;
        for capture in [10, 30, 80, 100, 180, 250, 350, 500] {
            for beside in [
                Beside::Nothing,
                Beside::Caret(800, 400),
                Beside::Caret(600, 600),
                Beside::Caret(500, 500),
            ] {
                for phase in (0..1_200).step_by(75) {
                    if matches!(beside, Beside::Nothing) && phase > 0 {
                        continue;
                    }
                    for changed_at in (1..1_300).step_by(100) {
                        for (from, to) in [(40, 60), (60, 40)] {
                            let shown = |at| {
                                let (cursor, caret) = beside.shown(at + phase);
                                (if at < changed_at { from } else { to }, cursor, caret)
                            };
                            let wider = scripts.run(capture, false, shown);
                            if wider.frame_state != ApplicationFrameState::Settled {
                                continue;
                            }
                            settled += 1;
                            let cell = scripts.run(capture, true, shown);
                            assert_eq!(
                                (cell.frame_state, cell.deadline_reached),
                                (ApplicationFrameState::Settled, false),
                                "capture {capture}, {beside:?} from {phase}, {from} to {to} at {changed_at}"
                            );
                        }
                    }
                }
            }
        }
        assert!(settled > 5_000, "{settled}");
    }

    #[test]
    fn a_flat_cell_that_stays_settles_beside_a_blinking_block_cursor() {
        let mut scripts = Scripts::default();
        for capture in [10, 30, 80, 100, 180, 250, 350] {
            for look in [450, 550, 750] {
                for phase in (0..2 * look).step_by(75) {
                    for changed_at in (1..950).step_by(100) {
                        let settling = scripts.run(capture, true, |at| {
                            let (cursor, caret) = Beside::Cursor(look).shown(at + phase);
                            (if at < changed_at { 60 } else { 40 }, cursor, caret)
                        });
                        // A cell cannot be seen to change before the window
                        // closes where no capture is left to see it.
                        if changed_at + capture + 20 > 1_000 {
                            continue;
                        }
                        assert_eq!(
                            (settling.frame_state, settling.deadline_reached),
                            (ApplicationFrameState::Settled, false),
                            "capture {capture}, look {look} from {phase}, at {changed_at}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn a_block_cursors_blink_alone_is_no_change_and_one_that_may_have_come_is_changing() {
        let mut scripts = Scripts::default();
        for capture in [10, 30, 80, 100, 180, 250, 350] {
            for look in [450, 550, 750] {
                for phase in (0..2 * look).step_by(25) {
                    let settling = scripts.run(capture, true, |at| {
                        let (cursor, caret) = Beside::Cursor(look).shown(at + phase);
                        (40, cursor, caret)
                    });
                    let shown_first = Beside::Cursor(look).shown(phase).0;
                    let expected = if shown_first {
                        ApplicationFrameState::Unchanged
                    } else {
                        ApplicationFrameState::Changing
                    };
                    assert_eq!(
                        settling.frame_state, expected,
                        "capture {capture}, look {look} from {phase}"
                    );
                    assert!(settling.deadline_reached);
                    // The window waits for the cursor to turn back once.
                    let longest = 1_000 + look + 2 * (capture + 20);
                    assert!(u64::from(settling.frames_compared) * (capture + 20) <= longest);
                }
            }
        }
    }

    /// The state a bar comes to that takes each width from its time on.
    fn stepped(capture: u64, steps: &[(u64, u32)]) -> FrameSettling {
        Scripts::default().run(capture, true, |at| {
            let (_, width) = steps.iter().rev().find(|(from, _)| at >= *from).unwrap();
            (*width, false, false)
        })
    }

    #[test]
    fn a_flat_cell_that_changes_more_than_once_settles_once_it_holds_still() {
        for steps in [
            // A narrow step before, and a cell that goes part of the way back.
            [(0, 60), (50, 58), (100, 40)],
            [(0, 40), (50, 42), (100, 60)],
            [(0, 40), (50, 60), (100, 50)],
            // One that turns back as a cursor does, and then stays changed.
            [(0, 40), (50, 60), (500, 40)],
        ] {
            let settling = stepped(30, &steps);
            if steps[2].1 == steps[0].1 {
                assert_eq!(settling.frame_state, ApplicationFrameState::Changing);
            } else {
                assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
            }
        }
        let blinked = [(0, 60), (50, 40), (500, 60), (950, 40)];
        assert_eq!(
            stepped(30, &blinked).frame_state,
            ApplicationFrameState::Settled
        );
        // The last change comes just before the first has stood for a second.
        let again = stepped(30, &[(0, 60), (50, 40), (1_000, 50)]);
        assert_eq!(again.frame_state, ApplicationFrameState::Settled);
        // Twenty frames to the change, then the quiet period's three.
        assert_eq!(again.frames_compared, 23);
    }

    #[test]
    fn a_change_that_comes_while_a_cursor_holds_the_window_open_is_told() {
        let mut scripts = Scripts::default();
        // The cursor goes off at 900 milliseconds and comes back at 1350.
        for (from, to) in [(60, 40), (40, 60), (10, 60)] {
            for changed_at in (1_000..1_300).step_by(50) {
                let settling = scripts.run(30, true, |at| {
                    let (cursor, caret) = Beside::Cursor(900).shown(at);
                    (
                        if at < changed_at { from } else { to },
                        cursor || at >= 1_350,
                        caret,
                    )
                });
                assert_eq!(
                    settling.frame_state,
                    ApplicationFrameState::Settled,
                    "{from} to {to} at {changed_at}"
                );
            }
        }
    }

    #[test]
    fn a_flat_cell_that_follows_a_wider_change_holds_still_before_it_settles() {
        // The wider change has held still for long enough at the fourth frame.
        let settling = stepped(30, &[(0, 10), (50, 60), (200, 40)]);

        assert_eq!(settling.frame_state, ApplicationFrameState::Settled);
        assert_eq!(settling.frames_compared, 7);
    }

    #[test]
    fn a_narrow_change_begun_after_the_frame_settled_is_followed_too() {
        // The bar grows at 50 milliseconds and has held still for long enough
        // at 200. The cursor goes off at 150, which keeps the look going, and a
        // thin line appears at 250.
        let run = |line_until| {
            Scripts::default().run(30, true, |at| {
                let width = if at < 50 { 10 } else { 60 };
                (
                    width,
                    !(150..600).contains(&at),
                    (250..line_until).contains(&at),
                )
            })
        };

        let stays = run(u64::MAX);
        assert_eq!(stays.frame_state, ApplicationFrameState::Changing);
        assert!(stays.deadline_reached);
        // One that turns back, as a caret does, leaves the bar's change
        // settled.
        let blinks = run(800);
        assert_eq!(blinks.frame_state, ApplicationFrameState::Settled);
        assert!(!blinks.deadline_reached);
    }

    #[test]
    fn cells_that_go_on_changing_do_not_hold_the_window_open_for_ever() {
        // Two bars shrink by turns, further each time, and each is back before
        // it can be told, though never before the other has changed.
        let frame = |at: u64| {
            let width = |from: u64| match at.checked_sub(from) {
                Some(since) if since % 900 < 600 => 36 - 4 * (since / 900) as u32,
                _ => 40,
            };
            let mut frame = image::RgbaImage::from_pixel(100, 40, image::Rgba([250; 4]));
            for y in 2..38 {
                for x in (0..width(50)).chain(50..50 + width(500)) {
                    frame.put_pixel(x, y, image::Rgba([20, 20, 20, 255]));
                }
            }
            frame
        };
        let (settling, taken) = sample_pixels(frame(0), (1..).map(|index| frame(50 * index)));

        assert_eq!(settling.frame_state, ApplicationFrameState::Changing);
        assert!(settling.deadline_reached);
        // The window closes at a second, and for good two seconds later.
        assert_eq!(taken, 60);
    }

    #[test]
    fn a_bar_that_never_stops_growing_does_not_hold_the_window_open_for_ever() {
        let mut scripts = Scripts::default();
        for (capture, growth) in [(30, 4), (350, 4), (500, 4), (700, 4), (1_000, 1)] {
            let settling = scripts.run(capture, true, |at| {
                (5 + (at / 100 * growth) as u32 % 70, false, false)
            });

            assert_eq!(settling.frame_state, ApplicationFrameState::Changing);
            assert!(settling.deadline_reached);
            // The window closes after a second or a few captures, a cell is
            // told within two more, and then has the time to settle once.
            let longest = 1_000.max(4 * capture) + 2_150 + 3 * (capture + 20);
            let taken = u64::from(settling.frames_compared) * (capture + 20);
            assert!(taken <= longest, "capture {capture}: {taken} ms");
        }
    }
}
