//! Telling a text caret's blink from a change to what an application shows.
//!
//! A text field with the keyboard focus draws a caret that blinks for some
//! seconds after its last input: GTK's default blinks for ten seconds on a
//! cycle of 1.2, and GTK 4 fades the caret in and out across it. Frames taken
//! a fraction of a second apart then differ in the caret's pixels however
//! still the text is, so a field with the focus never holds still for long
//! enough to be seen to.
//!
//! Two frames differ by no more than a caret where every pixel that differs
//! lies within a rectangle no wider than [`CARET_MAX_WIDTH`] and no taller
//! than [`CARET_MAX_HEIGHT`] logical pixels. Such a difference is neither a
//! change nor a blink until the pixels show which. A caret turns back, so a
//! narrow difference is a blink once every pixel it changes has turned back,
//! each channel of it that has moved having moved back the way it came,
//! at least once since the last wider difference, and stays within the
//! values it has taken since. The move that first turns a pixel back may
//! go past them: a caret first seen part way through a fade, then drawn
//! solid by a key, fades out past where it was first seen. A narrow
//! difference whose pixels have still not turned back once [`CARET_TURN`]
//! has passed since the first such difference is a change, provided no two
//! frames since came further apart than [`CARET_UNSEEN_TURN`]. Across a
//! longer gap a caret can turn twice unseen and look as if it went on one
//! way, so the change then takes [`CARET_TURN_DIFFERENCES`] such
//! differences. Each later difference that moves a pixel of a change again
//! is one too; a change leaves nothing undecided, so it settles once it
//! stops. A narrow difference that moves none of a change's pixels is
//! undecided for a second of its own. A blink settles nothing while pixels
//! an earlier narrow difference changed are neither turned back nor part of
//! a change. A frame that matches the one before decides nothing, so a
//! caret sampled more slowly than it blinks, and seen off twice running, is
//! not taken for a change.
//!
//! So a caret that fades in and out, by turns one column and two, is a blink
//! once it has turned, while a line whose colour keeps moving one way, a
//! fill that grows and text drawn a sliver at a time never turn back and
//! are a change. A narrow element that changes once and then holds still
//! stays undecided, and one that does turn back, as a thin line that
//! pulses, cannot be told from a caret and is taken for a blink. Text typed
//! or deleted moves the caret along with the glyphs, so its difference
//! spans both of the caret's places and is wider than a caret.
//!
//! A terminal's cursor is a block the size of a character cell, too wide for
//! that rule, and a cell of that size also holds what a program draws: a
//! spinner turns back just as a blink does. What tells a cursor over an empty
//! cell is that the whole cell goes from one flat colour to another, which no
//! character does. kitty and Alacritty both blink so, every pixel of the cell
//! at once about each half second. Two frames that differ only in a
//! rectangle that is one colour in each, no larger than [`BLOCK_MAX_WIDTH`]
//! by [`CARET_MAX_HEIGHT`] and taller than it is wide, as a cell is, are
//! judged as a caret's are, by whether the pixels turn back. A cursor that
//! moves on by a cell fills two, neither flat across both, and is a change.
//! Unlike a narrow difference, a block that has not turned back when a second
//! has passed is a change even where it holds still, since a cursor would
//! have turned. So something flat that an application draws once, a cell of a
//! bar say, still settles. Each block has a second of its own from when it
//! changed, whatever else on the screen blinks or moves meanwhile, and one that
//! turned back and changes again has another. Turning back is showing the look
//! it had before, so a cursor that fades is followed only where a frame catches
//! it whole. Once a block is a change, narrow differences from before it no
//! longer matter, as after any wider one. Where two frames come further apart than
//! [`BLOCK_UNSEEN_TURN`] a turn could pass unseen, so nothing tells a cursor
//! there, and a block is a change at once, as any other difference its size.
//!
//! Two frames alone cannot say whether a block is a blink, so whether a frame
//! has changed since an earlier one is answered, where they differ in a block,
//! by watching that cell on: [`Block::watch`] says it changed unless the cell
//! turns back.
//!
//! A cursor seen to blink where the earlier frame shows an empty cell may have
//! blinked in place or have come there, as it does when a space is typed: the
//! earlier frame does not show where it was. That is told as undecided and not
//! as no change, which leaves the frame `changing`. Where the earlier frame
//! shows the cursor, one that moves changes two cells and is a change.
//!
//! Two things a cursor does are not told so. One that blinks over a
//! character differs from the cell without it in some of the character's
//! pixels and not in others, as one character replacing another does, so it
//! counts as a change. So does an underline, which looks no different from a
//! step of a progress bar.
//!
//! The comparison is of decoded pixels. Frames that cannot be decoded, or
//! that differ in size, are taken to differ by more than a caret.

use std::{
    cmp::Ordering,
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::{Duration, Instant},
};

use image::RgbaImage;

/// The widest caret, in logical pixels.
const CARET_MAX_WIDTH: f64 = 3.0;
/// The tallest caret, in logical pixels: a line of large text.
const CARET_MAX_HEIGHT: f64 = 64.0;
/// The widest block cursor, in logical pixels: a cell of large text is about
/// half as wide as it is tall.
const BLOCK_MAX_WIDTH: f64 = 32.0;
/// The longest a caret shows one look before it turns back: GTK's default
/// shows it for 0.8 seconds of each 1.2, and Qt and Chromium for half of a
/// second.
pub(crate) const CARET_TURN: Duration = Duration::from_secs(1);
/// The longest time between two frames in which a caret cannot turn back and
/// turn again unseen: GTK holds its caret solid, and then off, for 0.3 seconds
/// of each blink.
const CARET_UNSEEN_TURN: Duration = Duration::from_millis(250);
/// The longest time between two frames in which a block cursor cannot turn back
/// and turn again unseen: kitty and Alacritty hold each look for 0.43 seconds or
/// more.
const BLOCK_UNSEEN_TURN: Duration = Duration::from_millis(400);
/// The pause between two looks at a block being watched.
const BLOCK_WATCH_INTERVAL: Duration = Duration::from_millis(20);
/// How many narrow differences, none of which turns back, a change takes where
/// frames came further apart than [`CARET_UNSEEN_TURN`]. Each frame can then
/// catch a fading caret further on in a different blink, and a few in a row do
/// by chance.
const CARET_TURN_DIFFERENCES: u32 = 6;

/// How the pixels of two frames differ.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Difference {
    /// In no pixel.
    None,
    /// Only in these pixels, which a caret could fill.
    CaretSized(ChangedPixels),
    /// Only in these pixels, a cell that went from one flat colour to
    /// another, as a terminal's block cursor blinks.
    Block(Block),
    /// By more than either could, or in a way that could not be measured.
    Wider,
}

