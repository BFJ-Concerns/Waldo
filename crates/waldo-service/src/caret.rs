//! Telling a text caret's blink from a change to what an application shows.
//!
//! A text field with the keyboard focus draws a caret that blinks for some
//! seconds after its last input: GTK's default blinks for ten seconds on a
//! cycle of 1.2, and GTK 4 fades the caret in and out across it. Frames taken
//! a fraction of a second apart then differ in the caret's pixels however
//! still the text is, so a field with the focus never holds still for long
//! enough to be seen to. A difference between two frames that lies within a
//! strip no wider than a caret is taken as a blink, not as a change: text
//! typed or deleted moves the caret along with the glyphs, so its difference
//! spans both of the caret's places and is wider than that.
//!
//! The comparison is of decoded pixels. Frames that cannot be decoded, or
//! that differ in size, are taken to differ by more than a caret.

use image::RgbaImage;

/// The widest caret, in logical pixels.
const CARET_MAX_WIDTH: f64 = 3.0;
/// The tallest caret, in logical pixels: a line of large text.
const CARET_MAX_HEIGHT: f64 = 64.0;

/// Whether the PNG frames `previous` and `current`, captured at `scale`
/// physical pixels to the logical pixel, differ by no more than a text
/// caret: in no pixel, or only within a strip a caret could fill.
pub(crate) fn difference_fits_a_caret(previous: &[u8], current: &[u8], scale: f64) -> bool {
    let (Some(previous), Some(current)) = (decode(previous), decode(current)) else {
        return false;
    };
    if previous.dimensions() != current.dimensions() {
        return false;
    }
    match changed_region(&previous, &current) {
        None => true,
        Some((width, height)) => {
            width <= physical(CARET_MAX_WIDTH, scale) && height <= physical(CARET_MAX_HEIGHT, scale)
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

/// The width and height of the smallest rectangle holding every pixel that
/// differs between two frames of the same size, or `None` where none does.
fn changed_region(previous: &RgbaImage, current: &RgbaImage) -> Option<(u32, u32)> {
    let row_bytes = previous.width() as usize * 4;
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
        let width = previous.width() as usize;
        let first = (0..width).find(differs).unwrap_or(0);
        let last = (0..width).rev().find(differs).unwrap_or(first);
        columns = Some(columns.map_or((first, last), |(left, right)| {
            (left.min(first), right.max(last))
        }));
        rows = Some(rows.map_or((y, y), |(top, _)| (top, y)));
    }
    let ((left, right), (top, bottom)) = columns.zip(rows)?;
    Some(((right - left + 1) as u32, (bottom - top + 1) as u32))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{ImageFormat, Rgba, RgbaImage};

    use super::difference_fits_a_caret;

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

    #[test]
    fn a_caret_fading_out_fits_a_caret() {
        assert!(difference_fits_a_caret(
            &png(&field(50, 230)),
            &png(&field(50, 90)),
            1.0
        ));
        assert!(difference_fits_a_caret(
            &png(&field(50, 230)),
            &png(&field(50, 0)),
            1.0
        ));
    }

    #[test]
    fn identical_pixels_fit_a_caret() {
        assert!(difference_fits_a_caret(
            &png(&field(50, 230)),
            &png(&field(50, 230)),
            1.0
        ));
    }

    #[test]
    fn a_narrow_character_typed_does_not_fit_a_caret() {
        // The glyph is two pixels wide, and the caret moves past it.
        assert!(!difference_fits_a_caret(
            &png(&field(50, 230)),
            &png(&field(53, 230)),
            1.0
        ));
    }

    #[test]
    fn a_strip_five_pixels_wide_fits_a_caret_at_a_scale_of_two_only() {
        let mut wide = field(50, 0);
        for x in 50..55 {
            for y in 20..40 {
                wide.put_pixel(x, y, INK);
            }
        }
        let before = png(&field(50, 0));
        let after = png(&wide);

        assert!(!difference_fits_a_caret(&before, &after, 1.0));
        assert!(difference_fits_a_caret(&before, &after, 2.0));
    }

    #[test]
    fn a_thin_line_taller_than_any_caret_does_not_fit_a_caret() {
        let mut tall = RgbaImage::from_pixel(20, 200, BACKGROUND);
        let before = png(&tall);
        for y in 0..100 {
            tall.put_pixel(5, y, INK);
        }

        assert!(!difference_fits_a_caret(&before, &png(&tall), 1.0));
    }

    #[test]
    fn frames_that_cannot_be_compared_do_not_fit_a_caret() {
        let frame = png(&field(50, 230));

        assert!(!difference_fits_a_caret(b"not a png", &frame, 1.0));
        assert!(!difference_fits_a_caret(
            &frame,
            &png(&RgbaImage::from_pixel(201, 60, BACKGROUND)),
            1.0
        ));
    }
}
