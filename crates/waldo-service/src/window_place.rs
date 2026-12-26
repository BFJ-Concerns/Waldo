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
//!
//! Where a window reaches the edge of the output, nothing shows its side
//! there, and a line inside a window that lies further in, such as the edge of
//! its sidebar, can be as far from that edge as the window is wide. The frame
//! tells the two apart: it turns the window's corner and goes on to the edge of
//! the output, in the one colour. A line at one side alone is taken for none.
//!
//! An application may draw a thin outline of its own round its window, over
//! the frame, as Firefox does in GTK's dark style. That line follows the
//! window's rounded corners and so stops short of the output's edge, and the
//! frame is then looked for just outside it.

use std::{collections::BTreeMap, ops::Range};

use image::RgbaImage;
use waldo_protocol::{LogicalPoint, LogicalRect, LogicalSize};

/// How far two pixels lie apart in some channel, at the least, for a side of
/// the window to run between them.
const APART: u8 = 12;
/// How far a colour's channels lie apart, at the least, for it to be known in
/// another shade. Greys, and the dark colours of one theme, are all shades of
/// each other.
const COLOURED: u8 = 48;
/// How much of a side has to be seen, in hundredths. A notification or the
/// corner of another window may lie over the rest.
const SEEN_PERCENT: usize = 90;
/// How much of each end of a side is passed over, in logical pixels, as the
/// window's corners may be rounded.
const CORNER: f64 = 24.0;
/// How thick an outline that an application draws round its window is, in
/// logical pixels.
const OUTLINE: f64 = 1.0;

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
    let pixel = |[x, y]: [usize; 2]| {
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
            let framed = sides.part(|x| pixel([x, y]));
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
                .filter(|x| ends.part(|y| pixel([*x, y])))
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
    let (left, top) = found?;
    let window = [
        (across.sides(left, blur), down.along(top, blur, corner)?),
        (down.sides(top, blur), across.along(left, blur, corner)?),
    ];
    let pixel_of = |axis, across, along| {
        pixel(if axis == 0 {
            [across, along]
        } else {
            [along, across]
        })
    };
    let at_the_edge = |sides: &Sides| sides.before.is_none() || sides.after.is_none();
    if window.iter().any(|(sides, _)| at_the_edge(sides)) && !framed(&window, pixel_of) {
        let outline = (OUTLINE * scale).ceil() as usize;
        let [(at_sides, along_sides), (at_ends, along_ends)] = &window;
        let beyond = [
            (
                at_sides.further_out(outline, across.extent)?,
                along_sides.clone(),
            ),
            (
                at_ends.further_out(outline, down.extent)?,
                along_ends.clone(),
            ),
        ];
        if colour_outside(&window, pixel_of).is_none() || !framed(&beyond, pixel_of) {
            return None;
        }
    }
    Some(LogicalRect {
        origin: LogicalPoint {
            x: output.origin.x + left as f64 / scale,
            y: output.origin.y + top as f64 / scale,
        },
        width: size.width,
        height: size.height,
    })
}

/// Whether one frame is seen round a window that reaches the edge of the
/// output, given each pair of its opposite sides and how those run. A window
/// as large as the output needs none. `pixel` reads a pixel of the pair given,
/// by its place across the sides and its place along them.
fn framed(window: &[(Sides, Along); 2], pixel: impl Fn(usize, usize, usize) -> [u8; 3]) -> bool {
    if window
        .iter()
        .all(|(sides, _)| sides.before.is_none() && sides.after.is_none())
    {
        return true;
    }
    let Some(colour) = colour_outside(window, &pixel) else {
        return false;
    };
    window.iter().enumerate().all(|(axis, (sides, along))| {
        let is_frame = |across, place| is_shade(pixel(axis, across, place), colour);
        [(sides.before, sides.first), (sides.after, sides.last)]
            .into_iter()
            .all(|(side, edge)| match side {
                Some((outside, _)) => along
                    .to_the_edge
                    .iter()
                    .cloned()
                    .flatten()
                    .all(|place| is_frame(outside, place)),
                // It is the window that lies at the edge.
                None => along.mostly_between_corners(|place| !is_frame(edge, place)),
            })
    })
}

/// The one colour, in whatever shades, seen just outside every side of the
/// window that shows, between its corners. A line at one side alone has none:
/// what tells a frame from a line is that it turns a corner.
fn colour_outside(
    window: &[(Sides, Along); 2],
    pixel: impl Fn(usize, usize, usize) -> [u8; 3],
) -> Option<[u8; 3]> {
    let mut colours = BTreeMap::new();
    let mut seen = 0;
    for (axis, (sides, along)) in window.iter().enumerate() {
        for (outside, _) in [sides.before, sides.after].into_iter().flatten() {
            seen += 1;
            for place in along.between_corners.clone() {
                *colours.entry(pixel(axis, outside, place)).or_insert(0) += 1;
            }
        }
    }
    let (colour, _) = colours
        .into_iter()
        .max_by_key(|(_, count): &(_, usize)| *count)?;
    let of_one_colour = window.iter().enumerate().all(|(axis, (sides, along))| {
        [sides.before, sides.after]
            .into_iter()
            .flatten()
            .all(|(outside, _)| {
                along.mostly_between_corners(|place| is_shade(pixel(axis, outside, place), colour))
            })
    });
    (seen > 1 && of_one_colour).then_some(colour)
}