/// The pixels in which two frames differ.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChangedPixels(Vec<ChangedPixel>);

/// A cell that is one flat colour in each of two frames, and not the same.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Block {
    pixels: ChangedPixels,
    /// Whether the earlier frame shows the cell as empty, the colour of what
    /// surrounds it, so that a cursor there now was not seen there before.
    appeared: bool,
}

/// What watching a block showed it to be.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Watched {
    /// It stood for as long as no cursor does, or could not be followed.
    Change,
    /// It turned back, as a cursor that stayed where it was does.
    Blink,
    /// It turned back, and the earlier frame does not show whether the cursor
    /// was there.
    UnplacedBlink,
}

impl Block {
    /// Watches the cell in frames `capture` returns as PNGs, until it turns
    /// back to its earlier look or a cursor would have.
    pub(crate) fn watch<E>(
        &self,
        mut capture: impl FnMut() -> Result<Arc<[u8]>, E>,
    ) -> Result<Watched, E> {
        let mut first_look = None;
        let mut last: Option<(Instant, Arc<[u8]>)> = None;
        loop {
            let frame = capture()?;
            let now = Instant::now();
            let unseen = last
                .as_ref()
                .is_some_and(|(at, _)| now.saturating_duration_since(*at) > BLOCK_UNSEEN_TURN);
            if last.as_ref().is_none_or(|(_, seen)| *seen != frame) && self.turned_back(&frame) {
                return Ok(if self.appeared {
                    Watched::UnplacedBlink
                } else {
                    Watched::Blink
                });
            }
            let since = *first_look.get_or_insert(now);
            if unseen || now.saturating_duration_since(since) >= CARET_TURN {
                return Ok(Watched::Change);
            }
            last = Some((now, frame));
            std::thread::sleep(BLOCK_WATCH_INTERVAL);
        }
    }

    /// Whether the PNG `frame` shows every pixel of the cell as it was in the
    /// earlier frame.
    fn turned_back(&self, frame: &[u8]) -> bool {
        decode(frame).is_some_and(|image| {
            self.pixels.0.iter().all(|pixel| {
                image
                    .get_pixel_checked(pixel.at.0, pixel.at.1)
                    .is_some_and(|now| now.0 == pixel.before)
            })
        })
    }
}

/// A pixel, by column and row in physical pixels, and its value in each of
/// two frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ChangedPixel {
    at: (u32, u32),
    before: [u8; 4],
    after: [u8; 4],
}

/// How the PNG frames `previous` and `current`, captured at `scale` physical
/// pixels to the logical pixel, differ, or `None` where `interrupted`
/// answered true between the steps of the comparison.
pub(crate) fn difference(
    previous: &[u8],
    current: &[u8],
    scale: f64,
    interrupted: impl Fn() -> bool,
) -> Option<Difference> {
    let previous = decode(previous);
    if interrupted() {
        return None;
    }
    let current = decode(current);
    if interrupted() {
        return None;
    }
    let (Some(previous), Some(current)) = (previous, current) else {
        return Some(Difference::Wider);
    };
    if previous.dimensions() != current.dimensions() {
        return Some(Difference::Wider);
    }
    Some(match changed_region(&previous, &current) {
        None => Difference::None,
        Some(region) if region.fits(CARET_MAX_WIDTH, CARET_MAX_HEIGHT, scale) => {
            Difference::CaretSized(changed_pixels(&previous, &current, region))
        }
        Some(region)
            if region.fits(BLOCK_MAX_WIDTH, CARET_MAX_HEIGHT, scale)
                && region.bottom - region.top > region.right - region.left
                && is_flat(&previous, region)
                && is_flat(&current, region) =>
        {
            Difference::Block(Block {
                pixels: changed_pixels(&previous, &current, region),
                appeared: is_empty(&previous, region),
            })
        }
        Some(_) => Difference::Wider,
    })
}

/// Whether an application's frame has changed since an earlier observation of
/// it, by more than a caret or a block cursor could change it. `later` and
/// `earlier` are PNG frames captured at `scale`; `capture` takes another frame
/// of the same source, and is called only where they differ in a block. `None`
/// where `interrupted` answered true between the steps of the comparison.
pub(crate) fn changed_beyond_caret<E>(
    earlier: &[u8],
    later: &[u8],
    scale: f64,
    interrupted: impl Fn() -> bool,
    capture: impl FnMut() -> Result<Arc<[u8]>, E>,
) -> Result<Option<Watched>, E> {
    Ok(match difference(earlier, later, scale, interrupted) {
        None => None,
        Some(Difference::Wider) => Some(Watched::Change),
        Some(Difference::None | Difference::CaretSized(_)) => Some(Watched::Blink),
        Some(Difference::Block(block)) => Some(block.watch(capture)?),
    })
}

/// What a difference between a frame and the one before it is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// A change to what the application shows.
    Change,
    /// A change as well: a block has stood for longer than a cursor would, and
    /// last changed at this frame, which may be an earlier one.
    ChangeSince(Instant),
    /// No change: none at all, or a caret's blink.
    NoChange,
    /// Narrow or a block, and not yet shown to be either.
    Undecided,
}

/// Follows the differences between successive frames, telling which are a
/// change to what the application shows and which a caret's blink.
#[derive(Debug, Default)]
pub(crate) struct CaretBlinks {
    narrow: NarrowBlinks,
    /// The blocks that do not look as they first did and are not yet taken for
    /// a change, the earliest first. No two hold the same pixel.
    blocks: Vec<StandingBlock>,
    /// The pixels of every block that has turned back.
    turned_back: BTreeSet<(u32, u32)>,
    /// Whether a block has appeared in an empty cell.
    block_appeared: bool,
    /// When the last frame was seen.
    last_frame: Option<Instant>,
}

/// A cell that changed from one flat colour to another and has not turned back.
#[derive(Debug)]
struct StandingBlock {
    since: Instant,
    /// When any of its pixels last changed.
    last_moved: Instant,
    /// Whether it is a cell that has turned back before, as a cursor's does.
    blinked: bool,
    /// The look each of its pixels had before, and has now.
    pixels: BTreeMap<(u32, u32), ([u8; 4], [u8; 4])>,
    /// The narrow differences since it changed. They are all that is left to
    /// decide once it is a change, as after any wider one.
    narrow_since: NarrowBlinks,
}

/// Follows the narrow differences between successive frames.
#[derive(Clone, Debug, Default)]
struct NarrowBlinks {
    /// What each pixel a narrow difference changed has done since the last
    /// wider difference.
    pixels: BTreeMap<(u32, u32), PixelHistory>,
    /// The differences still undecided: those whose pixels have neither
    /// turned back nor been taken for a change.
    undecided: Option<Undecided>,
}

