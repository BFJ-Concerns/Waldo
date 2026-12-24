//! Cutting a picture into parts, for a client that shows its model a picture
//! only up to some number of bytes.

use std::num::NonZeroUsize;

use image::{Rgba, RgbaImage, imageops};

/// The most parts a picture is cut into. One that needs more is delivered
/// whole. The Antigravity CLI showed its model all nine of a picture cut into
/// nine, and the model placed what it read in them correctly.
pub(crate) const MAX_PARTS: usize = 9;

/// The shortest edge a cut leaves, in pixels.
const MIN_EDGE: u32 = 64;

/// A rectangle of a picture and its encoding.
pub(crate) struct Part {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) encoded: Vec<u8>,
}

impl Part {
    pub(crate) fn whole(picture: &RgbaImage, encoded: Vec<u8>) -> Self {
        Self {
            x: 0,
            y: 0,
            width: picture.width(),
            height: picture.height(),
            encoded,
        }
    }
}

#[derive(Clone, Copy)]
enum Cut {
    /// Into a left and a right part.
    Columns,
    /// Into an upper and a lower part.
    Rows,
}

/// Cuts a picture, at its full resolution, into parts whose encodings are
/// each within `limit` bytes, from top to bottom and then left to right.
/// Returns the whole picture where it is within the limit already, and where
/// [`MAX_PARTS`] parts would not bring it there.
pub(crate) fn within_limit(
    picture: &RgbaImage,
    whole: Vec<u8>,
    limit: NonZeroUsize,
    encode: &(impl Fn(&RgbaImage) -> Result<Vec<u8>, String> + Sync),
) -> Result<Vec<Part>, String> {
    let limit = limit.get();
    let mut parts = vec![Part::whole(picture, whole.clone())];
    loop {
        let (largest, _) = parts
            .iter()
            .enumerate()
            .max_by_key(|(_, part)| part.encoded.len())
            .expect("a picture has at least one part");
        if parts[largest].encoded.len() <= limit {
            parts.sort_by_key(|part| (part.y, part.x));
            return Ok(parts);
        }
        // Cutting saves few bytes in all, so a picture this large in total
        // would only be cut in vain.
        let total: usize = parts.iter().map(|part| part.encoded.len()).sum();
        if parts.len() == MAX_PARTS || total > limit.saturating_mul(MAX_PARTS) {
            return Ok(vec![Part::whole(picture, whole)]);
        }
        let Some(halves) = halve(picture, &parts[largest], encode)? else {
            return Ok(vec![Part::whole(picture, whole)]);
        };
        parts.splice(largest..=largest, halves);
    }
}

/// Cuts a part in two, in whichever direction leaves the larger half smaller.
fn halve(
    picture: &RgbaImage,
    part: &Part,
    encode: &(impl Fn(&RgbaImage) -> Result<Vec<u8>, String> + Sync),
) -> Result<Option<[Part; 2]>, String> {
    let pixels = imageops::crop_imm(picture, part.x, part.y, part.width, part.height).to_image();
    let encode_half = |x, y, width, height| -> Result<Part, String> {
        Ok(Part {
            x: part.x + x,
            y: part.y + y,
            width,
            height,
            encoded: encode(&imageops::crop_imm(&pixels, x, y, width, height).to_image())?,
        })
    };
    let (width, height) = pixels.dimensions();
    let halves = |cut| -> Result<Option<[Part; 2]>, String> {
        let Some(seam) = seam(&pixels, cut) else {
            return Ok(None);
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| match cut {
                Cut::Columns => encode_half(0, 0, seam, height),
                Cut::Rows => encode_half(0, 0, width, seam),
            });
            let second = match cut {
                Cut::Columns => encode_half(seam, 0, width - seam, height),
                Cut::Rows => encode_half(0, seam, width, height - seam),
            };
            (first.join().expect("encoding does not panic"), second)
        });
        Ok(Some([first?, second?]))
    };
    let (columns, rows) = std::thread::scope(|scope| {
        let columns = scope.spawn(|| halves(Cut::Columns));
        let rows = halves(Cut::Rows);
        (columns.join().expect("encoding does not panic"), rows)
    });
    Ok([columns?, rows?]
        .into_iter()
        .flatten()
        .min_by_key(|halves| halves.iter().map(|half| half.encoded.len()).max()))
}

