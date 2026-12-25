//! Sending a picture in parts, for a client that shows its model an image only
//! up to some number of bytes.

use std::{
    borrow::Cow,
    num::{NonZeroU32, NonZeroUsize},
};

use image::{RgbaImage, imageops};

use crate::picture_size::{is_untouched, largest, resize, scaled};

/// The most parts a picture is cut into. The Antigravity CLI showed its model
/// all nine of a picture cut into nine, and the model placed what it read in
/// them correctly.
pub(crate) const MAX_PARTS: usize = 9;

/// The shortest edge a cut leaves, in pixels.
const MIN_EDGE: u32 = 64;

/// The side of the squares a picture's detail is counted in, in pixels.
const CELL: u32 = 16;

/// How far a cut moves from where it would share the detail evenly, to fall
/// between lines of text, as a share of one part's detail.
const SEAM_REACH: f64 = 0.06;

/// How much of what nine parts could hold a picture's bytes are expected to
/// fill, since no cut shares them quite evenly.
const EXPECTED_FILL: f64 = 0.85;

/// The fullest that nine parts are found to get. A picture that would need
/// more of them is not cut again to even them out.
const BEST_FILL: f64 = 0.95;

/// What a picture takes whole, as a share of what it takes in nine parts at
/// most.
const WHOLE_SHARE: f64 = 0.85;

/// How often a picture is cut at one size to share its bytes evenly.
const MOST_CUTS: usize = 3;

/// A rectangle of a picture and its encoding.
pub(crate) struct Part {
    pub(crate) area: Area,
    pub(crate) encoded: Vec<u8>,
}

/// A rectangle of a picture, in its pixels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Area {
    pub(crate) x: u32,
    pub(crate) y: u32,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

/// A picture as it goes in parts: the size it was brought to, and the parts,
/// from top to bottom and then left to right.
pub(crate) struct InParts {
    pub(crate) size: (u32, u32),
    pub(crate) parts: Vec<Part>,
}

/// Sends a picture at the largest size found that [`MAX_PARTS`] parts can
/// hold, each within `limit` bytes and of a size clients leave untouched.
/// `None` where they can't hold it at half its own size, about the smallest
/// at which models still read nine in ten of the small codes put to them.
///
/// Each size tried is a picture resized and encoded, so few are: its full
/// size, half of it, and up to two between. A screen of text usually takes
/// fewer bytes at full size than at nine tenths of it, since scaling blurs
/// its edges, so sizes just below full are not worth a try of their own.
pub(crate) fn at_largest_size(
    picture: &RgbaImage,
    set_edge: Option<NonZeroU32>,
    limit: NonZeroUsize,
    encode: &(impl Fn(&RgbaImage) -> Result<Vec<u8>, String> + Sync),
) -> Result<Option<InParts>, String> {
    let limit = limit.get();
    let source = picture.dimensions();
    let longest = source.0.max(source.1);
    let at_edge = |edge| -> Result<Option<Fitting>, String> {
        let size = scaled(source, edge);
        let picture = if size == source {
            Cow::Borrowed(picture)
        } else {
            Cow::Owned(resize(picture, size)?)
        };
        in_most_parts(picture, limit, encode)
    };

    let most = largest(
        source,
        set_edge.map_or(longest, |edge| longest.min(edge.get())),
        |width, height| fewest_parts(width, height) <= MAX_PARTS,
    );
    let most = most.0.max(most.1);
    if let Some(fitting) = at_edge(most)? {
        return fitting.in_fewest_parts(limit, encode).map(Some);
    }
    let least = longest.div_ceil(2);
    if least >= most {
        return Ok(None);
    }
    let Some(half) = at_edge(least)? else {
        return Ok(None);
    };
    // Between the two, bytes grow about as fast as the edge does.
    let room = limit as f64 * MAX_PARTS as f64 * EXPECTED_FILL / half.bytes() as f64;
    let guess = (f64::from(least) * room).min(f64::from(most) * 0.95) as u32;
    for edge in [guess, least.midpoint(guess)] {
        // A gain this small would not be seen.
        if edge <= least + least / 20 {
            break;
        }
        if let Some(fitting) = at_edge(edge)? {
            return fitting.in_fewest_parts(limit, encode).map(Some);
        }
    }
    half.in_fewest_parts(limit, encode).map(Some)
}