#[derive(Clone, Copy, Debug)]
struct Undecided {
    /// When the first of them was seen.
    since: Instant,
    /// How many there have been.
    differences: u32,
    /// Whether two frames since came further apart than
    /// [`CARET_UNSEEN_TURN`].
    sparse: bool,
    /// Whether the last frame differed from the one before it.
    moving: bool,
}

#[derive(Clone, Copy, Debug)]
struct PixelHistory {
    /// The least and greatest value of each channel it has taken.
    least: [u8; 4],
    greatest: [u8; 4],
    /// Which way each channel last moved.
    last_move: [Option<Ordering>; 4],
    /// Whether each channel has moved back the way it came.
    channel_turned: [bool; 4],
    /// Whether the pixel went on without turning back for as long as a
    /// caret's would take to, and so is part of a change.
    changed: bool,
}

impl CaretBlinks {
    /// What `difference`, between the frame taken at `at` and the frame
    /// before it, is.
    pub(crate) fn classify(&mut self, difference: Difference, at: Instant) -> Verdict {
        let gap = self
            .last_frame
            .replace(at)
            .map_or(Duration::ZERO, |last| at.saturating_duration_since(last));
        // A block cursor may have turned unseen, so nothing tells one here.
        let unfollowed = gap > BLOCK_UNSEEN_TURN;
        let (narrow, block) = match difference {
            Difference::None => (None, None),
            Difference::CaretSized(changed) => (Some(changed), None),
            Difference::Block(block) if !unfollowed => (None, Some(block)),
            Difference::Block(_) | Difference::Wider => {
                self.narrow = NarrowBlinks::default();
                self.blocks.clear();
                return Verdict::Change;
            }
        };

        if let Some(changed) = &narrow {
            self.move_blocks(changed, at);
        }
        if let Some(block) = &block {
            self.follow_block(block, at);
        }
        for standing in &mut self.blocks {
            standing.narrow_since.classify(narrow.as_ref(), at, gap);
        }
        let verdict = self.narrow.classify(narrow.as_ref(), at, gap);

        // A cursor would have turned back by now.
        let stood = self
            .blocks
            .iter()
            .take_while(|standing| {
                unfollowed || at.saturating_duration_since(standing.since) >= CARET_TURN
            })
            .count();
        if let Some(changed) = self.blocks.drain(..stood).next_back() {
            self.narrow = changed.narrow_since;
            return Verdict::ChangeSince(changed.last_moved);
        }
        if block.is_some() && !self.blocks.is_empty() {
            return Verdict::Undecided;
        }
        verdict
    }

    /// Records what `changed`, seen at `at`, does to the blocks being followed, forgetting any
    /// whose every pixel is as it was before, and returns the pixels no block
    /// held.
    fn move_blocks(&mut self, changed: &ChangedPixels, at: Instant) -> Vec<ChangedPixel> {
        let mut elsewhere = changed.0.clone();
        for standing in &mut self.blocks {
            elsewhere.retain(|pixel| match standing.pixels.get_mut(&pixel.at) {
                Some((_, now)) => {
                    *now = pixel.after;
                    standing.last_moved = at;
                    false
                }
                None => true,
            });
        }
        let turned_back = &mut self.turned_back;
        self.blocks.retain(|standing| {
            let stands = standing.pixels.values().any(|(before, now)| before != now);
            if !stands {
                turned_back.extend(standing.pixels.keys());
            }
            stands
        });
        elsewhere
    }

    /// Follows what `block`, first seen at `at`, changed that no block being
    /// followed holds.
    fn follow_block(&mut self, block: &Block, at: Instant) {
        let pixels = self.move_blocks(&block.pixels, at);
        if pixels.is_empty() {
            return;
        }
        self.block_appeared |= block.appeared && pixels.len() == block.pixels.0.len();
        self.blocks.push(StandingBlock {
            since: at,
            last_moved: at,
            blinked: pixels
                .iter()
                .all(|pixel| self.turned_back.contains(&pixel.at)),
            pixels: pixels
                .into_iter()
                .map(|pixel| (pixel.at, (pixel.before, pixel.after)))
                .collect(),
            narrow_since: NarrowBlinks::default(),
        });
    }

    /// Whether a block appeared in a cell that was empty before, so that a
    /// cursor blinking there may have come there.
    pub(crate) fn block_appeared(&self) -> bool {
        self.block_appeared
    }

    /// When the first of the differences still undecided was seen.
    pub(crate) fn undecided_since(&self) -> Option<Instant> {
        let narrow = self.narrow.undecided.map(|undecided| undecided.since);
        let block = self.blocks.first().map(|standing| standing.since);
        narrow.into_iter().chain(block).min()
    }

    /// Until when to go on capturing, each capture coming `next_capture` after
    /// the last, to see whether each difference first seen before `deadline`
    /// and still undecided is a blink or a change: `deadline` where none is. A
    /// cursor already seen to blink is followed for a turn later, so that one
    /// caught between two looks does not keep a change from settling.
    pub(crate) fn decided_by(&self, deadline: Instant, next_capture: Duration) -> Instant {
        let narrow = self.narrow.undecided.map(|undecided| {
            (
                undecided.since,
                undecided.time_to_decide(next_capture),
                deadline,
            )
        });
        self.blocks
            .iter()
            .map(|standing| {
                let later = if standing.blinked {
                    CARET_TURN
                } else {
                    Duration::ZERO
                };
                (standing.since, CARET_TURN + next_capture, deadline + later)
            })
            .chain(narrow)
            .filter(|(since, _, followed_until)| since < followed_until)
            .fold(deadline, |latest, (since, time, _)| {
                latest.max(since + time)
            })
    }
}

