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
//! than [`CARET_MAX_HEIGHT`] logical pixels. Such a difference is not a
//! change in itself. A caret that blinks changes the same pixels again and
//! again, so a narrow difference counts as a change only where it reaches a
//! pixel that the narrow differences since the last wider one did not. A
//! caret that fades in and out where it stands, by turns one column and two,
//! then counts as no change, while a narrow fill that grows, or text that
//! grows a sliver at a time, reaches new pixels at each step and keeps
//! changing. A narrow element that changes over and over in the same pixels,
//! as a thin line fading in, cannot be told from a caret and counts as no
//! change. Text typed or deleted moves the caret along with the glyphs, so
//! its difference spans both of the caret's places and is wider than a
//! caret.
//!
//! The comparison is of decoded pixels. Frames that cannot be decoded, or
//! that differ in size, are taken to differ by more than a caret.

use image::RgbaImage;

/// The widest caret, in logical pixels.
const CARET_MAX_WIDTH: f64 = 3.0;
/// The tallest caret, in logical pixels: a line of large text.
const CARET_MAX_HEIGHT: f64 = 64.0;

/// How the pixels of two frames differ.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Difference {
    /// In no pixel.
    None,
    /// Only in these pixels, which a caret could fill.
    CaretSized(ChangedPixels),
    /// By more than a caret could, or in a way that could not be measured.
    Wider,
}

/// The pixels, by row and column in physical pixels, in which two frames
/// differ, in order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChangedPixels(Vec<(u32, u32)>);

impl ChangedPixels {
    /// Whether every pixel of `self` is one of `other`'s.
    fn within(&self, other: &ChangedPixels) -> bool {
        self.0
            .iter()
            .all(|pixel| other.0.binary_search(pixel).is_ok())
    }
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
        Some(region)
            if region.right - region.left < physical(CARET_MAX_WIDTH, scale)
                && region.bottom - region.top < physical(CARET_MAX_HEIGHT, scale) =>
        {
            Difference::CaretSized(changed_pixels(&previous, &current, region))
        }
        Some(_) => Difference::Wider,
    })
}

/// Whether the PNG frame `later` differs from `earlier`, both captured at
/// `scale`, by more than a caret could: the test of whether an application's
/// frame has changed since an earlier observation of it.
pub(crate) fn changed_beyond_caret(earlier: &[u8], later: &[u8], scale: f64) -> bool {
    difference(earlier, later, scale, || false) == Some(Difference::Wider)
}

/// Follows the differences between successive frames, telling which are a
/// change to what the application shows and which a caret's blink.
#[derive(Debug, Default)]
pub(crate) struct CaretBlinks {
    /// The pixels the last narrow difference that reached new ones changed,
    /// since the last wider difference.
    caret: Option<ChangedPixels>,
}