/// A picture at a size that [`MAX_PARTS`] parts hold, cut into that many.
struct Fitting<'a> {
    picture: Cow<'a, RgbaImage>,
    detail: Detail,
    parts: Vec<Part>,
}

/// Cuts a picture into [`MAX_PARTS`] parts, each within `limit` bytes. `None`
/// where they would not hold it.
fn in_most_parts<'a>(
    picture: Cow<'a, RgbaImage>,
    limit: usize,
    encode: &(impl Fn(&RgbaImage) -> Result<Vec<u8>, String> + Sync),
) -> Result<Option<Fitting<'a>>, String> {
    let mut detail = Detail::of(&picture);
    for _ in 0..MOST_CUTS {
        let parts = cut(&picture, &detail, MAX_PARTS, encode)?;
        if within(&parts, limit) {
            return Ok(Some(Fitting {
                picture,
                detail,
                parts,
            }));
        }
        if bytes(&parts) as f64 > limit as f64 * parts.len() as f64 * BEST_FILL {
            return Ok(None);
        }
        detail.weigh_by_bytes(&parts);
    }
    Ok(None)
}

impl Fitting<'_> {
    fn bytes(&self) -> usize {
        bytes(&self.parts)
    }

    /// The same picture in as few parts as hold it, since fewer are easier to
    /// look at.
    fn in_fewest_parts(
        mut self,
        limit: usize,
        encode: &(impl Fn(&RgbaImage) -> Result<Vec<u8>, String> + Sync),
    ) -> Result<InParts, String> {
        let size = self.picture.dimensions();
        self.detail.weigh_by_bytes(&self.parts);
        let fewest = (self.bytes() as f64 * WHOLE_SHARE / limit as f64).ceil() as usize;
        let fewest = fewest.max(fewest_parts(size.0, size.1));
        // One more than the bytes ask for allows for a cut that shares them
        // unevenly.
        for count in (fewest..self.parts.len()).take(2) {
            let parts = cut(&self.picture, &self.detail, count, encode)?;
            if within(&parts, limit) {
                self.parts = parts;
                break;
            }
        }
        Ok(InParts {
            size,
            parts: self.parts,
        })
    }
}

fn bytes(parts: &[Part]) -> usize {
    parts.iter().map(|part| part.encoded.len()).sum()
}

/// Whether every part is within `limit` bytes and of a size clients leave
/// untouched.
fn within(parts: &[Part], limit: usize) -> bool {
    parts.iter().all(|Part { area, encoded }| {
        encoded.len() <= limit && is_untouched(area.width, area.height)
    })
}

/// Cuts a picture into `count` parts that share its detail, and encodes them.
fn cut(
    picture: &RgbaImage,
    detail: &Detail,
    count: usize,
    encode: &(impl Fn(&RgbaImage) -> Result<Vec<u8>, String> + Sync),
) -> Result<Vec<Part>, String> {
    let whole = Area::whole(picture.dimensions());
    let mut areas = Vec::new();
    divide(picture, detail, whole, count, &mut areas);
    areas.sort_by_key(|area| (area.y, area.x));
    encode_areas(picture, areas, encode)
}

/// Encodes areas of a picture side by side.
fn encode_areas(
    picture: &RgbaImage,
    areas: Vec<Area>,
    encode: &(impl Fn(&RgbaImage) -> Result<Vec<u8>, String> + Sync),
) -> Result<Vec<Part>, String> {
    std::thread::scope(|scope| {
        let encoding: Vec<_> = areas
            .into_iter()
            .map(|area| {
                scope.spawn(move || {
                    let Area {
                        x,
                        y,
                        width,
                        height,
                    } = area;
                    let pixels = imageops::crop_imm(picture, x, y, width, height).to_image();
                    encode(&pixels).map(|encoded| Part { area, encoded })
                })
            })
            .collect();
        encoding
            .into_iter()
            .map(|part| part.join().expect("encoding does not panic"))
            .collect()
    })
}

/// The fewest parts, in a grid, that a picture of this size makes whose sizes
/// clients leave untouched.
fn fewest_parts(width: u32, height: u32) -> usize {
    if is_untouched(width, height) {
        return 1;
    }
    // A picture that needs more in one direction is far beyond nine parts.
    let most = MAX_PARTS as u32 + 1;
    (1..=most)
        .flat_map(|columns| (1..=most).map(move |rows| (columns, rows)))
        .filter(|&(columns, rows)| is_untouched(width.div_ceil(columns), height.div_ceil(rows)))
        .map(|(columns, rows)| (columns * rows) as usize)
        .min()
        .unwrap_or(usize::MAX)
}