impl NarrowBlinks {
    /// What the narrow difference `changed`, between the frame taken at `at`
    /// and the one `gap` before it, is. `None` where they do not differ so.
    fn classify(&mut self, changed: Option<&ChangedPixels>, at: Instant, gap: Duration) -> Verdict {
        if let Some(undecided) = &mut self.undecided {
            undecided.sparse |= gap > CARET_UNSEEN_TURN;
            undecided.moving = changed.is_some();
        }
        let Some(changed) = changed else {
            return Verdict::NoChange;
        };
        let (mut continues_a_change, mut unturned) = (false, false);
        for pixel in &changed.0 {
            match self.blinks(*pixel) {
                (true, _) => {}
                (false, true) => continues_a_change = true,
                (false, false) => unturned = true,
            }
        }
        if !continues_a_change && !unturned {
            // Pixels an earlier narrow difference changed that have neither
            // turned back nor been taken for a change are still undecided.
            if self
                .pixels
                .values()
                .all(|history| history.turned() || history.changed)
            {
                self.undecided = None;
            }
            return Verdict::NoChange;
        }
        if unturned {
            let undecided = self.undecided.get_or_insert(Undecided {
                since: at,
                differences: 0,
                sparse: false,
                moving: true,
            });
            undecided.differences += 1;
        }
        if self.undecided.is_some_and(|undecided| {
            at.saturating_duration_since(undecided.since) >= CARET_TURN
                && (!undecided.sparse || undecided.differences >= CARET_TURN_DIFFERENCES)
        }) {
            self.take_unturned_for_a_change();
            return Verdict::Change;
        }
        if continues_a_change {
            Verdict::Change
        } else {
            Verdict::Undecided
        }
    }

    /// Takes every pixel that has not turned back for part of a change,
    /// which leaves nothing undecided.
    fn take_unturned_for_a_change(&mut self) {
        for history in self.pixels.values_mut() {
            history.changed |= !history.turned();
        }
        self.undecided = None;
    }

    /// Records the pixel's move and says whether it is a caret's, one that
    /// turns back for the first time or that has turned back and moves
    /// within the values it has taken, and whether the pixel was already
    /// part of a change.
    fn blinks(&mut self, pixel: ChangedPixel) -> (bool, bool) {
        let history = self.pixels.entry(pixel.at).or_insert(PixelHistory {
            least: pixel.before,
            greatest: pixel.before,
            last_move: [None; 4],
            channel_turned: [false; 4],
            changed: false,
        });
        let within = (0..4).all(|channel| {
            (history.least[channel]..=history.greatest[channel]).contains(&pixel.after[channel])
        });
        let had_turned = history.turned();
        for channel in 0..4 {
            let direction = pixel.after[channel].cmp(&pixel.before[channel]);
            if direction == Ordering::Equal {
                continue;
            }
            let last = &mut history.last_move[channel];
            if last.is_some_and(|last| last != direction) {
                history.channel_turned[channel] = true;
            }
            *last = Some(direction);
        }
        for channel in 0..4 {
            history.least[channel] = history.least[channel].min(pixel.after[channel]);
            history.greatest[channel] = history.greatest[channel].max(pixel.after[channel]);
        }
        let first_turn = !had_turned && !history.changed;
        (history.turned() && (within || first_turn), history.changed)
    }
}

impl Undecided {
    /// How long after the first of the differences to go on capturing to see
    /// whether they are a blink or a change.
    fn time_to_decide(&self, next_capture: Duration) -> Duration {
        let turn = CARET_TURN + next_capture;
        if self.sparse && self.moving {
            turn.max(next_capture * (CARET_TURN_DIFFERENCES - 1))
        } else {
            turn
        }
    }
}

impl PixelHistory {
    /// Whether every channel that has moved has turned back the way it came:
    /// one that has only ever moved one way is no caret's, whichever other
    /// channel of the pixel has turned.
    fn turned(&self) -> bool {
        (0..4).all(|channel| self.last_move[channel].is_none() || self.channel_turned[channel])
    }
}

fn decode(png: &[u8]) -> Option<RgbaImage> {
    image::load_from_memory_with_format(png, image::ImageFormat::Png)
        .ok()
        .map(|image| image.into_rgba8())
}

fn physical(logical: f64, scale: f64) -> u32 {
    (logical * scale).ceil() as u32
}

/// A rectangle of a frame, in physical pixels, its edges included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Region {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl Region {
    /// Whether it is no larger than `width` by `height` logical pixels.
    fn fits(self, width: f64, height: f64, scale: f64) -> bool {
        self.right - self.left < physical(width, scale)
            && self.bottom - self.top < physical(height, scale)
    }
}

/// Whether every pixel of `region` is the same colour.
fn is_flat(image: &RgbaImage, region: Region) -> bool {
    let colour = image.get_pixel(region.left, region.top);
    (region.top..=region.bottom)
        .all(|y| (region.left..=region.right).all(|x| image.get_pixel(x, y) == colour))
}

/// Whether `region` is the colour of most of the pixels just outside it, as an
/// empty cell is and a cursor's is not.
fn is_empty(image: &RgbaImage, region: Region) -> bool {
    let colour = image.get_pixel(region.left, region.top);
    let (left, right) = (region.left.saturating_sub(1), region.right + 1);
    let (top, bottom) = (region.top.saturating_sub(1), region.bottom + 1);
    let (mut around, mut same) = (0, 0);
    for y in top..=bottom {
        for x in left..=right {
            let inside = (region.left..=region.right).contains(&x)
                && (region.top..=region.bottom).contains(&y);
            if inside {
                continue;
            }
            if let Some(pixel) = image.get_pixel_checked(x, y) {
                around += 1;
                same += u32::from(pixel == colour);
            }
        }
    }
    same * 2 > around
}

/// The smallest rectangle holding every pixel that differs between two
/// frames of the same size, or `None` where none does.
fn changed_region(previous: &RgbaImage, current: &RgbaImage) -> Option<Region> {
    let width = previous.width() as usize;
    let row_bytes = width * 4;
    let mut columns: Option<(usize, usize)> = None;
    let mut rows: Option<(usize, usize)> = None;
    for (y, (before, after)) in previous
        .as_raw()
        .chunks_exact(row_bytes)
        .zip(current.as_raw().chunks_exact(row_bytes))
        .enumerate()
    {
        if before == after {
            continue;
        }
        let differs = |x: &usize| before[x * 4..x * 4 + 4] != after[x * 4..x * 4 + 4];
        let first = (0..width).find(differs).unwrap_or(0);
        let last = (0..width).rev().find(differs).unwrap_or(first);
        columns = Some(columns.map_or((first, last), |(left, right)| {
            (left.min(first), right.max(last))
        }));
        rows = Some(rows.map_or((y, y), |(top, _)| (top, y)));
    }
    let ((left, right), (top, bottom)) = columns.zip(rows)?;
    Some(Region {
        left: left as u32,
        top: top as u32,
        right: right as u32,
        bottom: bottom as u32,
    })
}

/// The pixels within `region` that differ between two frames of the same
/// size.
fn changed_pixels(previous: &RgbaImage, current: &RgbaImage, region: Region) -> ChangedPixels {
    let mut pixels = Vec::new();
    for y in region.top..=region.bottom {
        for x in region.left..=region.right {
            let (before, after) = (previous.get_pixel(x, y).0, current.get_pixel(x, y).0);
            if before != after {
                pixels.push(ChangedPixel {
                    at: (x, y),
                    before,
                    after,
                });
            }
        }
    }
    ChangedPixels(pixels)
}

