use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// A position in logical desktop coordinates, not in pixels of the picture.
///
/// A point that is a fraction `f` of the way across the picture is at
/// `logical_bounds.origin.x + f * logical_bounds.width`, and likewise down.
/// `logical_bounds` is in the observation's `coordinates` or, where the
/// picture came in parts, in the line before the part the point is in. An
/// element's `bounds` are in these coordinates already.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LogicalPoint {
    pub x: f64,
    pub y: f64,
}

/// A relative movement in logical desktop coordinates.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LogicalDelta {
    pub x: f64,
    pub y: f64,
}

/// A rectangle in logical desktop coordinates, the same that points are in.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct LogicalRect {
    pub origin: LogicalPoint,
    pub width: f64,
    pub height: f64,
}

impl LogicalRect {
    /// Whether a finite point lies in this half-open rectangle: its origin
    /// edges are inside, its far edges are not.
    pub fn contains(self, point: LogicalPoint) -> bool {
        point.x.is_finite()
            && point.y.is_finite()
            && point.x >= self.origin.x
            && point.y >= self.origin.y
            && point.x < self.origin.x + self.width
            && point.y < self.origin.y + self.height
    }
}

/// A width and height in the compositor's logical desktop coordinate space.
/// Only results carry one, so a reader ignores a field it does not know.
#[derive(Clone, Copy, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct LogicalSize {
    pub width: f64,
    pub height: f64,
}

/// Integer pixel dimensions.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PixelSize {
    pub width: u32,
    pub height: u32,
}

/// The transform applied by the compositor to an output buffer.
#[derive(Clone, Copy, Debug, Deserialize, Eq, JsonSchema, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputTransform {
    Normal,
    Rotate90,
    Rotate180,
    Rotate270,
    Flipped,
    Flipped90,
    Flipped180,
    Flipped270,
}

/// The mappings needed to ground model-image points in desktop input space.
#[derive(Clone, Debug, Deserialize, JsonSchema, PartialEq, Serialize)]
pub struct CoordinateMapping {
    /// Desktop-oriented capture dimensions before presentation resizing.
    pub source_pixels: PixelSize,
    /// Exact decoded dimensions of the image delivered to the model consumer.
    pub model_image_pixels: PixelSize,
    /// Desktop-logical rectangle represented by the complete delivered image.
    ///
    /// A model-image point maps linearly into this rectangle. For example,
    /// `logical_x = origin.x + image_x * width / model_image_pixels.width`.
    pub logical_bounds: LogicalRect,
    pub scale: f64,
    /// Output buffer transform, already accounted for in the delivered image.
    pub transform: OutputTransform,
}

#[cfg(test)]
mod tests {
    use super::{LogicalPoint, LogicalRect};

    #[test]
    fn rectangles_contain_their_origin_edges_but_not_their_far_edges() {
        let rect = LogicalRect {
            origin: LogicalPoint { x: 10.0, y: 20.0 },
            width: 100.0,
            height: 50.0,
        };
        let at = |x, y| rect.contains(LogicalPoint { x, y });

        assert!(at(10.0, 20.0));
        assert!(at(109.9, 69.9));
        assert!(!at(110.0, 40.0));
        assert!(!at(50.0, 70.0));
        assert!(!at(9.9, 40.0));
        assert!(!at(f64::NAN, 40.0));
    }
}