impl CaretBlinks {
    /// Whether `difference`, between a frame and the one before it, is a
    /// change to what the application shows: one wider than a caret, or a
    /// narrow one that reaches pixels the narrow differences before it since
    /// the last wider one did not, the first of those excepted.
    pub(crate) fn is_change(&mut self, difference: Difference) -> bool {
        match difference {
            Difference::None => false,
            Difference::CaretSized(pixels) => match &self.caret {
                Some(caret) if pixels.within(caret) => false,
                Some(_) => {
                    self.caret = Some(pixels);
                    true
                }
                None => {
                    self.caret = Some(pixels);
                    false
                }
            },
            Difference::Wider => {
                self.caret = None;
                true
            }
        }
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
/// size, in order.
fn changed_pixels(previous: &RgbaImage, current: &RgbaImage, region: Region) -> ChangedPixels {
    let mut pixels = Vec::new();
    for y in region.top..=region.bottom {
        for x in region.left..=region.right {
            if previous.get_pixel(x, y) != current.get_pixel(x, y) {
                pixels.push((y, x));
            }
        }
    }
    ChangedPixels(pixels)
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{ImageFormat, Rgba, RgbaImage};

    use super::{CaretBlinks, Difference, changed_beyond_caret, difference};

    const BACKGROUND: Rgba<u8> = Rgba([250, 250, 250, 255]);
    const INK: Rgba<u8> = Rgba([20, 20, 20, 255]);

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
        let earlier = png(&field(50, 230));

        assert!(!changed_beyond_caret(&earlier, &earlier, 1.0));
        assert!(!changed_beyond_caret(&earlier, &png(&field(50, 0)), 1.0));
        assert!(changed_beyond_caret(&earlier, &png(&field(53, 230)), 1.0));
    }

    /// Whether each difference between successive `frames` is a change.
    fn changes(frames: &[RgbaImage]) -> Vec<bool> {
        let mut blinks = CaretBlinks::default();
        frames
            .windows(2)
            .map(|pair| blinks.is_change(measure(&pair[0], &pair[1], 1.0)))
            .collect()
    }

    #[test]
    fn a_caret_that_blinks_in_one_place_is_never_a_change() {
        let frames = [230, 90, 0, 120, 230, 230, 40].map(|caret| field(50, caret));

        assert_eq!(changes(&frames), [false; 6]);
    }

    /// A field with no text whose caret, at `x`, is `columns` wide: the
    /// first at full ink, any second at half.
    fn caret_columns(x: u32, columns: u32) -> RgbaImage {
        let mut image = RgbaImage::from_pixel(200, 60, BACKGROUND);
        for y in 20..40 {
            image.put_pixel(x, y, INK);
            if columns > 1 {
                image.put_pixel(x + 1, y, Rgba([135, 135, 135, 255]));
            }
        }
        image
    }

    #[test]
    fn a_caret_by_turns_one_column_and_two_is_a_change_at_most_once() {
        let blank = RgbaImage::from_pixel(200, 60, BACKGROUND);
        let frames = [
            blank.clone(),
            caret_columns(50, 1),
            blank.clone(),
            caret_columns(50, 2),
            blank.clone(),
            caret_columns(50, 1),
            blank.clone(),
            caret_columns(50, 2),
            blank,
        ];

        // The second column is new once, at the first frame that shows it.
        assert_eq!(
            changes(&frames),
            [false, false, true, false, false, false, false, false]
        );
    }

    #[test]
    fn a_caret_by_turns_two_columns_and_one_is_never_a_change() {
        let frames = [
            caret_columns(50, 2),
            caret_columns(50, 1),
            caret_columns(50, 2),
            caret_columns(50, 1),
            caret_columns(50, 2),
        ];

        assert_eq!(changes(&frames), [false; 4]);
    }

    #[test]
    fn text_that_grows_a_sliver_at_a_time_is_a_change_after_its_first_step() {
        let frames: Vec<_> = (50..70).step_by(2).map(|end| field(end, 0)).collect();

        let changes = changes(&frames);
        assert!(!changes[0]);
        assert!(changes[1..].iter().all(|change| *change), "{changes:?}");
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
    fn a_fill_one_pixel_wide_that_grows_up_a_track_is_a_change_after_its_first_step() {
        let frames: Vec<_> = (30..50).rev().map(track_filled_to).collect();

        let changes = changes(&frames);
        assert!(!changes[0]);
        assert!(changes[1..].iter().all(|change| *change), "{changes:?}");
    }

    #[test]
    fn a_caret_that_moves_up_a_line_is_a_change() {
        // A caret in a column of lines, stepping from one line to the one
        // above it, is in new pixels each time, though in the same columns.
        let at_line = |top: u32| {
            let mut image = RgbaImage::from_pixel(40, 200, BACKGROUND);
            for y in top..top + 16 {
                image.put_pixel(20, y, INK);
            }
            image
        };
        let frames = [at_line(100), at_line(80), at_line(60)];

        assert_eq!(changes(&frames), [false, true]);
    }

    #[test]
    fn a_wider_change_makes_the_next_new_caret_pixels_no_change_again() {
        // The caret stays where it is across the wider change, which is to
        // text before it, and is first seen to blink at a second place after.
        let mut changed_text = field(50, 230);
        for x in 10..20 {
            for y in 45..55 {
                changed_text.put_pixel(x, y, INK);
            }
        }
        let mut moved = changed_text.clone();
        for y in 20..40 {
            moved.put_pixel(50, y, BACKGROUND);
            moved.put_pixel(120, y, INK);
        }
        let mut moved_and_faded = moved.clone();
        for y in 20..40 {
            moved_and_faded.put_pixel(120, y, BACKGROUND);
        }
        let frames = [
            field(50, 230),
            field(50, 0),
            changed_text,
            moved,
            moved_and_faded,
        ];

        // The move spans two places and is wider; the fade at the second
        // place after it is the first narrow difference since, and no change.
        assert_eq!(changes(&frames), [false, true, true, false]);
    }

    #[test]
    fn a_wider_change_forgets_the_pixels_a_caret_blinked_in() {
        // The caret blinks at one place, the text before it changes, and a
        // narrow difference then reaches pixels the caret never did: with
        // the caret's pixels forgotten, that is the first narrow difference
        // since the wider one, not a change; the next new pixels are.
        let mut changed_text = field(50, 230);
        for x in 10..20 {
            for y in 45..55 {
                changed_text.put_pixel(x, y, INK);
            }
        }
        let mut first_dot = changed_text.clone();
        first_dot.put_pixel(150, 10, INK);
        let mut second_dot = first_dot.clone();
        second_dot.put_pixel(150, 12, INK);
        let frames = [
            field(50, 230),
            field(50, 0),
            field(50, 230),
            changed_text,
            first_dot,
            second_dot,
        ];

        assert_eq!(changes(&frames), [false, false, true, false, true]);
    }
}