#[cfg(test)]
mod tests {
    use std::{
        io::Cursor,
        time::{Duration, Instant},
    };

    use image::{ImageFormat, Rgba, RgbaImage};

    use super::{
        BLOCK_UNSEEN_TURN, CARET_TURN, CaretBlinks, Difference, Verdict, Watched, difference,
    };

    /// What the frames after `later`, taken as they are asked for, show of a
    /// frame since `earlier`. The last of them stays.
    fn changed_beyond_caret(
        earlier: &RgbaImage,
        later: &RgbaImage,
        after: &[RgbaImage],
    ) -> Watched {
        let mut after = after.iter();
        let mut shown = later;
        super::changed_beyond_caret(
            &png(earlier),
            &png(later),
            1.0,
            || false,
            || {
                shown = after.next().unwrap_or(shown);
                Ok::<_, ()>(png(shown).into())
            },
        )
        .unwrap()
        .unwrap()
    }

    const BACKGROUND: Rgba<u8> = Rgba([250, 250, 250, 255]);
    const INK: Rgba<u8> = Rgba([20, 20, 20, 255]);
    /// The time between frames in these tests.
    const STEP: Duration = Duration::from_millis(50);

    fn png(image: &RgbaImage) -> Vec<u8> {
        let mut encoded = Cursor::new(Vec::new());
        image.write_to(&mut encoded, ImageFormat::Png).unwrap();
        encoded.into_inner()
    }

    /// A field holding text up to `text_end`, with its caret there drawn at
    /// `caret` intensity, 0 for none.
    fn field(text_end: u32, caret: u8) -> RgbaImage {
        let mut image = RgbaImage::from_pixel(200, 60, BACKGROUND);
        for x in 10..text_end {
            for y in 25..35 {
                if x % 3 != 0 {
                    image.put_pixel(x, y, INK);
                }
            }
        }
        if caret > 0 {
            let shade = 250 - caret;
            for y in 20..40 {
                image.put_pixel(text_end, y, Rgba([shade, shade, shade, 255]));
            }
        }
        image
    }

    fn measure(previous: &RgbaImage, current: &RgbaImage, scale: f64) -> Difference {
        difference(&png(previous), &png(current), scale, || false).unwrap()
    }

    fn caret_sized(previous: &RgbaImage, current: &RgbaImage, scale: f64) -> bool {
        matches!(measure(previous, current, scale), Difference::CaretSized(_))
    }

    #[test]
    fn a_caret_fading_out_is_caret_sized() {
        assert!(caret_sized(&field(50, 230), &field(50, 90), 1.0));
        assert!(caret_sized(&field(50, 230), &field(50, 0), 1.0));
    }

    #[test]
    fn identical_pixels_differ_in_none() {
        assert_eq!(
            measure(&field(50, 230), &field(50, 230), 1.0),
            Difference::None
        );
    }

    #[test]
    fn a_narrow_character_typed_is_wider_than_a_caret() {
        // The glyph is two pixels wide, and the caret moves past it.
        assert_eq!(
            measure(&field(50, 230), &field(53, 230), 1.0),
            Difference::Wider
        );
    }

    #[test]
    fn a_strip_five_pixels_wide_is_caret_sized_at_a_scale_of_two_only() {
        let mut wide = field(50, 0);
        for x in 50..55 {
            for y in 20..40 {
                wide.put_pixel(x, y, INK);
            }
        }
        let before = field(50, 0);

        assert!(!caret_sized(&before, &wide, 1.0));
        assert!(caret_sized(&before, &wide, 2.0));
    }

    #[test]
    fn a_thin_line_taller_than_any_caret_is_wider_than_a_caret() {
        let before = RgbaImage::from_pixel(20, 200, BACKGROUND);
        let mut tall = before.clone();
        for y in 0..100 {
            tall.put_pixel(5, y, INK);
        }

        assert!(!caret_sized(&before, &tall, 1.0));
    }

    /// A terminal's line of cells, 9 by 20 pixels each, light on dark, with
    /// a block cursor in the cell `cursor` where there is one.
    fn terminal(cursor: Option<u32>) -> RgbaImage {
        let mut image = RgbaImage::from_pixel(200, 60, Rgba([0, 0, 0, 255]));
        if let Some(cell) = cursor {
            fill_cell(&mut image, cell, |_, _| true);
        }
        image
    }

    /// Draws in light those pixels of a cell that `drawn` answers true for.
    fn fill_cell(image: &mut RgbaImage, cell: u32, drawn: impl Fn(u32, u32) -> bool) {
        for x in 0..9 {
            for y in 0..20 {
                if drawn(x, y) {
                    image.put_pixel(9 * cell + x, 20 + y, Rgba([204, 204, 204, 255]));
                }
            }
        }
    }

    #[test]
    fn only_a_whole_cell_changing_colour_is_a_block() {
        let empty = terminal(None);
        let cell = |drawn: fn(u32, u32) -> bool| {
            let mut image = terminal(None);
            fill_cell(&mut image, 4, drawn);
            image
        };
        let block = |before: &RgbaImage, after: &RgbaImage| {
            matches!(measure(before, after, 1.0), Difference::Block(_))
        };

        assert!(block(&empty, &terminal(Some(4))));
        assert!(block(&terminal(Some(4)), &empty));
        // Two looks of a spinner, which turn back as a cursor does.
        let (rising, falling) = (cell(|x, y| x == y / 2), cell(|x, y| x == 9 - y / 2));
        assert!(!block(&rising, &falling));
        // Part of the cell, which another character's strokes would be.
        assert!(!block(&empty, &cell(|x, y| y > 2 || x > 2)));
        // The cursor moving on to the next cell fills both.
        assert!(!block(&terminal(Some(4)), &terminal(Some(5))));
        // A flat square, as an indicator light is, and a larger panel.
        assert!(!block(&empty, &cell(|_, y| y < 9)));
        let mut panel = terminal(None);
        for x in 0..40 {
            for y in 0..60 {
                panel.put_pixel(x, y, INK);
            }
        }
        assert!(!block(&empty, &panel));
    }

    #[test]
    fn a_block_cursor_that_blinks_is_a_blink_once_it_turns() {
        let frames = [Some(4), None, None, Some(4), Some(4), None].map(terminal);

        assert_eq!(
            verdicts(&frames),
            [Undecided, NoChange, NoChange, NoChange, Undecided]
        );
    }