/// Whether `one` is `other`, or another shade of it where both are coloured
/// enough to tell. The shadow that a window casts darkens the ring that Niri
/// draws round it, below the window more than at its sides.
fn is_shade(one: [u8; 3], other: [u8; 3]) -> bool {
    let coloured = |colour: [u8; 3]| {
        let brightest = colour.into_iter().max().unwrap_or(0);
        let darkest = colour.into_iter().min().unwrap_or(0);
        (brightest - darkest >= COLOURED).then(|| {
            // With its brightest channel at the full.
            colour.map(|channel| (u16::from(channel) * 255 / u16::from(brightest)) as u8)
        })
    };
    difference(one, other) < APART
        || matches!((coloured(one), coloured(other)),
            (Some(one), Some(other)) if difference(one, other) < APART)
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
            first: start + blur,
            last: end - 1 - blur,
        }
    }

    /// How the sides of the other axis run along this one, where the window
    /// begins at `start`.
    fn along(&self, start: usize, blur: usize, corner: usize) -> Option<Along> {
        let between_corners = between_corners(start, self.length, corner)?;
        let sides = self.sides(start, blur);
        let before = sides.before.map_or(0..between_corners.start, |_| 0..0);
        let after = sides
            .after
            .map_or(between_corners.end..self.extent, |_| 0..0);
        Some(Along {
            between_corners,
            to_the_edge: [before, after],
        })
    }
}

/// How two opposite sides of the window run, by the pixels along them.
#[derive(Clone)]
struct Along {
    between_corners: Range<usize>,
    /// From either corner that is at the edge of the output to that edge.
    to_the_edge: [Range<usize>; 2],
}

impl Along {
    fn mostly_between_corners(&self, shown: impl Fn(usize) -> bool) -> bool {
        let count = self.between_corners.clone().filter(|at| shown(*at)).count();
        mostly(count, self.between_corners.len())
    }
}

/// The pixels just outside and just inside the two opposite sides of a
/// window, `None` where the side is the output's own.
struct Sides {
    before: Option<(usize, usize)>,
    after: Option<(usize, usize)>,
    /// The first pixel of the window and its last.
    first: usize,
    last: usize,
}