#[derive(Clone, Copy)]
enum Cut {
    /// Into a left and a right part.
    Columns,
    /// Into an upper and a lower part.
    Rows,
}

impl Area {
    /// All of a picture of this size.
    pub(crate) fn whole((width, height): (u32, u32)) -> Self {
        Self {
            x: 0,
            y: 0,
            width,
            height,
        }
    }

    fn length(self, cut: Cut) -> u32 {
        match cut {
            Cut::Columns => self.width,
            Cut::Rows => self.height,
        }
    }

    /// The two areas on either side of a line `at` pixels in.
    fn cut(self, cut: Cut, at: u32) -> [Self; 2] {
        match cut {
            Cut::Columns => [
                Self { width: at, ..self },
                Self {
                    x: self.x + at,
                    width: self.width - at,
                    ..self
                },
            ],
            Cut::Rows => [
                Self { height: at, ..self },
                Self {
                    y: self.y + at,
                    height: self.height - at,
                    ..self
                },
            ],
        }
    }
}

/// Divides an area into `count` parts with about as much detail in each, all
/// of a size clients leave untouched. An area too small to cut again makes
/// fewer.
fn divide(picture: &RgbaImage, detail: &Detail, area: Area, count: usize, parts: &mut Vec<Area>) {
    // Halves before anything less even.
    let mut shares: Vec<usize> = (1..count).collect();
    shares.sort_by_key(|share| share.abs_diff(count / 2));
    for share in shares {
        let seam = [Cut::Columns, Cut::Rows]
            .into_iter()
            .filter_map(|cut| seam(picture, detail, area, cut, [share, count - share]))
            .min_by_key(|seam| seam.changes);
        if let Some(Seam { cut, at, .. }) = seam {
            let [first, second] = area.cut(cut, at);
            divide(picture, detail, first, share, parts);
            divide(picture, detail, second, count - share, parts);
            return;
        }
    }
    parts.push(area);
}

/// A line to cut an area at.
struct Seam {
    cut: Cut,
    /// How far into the area it lies, in pixels.
    at: u32,
    /// How many pixels change across it.
    changes: usize,
}

/// Where to cut an area whose two sides are to make `shares` parts: near the
/// line that shares the detail so, moved to where the fewest pixels change
/// across the cut, so that it falls between lines of text or columns and not
/// through them. `None` where no line leaves both sides large enough to be a
/// part and small enough for their shares.
fn seam(
    picture: &RgbaImage,
    detail: &Detail,
    area: Area,
    cut: Cut,
    shares: [usize; 2],
) -> Option<Seam> {
    let last = area.length(cut).checked_sub(MIN_EDGE)?;
    let before = detail.before_each_line(area, cut);
    let part = before.last()? / (shares[0] + shares[1]) as f64;
    let unevenness = |at: u32| (before[at as usize] - part * shares[0] as f64).abs();
    let mut suiting: Vec<u32> = (MIN_EDGE..=last)
        .filter(|&at| {
            area.cut(cut, at)
                .into_iter()
                .zip(shares)
                .all(|(side, share)| fewest_parts(side.width, side.height) <= share)
        })
        .collect();
    let least = suiting
        .iter()
        .map(|&at| unevenness(at))
        .min_by(f64::total_cmp)?;
    suiting.retain(|&at| unevenness(at) <= least + part * SEAM_REACH);
    // Among equals, as where nothing is drawn, the most even in size.
    let even = area.length(cut) as usize * shares[0] / (shares[0] + shares[1]);
    suiting.sort_by_key(|at| at.abs_diff(even as u32));
    let mut best: Option<Seam> = None;
    for at in suiting {
        let changes = changes_across(picture, area, cut, at);
        if best.as_ref().is_none_or(|best| changes < best.changes) {
            best = Some(Seam { cut, at, changes });
        }
        if changes == 0 {
            break;
        }
    }
    best
}

/// How many pixels of an area's line `at` differ from the line before it.
fn changes_across(picture: &RgbaImage, area: Area, cut: Cut, at: u32) -> usize {
    let differs = |x: u32, y: u32| match cut {
        Cut::Columns => picture.get_pixel(x, y) != picture.get_pixel(x - 1, y),
        Cut::Rows => picture.get_pixel(x, y) != picture.get_pixel(x, y - 1),
    };
    match cut {
        Cut::Columns => (area.y..area.y + area.height)
            .filter(|&y| differs(area.x + at, y))
            .count(),
        Cut::Rows => (area.x..area.x + area.width)
            .filter(|&x| differs(x, area.y + at))
            .count(),
    }
}