    /// `frame` with a text caret at `caret` where it is drawn, and a bar
    /// `width` wide.
    fn bar_and_caret(width: u32, caret: bool) -> RgbaImage {
        let mut image = RgbaImage::from_pixel(200, 60, BACKGROUND);
        for y in 10..40 {
            for x in 10..10 + width {
                image.put_pixel(x, y, INK);
            }
            if caret {
                image.put_pixel(150, y, INK);
            }
        }
        image
    }

    #[test]
    fn a_block_that_stays_is_a_change_whatever_blinks_or_moves_beside_it() {
        // The caret turns every nine frames, the bar changes at the sixth.
        let blinking = |from: u32, to: u32| -> Vec<_> {
            (0..45)
                .map(|frame| bar_and_caret(if frame < 6 { from } else { to }, frame / 9 % 2 == 0))
                .collect()
        };
        let stepped = |widths: [u32; 3]| -> Vec<_> {
            let last = widths[2];
            widths
                .into_iter()
                .chain(std::iter::repeat_n(last, 30))
                .map(|width| bar_and_caret(width, false))
                .collect()
        };
        for frames in [
            blinking(40, 60),
            blinking(60, 40),
            stepped([60, 58, 40]),
            stepped([40, 42, 60]),
            stepped([60, 42, 40]),
        ] {
            let changes = verdicts(&frames)
                .into_iter()
                .filter(|verdict| matches!(verdict, ChangeSince(_)))
                .count();
            assert_eq!(changes, 1);
        }
    }

    #[test]
    fn a_block_that_blinked_and_then_stays_changed_is_a_change() {
        let mut frames = [Some(4), None, None, Some(4)].map(terminal).to_vec();
        frames.extend(std::iter::repeat_n(terminal(None), 30));

        assert!(
            verdicts(&frames)
                .iter()
                .any(|verdict| matches!(verdict, ChangeSince(_)))
        );
    }

    #[test]
    fn a_bar_that_shrinks_part_of_the_way_back_is_a_change() {
        let mut frames = vec![bar_and_caret(40, false), bar_and_caret(60, false)];
        frames.extend(std::iter::repeat_n(bar_and_caret(50, false), 30));

        assert!(
            verdicts(&frames)
                .iter()
                .any(|verdict| matches!(verdict, ChangeSince(_)))
        );
    }

    #[test]
    fn a_block_counts_as_a_change_since_an_earlier_frame_unless_it_turns_back() {
        let (on, off) = (terminal(Some(4)), terminal(None));

        // Drawn or cleared once, it stays.
        assert_eq!(changed_beyond_caret(&off, &on, &[]), Watched::Change);
        assert_eq!(changed_beyond_caret(&on, &off, &[]), Watched::Change);
        // A cursor turns back. Where the earlier frame shows it, it was there.
        assert_eq!(
            changed_beyond_caret(&on, &off, &[off.clone(), on.clone()]),
            Watched::Blink
        );
        assert_eq!(
            changed_beyond_caret(&off, &on, &[on.clone(), off.clone()]),
            Watched::UnplacedBlink
        );
    }

    #[test]
    fn a_block_watched_too_slowly_to_see_a_cursor_turn_is_a_change() {
        let (on, off) = (terminal(Some(4)), terminal(None));
        let mut looks = 0;
        let watched = super::changed_beyond_caret(
            &png(&on),
            &png(&off),
            1.0,
            || false,
            || {
                looks += 1;
                std::thread::sleep(BLOCK_UNSEEN_TURN);
                Ok::<_, ()>(png(&off).into())
            },
        );

        assert_eq!(watched, Ok(Some(Watched::Change)));
        assert_eq!(looks, 2);
    }

    #[test]
    fn a_block_that_appears_and_stays_is_a_change_once_a_cursor_would_have_turned() {
        let mut frames = vec![terminal(None)];
        frames.extend(std::iter::repeat_n(terminal(Some(4)), 30));

        let verdicts = verdicts(&frames);
        let turn = (CARET_TURN.as_millis() / STEP.as_millis()) as usize;
        assert_eq!(verdicts[0], Undecided);
        assert!(verdicts[1..turn].iter().all(|verdict| *verdict == NoChange));
        assert!(matches!(verdicts[turn], ChangeSince(_)));
        assert!(
            verdicts[turn + 1..]
                .iter()
                .all(|verdict| *verdict == NoChange)
        );
    }

    #[test]
    fn a_block_is_a_change_at_once_where_a_cursors_turn_could_pass_unseen() {
        let started = Instant::now();
        let appeared = measure(&terminal(None), &terminal(Some(4)), 1.0);
        let cleared = measure(&terminal(Some(4)), &terminal(None), 1.0);
        let gap = BLOCK_UNSEEN_TURN + Duration::from_millis(1);

        for next in [Difference::None, cleared] {
            let mut blinks = CaretBlinks::default();
            assert_eq!(blinks.classify(appeared.clone(), started), Undecided);
            assert!(matches!(
                blinks.classify(next, started + gap),
                Change | ChangeSince(_)
            ));
            assert_eq!(blinks.undecided_since(), None);
        }
    }

    #[test]
    fn frames_that_cannot_be_compared_differ_by_more_than_a_caret() {
        let frame = png(&field(50, 230));

        assert_eq!(
            difference(b"not a png", &frame, 1.0, || false),
            Some(Difference::Wider)
        );
        assert_eq!(
            difference(
                &frame,
                &png(&RgbaImage::from_pixel(201, 60, BACKGROUND)),
                1.0,
                || false
            ),
            Some(Difference::Wider)
        );
    }

    #[test]
    fn a_comparison_interrupted_measures_nothing() {
        let frame = png(&field(50, 230));

        assert_eq!(difference(&frame, &frame, 1.0, || true), None);
    }

    #[test]
    fn only_a_difference_wider_than_a_caret_is_a_change_since_an_earlier_frame() {
        let earlier = field(50, 230);
        let changed = |later: &RgbaImage| changed_beyond_caret(&earlier, later, &[]);

        assert_eq!(changed(&earlier), Watched::Blink);
        assert_eq!(changed(&field(50, 0)), Watched::Blink);
        assert_eq!(changed(&field(53, 230)), Watched::Change);
        assert_eq!(
            super::changed_beyond_caret(
                &png(&earlier),
                &png(&field(53, 230)),
                1.0,
                || true,
                || Err(())
            ),
            Ok(None)
        );
    }

    /// The verdict on each difference between successive `frames`, taken
    /// [`STEP`] apart.
    fn verdicts(frames: &[RgbaImage]) -> Vec<Verdict> {
        let started = Instant::now();
        let mut blinks = CaretBlinks::default();
        frames
            .windows(2)
            .enumerate()
            .map(|(index, pair)| {
                let at = started + STEP * (index as u32 + 1);
                blinks.classify(measure(&pair[0], &pair[1], 1.0), at)
            })
            .collect()
    }

