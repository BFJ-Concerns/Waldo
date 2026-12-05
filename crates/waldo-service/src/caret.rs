//! Telling a text caret's blink from a change to what an application shows.
//!
//! A text field with the keyboard focus draws a caret that blinks for some
//! seconds after its last input: GTK's default blinks for ten seconds on a
//! cycle of 1.2, and GTK 4 fades the caret in and out across it. Frames taken
//! a fraction of a second apart then differ in the caret's pixels however
//! still the text is, so a field with the focus never holds still for long
//! enough to be seen to.
//!
//! A blink is a difference no bigger than a caret that recurs in one place:
//! a difference between two frames that lies within a strip no wider than a
//! caret, and within the strip the difference before it of that size took.
//! The first such difference at a place is a change, so text that grows a
//! sliver at a time, which differs at a new place each time, keeps changing.
//! Text typed or deleted moves the caret along with the glyphs, so its
//! difference spans both of the caret's places and is wider than a caret.
//!
//! The comparison is of decoded pixels. Frames that cannot be decoded, or
//! that differ in size, are taken to differ by more than a caret.

use image::RgbaImage;

/// The widest caret, in logical pixels.
const CARET_MAX_WIDTH: f64 = 3.0;
/// The tallest caret, in logical pixels: a line of large text.
const CARET_MAX_HEIGHT: f64 = 64.0;

/// How the pixels of two frames differ.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Difference {
    /// In no pixel.
    None,
    /// Only within this rectangle, which a caret could fill.
    CaretSized(Region),
    /// By more than a caret could, or in a way that could not be measured.
    Wider,
}

/// A rectangle of a frame, in physical pixels, its edges included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Region {
    left: u32,
    top: u32,
    right: u32,
    bottom: u32,
}

impl Region {
    fn contains(self, other: Region) -> bool {
        self.left <= other.left
            && other.right <= self.right
            && self.top <= other.top
            && other.bottom <= self.bottom
    }
}

/// How the PNG frames `previous` and `current`, captured at `scale` physical
/// pixels to the logical pixel, differ.
pub(crate) fn difference(previous: &[u8], current: &[u8], scale: f64) -> Difference {
    let (Some(previous), Some(current)) = (decode(previous), decode(current)) else {
        return Difference::Wider;
    };
    if previous.dimensions() != current.dimensions() {
        return Difference::Wider;
    }
    match changed_region(&previous, &current) {
        None => Difference::None,
        Some(region)
            if region.right - region.left < physical(CARET_MAX_WIDTH, scale)
                && region.bottom - region.top < physical(CARET_MAX_HEIGHT, scale) =>
        {
            Difference::CaretSized(region)
        }
        Some(_) => Difference::Wider,
    }
}

/// Follows the differences between successive frames, telling which are a
/// caret's blink.
#[derive(Debug, Default)]
pub(crate) struct CaretBlinks {
    /// Where the last difference no bigger than a caret lay, since the last
    /// wider one.
    last: Option<Region>,
}

impl CaretBlinks {
    /// Whether `difference`, between a frame and the one before it, is no
    /// change to what the application shows: none at all, or a caret's blink
    /// in the place the previous difference of a caret's size took.
    pub(crate) fn is_blink(&mut self, difference: Difference) -> bool {
        match difference {
            Difference::None => true,
            Difference::CaretSized(region) => {
                let blink = self.last.is_some_and(|last| last.contains(region));
                self.last = Some(region);
                blink
            }
            Difference::Wider => {
                self.last = None;
                false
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

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{ImageFormat, Rgba, RgbaImage};

    use super::{CaretBlinks, Difference, difference};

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

    fn caret_sized(previous: &RgbaImage, current: &RgbaImage, scale: f64) -> bool {
        matches!(
            difference(&png(previous), &png(current), scale),
            Difference::CaretSized(_)
        )
    }

    #[test]
    fn a_caret_fading_out_is_caret_sized() {
        assert!(caret_sized(&field(50, 230), &field(50, 90), 1.0));
        assert!(caret_sized(&field(50, 230), &field(50, 0), 1.0));
    }

    #[test]
    fn identical_pixels_differ_in_none() {
        let frame = png(&field(50, 230));

        assert_eq!(difference(&frame, &frame, 1.0), Difference::None);
    }

    #[test]
    fn a_narrow_character_typed_is_wider_than_a_caret() {
        // The glyph is two pixels wide, and the caret moves past it.
        assert_eq!(
            difference(&png(&field(50, 230)), &png(&field(53, 230)), 1.0),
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

        assert_eq!(difference(b"not a png", &frame, 1.0), Difference::Wider);
        assert_eq!(
            difference(
                &frame,
                &png(&RgbaImage::from_pixel(201, 60, BACKGROUND)),
                1.0
            ),
            Difference::Wider
        );
    }

    /// Whether each difference between successive `frames` is a blink.
    fn blinks(frames: &[RgbaImage]) -> Vec<bool> {
        let mut blinks = CaretBlinks::default();
        frames
            .windows(2)
            .map(|pair| blinks.is_blink(difference(&png(&pair[0]), &png(&pair[1]), 1.0)))
            .collect()
    }

    #[test]
    fn a_caret_that_blinks_in_one_place_is_a_blink_after_its_first_difference() {
        let frames = [230, 90, 0, 120, 230].map(|caret| field(50, caret));

        assert_eq!(blinks(&frames), [false, true, true, true]);
    }

    #[test]
    fn text_that_grows_a_sliver_at_a_time_is_never_a_blink() {
        let frames: Vec<_> = (50..70).step_by(2).map(|end| field(end, 0)).collect();

        assert!(blinks(&frames).iter().all(|blink| !blink));
    }

    #[test]
    fn a_wider_change_makes_the_next_caret_difference_a_change_again() {
        let frames = [
            field(50, 230),
            field(50, 0),
            field(60, 230),
            field(60, 0),
            field(60, 230),
        ];

        assert_eq!(blinks(&frames), [false, false, false, true]);
    }
}