/// How much there is to encode in each square of [`CELL`] pixels of a picture.
struct Detail {
    columns: u32,
    cells: Vec<f64>,
}

impl Detail {
    /// Counts the pixels that differ from the one to their left or above.
    fn of(picture: &RgbaImage) -> Self {
        let width = picture.width() as usize;
        let columns = picture.width().div_ceil(CELL);
        let rows = picture.height().div_ceil(CELL);
        let mut cells = vec![0.0; (columns * rows) as usize];
        let (pixels, _) = picture.as_raw().as_chunks::<4>();
        let mut above: Option<&[[u8; 4]]> = None;
        for (y, line) in pixels.chunks_exact(width).enumerate() {
            let row = y / CELL as usize * columns as usize;
            for x in 0..width {
                let changes = u8::from(x > 0 && line[x] != line[x - 1])
                    + u8::from(above.is_some_and(|above| line[x] != above[x]));
                cells[row + x / CELL as usize] += f64::from(changes);
            }
            above = Some(line);
        }
        Self { columns, cells }
    }

    /// Weighs each part's detail by the bytes the part took, since a
    /// photograph takes more for each pixel that changes than a window does.
    fn weigh_by_bytes(&mut self, parts: &[Part]) {
        let counted = Self {
            columns: self.columns,
            cells: self.cells.clone(),
        };
        for part in parts {
            let total: f64 = counted.within(part.area).map(|(_, detail)| detail).sum();
            let weight = part.encoded.len() as f64 / total.max(1.0);
            for (cell, detail) in counted.within(part.area) {
                self.cells[cell] = detail * weight;
            }
        }
    }

    /// The cells whose first line and column lie in an area, and the detail of
    /// each.
    fn within(&self, area: Area) -> impl Iterator<Item = (usize, f64)> + '_ {
        let cells = |from: u32, length: u32| from.div_ceil(CELL)..(from + length).div_ceil(CELL);
        let columns = cells(area.x, area.width);
        cells(area.y, area.height).flat_map(move |row| {
            columns.clone().map(move |column| {
                let cell = (row * self.columns + column) as usize;
                (cell, self.cells[cell])
            })
        })
    }

    /// How much of an area's detail lies before each of its lines, and last
    /// all of it.
    fn before_each_line(&self, area: Area, cut: Cut) -> Vec<f64> {
        let (origin, length) = match cut {
            Cut::Columns => (area.x, area.width),
            Cut::Rows => (area.y, area.height),
        };
        let start = origin.div_ceil(CELL);
        let mut cells = vec![0.0; length.div_ceil(CELL) as usize + 1];
        for (cell, detail) in self.within(area) {
            let line = match cut {
                Cut::Columns => cell as u32 % self.columns,
                Cut::Rows => cell as u32 / self.columns,
            };
            cells[(line - start) as usize] += detail;
        }
        let mut before = vec![0.0];
        let mut sum = 0.0;
        for line in origin..origin + length {
            // The cell a cut leaves behind its line belongs to the other side.
            if let Some(cell) = (line / CELL).checked_sub(start) {
                sum += cells[cell as usize] / f64::from(CELL);
            }
            before.push(sum);
        }
        before
    }
}

#[cfg(test)]
mod tests {
    use std::num::{NonZeroU32, NonZeroUsize};

    use image::{Rgba, RgbaImage, imageops};

    use super::{Area, InParts, MAX_PARTS, at_largest_size};
    use crate::{picture_size::is_untouched, webp_image};

    const PAPER: Rgba<u8> = Rgba([250, 250, 250, 255]);

    /// Made-up text in the left `inked` pixels of a page: lines 10 pixels high
    /// with 6 clear pixels between.
    fn page(width: u32, height: u32, inked: u32) -> RgbaImage {
        let mut noise = 7_u32;
        RgbaImage::from_fn(width, height, |x, y| {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            if x < inked && y % 16 < 10 && noise >> 30 == 0 {
                Rgba([20, 20, 20, 255])
            } else {
                PAPER
            }
        })
    }

    fn bytes(picture: &RgbaImage) -> usize {
        webp_image::encode(picture).unwrap().len()
    }