    use Verdict::{Change, ChangeSince, NoChange, Undecided};

    #[test]
    fn a_caret_that_fades_in_and_out_in_one_place_is_a_blink_once_it_turns() {
        let frames = [230, 90, 0, 120, 230, 230, 40, 0, 200].map(|caret| field(50, caret));

        assert_eq!(
            verdicts(&frames),
            [
                Undecided, Undecided, NoChange, NoChange, NoChange, NoChange, NoChange, NoChange
            ]
        );
    }

    /// A field with no text whose caret, at `x`, is `columns` wide: the
    /// first at full ink, any second at half.
    fn caret_columns(x: u32, columns: u32) -> RgbaImage {
        let mut image = RgbaImage::from_pixel(200, 60, BACKGROUND);
        for column in 0..columns {
            let shade = if column == 0 {
                INK
            } else {
                Rgba([135, 135, 135, 255])
            };
            for y in 20..40 {
                image.put_pixel(x + column, y, shade);
            }
        }
        image
    }

    #[test]
    fn a_caret_by_turns_one_column_and_two_is_never_a_change() {
        let frames = [1, 0, 2, 0, 1, 0, 2, 0].map(|columns| caret_columns(50, columns));

        // The first column is undecided until it turns back, as the second
        // column first shows; the second, until it first turns back.
        assert_eq!(
            verdicts(&frames),
            [
                Undecided, Undecided, NoChange, NoChange, NoChange, NoChange, NoChange
            ]
        );
    }

    #[test]
    fn a_caret_by_turns_two_columns_and_one_is_never_a_change() {
        let frames = [2, 1, 2, 1, 2].map(|columns| caret_columns(50, columns));

        assert_eq!(verdicts(&frames), [Undecided, NoChange, NoChange, NoChange]);
    }

    #[test]
    fn a_caret_between_two_colours_of_equal_brightness_is_a_blink_once_it_turns() {
        // Red on green: every channel moves, but their sum never does.
        let frame = |on: bool| {
            let mut image = RgbaImage::from_pixel(200, 60, Rgba([0, 250, 0, 255]));
            if on {
                for y in 20..40 {
                    image.put_pixel(50, y, Rgba([250, 0, 0, 255]));
                }
            }
            image
        };
        let frames = [true, false, true, false, true].map(frame);

        assert_eq!(verdicts(&frames), [Undecided, NoChange, NoChange, NoChange]);
    }

    #[test]
    fn a_line_whose_hue_keeps_moving_one_way_is_a_change() {
        // Red gives way to blue at constant brightness, never turning back.
        let frames: Vec<_> = (0..40u8)
            .map(|step| {
                let mut image = RgbaImage::from_pixel(200, 60, BACKGROUND);
                for y in 10..50 {
                    image.put_pixel(100, y, Rgba([240 - 6 * step, 0, 6 * step, 255]));
                }
                image
            })
            .collect();

        change_follows(&verdicts(&frames));
    }

    /// A field with a line one pixel wide at x 100, of `shade`.
    fn line_of_shade(shade: u8) -> RgbaImage {
        let mut image = RgbaImage::from_pixel(200, 60, BACKGROUND);
        for y in 10..50 {
            image.put_pixel(100, y, Rgba([shade, shade, shade, 255]));
        }
        image
    }

    #[test]
    fn a_caret_first_seen_mid_fade_is_a_blink_when_it_turns_past_where_it_was() {
        // Seen part way through a fade, the caret is drawn solid by a key and
        // held so for longer than a caret takes to turn, then fades out past
        // the shade it was first seen in and in again.
        let started = Instant::now();
        let mut blinks = CaretBlinks::default();
        let mut step = |from: u8, to: u8, at| {
            blinks.classify(
                measure(&line_of_shade(from), &line_of_shade(to), 1.0),
                started + at,
            )
        };

        assert_eq!(step(100, 20, Duration::ZERO), Undecided);
        let fades = CARET_TURN + STEP;
        assert_eq!(step(20, 150, fades), NoChange);
        // Going further than it has yet, it has a second to turn again.
        assert_eq!(step(150, 250, fades + STEP), Undecided);
        assert_eq!(step(250, 150, fades + CARET_TURN), NoChange);
        assert_eq!(blinks.undecided_since(), None);
    }

    #[test]
    fn a_fading_caret_caught_further_on_by_slow_captures_is_not_a_change() {
        // Frames 0.4 seconds apart each catch the caret of another blink
        // further on in its fade, and then one drawn solid.
        let started = Instant::now();
        let mut blinks = CaretBlinks::default();
        let shades = [20, 60, 100, 140, 180, 230, 20];
        let verdicts: Vec<_> = shades
            .windows(2)
            .enumerate()
            .map(|(index, pair)| {
                let difference = measure(&line_of_shade(pair[0]), &line_of_shade(pair[1]), 1.0);
                blinks.classify(difference, started + CARET_TURN * 2 / 5 * index as u32)
            })
            .collect();

        assert_eq!(verdicts[..5], [Undecided; 5]);
        assert_eq!(verdicts[5], NoChange);
    }

    #[test]
    fn one_late_frame_is_enough_to_hide_a_caret_turning() {
        // Close frames catch a caret fading out, a late one catches it lower
        // in another blink, and it goes on fading out.
        let started = Instant::now();
        let mut blinks = CaretBlinks::default();
        let mut step = |from: u8, to: u8, milliseconds| {
            blinks.classify(
                measure(&line_of_shade(from), &line_of_shade(to), 1.0),
                started + Duration::from_millis(milliseconds),
            )
        };

        assert_eq!(step(20, 60, 0), Undecided);
        assert_eq!(step(60, 90, 50), Undecided);
        assert_eq!(step(90, 130, 1_250), Undecided);
        assert_eq!(step(130, 170, 1_300), Undecided);
        assert_eq!(step(170, 60, 1_900), NoChange);
    }

    #[test]
    fn a_line_that_turns_once_and_then_keeps_moving_one_way_is_a_change() {
        let frames: Vec<_> = [100, 90]
            .into_iter()
            .chain((0..40).map(|step| 95 + 2 * step))
            .map(line_of_shade)
            .collect();

        let verdicts = verdicts(&frames);
        assert_eq!(verdicts[0], Undecided);
        assert!(verdicts.contains(&Change), "{verdicts:?}");
    }

    fn change_follows(verdicts: &[Verdict]) {
        assert!(!verdicts.contains(&NoChange), "{verdicts:?}");
        assert!(verdicts.contains(&Change), "{verdicts:?}");
    }

