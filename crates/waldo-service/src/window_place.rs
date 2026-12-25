//! Finds in a picture of the screen where a tiled window is.
//!
//! Niri says how large a tiled window is and not where. What surrounds it, a
//! focus ring, a border or the gap to the next window, shows as a frame of
//! one colour just outside it. So the window is the one rectangle of its size
//! round a point known to be in it, all of whose sides part what is inside
//! from such a frame.
//!
//! Whoever asks goes on to rely on the answer, so there is one only where the
//! picture leaves no other. Windows with nothing between them, and a window
//! before a wallpaper with no ring or border round it, may have none.

use image::RgbaImage;
use waldo_protocol::{LogicalPoint, LogicalRect, LogicalSize};

/// How far two pixels lie apart in some channel, at the least, for a side of
/// the window to run between them.
const APART: u8 = 12;
/// How much of a side has to be seen, in hundredths. A notification or the
/// corner of another window may lie over the rest.
const SEEN_PERCENT: usize = 90;
/// How much of each end of a side is passed over, in logical pixels, as the
/// window's corners may be rounded.
const CORNER: f64 = 24.0;

/// Where on the screen the window of `size` round `at` is, as `frame`, a
/// picture of the whole output at `output`, shows it.
pub(crate) fn window_place(
    frame: &RgbaImage,
    output: LogicalRect,
    size: LogicalSize,
    at: LogicalPoint,
) -> Option<LogicalRect> {
    let scale = f64::from(frame.width()) / output.width;
    let pixels = |logical: f64| (logical * scale).round() as usize;
    let blurred = [size.width, size.height]
        .iter()
        .any(|length| (length * scale).fract() != 0.0);
    // Between two pixels, a side is drawn on both.
    let blur = usize::from(blurred);
    let corner = pixels(CORNER);
    let across = Span::new(
        frame.width() as usize,
        pixels(size.width),
        pixels(at.x - output.origin.x),
    )?;
    let down = Span::new(
        frame.height() as usize,
        pixels(size.height),
        pixels(at.y - output.origin.y),
    )?;
    let pixel = |x: usize, y: usize| {
        let start = (y * frame.width() as usize + x) * 4;
        let raw = &frame.as_raw()[start..start + 3];
        [raw[0], raw[1], raw[2]]
    };

    let mut found: Option<(usize, usize)> = None;
    for left in across.starts() {
        let sides = across.sides(left, blur);
        // How much of the two sides is seen above each row.
        let mut seen = Vec::with_capacity(down.extent + 1);
        seen.push(0);
        for y in 0..down.extent {
            let framed = sides.part(|x| pixel(x, y));
            seen.push(seen[y] + usize::from(framed));
        }
        for top in down.starts() {
            let rows = between_corners(top, down.length, corner)?;
            if !mostly(seen[rows.end] - seen[rows.start], rows.len()) {
                continue;
            }
            let columns = between_corners(left, across.length, corner)?;
            let ends = down.sides(top, blur);
            let framed = columns
                .clone()
                .filter(|x| ends.part(|y| pixel(*x, y)))
                .count();
            if !mostly(framed, columns.len()) {
                continue;
            }
            match found {
                None => found = Some((left, top)),
                // A blurred side is seen from either of the pixels it is on.
                Some(first)
                    if left.abs_diff(first.0) <= 2 * blur && top.abs_diff(first.1) <= 2 * blur => {}
                Some(_) => return None,
            }
        }
    }
    found.map(|(left, top)| LogicalRect {
        origin: LogicalPoint {
            x: output.origin.x + left as f64 / scale,
            y: output.origin.y + top as f64 / scale,
        },
        width: size.width,
        height: size.height,
    })
}

/// One axis of the search: a window of `length` that lies whole on an output
/// of `extent`, with the pixel at `within` in it.
struct Span {
    extent: usize,
    length: usize,
    within: usize,
}

impl Span {
    fn new(extent: usize, length: usize, within: usize) -> Option<Self> {
        (1..=extent)
            .contains(&length)
            .then_some(Self {
                extent,
                length,
                within,
            })
            .filter(|_| within < extent)
    }

    fn starts(&self) -> std::ops::RangeInclusive<usize> {
        (self.within + 1).saturating_sub(self.length)..=self.within.min(self.extent - self.length)
    }