impl Sides {
    /// The same sides with what is outside them read `by` pixels further out,
    /// `None` where that is off the output, which is `extent` long.
    fn further_out(&self, by: usize, extent: usize) -> Option<Self> {
        let before = match self.before {
            Some((outside, inside)) => Some((outside.checked_sub(by)?, inside)),
            None => None,
        };
        let after = match self.after {
            Some((outside, inside)) if outside + by < extent => Some((outside + by, inside)),
            Some(_) => return None,
            None => None,
        };
        Some(Self {
            before,
            after,
            ..*self
        })
    }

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
fn between_corners(start: usize, length: usize, corner: usize) -> Option<Range<usize>> {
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
    fn a_window_against_the_edges_of_its_output_is_found_by_the_ring_round_the_rest() {
        // In a corner, as on a private desktop, and against one edge alone.
        let at = |x: u32, y: u32, width: u32, height: u32| {
            Screen::new(800, 400)
                .fill(RING, x.max(4) - 4, y.max(4) - 4, width + 8, height + 8)
                .fill(PAGE, x, y, width, height)
                .fill(SIDEBAR, x, y, width / 4, height)
        };
        for (x, y) in [(0, 0), (400, 0), (0, 100), (400, 100), (0, 50), (200, 100)] {
            let screen = at(x, y, 400, 300);
            assert_eq!(
                screen.place((400.0, 300.0), (f64::from(x) + 150.0, 200.0)),
                Some((f64::from(x), f64::from(y)))
            );
        }
    }

    #[test]
    fn a_window_as_high_as_its_output_is_found_by_the_ring_at_its_sides() {
        let screen = |x, width| {
            Screen::new(800, 400)
                .fill(RING, 196, 0, 308, 400)
                .fill(PAGE, x, 0, width, 400)
        };
        let place = |screen: Screen, width| screen.place((width, 400.0), (350.0, 200.0));
        assert_eq!(place(screen(200, 300), 300.0), Some((200.0, 0.0)));
        // As large as the output, which leaves no doubt.
        assert_eq!(place(screen(0, 800), 800.0), Some((0.0, 0.0)));
    }

    #[test]
    fn a_ring_that_the_window_shades_is_one_frame_and_two_dark_colours_are_not() {
        // As GTK shades Niri's ring in the corner of a private desktop, most
        // below the window and hardly at all at the edge of the output.
        let framed_in = |right, below| {
            Screen::new(800, 400)
                .fill(below, 0, 300, 304, 4)
                .fill(right, 300, 0, 4, 300)
                .fill(PAGE, 0, 0, 300, 300)
        };
        let place = |screen: Screen| screen.place((300.0, 300.0), (150.0, 150.0));
        let (right, below) = ([71, 112, 143], [59, 93, 119]);
        let shaded = framed_in(right, below).fill([122, 191, 244], 300, 0, 4, 2);
        assert_eq!(place(shaded), Some((0.0, 0.0)));
        assert_eq!(place(framed_in(right, [119, 93, 59])), None);
        for (right, below) in [([110; 3], [80; 3]), ([30, 30, 46], [17, 17, 27])] {
            assert_eq!(place(framed_in(right, below)), None);
        }
    }

    #[test]
    fn an_outline_that_an_application_draws_over_the_ring_is_looked_past() {
        const OUTLINE: [u8; 3] = [58, 58, 60];
        // As Firefox draws it in GTK's dark style, in the corner of a private
        // desktop: over the ring, but for the window's rounded corners.
        let outlined = |thick: u32| {
            Screen::new(800, 400)
                .fill([107, 169, 215], 0, 0, 308, 308)
                .fill([113, 177, 226], 300, 0, 8, 300)
                .fill(OUTLINE, 300, 12, thick, 276)
                .fill(OUTLINE, 12, 300, 276, thick)
                .fill(PAGE, 0, 0, 300, 300)
        };
        let at = (150.0, 150.0);
        assert_eq!(outlined(1).place((300.0, 300.0), at), Some((0.0, 0.0)));
        assert_eq!(
            outlined(2).place_at_scale(2.0, (150.0, 150.0), (75.0, 75.0)),
            Some((0.0, 0.0))
        );
        // A thicker line is no outline, nor is one with no ring beyond it.
        assert_eq!(outlined(3).place((300.0, 300.0), at), None);
        let bare = Screen::new(800, 400)
            .fill([20; 3], 300, 12, 1, 276)
            .fill([20; 3], 12, 300, 276, 1)
            .fill(PAGE, 0, 0, 300, 300)
            .fill(SIDEBAR, 301, 0, 499, 400);
        assert_eq!(bare.place((300.0, 300.0), at), None);
    }

    #[test]
    fn a_line_inside_a_window_is_not_taken_for_its_side() {
        let screen = || Screen::new(800, 400);
        for (inside, screen, size) in [
            // The window is at 100, beside another of its colour, and as high
            // as the output.
            (
                "a sidebar's edge",
                screen()
                    .fill(SIDEBAR, 0, 0, 300, 400)
                    .fill(PAGE, 300, 0, 500, 400),
                (300.0, 400.0),
            ),
            (
                "a toolbar's edge",
                screen()
                    .fill(SIDEBAR, 0, 0, 800, 250)
                    .fill(PAGE, 0, 250, 800, 150),
                (800.0, 250.0),
            ),
            // The window is at 20, between a wall above it and below.
            (
                "a sidebar's edge with the window's top and bottom",
                screen()
                    .fill(PAGE, 0, 50, 300, 300)
                    .fill(SIDEBAR, 300, 50, 500, 300),
                (300.0, 300.0),
            ),
            // The same, where a line parts the sidebar from content that has
            // the colour of the wall.
            (
                "a line beside a sidebar with the window's top and bottom",
                screen()
                    .fill(PAGE, 0, 50, 300, 300)
                    .fill(SIDEBAR, 300, 50, 1, 300),
                (300.0, 300.0),
            ),
            // The window is at 16, 16, before a wall of its own colour.
            (
                "the scroll bars at its right and below",
                screen()
                    .fill(SIDEBAR, 300, 16, 16, 300)
                    .fill(SIDEBAR, 16, 300, 300, 16),
                (300.0, 300.0),
            ),
            // The window is at 100 and as high as the output, before a wall of
            // its own colour.
            (
                "a panel short of the window's top and bottom",
                screen().fill(PAGE, 200, 24, 300, 352),
                (300.0, 400.0),
            ),
            // The window is at 16, 0, before a wall of its own colour.
            (
                "the edge of a list as high as the window",
                screen().fill(PAGE, 16, 0, 284, 300),
                (300.0, 300.0),
            ),
        ] {
            assert_eq!(screen.place(size, (250.0, 150.0)), None, "{inside}");
        }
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