    /// Sends a picture, and checks what holds of every picture in parts: each
    /// is within both limits and as large as it is said to be, and together
    /// they cover the picture once.
    fn send(picture: &RgbaImage, edge: Option<u32>, limit: usize) -> Option<InParts> {
        let sent = at_largest_size(
            picture,
            edge.map(|edge| NonZeroU32::new(edge).unwrap()),
            NonZeroUsize::new(limit).unwrap(),
            &webp_image::encode,
        )
        .unwrap()?;
        assert!((1..=MAX_PARTS).contains(&sent.parts.len()));
        let mut covered = RgbaImage::new(sent.size.0, sent.size.1);
        for part in &sent.parts {
            let Area {
                x,
                y,
                width,
                height,
            } = part.area;
            assert!(part.encoded.len() <= limit);
            assert!(is_untouched(width, height), "{width}x{height}");
            let pixels = image::load_from_memory(&part.encoded).unwrap().into_rgba8();
            assert_eq!(pixels.dimensions(), (width, height));
            imageops::replace(&mut covered, &pixels, x.into(), y.into());
        }
        let area = |part: &super::Part| part.area.width * part.area.height;
        assert_eq!(
            sent.parts.iter().map(area).sum::<u32>(),
            sent.size.0 * sent.size.1
        );
        // An uncovered pixel would still be clear.
        assert!(covered.pixels().all(|pixel| pixel.0[3] == 255));
        assert!(
            sent.parts
                .is_sorted_by_key(|part| (part.area.y, part.area.x))
        );
        Some(sent)
    }

    #[test]
    fn a_picture_the_parts_can_hold_goes_at_full_size_and_unchanged() {
        // The text in one half only, so that parts of equal size would not do.
        let picture = page(640, 400, 320);
        let limit = bytes(&picture) / 6;
        let sent = send(&picture, None, limit).unwrap();
        assert_eq!(sent.size, (640, 400));
        assert!(sent.parts.len() > 6);

        let mut together = RgbaImage::new(640, 400);
        for part in &sent.parts {
            let pixels = image::load_from_memory(&part.encoded).unwrap().into_rgba8();
            imageops::replace(
                &mut together,
                &pixels,
                part.area.x.into(),
                part.area.y.into(),
            );
        }
        assert_eq!(together, picture);
    }

    #[test]
    fn a_picture_within_both_limits_is_not_cut() {
        let picture = page(640, 400, 640);
        let sent = send(&picture, None, bytes(&picture)).unwrap();
        assert_eq!(sent.parts.len(), 1);
        assert_eq!(sent.size, (640, 400));
    }

    #[test]
    fn a_wide_picture_of_few_bytes_is_cut_to_sizes_clients_leave_untouched() {
        let sent = send(&page(3840, 2160, 40), None, 100_000).unwrap();
        assert_eq!(sent.size, (3840, 2160));
        assert_eq!(sent.parts.len(), 4);
    }

    #[test]
    fn a_picture_too_full_for_its_own_size_goes_smaller_but_not_below_half() {
        // Grain, as in a photograph, whose bytes go down with its size.
        let mut noise = 7_u32;
        let picture = RgbaImage::from_fn(1200, 720, |x, y| {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let shade = |base: u32| (base + (noise >> 27)) as u8;
            Rgba([shade(x / 6), shade(y / 4), shade((x + y) / 10), 255])
        });
        let whole = bytes(&picture);

        // Nine parts hold a little less than the picture takes.
        let sent = send(&picture, None, whole * 9 / 10 / MAX_PARTS).unwrap();
        assert!((600..1200).contains(&sent.size.0), "{:?}", sent.size);

        assert!(send(&picture, None, whole / 40 / MAX_PARTS).is_none());
    }

    #[test]
    fn a_set_edge_bounds_the_picture_that_is_cut() {
        let picture = page(800, 480, 800);
        let sent = send(&picture, Some(600), bytes(&picture) / 2).unwrap();
        assert_eq!(sent.size, (600, 360));
        assert!(sent.parts.len() > 1);
    }

    #[test]
    fn a_cut_between_rows_falls_between_lines_of_text() {
        let picture = page(640, 400, 640);
        let sent = send(&picture, None, bytes(&picture) / 3).unwrap();
        for part in sent.parts.iter().filter(|part| part.area.y > 0) {
            let line = part.area.y % 16;
            assert!((10..16).contains(&line) || line == 0, "cut at {line}");
        }
    }
}
