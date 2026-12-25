//! How large an image may be for a client to pass it to its model untouched.

use std::num::NonZeroU32;

use fast_image_resize::{
    PixelType, ResizeOptions, Resizer,
    images::{Image, ImageRef},
};
use image::RgbaImage;

/// The longest edge, in pixels, that the clients measured pass on untouched.
/// Claude Code and the Antigravity CLI both shrink a longer one to this
/// without saying so, and the size Waldo gives is then wrong.
const UNTOUCHED_EDGE: u32 = 2_000;

/// The side of the squares, in pixels, that Claude Code counts an image in.
const SQUARE: u32 = 28;

/// The most squares, whole or begun, that Claude Code passes on untouched.
const UNTOUCHED_SQUARES: u32 = 4_784;

/// Whether every client measured passes on an image of this size untouched.
pub(crate) fn is_untouched(width: u32, height: u32) -> bool {
    width.max(height) <= UNTOUCHED_EDGE
        && width.div_ceil(SQUARE) * height.div_ceil(SQUARE) <= UNTOUCHED_SQUARES
}

/// The size a picture goes at as one image: its own where that is small
/// enough, else the largest of the same shape that is. A longest edge that
/// was set bounds it too, and one set beyond what the clients measured pass
/// on is for a client that takes more, so it is then the only bound.
pub(crate) fn as_one_image(source: (u32, u32), set_edge: Option<NonZeroU32>) -> (u32, u32) {
    let longest = source.0.max(source.1);
    match set_edge.map(NonZeroU32::get) {
        Some(edge) if edge > UNTOUCHED_EDGE => scaled(source, longest.min(edge)),
        set => {
            let edge = longest.min(set.unwrap_or(UNTOUCHED_EDGE));
            largest(source, edge, is_untouched)
        }
    }
}

/// The largest size of a picture's shape, with a longest edge of `edge` or
/// less, that `accepts` accepts.
pub(crate) fn largest(
    source: (u32, u32),
    edge: u32,
    accepts: impl Fn(u32, u32) -> bool,
) -> (u32, u32) {
    (1..=edge)
        .rev()
        .map(|edge| scaled(source, edge))
        .find(|&(width, height)| accepts(width, height))
        .unwrap_or((1, 1))
}

/// The size of a picture's shape whose longest edge is `edge`.
pub(crate) fn scaled((width, height): (u32, u32), edge: u32) -> (u32, u32) {
    let ratio = f64::from(edge) / f64::from(width.max(height));
    let along = |length: u32| ((f64::from(length) * ratio).round() as u32).max(1);
    (along(width), along(height))
}

/// A picture brought to another size.
pub(crate) fn resize(picture: &RgbaImage, size: (u32, u32)) -> Result<RgbaImage, String> {
    let failed = |error: &dyn std::fmt::Display| format!("resize presented picture: {error}");
    let source = ImageRef::new(
        picture.width(),
        picture.height(),
        picture.as_raw(),
        PixelType::U8x4,
    )
    .map_err(|error| failed(&error))?;
    let mut resized = RgbaImage::new(size.0, size.1);
    let mut destination = Image::from_slice_u8(size.0, size.1, &mut resized, PixelType::U8x4)
        .map_err(|error| failed(&error))?;
    // A capture is opaque, so its alpha needs no care. The filter is Lanczos.
    let options = ResizeOptions::new().use_alpha(false);
    Resizer::new()
        .resize(&source, &mut destination, &options)
        .map_err(|error| failed(&error))?;
    Ok(resized)
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU32;

    use super::as_one_image;

    #[test]
    fn one_image_is_the_largest_that_claude_code_does_not_shrink() {
        for (source, expected) in [
            // Bounded by the edge.
            ((3840, 2160), (2000, 1125)),
            ((3440, 1440), (2000, 837)),
            ((1440, 2560), (1125, 2000)),
            // Claude Code was seen to make 1932 by 1932 of 2000 by 2000.
            ((2000, 2000), (1932, 1932)),
            // Small enough as it is.
            ((1920, 1080), (1920, 1080)),
            ((3, 2), (3, 2)),
        ] {
            assert_eq!(as_one_image(source, None), expected, "{source:?}");
        }
    }

    #[test]
    fn a_set_edge_bounds_one_image_and_a_larger_one_is_the_only_bound() {
        let set = |source, edge| as_one_image(source, NonZeroU32::new(edge));
        assert_eq!(set((3840, 2160), 1280), (1280, 720));
        assert_eq!(set((3000, 3000), 1990), (1932, 1932));
        assert_eq!(set((3840, 2160), 3000), (3000, 1688));
        assert_eq!(set((2560, 1440), 3000), (2560, 1440));
    }
}