    fn sides(&self, start: usize, blur: usize) -> Sides {
        let end = start + self.length;
        Sides {
            before: start
                .checked_sub(1 + blur)
                .map(|outside| (outside, start + blur)),
            after: Some(end + blur)
                .filter(|outside| *outside < self.extent)
                .map(|outside| (outside, end - 1 - blur)),
        }
    }
}

/// The pixels just outside and just inside the two opposite sides of a
/// window, `None` where the side is the output's own.
struct Sides {
    before: Option<(usize, usize)>,
    after: Option<(usize, usize)>,
}

impl Sides {
    /// Whether both sides part the window from its frame along the line that
    /// `pixel` reads.
    fn part(&self, pixel: impl Fn(usize) -> [u8; 3]) -> bool {
        let apart = |(outside, inside)| {
            let outside = pixel(outside);
            (outside, difference(outside, pixel(inside)))
        };
        match (self.before.map(apart), self.after.map(apart)) {
            (None, None) => true,
            (Some((_, contrast)), None) | (None, Some((_, contrast))) => contrast >= APART,
            // Two windows of one application side by side show the same
            // line at the same distance. What is outside the one line is
            // then inside the other, and no frame round a window.
            (Some((before, first)), Some((after, second))) => {
                let contrast = first.min(second);
                contrast >= APART && difference(before, after) <= contrast / 2
            }
        }
    }
}

fn difference(one: [u8; 3], other: [u8; 3]) -> u8 {
    one.iter()
        .zip(other)
        .map(|(one, other)| one.abs_diff(other))
        .max()
        .unwrap_or(0)
}

/// The part of a side that its corners leave, `None` where they leave none.
fn between_corners(start: usize, length: usize, corner: usize) -> Option<std::ops::Range<usize>> {
    (length > 2 * corner).then(|| start + corner..start + length - corner)
}

fn mostly(seen: usize, all: usize) -> bool {
    seen * 100 >= all * SEEN_PERCENT
}

#[cfg(test)]
mod tests {
    use image::Rgba;

    use super::*;

    const WALL: [u8; 3] = [64, 64, 64];
    const RING: [u8; 3] = [127, 200, 255];
    const PAGE: [u8; 3] = [246, 245, 244];
    const SIDEBAR: [u8; 3] = [210, 210, 214];

    struct Screen(RgbaImage);

    impl Screen {
        fn new(width: u32, height: u32) -> Self {
            Self(RgbaImage::from_pixel(width, height, opaque(WALL)))
        }

        fn fill(mut self, colour: [u8; 3], x: u32, y: u32, width: u32, height: u32) -> Self {
            for row in y..(y + height).min(self.0.height()) {
                for column in x..(x + width).min(self.0.width()) {
                    self.0.put_pixel(column, row, opaque(colour));
                }
            }
            self
        }

        /// A window with a sidebar, and a ring of `ring` pixels round it.
        fn window(self, x: u32, y: u32, width: u32, height: u32, ring: u32) -> Self {
            self.fill(
                RING,
                x - ring,
                y - ring,
                width + 2 * ring,
                height + 2 * ring,
            )
            .fill(PAGE, x, y, width, height)
            .fill(SIDEBAR, x, y, width / 4, height)
        }

        fn place(&self, size: (f64, f64), at: (f64, f64)) -> Option<(f64, f64)> {
            self.place_at_scale(1.0, size, at)
        }

        fn place_at_scale(
            &self,
            scale: f64,
            size: (f64, f64),
            at: (f64, f64),
        ) -> Option<(f64, f64)> {
            let output = LogicalRect {
                origin: LogicalPoint {
                    x: 1000.0,
                    y: -50.0,
                },
                width: f64::from(self.0.width()) / scale,
                height: f64::from(self.0.height()) / scale,
            };
            let place = window_place(
                &self.0,
                output,
                LogicalSize {
                    width: size.0,
                    height: size.1,
                },
                LogicalPoint {
                    x: 1000.0 + at.0,
                    y: -50.0 + at.1,
                },
            )?;
            assert_eq!((place.width, place.height), size);
            Some((place.origin.x - 1000.0, place.origin.y + 50.0))
        }
    }

