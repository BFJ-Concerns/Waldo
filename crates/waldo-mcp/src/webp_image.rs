//! WebP encoding of the pictures a model is shown.

use std::collections::HashSet;

use image::RgbaImage;

/// The longest edge WebP can hold, in pixels.
const MAX_EDGE: u32 = 16_383;

/// The quality of the lossy encoding. At full size, the models of the
/// supported agents read text of 10 to 13 pixels from it as well as they
/// read it from the PNG.
const LOSSY_QUALITY: f32 = 60.0;

/// The most colours a picture made of windows and text is taken to have.
/// Full screens of coloured, smoothed text held about 2,000, and one with a
/// photographic background 200,000.
const PHOTOGRAPHIC_COLOURS: usize = 32_768;

/// Encodes a picture both losslessly and lossily and returns the smaller.
/// Windows and text come out smaller lossless, and photographs and
/// gradients lossy, and which a desktop holds shows only in the result.
/// Returns `None` for a picture larger than WebP can hold.
pub(crate) fn encode(picture: &RgbaImage) -> Result<Option<Vec<u8>>, String> {
    if picture.width() > MAX_EDGE || picture.height() > MAX_EDGE {
        return Ok(None);
    }
    let (lossless, lossy) = std::thread::scope(|scope| {
        let lossless = scope
            .spawn(|| (!is_photographic(picture)).then(|| encode_as(picture, Encoding::Lossless)));
        let lossy = encode_as(picture, Encoding::Lossy);
        (
            lossless
                .join()
                .expect("the lossless encoder does not panic"),
            lossy,
        )
    });
    let lossy = lossy?;
    Ok(Some(match lossless.transpose()? {
        Some(lossless) if lossless.len() <= lossy.len() => lossless,
        _ => lossy,
    }))
}

/// Whether a picture holds more colours than windows and text do. A photograph
/// takes about a second to encode losslessly, several times what windows
/// take, and comes out larger than its lossy encoding.
fn is_photographic(picture: &RgbaImage) -> bool {
    let mut colours = HashSet::new();
    picture.pixels().any(|pixel| {
        colours.insert(pixel.0);
        colours.len() > PHOTOGRAPHIC_COLOURS
    })
}

#[derive(Clone, Copy)]
enum Encoding {
    Lossless,
    Lossy,
}

fn encode_as(picture: &RgbaImage, encoding: Encoding) -> Result<Vec<u8>, String> {
    let (lossless, quality) = match encoding {
        // For a lossless encoding the number is effort, not fidelity.
        Encoding::Lossless => (true, 75.0),
        Encoding::Lossy => (false, LOSSY_QUALITY),
    };
    webp::Encoder::from_rgba(picture, picture.width(), picture.height())
        .encode_simple(lossless, quality)
        .map(|encoded| encoded.to_vec())
        .map_err(|error| format!("encode presented WebP: {error:?}"))
}

#[cfg(test)]
mod tests {
    use image::{ImageFormat, Rgba, RgbaImage};

    use super::{Encoding, MAX_EDGE, encode, encode_as, is_photographic};

    /// Flat panels with one-pixel strokes, as windows and text are.
    fn interface() -> RgbaImage {
        RgbaImage::from_fn(320, 200, |x, y| {
            if y % 14 < 9 && x % 7 == 3 && (x / 7 + y / 14) % 3 != 0 {
                Rgba([200, 30, 30, 255])
            } else {
                Rgba([250, 250, 250, 255])
            }
        })
    }

    /// Smooth shading with grain, as a photograph is.
    fn photograph() -> RgbaImage {
        let mut grain = 1_u32;
        RgbaImage::from_fn(320, 200, |x, y| {
            grain = grain.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let shade = |base: u32| (base + (grain >> 28)) as u8;
            Rgba([shade(x / 2), shade(y), shade((x + y) / 3), 255])
        })
    }

    fn decode(encoded: &[u8]) -> RgbaImage {
        image::load_from_memory_with_format(encoded, ImageFormat::WebP)
            .unwrap()
            .into_rgba8()
    }

    #[test]
    fn an_interface_is_delivered_without_loss() {
        let picture = interface();
        let encoded = encode(&picture).unwrap().unwrap();
        assert_eq!(decode(&encoded), picture);
    }

    #[test]
    fn a_photograph_takes_the_lossy_encoding_at_its_own_size() {
        let picture = photograph();
        let encoded = encode(&picture).unwrap().unwrap();
        assert!(encoded.len() < encode_as(&picture, Encoding::Lossless).unwrap().len());
        assert_eq!(decode(&encoded).dimensions(), picture.dimensions());
    }

    #[test]
    fn only_a_picture_of_very_many_colours_skips_the_lossless_encoding() {
        assert!(!is_photographic(&interface()));
        let every_pixel_its_own_colour = RgbaImage::from_fn(320, 200, |x, y| {
            Rgba([x as u8, y as u8, (x >> 8) as u8, 255])
        });
        assert!(is_photographic(&every_pixel_its_own_colour));
    }

    #[test]
    fn a_picture_beyond_the_format_is_left_to_the_caller() {
        assert!(encode(&RgbaImage::new(MAX_EDGE, 1)).unwrap().is_some());
        assert!(encode(&RgbaImage::new(MAX_EDGE + 1, 1)).unwrap().is_none());
    }
}
