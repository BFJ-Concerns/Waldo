use std::{
    io::Cursor,
    num::{NonZeroU32, NonZeroUsize},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use image::{ImageFormat, RgbaImage};
use serde_json::{Map, Value, json};
use waldo_protocol::{
    CoordinateMapping, ErrorCode, LogicalPoint, LogicalRect, Observation, PixelSize, ProtocolError,
    ServerMessage, StopReason,
};

use crate::{
    parts::{self, Area, Part},
    picture_size,
    tools::ToolResult,
    webp_image,
};
use waldo_settings::{ModelImageFormat, Settings, SettingsError};
use waldo_socket::TransportError;

/// How observation images are prepared for the model.
#[derive(Clone, Copy, Debug)]
pub struct ImagePresentation {
    /// The longest edge a whole picture is delivered at, in pixels, where the
    /// person has set one. Otherwise it goes as large as clients leave
    /// untouched and, in parts, as large as the parts can hold.
    pub max_edge: Option<NonZeroU32>,
    pub format: ModelImageFormat,
    /// The most bytes of an image the client shows its model, where it has
    /// such a limit. A picture then goes in parts within it.
    pub max_bytes: Option<NonZeroUsize>,
}

/// A picture ready to deliver, whole or in parts.
#[derive(Debug)]
struct Picture {
    mime_type: &'static str,
    parts: Vec<PicturePart>,
}

#[derive(Debug)]
struct PicturePart {
    data_base64: String,
    image_pixels: PixelSize,
    /// The desktop-logical rectangle this part shows.
    logical_bounds: LogicalRect,
}

impl ImagePresentation {
    pub fn from_settings(settings: &Settings) -> Result<Self, SettingsError> {
        Ok(Self {
            max_edge: settings.model_image_max_edge()?,
            format: settings.model_image_format()?,
            max_bytes: settings.model_image_max_bytes()?,
        })
    }
}

/// Renders a controller response as an MCP tool result. `isError` is set for
/// a protocol error, a batch that did not complete, unfinished desktop or
/// lease cleanup, and an observation image that could not
/// be presented; an inconclusive application outcome on a completed batch
/// is not an error. The structured content is the controller's whole
/// response either way, including any cleanup limitation.
pub(crate) fn tool_response(mut response: ServerMessage, presentation: ImagePresentation) -> Value {
    if let ServerMessage::Error { error, .. } = &response {
        return tool_failure(error.clone());
    }

    let batch_failed = matches!(
        &response,
        ServerMessage::Acted { result, .. } if result.stop_reason != StopReason::Completed
    );
    let cleanup_failed = match &response {
        ServerMessage::Stopped { result, .. } => result.cleanup_limitation.is_some(),
        ServerMessage::HandedOver { result, .. } => result.cleanup_limitation.is_some(),
        ServerMessage::DesktopEnded { result, .. } => result.cleanup_limitation.is_some(),
        _ => false,
    };
    let presented = present_response_images(&mut response, presentation);
    let mut response = serde_json::to_value(response).expect("controller responses serialise");
    let is_error = batch_failed || cleanup_failed || presented.is_err();
    let picture = presented.unwrap_or_else(|error| {
        // The receipts stay: the actions they report ran whether or not the
        // resulting image can be shown, and repeating them is not safe.
        response["presentation_error"] = serde_json::to_value(ProtocolError {
            code: ErrorCode::Internal,
            message: format!("the picture could not be prepared: {error}. An act this came from has still run as its receipts say, so observe again and do not repeat it"),
            retryable: false,
        })
        .expect("protocol errors serialise");
        None
    });
    describe_image(&mut response, picture.as_ref());
    let mut content = vec![json!({
        "type": "text",
        "text": serde_json::to_string(&response).expect("structured response serialises")
    })];
    if let Some(picture) = picture {
        content.extend(picture_content(picture));
    }
    serde_json::to_value(ToolResult {
        content,
        structured_content: Some(response),
        is_error,
    })
    .expect("tool result serialises")
}

/// Adds to the result of a call the person was asked for that they were asked
/// just now, what of their answer could not be kept, and what the agent is to
/// pass on to them.
pub(crate) fn note_permission_asked(
    result: &mut Value,
    limitations: &[String],
    to_pass_on: Option<&str>,
) {
    result["structuredContent"]["permission_asked_now"] = json!(true);
    if let Some(message) = to_pass_on {
        result["structuredContent"]["permission_message"] = json!(message);
    }
    if !limitations.is_empty() {
        result["structuredContent"]["permission_limitation"] = json!(limitations.join(" "));
    }
    result["content"][0]["text"] = json!(result["structuredContent"].to_string());
}

/// Adds to a result, as `field`, what became of calls cancelled before it,
/// which it has nothing else to do with.
pub(crate) fn note_cancelled(result: &mut Value, field: &str, reports: Vec<Value>) {
    result["structuredContent"][field] = Value::Array(reports);
    result["content"][0]["text"] = json!(result["structuredContent"].to_string());
}

/// Puts in place of an observation's image data what became of it: delivered
/// beside the structured result, with where each part lies if it was cut, or
/// withheld because it could not be presented.
fn describe_image(response: &mut Value, picture: Option<&Picture>) {
    let Some(image) = observation_image(response) else {
        return;
    };
    image.remove("data_base64");
    let Some(picture) = picture else {
        image.insert("withheld".into(), Value::Bool(true));
        return;
    };
    image.remove("mime_type");
    image.insert("delivered_as_content".into(), Value::Bool(true));
    if picture.parts.len() > 1 {
        let parts = picture.parts.iter().map(PicturePart::placement).collect();
        image.insert("parts".into(), Value::Array(parts));
    }
}

/// The content blocks of a picture: its image, or each part's image after a
/// line saying which part it is and where it lies.
fn picture_content(picture: Picture) -> Vec<Value> {
    let count = picture.parts.len();
    let mut content = Vec::new();
    for (index, part) in picture.parts.into_iter().enumerate() {
        if count > 1 {
            let text = format!("Part {} of {count}: {}", index + 1, part.placement());
            content.push(json!({ "type": "text", "text": text }));
        }
        content.push(json!({
            "type": "image", "mimeType": picture.mime_type, "data": part.data_base64
        }));
    }
    content
}

impl PicturePart {
    fn new(part: &Part, whole: &CoordinateMapping) -> Self {
        let bounds = whole.logical_bounds;
        let area = part.area;
        let across = bounds.width / f64::from(whole.model_image_pixels.width);
        let down = bounds.height / f64::from(whole.model_image_pixels.height);
        Self {
            data_base64: BASE64.encode(&part.encoded),
            image_pixels: PixelSize {
                width: area.width,
                height: area.height,
            },
            logical_bounds: LogicalRect {
                origin: LogicalPoint {
                    x: bounds.origin.x + f64::from(area.x) * across,
                    y: bounds.origin.y + f64::from(area.y) * down,
                },
                width: f64::from(area.width) * across,
                height: f64::from(area.height) * down,
            },
        }
    }

    fn placement(&self) -> Value {
        json!({ "image_pixels": self.image_pixels, "logical_bounds": self.logical_bounds })
    }
}

fn present_response_images(
    response: &mut ServerMessage,
    presentation: ImagePresentation,
) -> Result<Option<Picture>, String> {
    let observation = match response {
        ServerMessage::Observed { observation, .. } => Some(observation),
        ServerMessage::Acted { result, .. } => result.observation.as_mut(),
        _ => None,
    };
    observation
        .map(|observation| present_observation_image(observation, presentation))
        .transpose()
}

fn present_observation_image(
    observation: &mut Observation,
    presentation: ImagePresentation,
) -> Result<Picture, String> {
    if observation.image.mime_type != "image/png" {
        return Err(format!(
            "unsupported observation image type {}",
            observation.image.mime_type
        ));
    }
    let png = BASE64
        .decode(&observation.image.data_base64)
        .map_err(|error| format!("decode controller PNG: {error}"))?;
    let decoded = image::load_from_memory_with_format(&png, ImageFormat::Png)
        .map_err(|error| format!("decode controller PNG pixels: {error}"))?
        .into_rgba8();
    let source = decoded.dimensions();
    let (source_width, source_height) = source;
    let decoded_size = PixelSize {
        width: source_width,
        height: source_height,
    };
    if decoded_size != observation.coordinates.source_pixels {
        return Err(format!(
            "controller source dimensions {}x{} do not match decoded PNG {}x{}",
            observation.coordinates.source_pixels.width,
            observation.coordinates.source_pixels.height,
            source_width,
            source_height
        ));
    }

    let mime_type = match presentation.format {
        ModelImageFormat::Webp if webp_image::holds(source_width, source_height) => "image/webp",
        _ => "image/png",
    };
    let encode = |picture: &RgbaImage| match mime_type {
        "image/webp" => webp_image::encode(picture),
        _ => encode_png(picture),
    };
    let in_parts = match presentation.max_bytes {
        Some(limit) => parts::at_largest_size(&decoded, presentation.max_edge, limit, &encode)?,
        None => None,
    };
    let (size, parts) = match in_parts {
        Some(in_parts) => (in_parts.size, in_parts.parts),
        None => {
            let size = picture_size::as_one_image(source, presentation.max_edge);
            let encoded = if size != source {
                encode(&picture_size::resize(&decoded, size)?)?
            } else if mime_type == "image/png" {
                png
            } else {
                encode(&decoded)?
            };
            let area = Area::whole(size);
            (size, vec![Part { area, encoded }])
        }
    };
    observation.coordinates.model_image_pixels = PixelSize {
        width: size.0,
        height: size.1,
    };
    Ok(Picture {
        mime_type,
        parts: parts
            .iter()
            .map(|part| PicturePart::new(part, &observation.coordinates))
            .collect(),
    })
}

fn encode_png(picture: &RgbaImage) -> Result<Vec<u8>, String> {
    let mut png = Cursor::new(Vec::new());
    picture
        .write_to(&mut png, ImageFormat::Png)
        .map_err(|error| format!("encode presented PNG: {error}"))?;
    Ok(png.into_inner())
}

fn observation_image(response: &mut Value) -> Option<&mut Map<String, Value>> {
    let observation = if response.get("observation").is_some() {
        response.get_mut("observation")
    } else {
        response
            .get_mut("result")
            .and_then(|result| result.get_mut("observation"))
    };
    observation
        .and_then(|observation| observation.get_mut("image"))
        .and_then(Value::as_object_mut)
}

pub(crate) fn tool_failure(error: ProtocolError) -> Value {
    let code = serde_json::to_value(error.code)
        .expect("error codes serialise")
        .as_str()
        .expect("error codes serialise as strings")
        .to_owned();
    let message = format!("{code}: {}", error.message);
    let structured = json!({
        "type": "error",
        "request_id": null,
        "error": error,
    });
    serde_json::to_value(ToolResult {
        content: vec![json!({ "type": "text", "text": message })],
        structured_content: Some(structured),
        is_error: true,
    })
    .expect("tool failure serialises")
}

pub(crate) fn transport_failure(error: TransportError) -> Value {
    let (message, retryable) = match error {
        TransportError::OutcomeUnknown { reason } => (
            format!(
                "the request may have run, but its answer was lost: {reason}. Observe before you decide whether to send it again"
            ),
            false,
        ),
        error => (
            format!(
                "Waldo's service gave no usable answer: {error}. Try once more and, if that fails too, tell the user. Leave restarting `waldod` to them, since it ends every private desktop"
            ),
            true,
        ),
    };
    tool_failure(ProtocolError::backend_failure(message, retryable))
}

#[cfg(test)]
mod tests {
    use std::{io::Cursor, num::NonZeroUsize};

    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use image::{DynamicImage, GenericImageView, ImageBuffer, ImageFormat, Rgba};
    use serde_json::json;
    use waldo_protocol::{
        CaptureProvenance, CaptureRoute, CoordinateMapping, FocusState, ImageData, LogicalPoint,
        LogicalRect, Observation, ObservationId, OutputId, OutputTransform, PixelSize,
        ServerMessage, SourceSelector,
    };

    use waldo_protocol::{ErrorCode, ProtocolError};

    use waldo_settings::ModelImageFormat;

    use super::{ImagePresentation, present_observation_image, tool_failure};

    fn presentation(max_edge: u32) -> ImagePresentation {
        ImagePresentation {
            max_edge: std::num::NonZeroU32::new(max_edge),
            format: ModelImageFormat::Webp,
            max_bytes: None,
        }
    }

    /// An observation whose picture shows a rectangle at (200, 40): 1000 by
    /// 600 for one 10 pixels wide, else twice the picture's size.
    fn observation(picture: DynamicImage) -> Observation {
        let (width, height) = picture.dimensions();
        let mut encoded = Cursor::new(Vec::new());
        picture.write_to(&mut encoded, ImageFormat::Png).unwrap();
        let pixels = PixelSize { width, height };
        // The coordinate checks need a scale other than one.
        let logical = if width == 10 {
            (1000.0, 600.0)
        } else {
            (f64::from(width) * 2.0, f64::from(height) * 2.0)
        };
        Observation {
            desktop_id: waldo_protocol::DesktopId::from_index(1).unwrap(),
            id: ObservationId::new(7),
            captured_at_unix_ms: 1,
            source: SourceSelector::Output {
                output_id: OutputId("fixture".into()),
            },
            stable_output_id: OutputId("fixture".into()),
            capture: CaptureProvenance {
                route: CaptureRoute::FullOutput,
                output_local_bounds: None,
            },
            image: ImageData {
                mime_type: "image/png".into(),
                data_base64: BASE64.encode(encoded.into_inner()),
            },
            coordinates: CoordinateMapping {
                source_pixels: pixels,
                model_image_pixels: pixels,
                logical_bounds: LogicalRect {
                    origin: LogicalPoint { x: 200.0, y: 40.0 },
                    width: logical.0,
                    height: logical.1,
                },
                scale: 1.0,
                transform: OutputTransform::Normal,
            },
            focus: FocusState {
                window_id: None,
                element: None,
            },
            accessibility: Vec::new(),
            accessibility_available: false,
            accessibility_limitation: None,
            continuation: None,
        }
    }

    fn small_picture() -> DynamicImage {
        DynamicImage::ImageRgba8(ImageBuffer::from_fn(10, 6, |x, y| {
            let cell = (x / 2) + (y / 2) * 5;
            Rgba([cell as u8 * 11, 255 - cell as u8 * 7, cell as u8 * 3, 255])
        }))
    }

    fn observed(picture: DynamicImage) -> ServerMessage {
        ServerMessage::Observed {
            request_id: waldo_protocol::RequestId::new(3),
            observation: observation(picture),
        }
    }

    #[test]
    fn images_are_emitted_once_as_mcp_image_content() {
        let result = super::tool_response(observed(small_picture()), presentation(64));

        let content = result["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[1]["type"], "image");
        let image = &result["structuredContent"]["observation"]["image"];
        assert_eq!(image, &json!({"delivered_as_content": true}));
        assert!(
            !content[0]["text"]
                .as_str()
                .unwrap()
                .contains(content[1]["data"].as_str().unwrap())
        );
    }

    #[test]
    fn a_picture_over_the_byte_limit_arrives_in_parts_that_each_say_where_they_lie() {
        let mut noise = 7_u32;
        let picture = image::RgbaImage::from_fn(500, 300, |_, y| {
            noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            let ink = y % 16 < 10 && noise >> 30 == 0;
            Rgba(if ink { [0, 0, 0, 255] } else { [255; 4] })
        });
        for format in [ModelImageFormat::Webp, ModelImageFormat::Png] {
            let whole = ImagePresentation {
                format,
                ..presentation(2048)
            };
            let message = || observed(DynamicImage::ImageRgba8(picture.clone()));
            let decode = |content: &serde_json::Value| {
                BASE64.decode(content["data"].as_str().unwrap()).unwrap()
            };
            let size = decode(&super::tool_response(message(), whole)["content"][1]).len();
            let limit = size / 3;
            let limited = ImagePresentation {
                max_bytes: NonZeroUsize::new(limit),
                ..whole
            };

            let result = super::tool_response(message(), limited);

            let parts = &result["structuredContent"]["observation"]["image"]["parts"];
            let parts = parts.as_array().unwrap();
            let content = &result["content"].as_array().unwrap()[1..];
            assert_eq!(content.len(), parts.len() * 2);
            for (index, (blocks, part)) in content.as_chunks::<2>().0.iter().zip(parts).enumerate()
            {
                let label = format!("Part {} of {}: {part}", index + 1, parts.len());
                assert_eq!(blocks[0], json!({"type": "text", "text": label}));
                let encoded = decode(&blocks[1]);
                assert!(encoded.len() <= limit);
                let pixels = image::load_from_memory(&encoded).unwrap().into_rgba8();
                assert_eq!(
                    part["image_pixels"],
                    json!({"width": pixels.width(), "height": pixels.height()})
                );
                // The picture shows a rectangle twice its size in logical
                // pixels, at (200, 40): each part's own bounds lead back to
                // the pixels it was cut from.
                let bounds = &part["logical_bounds"];
                let at = |value: &serde_json::Value, origin: f64| {
                    ((value.as_f64().unwrap() - origin) / 2.0).round() as u32
                };
                let (x, y) = (
                    at(&bounds["origin"]["x"], 200.0),
                    at(&bounds["origin"]["y"], 40.0),
                );
                assert_eq!(at(&bounds["width"], 0.0), pixels.width());
                assert_eq!(at(&bounds["height"], 0.0), pixels.height());
                let source =
                    image::imageops::crop_imm(&picture, x, y, pixels.width(), pixels.height());
                assert_eq!(source.to_image(), pixels);
            }
        }
    }

    #[test]
    fn tool_errors_retain_the_protocol_error_as_structured_content() {
        let result = tool_failure(ProtocolError {
            code: ErrorCode::InvalidRequest,
            message: "request does not match the protocol schema".into(),
            retryable: false,
        });

        assert_eq!(result["isError"], true);
        assert_eq!(
            result["structuredContent"]["error"]["code"],
            "invalid_request"
        );
        assert_eq!(result["structuredContent"]["error"]["retryable"], false);
    }

    fn acted(stop_reason: &str, observation: serde_json::Value) -> waldo_protocol::ServerMessage {
        serde_json::from_value(json!({
            "type": "acted",
            "request_id": 3,
            "result": {
                "driving_session": 1,
                "receipts": [{"index": 0, "status": "failed", "route": null, "error": null}],
                "first_not_executed": null,
                "stop_reason": stop_reason,
                "observation": observation,
                "completion_error": null,
                "verification": [],
                "application_outcome": "inconclusive",
                "completion_evidence": {
                    "frame_state": "unchanged",
                    "settle_deadline_reached": false,
                    "verification_agreement": "not_evaluated"
                }
            }
        }))
        .unwrap()
    }

    #[test]
    fn a_batch_that_did_not_complete_is_a_tool_error() {
        let edge = presentation(64);

        let failed = super::tool_response(acted("execution_failed", json!(null)), edge);
        let completed = super::tool_response(acted("completed", json!(null)), edge);

        assert_eq!(failed["isError"], true);
        assert_eq!(
            failed["structuredContent"]["result"]["receipts"][0]["status"],
            "failed"
        );
        assert!(completed.get("isError").is_none());
    }

    /// What an earlier lease left undone reaches the agent, and does not mark
    /// the batch that is told of it as failed.
    #[test]
    fn what_an_earlier_lease_left_is_carried_and_is_no_tool_error() {
        let mut response = acted("completed", json!(null));
        let waldo_protocol::ServerMessage::Acted { result, .. } = &mut response else {
            unreachable!("the response is an Act's");
        };
        result.previous_lease_limitation = Some("clipboard restoration failed".into());

        let told = super::tool_response(response, presentation(64));

        assert!(told.get("isError").is_none());
        assert_eq!(
            told["structuredContent"]["result"]["previous_lease_limitation"],
            "clipboard restoration failed"
        );
    }

    #[test]
    fn a_stop_whose_cleanup_left_state_unrestored_is_a_tool_error() {
        let edge = presentation(64);
        let stopped = |cleanup_limitation: Option<&str>| waldo_protocol::ServerMessage::Stopped {
            request_id: waldo_protocol::RequestId::new(9),
            result: waldo_protocol::StopResult {
                released_sessions: vec![waldo_protocol::ReleasedSession {
                    desktop_id: waldo_protocol::DesktopId::from_index(1).unwrap(),
                    driving_session: waldo_protocol::DrivingSessionId::new(3),
                }],
                cleanup_limitation: cleanup_limitation.map(str::to_owned),
            },
        };

        let clean = super::tool_response(stopped(None), edge);
        let unrestored = super::tool_response(
            stopped(Some(
                "clipboard mutation is blocked until exact restoration succeeds",
            )),
            edge,
        );

        assert!(clean.get("isError").is_none());
        assert_eq!(unrestored["isError"], true);
        assert_eq!(
            unrestored["structuredContent"]["result"]["released_sessions"][0]["driving_session"],
            3
        );
        assert_eq!(
            unrestored["structuredContent"]["result"]["cleanup_limitation"],
            "clipboard mutation is blocked until exact restoration succeeds"
        );
    }

    #[test]
    fn an_end_or_handover_with_unfinished_cleanup_is_a_tool_error() {
        let edge = presentation(64);
        for mut response in [
            json!({"type": "desktop_ended", "request_id": 9, "result": {"desktop_id": "rampant-badger"}}),
            json!({"type": "handed_over", "request_id": 9, "result": {
                "previous_session": 3, "driving_session": 4, "owner": 5
            }}),
        ] {
            let clean =
                super::tool_response(serde_json::from_value(response.clone()).unwrap(), edge);
            assert!(clean.get("isError").is_none());
            response["result"]["cleanup_limitation"] = json!("cleanup incomplete");
            let unfinished =
                super::tool_response(serde_json::from_value(response.clone()).unwrap(), edge);
            assert_eq!(unfinished["isError"], true);
            assert_eq!(unfinished["structuredContent"], response);
        }
    }

    #[test]
    fn an_unpresentable_image_keeps_the_receipts_and_withholds_only_the_image() {
        let observation = json!({
            "id": 7,
            "desktop_id": "rampant-badger",
            "captured_at_unix_ms": 1,
            "source": {"type": "output", "output_id": "fixture"},
            "stable_output_id": "fixture",
            "capture": {"route": "full_output", "output_local_bounds": null},
            "image": {"mime_type": "image/png", "data_base64": BASE64.encode("not a png")},
            "coordinates": {
                "source_pixels": {"width": 10, "height": 6},
                "model_image_pixels": {"width": 10, "height": 6},
                "logical_bounds": {"origin": {"x": 0.0, "y": 0.0}, "width": 10.0, "height": 6.0},
                "scale": 1.0,
                "transform": "normal"
            },
            "focus": {"window_id": null, "element": null},
            "accessibility": [],
            "accessibility_available": false
        });

        let result = super::tool_response(acted("completed", observation), presentation(64));

        assert_eq!(result["isError"], true);
        let structured = &result["structuredContent"];
        assert_eq!(structured["result"]["receipts"][0]["index"], 0);
        assert_eq!(structured["presentation_error"]["retryable"], false);
        assert_eq!(
            structured["result"]["observation"]["image"]["withheld"],
            true
        );
        assert!(structured.to_string().find("data_base64").is_none());
        assert!(
            result["content"]
                .as_array()
                .unwrap()
                .iter()
                .all(|content| content["type"] == "text")
        );
    }

    #[test]
    fn model_image_metadata_matches_the_final_resized_image() {
        let mut observation = observation(small_picture());

        let picture = present_observation_image(&mut observation, presentation(5)).unwrap();

        assert_eq!(picture.mime_type, "image/webp");
        let delivered = BASE64.decode(&picture.parts[0].data_base64).unwrap();
        let decoded = image::load_from_memory_with_format(&delivered, ImageFormat::WebP).unwrap();
        assert_eq!(decoded.dimensions(), (5, 3));
        assert_eq!(
            observation.coordinates.model_image_pixels,
            PixelSize {
                width: 5,
                height: 3
            }
        );
        assert_eq!(
            observation.coordinates.source_pixels,
            PixelSize {
                width: 10,
                height: 6
            }
        );

        // An independent consumer selecting the centre of delivered cell (3, 1)
        // maps to the same logical target without a hidden correction factor.
        let model_x = 3.5;
        let model_y = 1.5;
        let logical_x = observation.coordinates.logical_bounds.origin.x
            + model_x * observation.coordinates.logical_bounds.width / 5.0;
        let logical_y = observation.coordinates.logical_bounds.origin.y
            + model_y * observation.coordinates.logical_bounds.height / 3.0;
        assert_eq!((logical_x, logical_y), (900.0, 340.0));
    }
}