    fn opaque([red, green, blue]: [u8; 3]) -> Rgba<u8> {
        Rgba([red, green, blue, 255])
    }

    #[test]
    fn a_tiled_window_is_found_by_the_ring_round_it() {
        let screen = Screen::new(800, 400).window(216, 16, 300, 368, 4);
        for at in [(216.0, 16.0), (400.0, 200.0), (515.0, 383.0)] {
            assert_eq!(screen.place((300.0, 368.0), at), Some((216.0, 16.0)));
        }
        // It is not where the point is, or not of that size.
        assert_eq!(screen.place((300.0, 368.0), (600.0, 200.0)), None);
        assert_eq!(screen.place((299.0, 368.0), (400.0, 200.0)), None);
        assert_eq!(screen.place((900.0, 368.0), (400.0, 200.0)), None);
    }

    #[test]
    fn a_window_beside_another_of_its_size_is_told_by_the_point() {
        let screen = Screen::new(800, 400)
            .window(16, 16, 376, 368, 0)
            .window(408, 16, 376, 368, 4);
        let size = (376.0, 368.0);
        assert_eq!(screen.place(size, (100.0, 200.0)), Some((16.0, 16.0)));
        assert_eq!(screen.place(size, (500.0, 200.0)), Some((408.0, 16.0)));
    }

    #[test]
    fn a_window_against_the_edges_of_its_output_is_found_by_its_free_sides() {
        let screen = Screen::new(800, 400).fill(PAGE, 0, 0, 400, 400);
        assert_eq!(
            screen.place((400.0, 400.0), (200.0, 90.0)),
            Some((0.0, 0.0))
        );
        let below = Screen::new(800, 400).fill(PAGE, 0, 150, 800, 250);
        assert_eq!(
            below.place((800.0, 250.0), (200.0, 300.0)),
            Some((0.0, 150.0))
        );
    }

    #[test]
    fn windows_of_one_application_with_nothing_between_them_are_not_told_apart() {
        // The sidebars' edges lie as far apart as the windows are wide, and
        // the line between the windows is not drawn.
        let mut screen = Screen::new(900, 400).fill(PAGE, 0, 0, 900, 400);
        for x in [0, 300, 600] {
            screen = screen.fill(SIDEBAR, x + 75, 0, 50, 400);
        }
        for at in [150.0, 450.0, 750.0] {
            assert_eq!(screen.place((300.0, 400.0), (at, 200.0)), None, "{at}");
        }
    }

    #[test]
    fn a_window_whose_sides_do_not_all_show_is_not_placed() {
        // Its colour is that of the wall, but for the sidebar.
        let hidden = Screen::new(800, 400).fill(SIDEBAR, 216, 16, 75, 368);
        assert_eq!(hidden.place((300.0, 368.0), (400.0, 200.0)), None);
        // Another window lies over a corner, then over half of a side.
        let shown = || Screen::new(800, 400).window(216, 16, 300, 368, 4);
        let corner = shown().fill(PAGE, 480, 340, 300, 60);
        assert_eq!(
            corner.place((300.0, 368.0), (400.0, 200.0)),
            Some((216.0, 16.0))
        );
        let half = shown().fill(PAGE, 480, 200, 300, 200);
        assert_eq!(half.place((300.0, 368.0), (300.0, 100.0)), None);
    }

    #[test]
    fn a_scaled_output_is_searched_in_its_own_pixels() {
        let twice = Screen::new(800, 400).window(216, 16, 300, 368, 8);
        assert_eq!(
            twice.place_at_scale(2.0, (150.0, 184.0), (200.0, 100.0)),
            Some((108.0, 8.0))
        );
        // 243 logical pixels are 303.75 pixels of the screen.
        let blurred = Screen::new(1000, 500)
            .window(200, 20, 304, 460, 5)
            .fill([190, 220, 250], 200, 20, 1, 460)
            .fill([190, 220, 250], 503, 20, 1, 460);
        let (x, y) = blurred
            .place_at_scale(1.25, (243.0, 368.0), (240.0, 200.0))
            .unwrap();
        assert!(
            (x - 160.0).abs() <= 2.0 && (y - 16.0).abs() <= 2.0,
            "{x} {y}"
        );
    }
}