/// Where to cut: near the line with as much detail on either side, moved to
/// where the fewest pixels change across the cut, so that it falls between
/// lines of text or columns and not through them.
fn seam(pixels: &RgbaImage, cut: Cut) -> Option<u32> {
    let (length, breadth) = match cut {
        Cut::Columns => (pixels.width(), pixels.height()),
        Cut::Rows => (pixels.height(), pixels.width()),
    };
    if length < 2 * MIN_EDGE {
        return None;
    }
    let pixel = |along, across| -> &Rgba<u8> {
        match cut {
            Cut::Columns => pixels.get_pixel(along, across),
            Cut::Rows => pixels.get_pixel(across, along),
        }
    };
    // Changes between each line and the one before it, and within each line.
    let crossing: Vec<u32> = (0..length)
        .map(|line| match line {
            0 => 0,
            _ => (0..breadth)
                .map(|at| u32::from(pixel(line, at) != pixel(line - 1, at)))
                .sum(),
        })
        .collect();
    let detail: Vec<u64> = (0..length)
        .map(|line| {
            let within: u32 = (1..breadth)
                .map(|at| u32::from(pixel(line, at) != pixel(line, at - 1)))
                .sum();
            u64::from(within + crossing[line as usize])
        })
        .collect();
    let total: u64 = detail.iter().sum();
    let mut before = 0;
    let balanced = detail
        .iter()
        .position(|line| {
            before += line;
            before * 2 >= total
        })
        .unwrap_or(0) as u32;
    let (first, last) = (MIN_EDGE, length - MIN_EDGE);
    let balanced = balanced.clamp(first, last);
    let reach = length / 12;
    (balanced.saturating_sub(reach).max(first)..=(balanced + reach).min(last))
        .min_by_key(|&line| (crossing[line as usize], line.abs_diff(balanced)))
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use image::{Rgba, RgbaImage, imageops};

    use super::{Cut, MAX_PARTS, Part, seam, within_limit};
    use crate::webp_image;

    /// Lines of made-up text, 10 pixels high with 6 clear pixels between.
    fn page(width: u32, height: u32) -> RgbaImage {
        let mut noise = 7_u32;
        RgbaImage::from_fn(width, height, |_, y| {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if y % 16 < 10 && noise >> 30 == 0 {
                Rgba([20, 20, 20, 255])
            } else {
                Rgba([250, 250, 250, 255])
            }
        })
    }

    fn encode(picture: &RgbaImage) -> Result<Vec<u8>, String> {
        webp_image::encode(picture).map(|encoded| encoded.expect("the picture fits WebP"))
    }

    fn cut(picture: &RgbaImage, limit: usize) -> Vec<Part> {
        let whole = encode(picture).unwrap();
        within_limit(picture, whole, NonZeroUsize::new(limit).unwrap(), &encode).unwrap()
    }

    #[test]
    fn parts_within_the_limit_put_the_picture_back_together_exactly() {
        let picture = page(640, 400);
        let whole = encode(&picture).unwrap().len();
        let limit = whole / 3;
        let parts = cut(&picture, limit);
        assert!((2..=MAX_PARTS).contains(&parts.len()), "{}", parts.len());

        let mut covered = 0;
        let mut together = RgbaImage::new(640, 400);
        for part in &parts {
            assert!(part.encoded.len() <= limit);
            let pixels = image::load_from_memory(&part.encoded).unwrap().into_rgba8();
            assert_eq!(pixels.dimensions(), (part.width, part.height));
            covered += part.width * part.height;
            imageops::replace(&mut together, &pixels, part.x.into(), part.y.into());
        }
        assert_eq!(covered, 640 * 400);
        assert_eq!(together, picture);
        assert!(parts.is_sorted_by_key(|part| (part.y, part.x)));
    }

    #[test]
    fn a_picture_within_the_limit_or_beyond_cutting_stays_whole() {
        let picture = page(640, 400);
        let whole = encode(&picture).unwrap().len();
        for limit in [whole, whole / (MAX_PARTS * 2)] {
            let parts = cut(&picture, limit);
            assert_eq!(parts.len(), 1);
            assert_eq!((parts[0].width, parts[0].height), (640, 400));
            assert_eq!(parts[0].encoded.len(), whole);
        }
    }

    #[test]
    fn a_cut_between_rows_falls_between_lines_of_text() {
        let line = seam(&page(640, 400), Cut::Rows).unwrap();
        assert!((11..16).contains(&(line % 16)), "cut at {line}");
        assert!(seam(&page(640, 100), Cut::Rows).is_none());
    }
}