    #[test]
    fn a_line_whose_colour_keeps_moving_one_way_is_a_change() {
        let frames: Vec<_> = (0..40).map(|step| line_of_shade(30 + 2 * step)).collect();

        change_follows(&verdicts(&frames));
    }

    #[test]
    fn a_line_that_darkens_then_holds_still_stays_undecided() {
        let mut frames: Vec<_> = (0..5).map(|step| line_of_shade(200 - 40 * step)).collect();
        frames.extend(std::iter::repeat_n(line_of_shade(40), 30));

        let verdicts = verdicts(&frames);
        assert_eq!(&verdicts[..4], [Undecided; 4]);
        assert!(verdicts[4..].iter().all(|verdict| *verdict == NoChange));
    }

    #[test]
    fn a_channel_that_climbs_after_another_has_turned_is_no_blink() {
        // The line's red turns back; its green then climbs, never turning.
        let line = |red: u8, green: u8| {
            let mut image = RgbaImage::from_pixel(200, 60, BACKGROUND);
            for y in 10..50 {
                image.put_pixel(100, y, Rgba([red, green, 0, 255]));
            }
            image
        };
        let mut frames = vec![line(200, 100), line(100, 100), line(200, 100)];
        frames.extend((1..30).map(|step| line(200, 100 + 4 * step)));

        let verdicts = verdicts(&frames);
        assert_eq!(&verdicts[..2], [Undecided, NoChange]);
        change_follows(&verdicts[2..]);
    }

    #[test]
    fn a_channel_that_climbs_while_another_alternates_is_no_blink() {
        // Red turns back at every frame; green climbs every other frame and
        // never turns, so the red-only frames between must not clear it.
        let line = |red: u8, green: u8| {
            let mut image = RgbaImage::from_pixel(200, 60, BACKGROUND);
            for y in 10..50 {
                image.put_pixel(100, y, Rgba([red, green, 0, 255]));
            }
            image
        };
        let frames: Vec<_> = (0..30u8)
            .map(|step| {
                line(
                    if step.is_multiple_of(2) { 200 } else { 100 },
                    100 + 4 * (step / 2),
                )
            })
            .collect();
        let started = Instant::now();
        let mut blinks = CaretBlinks::default();
        for (index, pair) in frames.windows(2).enumerate() {
            let at = started + STEP * (index as u32 + 1);
            blinks.classify(measure(&pair[0], &pair[1], 1.0), at);
            if at < started + CARET_TURN {
                assert_eq!(
                    blinks.undecided_since(),
                    Some(started + STEP),
                    "frame {index}"
                );
            }
        }
    }

    #[test]
    fn a_separate_line_after_a_change_is_undecided_for_a_second_of_its_own() {
        // One line darkens for over a second and is a change; once it holds
        // still, a second line beside it darkens once and holds.
        let lines = |first: u8, second: u8| {
            let mut image = line_of_shade(first);
            for y in 10..50 {
                image.put_pixel(102, y, Rgba([second, second, second, 255]));
            }
            image
        };
        let mut frames: Vec<_> = (0..25).map(|step| lines(240 - 4 * step, 250)).collect();
        frames.extend([lines(144, 250), lines(144, 100), lines(144, 100)]);
        let started = Instant::now();
        let mut blinks = CaretBlinks::default();
        let mut last = NoChange;
        for (index, pair) in frames.windows(2).enumerate() {
            let at = started + STEP * (index as u32 + 1);
            last = blinks.classify(measure(&pair[0], &pair[1], 1.0), at);
            if index == 23 {
                assert_eq!(last, Change);
            }
        }

        assert_eq!(last, NoChange);
        assert_eq!(blinks.undecided_since(), Some(started + STEP * 26));
    }

    #[test]
    fn text_that_grows_a_sliver_at_a_time_is_a_change() {
        let frames: Vec<_> = (50..130).step_by(2).map(|end| field(end, 0)).collect();

        change_follows(&verdicts(&frames));
    }

    /// A track one pixel wide, filled from its foot at row 50 up to row
    /// `top`.
    fn track_filled_to(top: u32) -> RgbaImage {
        let mut image = RgbaImage::from_pixel(40, 60, BACKGROUND);
        for y in top..50 {
            image.put_pixel(20, y, INK);
        }
        image
    }

    #[test]
    fn a_fill_one_pixel_wide_that_grows_up_a_track_is_a_change() {
        let frames: Vec<_> = (2..50).rev().map(track_filled_to).collect();

        change_follows(&verdicts(&frames));
    }

    #[test]
    fn a_wider_change_forgets_how_the_caret_turned() {
        // The caret blinks at one place and has turned; the text before it
        // then changes, and the caret's next fade has not turned since.
        let mut changed_text = field(50, 230);
        for x in 10..20 {
            for y in 45..55 {
                changed_text.put_pixel(x, y, INK);
            }
        }
        let mut faded = changed_text.clone();
        for y in 20..40 {
            faded.put_pixel(50, y, BACKGROUND);
        }
        let frames = [
            field(50, 230),
            field(50, 0),
            field(50, 230),
            changed_text,
            faded,
        ];

        assert_eq!(verdicts(&frames), [Undecided, NoChange, Change, Undecided]);
    }

    #[test]
    fn a_narrow_difference_still_unturned_after_a_caret_would_have_turned_is_a_change() {
        let started = Instant::now();
        let mut blinks = CaretBlinks::default();
        let step = |blinks: &mut CaretBlinks, from: u8, to: u8, at| {
            blinks.classify(measure(&line_of_shade(from), &line_of_shade(to), 1.0), at)
        };

        assert_eq!(step(&mut blinks, 200, 150, started), Undecided);
        assert_eq!(blinks.undecided_since(), Some(started));
        // A frame like the one before decides nothing.
        for quarter in 1..4 {
            assert_eq!(
                blinks.classify(Difference::None, started + CARET_TURN * quarter / 4),
                NoChange
            );
        }
        assert_eq!(blinks.undecided_since(), Some(started));
        assert_eq!(step(&mut blinks, 150, 50, started + CARET_TURN), Change);
        // A change leaves nothing undecided, and the next like it is one too.
        assert_eq!(blinks.undecided_since(), None);
        assert_eq!(step(&mut blinks, 50, 40, started + CARET_TURN * 2), Change);
        assert_eq!(blinks.undecided_since(), None);
        // Turning back shows a blink, and nothing is undecided after it.
        assert_eq!(
            step(&mut blinks, 40, 120, started + CARET_TURN * 3),
            NoChange
        );
        assert_eq!(blinks.undecided_since(), None);
    }
}
